use std::{
    cell::RefCell,
    ffi::c_void,
    io::{self, ErrorKind},
    mem::MaybeUninit,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    ptr,
    sync::Arc,
    task::Waker,
    time::Duration,
};

use mio::{Interest, Token};
use slab::Slab;
use windows_sys::{
    Wdk::{
        Foundation::OBJECT_ATTRIBUTES,
        Storage::FileSystem::{
            FILE_COMPLETION_INFORMATION, FILE_OPEN, FileReplaceCompletionInformation,
            NtCancelIoFileEx, NtCreateFile, NtSetInformationFile,
        },
        System::IO::NtDeviceIoControlFile,
    },
    Win32::{
        Foundation::{
            ERROR_ABANDONED_WAIT_0, ERROR_ARITHMETIC_OVERFLOW, HANDLE, INVALID_HANDLE_VALUE,
            NTSTATUS, OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError, UNICODE_STRING, WAIT_TIMEOUT,
        },
        Networking::WinSock::{
            self as WinSock, INVALID_SOCKET, SIO_BASE_HANDLE, SIO_BSP_HANDLE_POLL, SOCKET,
            SOCKET_ERROR,
        },
        Storage::FileSystem::{
            FILE_SHARE_READ, FILE_SHARE_WRITE, SetFileCompletionNotificationModes,
        },
        System::IO::{
            CancelIoEx, CreateIoCompletionPort, GetQueuedCompletionStatusEx, IO_STATUS_BLOCK,
            OVERLAPPED, OVERLAPPED_ENTRY, PostQueuedCompletionStatus,
        },
    },
};

use crate::vibeio::{
    driver::{CompletionIoResult, Driver, Interruptor, RegistrationMode},
    fd_inner::{InnerRawHandle, RawOsHandle},
    op::Op,
};

const INTERRUPT_KEY: usize = usize::MAX;
const AFD_POLL_COMPLETION_KEY: usize = usize::MAX - 1;
const IOCP_BATCH_SIZE: usize = 128;
const IOCP_DRAIN_BATCHES: usize = 8;

#[cfg(test)]
mod retirement_tests {
    use std::{
        cell::Cell,
        rc::{Rc, Weak},
    };

    use super::*;

    thread_local! {
        static WAKER_DROP_DRIVER: RefCell<Option<Rc<IocpDriver>>> = const { RefCell::new(None) };
    }

    struct WakerDropScope;
    impl Drop for WakerDropScope {
        fn drop(&mut self) {
            let driver = WAKER_DROP_DRIVER.with(|slot| slot.borrow_mut().take());
            drop(driver);
        }
    }

    struct CheckWakerDrop(Arc<std::sync::atomic::AtomicBool>);
    #[allow(
        clippy::manual_noop_waker,
        reason = "The destructor checks reentrancy; Waker::noop has no destructor to test"
    )]
    impl std::task::Wake for CheckWakerDrop {
        fn wake(self: Arc<Self>) {}
    }
    impl Drop for CheckWakerDrop {
        fn drop(&mut self) {
            WAKER_DROP_DRIVER.with(|slot| {
                let driver = slot.borrow();
                assert!(driver.as_ref().unwrap().state.try_borrow_mut().is_ok());
            });
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn packets_enter_reuse_pools_only_after_completion_acknowledgement() {
        let driver = IocpDriver::new().unwrap();
        let (completion_pointer, poll_pointer) = {
            let mut state = driver.state.borrow_mut();
            let token = state.completions.vacant_key();
            let mut packet = Box::new(OverlappedCtx {
                overlapped: OVERLAPPED::default(),
                token,
            });
            let completion_pointer = &mut packet.overlapped as *mut OVERLAPPED;
            state.completions.insert(Completion {
                waiter: None,
                completed: None,
                overlapped: Some(packet),
                ignored_data: None,
            });
            let token = state.poll_ops.vacant_key();
            let mut packet = Box::new(AfdPollPacket {
                io_status: IO_STATUS_BLOCK::default(),
                token,
                info: AfdPollInfo::new(0, 0),
            });
            let poll_pointer = (&mut packet.io_status as *mut IO_STATUS_BLOCK).cast();
            state.poll_ops.insert(PollOp {
                registration_token: usize::MAX,
                registration_generation: 0,
                packet,
            });
            assert!(state.free_overlapped.is_empty());
            assert!(state.free_poll_packets.is_empty());
            (completion_pointer, poll_pointer)
        };
        driver.process_entries(&[
            OVERLAPPED_ENTRY {
                lpOverlapped: completion_pointer,
                ..OVERLAPPED_ENTRY::default()
            },
            OVERLAPPED_ENTRY {
                lpCompletionKey: AFD_POLL_COMPLETION_KEY,
                lpOverlapped: poll_pointer,
                ..OVERLAPPED_ENTRY::default()
            },
        ]);
        let mut state = driver.state.borrow_mut();
        let mut completion = state
            .free_overlapped
            .pop()
            .expect("acknowledged completion reusable");
        let mut poll = state
            .free_poll_packets
            .pop()
            .expect("acknowledged AFD packet reusable");
        assert_eq!(
            &mut completion.overlapped as *mut OVERLAPPED,
            completion_pointer
        );
        assert_eq!(
            (&mut poll.io_status as *mut IO_STATUS_BLOCK).cast::<OVERLAPPED>(),
            poll_pointer
        );
        assert!(state.poll_ops.is_empty());
        assert!(
            state
                .completions
                .iter()
                .all(|(_, op)| op.overlapped.is_none())
        );
    }

    #[test]
    fn failed_submission_drops_waker_outside_state_borrow() {
        struct UnsupportedOp;
        impl Op for UnsupportedOp {
            type Output = ();
        }
        let driver = Rc::new(IocpDriver::new().unwrap());
        WAKER_DROP_DRIVER.with(|slot| *slot.borrow_mut() = Some(driver.clone()));
        let _scope = WakerDropScope;
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let result = driver.submit_completion(
            &mut UnsupportedOp,
            Waker::from(Arc::new(CheckWakerDrop(dropped.clone()))),
        );
        assert!(
            matches!(result, CompletionIoResult::SubmitErr(error) if error.kind() == ErrorKind::Unsupported)
        );
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
        assert!(driver.state.borrow().completions.is_empty());
    }

    #[test]
    fn packet_batches_are_bounded_and_drain_without_losing_interrupts() {
        let driver = IocpDriver::new().unwrap();
        assert_eq!(driver.process_batch(0).unwrap(), 0);
        let packets = IOCP_BATCH_SIZE * 2 + 1;
        for _ in 0..packets {
            // SAFETY: the driver owns the live port. Interrupt packets carry
            // no OVERLAPPED allocation and are recognized before dereferencing.
            let posted = unsafe {
                PostQueuedCompletionStatus(driver.iocp_handle(), 0, INTERRUPT_KEY, ptr::null_mut())
            };
            assert_ne!(posted, 0);
        }
        let mut removed = 0;
        // Every successful nonempty batch removes at least one packet; bound
        // iterations without assuming Windows always fills the output array.
        for _ in 0..packets {
            let count = driver.process_batch(0).unwrap();
            assert!((1..=IOCP_BATCH_SIZE).contains(&count));
            removed += count;
            assert!(removed <= packets);
            if removed == packets {
                break;
            }
        }
        assert_eq!(removed, packets);
        assert_eq!(driver.process_batch(0).unwrap(), 0);
        assert!(driver.state.borrow().completions.is_empty());
    }

    #[test]
    fn afd_handle_is_cached_and_not_inheritable() {
        use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE_FLAG_INHERIT};
        let driver = IocpDriver::new().unwrap();
        assert!(driver.afd.borrow().is_none());
        let afd = driver.ensure_afd_handle().unwrap();
        assert_eq!(driver.ensure_afd_handle().unwrap(), afd);
        assert_eq!(
            driver.afd.borrow().as_ref().unwrap().as_raw_handle() as HANDLE,
            afd
        );
        let mut flags = 0;
        // SAFETY: driver owns the live AFD handle and flags is writable output.
        assert_ne!(unsafe { GetHandleInformation(afd, &mut flags) }, 0);
        assert_eq!(flags & HANDLE_FLAG_INHERIT, 0);
    }

    #[test]
    fn base_socket_queries_preserve_live_socket_ownership() {
        use std::os::windows::io::AsRawSocket;
        for domain in [socket2::Domain::IPV4, socket2::Domain::IPV6] {
            let socket =
                socket2::Socket::new(domain, socket2::Type::STREAM, Some(socket2::Protocol::TCP))
                    .unwrap();
            let base = IocpDriver::resolve_base_socket(socket.as_raw_socket() as SOCKET).unwrap();
            assert_ne!(base, INVALID_SOCKET);
            // Resolution returns a borrowed provider handle, not a new owner.
            assert_eq!(socket.r#type().unwrap(), socket2::Type::STREAM);
        }
        assert_eq!(
            IocpDriver::resolve_base_socket(INVALID_SOCKET)
                .unwrap_err()
                .raw_os_error(),
            Some(WinSock::WSAENOTSOCK)
        );
    }

    #[test]
    fn repeated_cancellation_retains_both_payloads_until_packet_retirement() {
        let mut state = DriverState {
            registrations: Slab::new(),
            completions: Slab::new(),
            poll_ops: Slab::new(),
            next_registration_generation: 0,
            free_overlapped: Vec::new(),
            free_poll_packets: Vec::new(),
        };
        let token = state.completions.vacant_key();
        let mut ctx = Box::new(OverlappedCtx {
            overlapped: OVERLAPPED::default(),
            token,
        });
        let pointer = &mut ctx.overlapped as *mut OVERLAPPED;
        state.completions.insert(Completion {
            waiter: None,
            completed: None,
            overlapped: Some(ctx),
            ignored_data: None,
        });
        let first = Rc::new(());
        let second = Rc::new(());
        let first_weak = Rc::downgrade(&first);
        let second_weak = Rc::downgrade(&second);
        for payload in [first, second] {
            let (retired, retained_pointer) = state.retain_cancelled(token, Box::new(payload));
            assert!(retired.is_none());
            assert_eq!(retained_pointer, Some(pointer));
        }
        assert!(first_weak.upgrade().is_some());
        assert!(second_weak.upgrade().is_some());
        state.completions[token].completed = Some(0);
        state.completions[token].overlapped = None;
        let (retired, retained_pointer) = state.retain_cancelled(token, Box::new(()));
        assert!(retained_pointer.is_none());
        assert!(state.completions.is_empty());
        assert!(first_weak.upgrade().is_some());
        assert!(second_weak.upgrade().is_some());
        drop(retired);
        assert!(first_weak.upgrade().is_none());
        assert!(second_weak.upgrade().is_none());
    }

    #[test]
    fn successful_completion_counts_do_not_wrap_into_unrelated_errors() {
        for count in [0, 1, i32::MAX as u32] {
            let entry = OVERLAPPED_ENTRY {
                dwNumberOfBytesTransferred: count,
                ..OVERLAPPED_ENTRY::default()
            };
            assert_eq!(
                IocpDriver::completion_result_from_entry(&entry),
                count as i32
            );
        }
        for count in [i32::MAX as u32 + 1, u32::MAX] {
            let entry = OVERLAPPED_ENTRY {
                dwNumberOfBytesTransferred: count,
                ..OVERLAPPED_ENTRY::default()
            };
            assert_eq!(
                IocpDriver::completion_result_from_entry(&entry),
                -(ERROR_ARITHMETIC_OVERFLOW as i32)
            );
        }
    }

    #[test]
    fn native_completion_statuses_preserve_common_errors() {
        use windows_sys::Win32::Foundation::{
            ERROR_HANDLE_EOF, ERROR_INVALID_HANDLE, ERROR_OPERATION_ABORTED, STATUS_CANCELLED,
            STATUS_END_OF_FILE, STATUS_INVALID_HANDLE,
        };
        for (status, expected) in [
            (STATUS_CANCELLED, ERROR_OPERATION_ABORTED),
            (STATUS_END_OF_FILE, ERROR_HANDLE_EOF),
            (STATUS_INVALID_HANDLE, ERROR_INVALID_HANDLE),
        ] {
            let entry = OVERLAPPED_ENTRY {
                Internal: status as usize,
                dwNumberOfBytesTransferred: 123,
                ..OVERLAPPED_ENTRY::default()
            };
            assert_eq!(
                IocpDriver::completion_result_from_entry(&entry),
                -(expected as i32)
            );
        }
    }

    #[test]
    fn shutdown_waits_for_packet_before_releasing_storage() {
        struct Tracked(Rc<Cell<bool>>);
        impl Drop for Tracked {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }
        let mut driver = IocpDriver::new().unwrap();
        let dropped = Rc::new(Cell::new(false));
        let token = driver.state.get_mut().completions.vacant_key();
        let mut ctx = Box::new(OverlappedCtx {
            overlapped: OVERLAPPED::default(),
            token,
        });
        let pointer = &mut ctx.overlapped as *mut OVERLAPPED;
        driver.state.get_mut().completions.insert(Completion {
            waiter: None,
            completed: None,
            overlapped: Some(ctx),
            ignored_data: Some(Box::new(Tracked(dropped.clone()))),
        });
        assert_eq!(
            driver.quiesce(Duration::ZERO).unwrap_err().kind(),
            ErrorKind::TimedOut
        );
        assert!(!dropped.get());
        // SAFETY: this modeled packet uses an owned context held by the driver
        // until dequeued. No kernel I/O was submitted with this pointer.
        let posted = unsafe { PostQueuedCompletionStatus(driver.iocp_handle(), 0, 0, pointer) };
        assert_ne!(posted, 0);
        driver.quiesce(Duration::from_secs(5)).unwrap();
        assert!(dropped.get());
        assert!(driver.state.get_mut().completions.is_empty());
    }

    struct ReentrantDrop {
        driver: Weak<IocpDriver>,
        dropped: Rc<Cell<bool>>,
    }
    impl Drop for ReentrantDrop {
        fn drop(&mut self) {
            let driver = self.driver.upgrade().unwrap();
            assert!(
                driver.state.try_borrow_mut().is_ok(),
                "payload dropped under state borrow"
            );
            self.dropped.set(true);
        }
    }

    #[test]
    fn consuming_completed_record_releases_payload_outside_state_borrow() {
        let driver = Rc::new(IocpDriver::new().unwrap());
        let dropped = Rc::new(Cell::new(false));
        let token = driver.state.borrow_mut().completions.insert(Completion {
            waiter: None,
            completed: Some(7),
            overlapped: None,
            ignored_data: Some(Box::new(ReentrantDrop {
                driver: Rc::downgrade(&driver),
                dropped: dropped.clone(),
            })),
        });
        assert_eq!(driver.get_completion_result(token), Some(7));
        assert!(dropped.get());
        assert_eq!(driver.get_completion_result(token), None);
    }

    #[test]
    fn completed_and_unknown_cancellation_release_payload_outside_borrow() {
        let driver = Rc::new(IocpDriver::new().unwrap());
        for completed in [false, true] {
            let dropped = Rc::new(Cell::new(false));
            let token = if completed {
                driver.state.borrow_mut().completions.insert(Completion {
                    waiter: None,
                    completed: Some(0),
                    overlapped: None,
                    ignored_data: None,
                })
            } else {
                usize::MAX
            };
            // No CancelIoEx call is needed for a completed or unknown token.
            driver.cancel_completion(
                token,
                RawOsHandle::Handle(ptr::null_mut()),
                Box::new(ReentrantDrop {
                    driver: Rc::downgrade(&driver),
                    dropped: dropped.clone(),
                }),
            );
            assert!(dropped.get());
            assert!(driver.state.borrow().completions.is_empty());
        }
    }

    #[test]
    fn dequeuing_cancelled_completion_releases_payload_outside_borrow() {
        let driver = Rc::new(IocpDriver::new().unwrap());
        let dropped = Rc::new(Cell::new(false));
        let mut state = driver.state.borrow_mut();
        let token = state.completions.vacant_key();
        let mut ctx = Box::new(OverlappedCtx {
            overlapped: OVERLAPPED::default(),
            token,
        });
        let pointer = &mut ctx.overlapped as *mut OVERLAPPED;
        state.completions.insert(Completion {
            waiter: None,
            completed: None,
            overlapped: Some(ctx),
            ignored_data: Some(Box::new(ReentrantDrop {
                driver: Rc::downgrade(&driver),
                dropped: dropped.clone(),
            })),
        });
        drop(state);
        let entry = OVERLAPPED_ENTRY {
            lpOverlapped: pointer,
            ..Default::default()
        };
        driver.process_entries(&[entry]);
        assert!(dropped.get());
        assert!(driver.state.borrow().completions.is_empty());
    }
}

const STATUS_PENDING: NTSTATUS = 0x0000_0103;
const IOCTL_AFD_POLL: u32 = 0x0001_2024;
const FILE_SKIP_SET_EVENT_ON_HANDLE: u8 = 0x02;
const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;

const AFD_POLL_RECEIVE: u32 = 0x0001;
const AFD_POLL_RECEIVE_EXPEDITED: u32 = 0x0002;
const AFD_POLL_SEND: u32 = 0x0004;
const AFD_POLL_DISCONNECT: u32 = 0x0008;
const AFD_POLL_ABORT: u32 = 0x0010;
const AFD_POLL_LOCAL_CLOSE: u32 = 0x0020;
const AFD_POLL_CONNECT: u32 = 0x0040;
const AFD_POLL_ACCEPT: u32 = 0x0080;
const AFD_POLL_CONNECT_FAIL: u32 = 0x0100;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AfdPollHandleInfo {
    handle: HANDLE,
    events: u32,
    status: NTSTATUS,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AfdPollInfo {
    timeout: i64,
    number_of_handles: u32,
    exclusive: u32,
    handles: [AfdPollHandleInfo; 1],
}

impl AfdPollInfo {
    #[inline]
    fn new(socket: SOCKET, events: u32) -> Self {
        Self {
            timeout: i64::MAX,
            number_of_handles: 1,
            exclusive: 0,
            handles: [AfdPollHandleInfo {
                handle: socket as HANDLE,
                events,
                status: 0,
            }],
        }
    }
}

pub struct IocpInterruptor {
    port: std::sync::Weak<OwnedHandle>,
}

impl Interruptor for IocpInterruptor {
    #[inline]
    fn interrupt(&self) {
        if let Some(port) = self.port.upgrade() {
            // SAFETY: the upgraded Arc holds a live completion port through the
            // call. This wake packet uses a reserved key and no OVERLAPPED
            // data; no Rust memory is passed for asynchronous
            // access.
            let _ = unsafe {
                PostQueuedCompletionStatus(
                    port.as_raw_handle() as HANDLE,
                    0,
                    INTERRUPT_KEY,
                    ptr::null_mut(),
                )
            };
        }
    }
}

struct Completion {
    waiter: Option<Waker>,
    completed: Option<i32>,
    overlapped: Option<Box<OverlappedCtx>>,
    ignored_data: Option<Box<dyn std::any::Any>>,
}

#[repr(C)]
struct OverlappedCtx {
    overlapped: OVERLAPPED,
    token: usize,
}

#[repr(C)]
struct AfdPollPacket {
    io_status: IO_STATUS_BLOCK,
    token: usize,
    info: AfdPollInfo,
}

struct PollOp {
    registration_token: usize,
    registration_generation: u64,
    packet: Box<AfdPollPacket>,
}

struct PollRegistration {
    socket: SOCKET,
    waiter: Option<Waker>,
    interest: Interest,
    poll_token: Option<usize>,
    generation: u64,
}

enum HandleRegistration {
    Completion,
    Poll(PollRegistration),
}

#[allow(
    clippy::vec_box,
    reason = "kernel-visible packets require stable addresses across pool growth"
)]
struct DriverState {
    registrations: Slab<HandleRegistration>,
    completions: Slab<Completion>,
    poll_ops: Slab<PollOp>,
    next_registration_generation: u64,
    free_overlapped: Vec<Box<OverlappedCtx>>,
    free_poll_packets: Vec<Box<AfdPollPacket>>,
}

impl DriverState {
    fn retain_cancelled(
        &mut self,
        token: usize,
        data: Box<dyn std::any::Any>,
    ) -> (Option<Completion>, Option<*mut OVERLAPPED>) {
        let Some(completion) = self.completions.get_mut(token) else {
            return (
                Some(Completion {
                    waiter: None,
                    completed: None,
                    overlapped: None,
                    ignored_data: Some(data),
                }),
                None,
            );
        };
        super::retain_completion_data(&mut completion.ignored_data, data);
        if completion.completed.is_some() {
            // Its packet was already dequeued: no future IOCP notification can
            // release this entry. Return it for destruction outside the borrow.
            return (Some(self.completions.remove(token)), None);
        }
        let overlapped = completion
            .overlapped
            .as_deref_mut()
            .map(|ctx| &mut ctx.overlapped as *mut OVERLAPPED);
        (None, overlapped)
    }
}

pub struct IocpDriver {
    port: Arc<OwnedHandle>,
    afd: RefCell<Option<OwnedHandle>>,
    state: RefCell<DriverState>,
    ready_wakers: RefCell<Vec<Waker>>,
    retired_completions: RefCell<Vec<Completion>>,
}

impl Drop for IocpDriver {
    fn drop(&mut self) {
        if self.quiesce(Duration::from_secs(1)).is_err() {
            // CancelIoEx/NtCancelIoFileEx are requests, not acknowledgements.
            // Keep every unacknowledged kernel pointer alive on timeout/error.
            // Completed entries need no retention and can be released normally.
            for (_, completion) in std::mem::take(&mut self.state.get_mut().completions) {
                if completion.overlapped.is_some() {
                    std::mem::forget(completion);
                }
            }
            std::mem::forget(std::mem::take(&mut self.state.get_mut().poll_ops));
        }
    }
}

impl IocpDriver {
    fn quiesce(&mut self, timeout: Duration) -> io::Result<()> {
        let mut wakers = Vec::new();
        let state = self.state.get_mut();
        for (_, completion) in &mut state.completions {
            if let Some(waker) = completion.waiter.take() {
                wakers.push(waker);
            }
        }
        for (_, registration) in &mut state.registrations {
            if let HandleRegistration::Poll(registration) = registration {
                if let Some(waker) = registration.waiter.take() {
                    wakers.push(waker);
                }
            }
        }
        let poll_tokens = state
            .poll_ops
            .iter()
            .map(|(token, _)| token)
            .collect::<Vec<_>>();
        // No task wakeups or rearming during teardown. Operation drops have
        // requested cancellation of completion I/O before releasing their
        // driver owner; outstanding driver-owned AFD polls must be
        // cancelled here.
        drop(wakers);
        for token in poll_tokens {
            self.cancel_poll_operation(token);
        }

        let deadline = std::time::Instant::now() + timeout;
        loop {
            let state = self.state.get_mut();
            let pending = !state.poll_ops.is_empty()
                || state
                    .completions
                    .iter()
                    .any(|(_, completion)| completion.overlapped.is_some());
            if !pending {
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "IOCP shutdown awaiting completion packets",
                ));
            }
            self.process_batch(Self::duration_to_timeout_ms(Some(remaining)))?;
        }
    }

    #[inline]
    pub(crate) fn new() -> Result<Self, io::Error> {
        // SAFETY: INVALID_HANDLE_VALUE plus a null existing port requests a new
        // port without associating a file. Failure is checked before ownership.
        let port = unsafe {
            CreateIoCompletionPort(INVALID_HANDLE_VALUE as HANDLE, ptr::null_mut(), 0, 0)
        };
        if port.is_null() {
            return Err(io::Error::last_os_error());
        }

        Ok(Self {
            // SAFETY: successful creation returned a fresh non-null port handle;
            // this is its sole owning wrapper, shared only through the Arc.
            port: Arc::new(unsafe { OwnedHandle::from_raw_handle(port as RawHandle) }),
            afd: RefCell::new(None),
            ready_wakers: RefCell::new(Vec::new()),
            retired_completions: RefCell::new(Vec::new()),
            state: RefCell::new(DriverState {
                registrations: Slab::with_capacity(1024),
                completions: Slab::with_capacity(1024),
                poll_ops: Slab::with_capacity(1024),
                next_registration_generation: 0,
                free_overlapped: Vec::new(),
                free_poll_packets: Vec::new(),
            }),
        })
    }

    #[inline]
    fn update_waiter(waiter_slot: &mut Option<Waker>, waker: Waker) -> Option<Waker> {
        if !waiter_slot
            .as_ref()
            .is_some_and(|waiter| waiter.will_wake(&waker))
        {
            waiter_slot.replace(waker)
        } else {
            Some(waker)
        }
    }

    #[inline]
    fn iocp_handle(&self) -> HANDLE {
        self.port.as_raw_handle() as HANDLE
    }

    #[inline]
    fn status_is_success(status: NTSTATUS) -> bool {
        status >= 0
    }

    #[inline]
    fn ntstatus_to_io_error(status: NTSTATUS) -> io::Error {
        // SAFETY: this conversion takes only an integer status, with no pointer
        // arguments or retained storage.
        let mapped = unsafe { RtlNtStatusToDosError(status) } as i32;
        if mapped != 0 {
            io::Error::from_raw_os_error(mapped)
        } else {
            io::Error::from_raw_os_error(status)
        }
    }

    #[inline]
    fn raw_os_handle_to_windows_handle(handle: RawOsHandle) -> HANDLE {
        match handle {
            RawOsHandle::Socket(socket) => socket as HANDLE,
            RawOsHandle::Handle(handle) => handle as HANDLE,
        }
    }

    #[inline]
    fn raw_os_handle_to_socket(handle: RawOsHandle) -> Result<SOCKET, io::Error> {
        match handle {
            RawOsHandle::Socket(socket) => Ok(socket as SOCKET),
            RawOsHandle::Handle(_) => Err(io::Error::new(
                ErrorKind::Unsupported,
                "poll mode currently supports sockets only on Windows",
            )),
        }
    }

    #[inline]
    fn duration_to_timeout_ms(timeout: Option<Duration>) -> u32 {
        super::iocp_timeout_ms(timeout)
    }

    #[inline]
    fn completion_result_from_entry(entry: &OVERLAPPED_ENTRY) -> i32 {
        if entry.Internal == 0 {
            // The shared completion representation reserves negative values
            // for errors. Do not reinterpret a large successful count as an
            // unrelated error (or i32::MIN, whose negation would overflow).
            return i32::try_from(entry.dwNumberOfBytesTransferred)
                .unwrap_or(-(ERROR_ARITHMETIC_OVERFLOW as i32));
        }

        let ntstatus = entry.Internal as i32;
        // SAFETY: integer-only status conversion; no Rust memory is passed.
        let win32_error = unsafe { RtlNtStatusToDosError(ntstatus) };
        // A nonzero native status must not turn into a successful count through
        // a narrowing cast, negation overflow, or fallback to signed NTSTATUS.
        super::encode_completion_error(win32_error).unwrap_or(-(ERROR_ARITHMETIC_OVERFLOW as i32))
    }

    #[inline]
    fn interest_to_afd_events(interest: Interest) -> u32 {
        let mut events = AFD_POLL_DISCONNECT | AFD_POLL_ABORT | AFD_POLL_LOCAL_CLOSE;

        if interest.is_readable() {
            events |= AFD_POLL_RECEIVE | AFD_POLL_RECEIVE_EXPEDITED | AFD_POLL_ACCEPT;
        }
        if interest.is_writable() {
            events |= AFD_POLL_SEND | AFD_POLL_CONNECT | AFD_POLL_CONNECT_FAIL;
        }

        if events == (AFD_POLL_DISCONNECT | AFD_POLL_ABORT | AFD_POLL_LOCAL_CLOSE) {
            events |= AFD_POLL_RECEIVE | AFD_POLL_SEND | AFD_POLL_ACCEPT | AFD_POLL_CONNECT;
        }

        events
    }

    #[inline]
    fn get_base_socket(socket: SOCKET, ioctl: u32) -> Result<SOCKET, io::Error> {
        let mut base_socket: SOCKET = INVALID_SOCKET;
        let mut bytes: u32 = 0;
        // SAFETY: both outputs are writable locals with the exact SOCKET output
        // capacity. These handle-query IOCTLs run synchronously with null
        // OVERLAPPED/callback and do not retain pointers into this stack frame.
        let result = unsafe {
            WinSock::WSAIoctl(
                socket,
                ioctl,
                ptr::null_mut(),
                0,
                (&mut base_socket as *mut SOCKET).cast(),
                std::mem::size_of::<SOCKET>() as u32,
                &mut bytes,
                ptr::null_mut(),
                None,
            )
        };

        if result == SOCKET_ERROR {
            // SAFETY: reads the calling thread's last Winsock error; no
            // pointers.
            let err = unsafe { WinSock::WSAGetLastError() };
            return Err(io::Error::from_raw_os_error(err));
        }

        if bytes as usize != std::mem::size_of::<SOCKET>() || base_socket == INVALID_SOCKET {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "provider returned an invalid socket handle result",
            ));
        }
        Ok(base_socket)
    }

    #[inline]
    fn resolve_base_socket(socket: SOCKET) -> Result<SOCKET, io::Error> {
        super::resolve_base_socket_with(
            socket,
            |socket| Self::get_base_socket(socket, SIO_BASE_HANDLE),
            |socket| Self::get_base_socket(socket, SIO_BSP_HANDLE_POLL),
        )
    }

    #[inline]
    fn open_afd_handle() -> Result<OwnedHandle, io::Error> {
        let device_name = format!("\\Device\\Afd\\vibeio-{}", std::process::id());
        let mut device_name_utf16: Vec<u16> = device_name.encode_utf16().collect();
        let name_len = (device_name_utf16.len() * std::mem::size_of::<u16>()) as u16;

        let object_name = UNICODE_STRING {
            Length: name_len,
            MaximumLength: name_len,
            Buffer: device_name_utf16.as_mut_ptr(),
        };
        let object_attributes = OBJECT_ATTRIBUTES {
            Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: ptr::null_mut(),
            ObjectName: &object_name,
            Attributes: OBJ_CASE_INSENSITIVE,
            SecurityDescriptor: ptr::null(),
            SecurityQualityOfService: ptr::null(),
        };

        let mut afd_handle: HANDLE = ptr::null_mut();
        let mut create_status = IO_STATUS_BLOCK::default();
        // SAFETY: the counted UTF-16 name, UNICODE_STRING and object attributes
        // remain live for this create/open call. Their pointers and byte
        // lengths describe initialized storage; handle/status outputs
        // are writable locals. Optional allocation-size and EA inputs
        // are null with zero EA length.
        let status = unsafe {
            NtCreateFile(
                &mut afd_handle,
                SYNCHRONIZE_ACCESS,
                &object_attributes,
                &mut create_status,
                ptr::null(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                FILE_OPEN,
                0,
                ptr::null(),
                0,
            )
        };

        if !Self::status_is_success(status) {
            return Err(Self::ntstatus_to_io_error(status));
        }
        if afd_handle.is_null() {
            return Err(io::Error::new(
                ErrorKind::Other,
                "NtCreateFile returned a null AFD handle",
            ));
        }

        // SAFETY: successful NtCreateFile returned a new non-null handle. This
        // wrapper takes sole ownership before any subsequent setup can fail.
        Ok(unsafe { OwnedHandle::from_raw_handle(afd_handle as RawHandle) })
    }

    #[inline]
    fn ensure_afd_handle(&self) -> Result<HANDLE, io::Error> {
        {
            let afd = self.afd.borrow();
            if let Some(afd) = afd.as_ref() {
                return Ok(afd.as_raw_handle() as HANDLE);
            }
        }

        let mut afd_slot = self.afd.borrow_mut();
        if afd_slot.is_none() {
            let afd = Self::open_afd_handle()?;
            let afd_handle = afd.as_raw_handle() as HANDLE;

            // SAFETY: afd and self.port keep both handles live during
            // association. The returned port aliases self.port; it
            // is not a second owned handle.
            let completion_port = unsafe {
                CreateIoCompletionPort(afd_handle, self.iocp_handle(), AFD_POLL_COMPLETION_KEY, 0)
            };
            if completion_port.is_null() {
                return Err(io::Error::last_os_error());
            }

            // SAFETY: afd owns the live file handle; this flag-only call
            // retains no pointers. Only event signaling is skipped,
            // not successful IOCP packets, which are required to
            // retire pending operation storage.
            if unsafe {
                SetFileCompletionNotificationModes(afd_handle, FILE_SKIP_SET_EVENT_ON_HANDLE)
            } == 0
            {
                return Err(io::Error::last_os_error());
            }

            *afd_slot = Some(afd);
        }

        Ok(afd_slot
            .as_ref()
            .expect("AFD handle must be initialized")
            .as_raw_handle() as HANDLE)
    }

    #[inline]
    fn arm_poll_operation(
        &self,
        registration_token: usize,
        socket: SOCKET,
        interest: Interest,
    ) -> Result<(), io::Error> {
        let afd_handle = self.ensure_afd_handle()?;
        let poll_events = Self::interest_to_afd_events(interest);

        let (poll_token, io_status_ptr, input_ptr, output_ptr) = {
            let mut state = self.state.borrow_mut();

            let registration_generation = match state.registrations.get(registration_token) {
                Some(HandleRegistration::Poll(registration)) => {
                    if registration.poll_token.is_some() {
                        return Ok(());
                    }
                    registration.generation
                }
                Some(HandleRegistration::Completion) => {
                    return Err(io::Error::new(
                        ErrorKind::Unsupported,
                        format!(
                            "I/O token {} is registered for completion mode, not poll mode",
                            registration_token
                        ),
                    ));
                }
                None => {
                    return Err(io::Error::new(
                        ErrorKind::NotFound,
                        format!(
                            "I/O token {} is not registered with this driver",
                            registration_token
                        ),
                    ));
                }
            };

            let mut packet = state.free_poll_packets.pop().unwrap_or_else(|| {
                Box::new(AfdPollPacket {
                    io_status: IO_STATUS_BLOCK::default(),
                    token: 0,
                    info: AfdPollInfo::new(socket, poll_events),
                })
            });
            let poll_entry = state.poll_ops.vacant_entry();
            let poll_token = poll_entry.key();
            packet.io_status = IO_STATUS_BLOCK::default();
            packet.token = poll_token;
            packet.info = AfdPollInfo::new(socket, poll_events);
            let io_status_ptr = &mut packet.io_status as *mut IO_STATUS_BLOCK;
            let input_ptr = (&mut packet.info as *mut AfdPollInfo).cast();
            let output_ptr = input_ptr;
            poll_entry.insert(PollOp {
                registration_token,
                registration_generation,
                packet,
            });
            if let Some(HandleRegistration::Poll(registration)) =
                state.registrations.get_mut(registration_token)
            {
                registration.poll_token = Some(poll_token);
            }

            (poll_token, io_status_ptr, input_ptr, output_ptr)
        };

        // SAFETY: afd_handle is owned by this driver. The status, input and
        // output pointers share one AFD poll-info buffer, as supported by AFD
        // and used by mio's native Windows backend. The status/header and info
        // are in one stable boxed packet owned by poll_ops. None of that
        // storage is released merely because this submission is pending
        // or cancelled.
        let status = unsafe {
            NtDeviceIoControlFile(
                afd_handle,
                ptr::null_mut(),
                None,
                io_status_ptr as *const c_void,
                io_status_ptr,
                IOCTL_AFD_POLL,
                input_ptr,
                std::mem::size_of::<AfdPollInfo>() as u32,
                output_ptr,
                std::mem::size_of::<AfdPollInfo>() as u32,
            )
        };

        if Self::status_is_success(status) || status == STATUS_PENDING {
            return Ok(());
        }

        let mut state = self.state.borrow_mut();
        if let Some(op) = state.poll_ops.try_remove(poll_token) {
            if state.free_poll_packets.len() < 1024 {
                state.free_poll_packets.push(op.packet);
            }
        }
        if let Some(HandleRegistration::Poll(registration)) =
            state.registrations.get_mut(registration_token)
        {
            if registration.poll_token == Some(poll_token) {
                registration.poll_token = None;
            }
        }

        Err(Self::ntstatus_to_io_error(status))
    }

    #[inline]
    fn cancel_poll_operation(&self, poll_token: usize) {
        let afd_handle = {
            let afd = self.afd.borrow();
            let Some(afd) = afd.as_ref() else {
                return;
            };
            afd.as_raw_handle() as HANDLE
        };

        let io_status_ptr = {
            let state = self.state.borrow();
            let Some(poll_op) = state.poll_ops.get(poll_token) else {
                return;
            };
            &poll_op.packet.io_status as *const IO_STATUS_BLOCK
        };

        let mut cancel_status = IO_STATUS_BLOCK::default();
        // SAFETY: afd_handle is still driver-owned and io_status_ptr identifies
        // the boxed status of the retained poll operation. cancel_status is
        // writable output for this call. Cancellation does not remove poll_ops:
        // its kernel-visible storage remains until a completion is processed.
        let _ = unsafe { NtCancelIoFileEx(afd_handle, io_status_ptr, &mut cancel_status) };
    }

    #[inline]
    fn disassociate_iocp_handle(&self, handle: &InnerRawHandle) -> io::Result<()> {
        let windows_handle = Self::raw_os_handle_to_windows_handle(handle.handle);
        let info: FILE_COMPLETION_INFORMATION = FILE_COMPLETION_INFORMATION {
            Port: std::ptr::null_mut(),
            Key: std::ptr::null_mut(),
        };
        let mut status = IO_STATUS_BLOCK::default();
        // SAFETY: this synchronous information call uses a live borrowed
        // handle, an initialized input of the exact requested type/size
        // and writable local status storage. Nt/ZwSetInformationFile is
        // synchronous even for asynchronous handles (see Microsoft's
        // IoIsOperationSynchronous docs). A null Port requests
        // detachment; no pointer in info is dereferenced.
        let result = unsafe {
            NtSetInformationFile(
                windows_handle,
                &mut status,
                &info as *const FILE_COMPLETION_INFORMATION as *const c_void,
                std::mem::size_of::<FILE_COMPLETION_INFORMATION>() as u32,
                FileReplaceCompletionInformation,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(Self::ntstatus_to_io_error(result))
        }
    }

    #[inline]
    fn process_entries(&self, entries: &[OVERLAPPED_ENTRY]) {
        let mut wakers = std::mem::take(&mut *self.ready_wakers.borrow_mut());
        let mut retired = std::mem::take(&mut *self.retired_completions.borrow_mut());
        let mut state = self.state.borrow_mut();
        for entry in entries {
            if entry.lpCompletionKey == INTERRUPT_KEY {
                continue;
            }

            if entry.lpCompletionKey == AFD_POLL_COMPLETION_KEY {
                if entry.lpOverlapped.is_null() {
                    continue;
                }

                // SAFETY: every AFD poll submission passes a pointer to
                // AfdPollPacket::io_status, and AfdPollPacket is repr(C) with
                // io_status as its first field.
                let poll_token = unsafe { (*entry.lpOverlapped.cast::<AfdPollPacket>()).token };
                let registration = state
                    .poll_ops
                    .get(poll_token)
                    .map(|poll| (poll.registration_token, poll.registration_generation));
                if let Some(op) = state.poll_ops.try_remove(poll_token) {
                    if state.free_poll_packets.len() < 1024 {
                        state.free_poll_packets.push(op.packet);
                    }
                }

                if let Some((registration_token, generation)) = registration {
                    if let Some(HandleRegistration::Poll(registration)) =
                        state.registrations.get_mut(registration_token)
                    {
                        if registration.generation == generation {
                            if registration.poll_token == Some(poll_token) {
                                registration.poll_token = None;
                            }
                            if let Some(waiter) = registration.waiter.take() {
                                wakers.push(waiter);
                            }
                        }
                    }
                }
                continue;
            }

            if entry.lpOverlapped.is_null() {
                continue;
            }

            // SAFETY: every OVERLAPPED pointer submitted by completion
            // operations points to the first field of OverlappedCtx
            // (repr(C), first field), and
            // lives in Completion::overlapped until consumed here.
            let completion_token = unsafe { (*entry.lpOverlapped.cast::<OverlappedCtx>()).token };
            if let Some(completion) = state.completions.get_mut(completion_token) {
                completion.completed = Some(Self::completion_result_from_entry(entry));
                let reusable = completion.overlapped.take();
                if let Some(waiter) = completion.waiter.take() {
                    wakers.push(waiter);
                }
                if completion.ignored_data.is_some() {
                    retired.push(state.completions.remove(completion_token));
                }
                if let Some(packet) = reusable {
                    if state.free_overlapped.len() < 1024 {
                        state.free_overlapped.push(packet);
                    }
                }
            }
        }
        // Wakers and retained payload destructors can re-enter the driver.
        drop(state);
        retired.clear();
        for waker in wakers.drain(..) {
            waker.wake();
        }
        // Both buffers are empty, so replacing a reentrantly filled cache
        // cannot invoke user destructors under a RefCell borrow.
        *self.ready_wakers.borrow_mut() = wakers;
        *self.retired_completions.borrow_mut() = retired;
    }

    #[inline]
    fn process_batch(&self, timeout_ms: u32) -> Result<usize, io::Error> {
        // GetQueuedCompletionStatusEx initializes exactly the entries it
        // reports. Avoid clearing the full 4 KiB batch on every empty or
        // lightly populated poll.
        let mut entries = [MaybeUninit::<OVERLAPPED_ENTRY>::uninit(); IOCP_BATCH_SIZE];
        let mut entries_removed: u32 = 0;

        // SAFETY: self retains the live port throughout this synchronous call.
        // Both output pointers refer to writable locals, with ulCount equal to
        // the array capacity. On success Windows reports at most that count;
        // on failure no entries are inspected. Alertable callbacks are
        // disabled.
        let success = unsafe {
            GetQueuedCompletionStatusEx(
                self.iocp_handle(),
                entries.as_mut_ptr().cast::<OVERLAPPED_ENTRY>(),
                entries.len() as u32,
                &mut entries_removed,
                timeout_ms,
                0,
            )
        } != 0;

        if !success {
            let err = io::Error::last_os_error();
            if matches!(
                err.raw_os_error(),
                Some(code) if code == WAIT_TIMEOUT as i32 || code == ERROR_ABANDONED_WAIT_0 as i32
            ) {
                return Ok(0);
            }
            return Err(err);
        }

        if entries_removed == 0 {
            return Ok(0);
        }

        let entries_removed = entries_removed as usize;
        if entries_removed > entries.len() {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "IOCP returned more entries than the supplied batch capacity",
            ));
        }

        // SAFETY: a successful GetQueuedCompletionStatusEx call initialized
        // the first `entries_removed` records, and the count was checked
        // against the output buffer capacity above.
        let initialized = unsafe {
            std::slice::from_raw_parts(entries.as_ptr().cast::<OVERLAPPED_ENTRY>(), entries_removed)
        };
        self.process_entries(initialized);

        Ok(entries_removed)
    }

    #[inline]
    fn process_ready_completions(&self) -> Result<(), io::Error> {
        for _ in 0..IOCP_DRAIN_BATCHES {
            if self.process_batch(0)? == 0 {
                break;
            }
        }
        Ok(())
    }
}

impl Driver for IocpDriver {
    type Interruptor = IocpInterruptor;

    #[inline]
    fn flush(&self) {
        match self.process_ready_completions() {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => panic!("iocp flush failed while processing completions: {err}"),
        }
    }

    #[inline]
    fn wait(&self, timeout: Option<Duration>) {
        let timeout_ms = Self::duration_to_timeout_ms(timeout);
        match self.process_batch(timeout_ms) {
            Ok(processed) if processed > 0 => {
                if let Err(err) = self.process_ready_completions() {
                    panic!("iocp drain failed while waiting for I/O: {err}");
                }
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => panic!("iocp wait failed while waiting for I/O: {err}"),
        }
    }

    #[inline]
    fn register_handle(
        &self,
        handle: &InnerRawHandle,
        interest: Interest,
    ) -> Result<Token, io::Error> {
        self.register_handle_with_mode(handle, interest, RegistrationMode::Completion)
    }

    #[inline]
    fn register_handle_with_mode(
        &self,
        handle: &InnerRawHandle,
        interest: Interest,
        mode: RegistrationMode,
    ) -> Result<Token, io::Error> {
        match mode {
            RegistrationMode::Completion => {
                let token = {
                    let mut state = self.state.borrow_mut();
                    let entry = state.registrations.vacant_entry();
                    let token = Token(entry.key());
                    entry.insert(HandleRegistration::Completion);
                    token
                };

                let source_handle = Self::raw_os_handle_to_windows_handle(handle.handle);
                // SAFETY: the borrowed source and self-owned port remain live
                // through association. The key is an integer, not a pointer.
                // A successful result aliases our existing port: it must not
                // be wrapped in a second owner or closed independently.
                let completion_port = unsafe {
                    CreateIoCompletionPort(source_handle, self.iocp_handle(), token.0, 0)
                };
                if completion_port.is_null() {
                    let mut state = self.state.borrow_mut();
                    let _ = state.registrations.try_remove(token.0);
                    return Err(io::Error::last_os_error());
                }

                Ok(token)
            }
            RegistrationMode::Poll => {
                let socket = Self::raw_os_handle_to_socket(handle.handle)?;
                let base_socket = Self::resolve_base_socket(socket)?;
                self.ensure_afd_handle()?;

                let mut state = self.state.borrow_mut();
                state.next_registration_generation =
                    state.next_registration_generation.wrapping_add(1);
                if state.next_registration_generation == 0 {
                    state.next_registration_generation = 1;
                }
                let generation = state.next_registration_generation;
                let entry = state.registrations.vacant_entry();
                let token = Token(entry.key());
                entry.insert(HandleRegistration::Poll(PollRegistration {
                    socket: base_socket,
                    waiter: None,
                    interest,
                    poll_token: None,
                    generation,
                }));
                Ok(token)
            }
        }
    }

    #[inline]
    fn reregister_handle(
        &self,
        handle: &InnerRawHandle,
        interest: Interest,
    ) -> Result<(), io::Error> {
        let mut state = self.state.borrow_mut();
        match state.registrations.get_mut(handle.token.0) {
            Some(HandleRegistration::Completion) => Ok(()),
            Some(HandleRegistration::Poll(registration)) => {
                registration.interest = interest;
                Ok(())
            }
            None => Err(io::Error::new(
                ErrorKind::NotFound,
                format!(
                    "I/O token {} is not registered with this driver",
                    handle.token.0
                ),
            )),
        }
    }

    #[inline]
    fn deregister_handle(&self, handle: &InnerRawHandle) -> Result<(), io::Error> {
        let is_completion = matches!(
            self.state.borrow().registrations.get(handle.token.0),
            Some(HandleRegistration::Completion)
        );
        if is_completion {
            // Keep the registration valid if the kernel refuses detachment.
            // In particular, rebind_mode must not proceed after such a failure.
            self.disassociate_iocp_handle(handle)?;
        }
        let registration = self
            .state
            .borrow_mut()
            .registrations
            .try_remove(handle.token.0)
            .ok_or_else(|| {
                io::Error::new(
                    ErrorKind::NotFound,
                    format!(
                        "I/O token {} is not registered with this driver",
                        handle.token.0
                    ),
                )
            })?;
        match &registration {
            HandleRegistration::Poll(registration) => {
                if let Some(poll_token) = registration.poll_token {
                    self.cancel_poll_operation(poll_token);
                }
            }
            HandleRegistration::Completion => {}
        }
        drop(registration);
        Ok(())
    }

    #[inline]
    fn supports_completion(&self) -> bool {
        true
    }

    #[inline]
    fn submit_completion<O>(&self, op: &mut O, waker: Waker) -> CompletionIoResult
    where
        O: Op,
    {
        let (completion_token, overlapped_ptr) = {
            let mut state = self.state.borrow_mut();
            let mut overlapped = state.free_overlapped.pop().unwrap_or_else(|| {
                Box::new(OverlappedCtx {
                    overlapped: OVERLAPPED::default(),
                    token: 0,
                })
            });
            let vacant_completion = state.completions.vacant_entry();
            let completion_token = vacant_completion.key();
            overlapped.overlapped = OVERLAPPED::default();
            overlapped.token = completion_token;
            let overlapped_ptr: *mut OVERLAPPED = &mut overlapped.overlapped;

            vacant_completion.insert(Completion {
                waiter: Some(waker),
                completed: None,
                overlapped: Some(overlapped),
                ignored_data: None,
            });

            (completion_token, overlapped_ptr)
        };

        if let Err(err) = op.submit_windows(overlapped_ptr) {
            let retired = self
                .state
                .borrow_mut()
                .completions
                .try_remove(completion_token);
            // Waker destructors may re-enter the driver, including on failure.
            drop(retired);
            return CompletionIoResult::SubmitErr(err);
        }

        CompletionIoResult::Retry(completion_token)
    }

    #[inline]
    fn submit_poll(
        &self,
        handle: &InnerRawHandle,
        waker: Waker,
        interest: Interest,
    ) -> Result<(), io::Error> {
        let old_waker;
        let (socket, should_arm) = {
            let mut state = self.state.borrow_mut();
            let registration = state.registrations.get_mut(handle.token.0).ok_or_else(|| {
                io::Error::new(
                    ErrorKind::NotFound,
                    format!(
                        "I/O token {} is not registered with this driver",
                        handle.token.0
                    ),
                )
            })?;

            let HandleRegistration::Poll(registration) = registration else {
                return Err(io::Error::new(
                    ErrorKind::Unsupported,
                    format!(
                        "I/O token {} is registered for completion mode, not poll mode",
                        handle.token.0
                    ),
                ));
            };

            registration.interest = interest;
            old_waker = Self::update_waiter(&mut registration.waiter, waker);
            (registration.socket, registration.poll_token.is_none())
        };

        if should_arm {
            if let Err(error) = self.arm_poll_operation(handle.token.0, socket, interest) {
                let mut state = self.state.borrow_mut();
                let failed_waker = match state.registrations.get_mut(handle.token.0) {
                    Some(HandleRegistration::Poll(registration)) => registration.waiter.take(),
                    _ => None,
                };
                drop(state);
                drop(failed_waker);
                return Err(error);
            }
        }
        drop(old_waker);
        Ok(())
    }

    #[inline]
    fn get_completion_result(&self, token: usize) -> Option<i32> {
        let mut state = self.state.borrow_mut();
        let completed = state
            .completions
            .get(token)
            .and_then(|completion| completion.completed);
        let retired = completed.map(|_| state.completions.remove(token));
        drop(state);
        drop(retired);
        completed
    }

    #[inline]
    fn set_completion_waker(&self, token: usize, waker: Waker) {
        let mut state = self.state.borrow_mut();
        let old_waker = if let Some(completion) = state.completions.get_mut(token) {
            Self::update_waiter(&mut completion.waiter, waker)
        } else {
            Some(waker)
        };
        drop(state);
        drop(old_waker);
    }

    #[inline]
    fn get_interruptor(&self) -> Self::Interruptor {
        IocpInterruptor {
            port: Arc::downgrade(&self.port),
        }
    }

    #[inline]
    fn ignore_completion(&self, token: usize, data: Box<dyn std::any::Any>) {
        let (retired, _) = self.state.borrow_mut().retain_cancelled(token, data);
        drop(retired);
    }

    #[inline]
    fn cancel_completion(&self, token: usize, handle: RawOsHandle, data: Box<dyn std::any::Any>) {
        let (retired, overlapped) = self.state.borrow_mut().retain_cancelled(token, data);
        drop(retired);

        if let Some(overlapped) = overlapped {
            // SAFETY: retain_cancelled returns a pointer only while its boxed
            // context remains in the driver. In that branch retired is None,
            // so no payload destructor can re-enter and retire it before this
            // call. The operation's borrowed registration keeps its handle
            // live. Neither success nor failure acknowledges
            // completion: context and payload remain retained until
            // the packet is dequeued.
            let _ =
                unsafe { CancelIoEx(Self::raw_os_handle_to_windows_handle(handle), overlapped) };
        }
    }
}
