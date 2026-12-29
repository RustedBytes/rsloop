//! Python loop-thread state and the bridge to runtime and worker threads.
//!
//! `LoopCore` owns lifecycle state and ready queues. Python callbacks execute
//! on the caller's loop thread; other threads only enqueue commands or results.

use std::{
    cell::{Cell, RefCell},
    collections::{BinaryHeap, HashMap, VecDeque},
    fmt,
    future::Future,
    ops::DerefMut,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    task::{Context, Poll, Waker},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam_channel::Sender;
use futures::task::AtomicWaker;
use pyo3::{
    prelude::*,
    types::{PyDict, PySet, PyTuple},
};

#[cfg(unix)]
use super::commands::{ConnectCompletion, SocketReaderStart};
use super::{
    callbacks::{CallbackArgs, CallbackId, CallbackKind, ReadyCallback, TimerCallback},
    commands::{
        AcceptedConnection, FutureCompletion, LoopCommand, LoopFutureCommand, LoopIoCommand,
        LoopRunCommand, LoopTransportCommand, PendingReady, ReadyItem, ServerAcceptStart,
    },
    dispatcher::run_runtime_thread,
    timer_entry::{TimerEntry, TimerQueue},
};
use crate::{
    context::{capture_callback_context, capture_context, clear_running_loop, ensure_running_loop},
    errors::handle_callback_error,
    fd_ops::RawFd,
};

/// Loop-thread readiness waits for one loop, keyed by `(fd, writable)`.
#[cfg(unix)]
type FdWatchTasks = HashMap<(RawFd, bool), crate::vibeio::JoinHandle<()>>;

thread_local! {
    /// Per-loop vibeio runtime hosted on the loop thread. Keyed by `LoopCore`
    /// pointer so a thread that runs several loops sequentially keeps each
    /// loop's spawned I/O tasks alive across `run_until_complete` calls. The
    /// runtime is `!Send`, which is why it lives in thread-local storage rather
    /// than on `LoopCore`; asyncio's contract that a loop only runs on one
    /// thread makes that safe.
    /// `ManuallyDrop` so a runtime is only ever dropped explicitly in
    /// `LoopCore::close` (on the loop thread, while vibeio's own thread-locals
    /// are still alive). If a loop is never closed, its runtime is leaked at
    /// thread exit rather than dropped — dropping during TLS destruction trips
    /// an AccessError panic inside vibeio's `Runtime::drop`.
    static LOOP_RUNTIMES: RefCell<HashMap<usize, std::mem::ManuallyDrop<crate::vibeio::Runtime>>> =
        RefCell::new(HashMap::new());

    /// Handles for cancellable I/O tasks (accept loops, socket readers) spawned
    /// on the loop runtime, keyed by loop pointer then by fd. A separate
    /// thread-local from `LOOP_RUNTIMES` so registering a task (`borrow_mut`
    /// here) never conflicts with the park holding an immutable `LOOP_RUNTIMES`
    /// borrow across `block_on`. `JoinHandle` is `!Send`, so this must live in
    /// TLS on the loop thread.
    static IO_TASKS: RefCell<HashMap<usize, HashMap<RawFd, crate::vibeio::JoinHandle<()>>>> =
        RefCell::new(HashMap::new());

    /// `add_reader()` / `add_writer()` readiness waits armed while the loop
    /// runs, keyed by loop pointer then by `(fd, writable)`. Each wait owns a
    /// duplicate of the descriptor; keeping it on the loop thread lets
    /// removal drop that duplicate before `remove_reader()` returns, so a
    /// caller that closes its socket next really releases it.
    #[cfg(unix)]
    static FD_WATCH_TASKS: RefCell<HashMap<usize, FdWatchTasks>> = RefCell::new(HashMap::new());
}

/// Cross-thread wake state for the loop thread, kept separate from `LoopCore`
/// so it stays `Ungil` (contains no Python objects) and can therefore be held
/// by a future driven under `py.detach`. `ready_pending` is the "ready queue
/// non-empty" flag the park future polls; `ready_waker` holds the loop thread's
/// task waker while it is parked. Replaces the old mpsc wake channel.
pub struct LoopWake {
    ready_pending: AtomicBool,
    ready_waker: AtomicWaker,
}

impl LoopWake {
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopWake"))]
    fn new() -> Self {
        Self {
            ready_pending: AtomicBool::new(false),
            ready_waker: AtomicWaker::new(),
        }
    }

    /// Marks the ready queue non-empty and wakes the parked loop thread. Cheap
    /// and idempotent while a wake is already pending.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopWake"))]
    #[inline]
    pub fn signal(&self) {
        if !self.ready_pending.swap(true, Ordering::AcqRel) {
            self.ready_waker.wake();
        }
    }
}

/// Root wait whose deadline is passed directly to the native driver.
struct WaitForWake<'a> {
    wake: &'a LoopWake,
}
impl<'a> WaitForWake<'a> {
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "WaitForWake"))]
    fn new(wake: &'a LoopWake) -> Self {
        Self { wake }
    }
}

/// Optional bounded busy-wait before parking in `block_on`, off by default.
///
/// A spin saves the `driver.wait` park + interrupt round-trip when the waker is
/// a GIL-free Rust thread, but most cross-thread wakes come from Python threads
/// (`call_soon_threadsafe` from a server's I/O threads) that still hold the
/// GIL when the flag flips. The spinning loop thread then queues for the GIL
/// behind those threads, each reattach costing up to the switch interval, and
/// request starts and completions arrive in bursts: behind Granian with a
/// small SQLAlchemy pool that made the pool discard and reopen connections
/// (~55 new Postgres sessions per 1k requests vs 0 parked). A parked loop
/// wakes once the producer has let go of the GIL and drains everything queued.
/// `RSLOOP_WAKE_SPIN_US` opts back in (microseconds, at most 1000).
#[cfg_attr(feature = "profile", hotpath::measure)]
fn wake_spin_window() -> Duration {
    static WINDOW: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *WINDOW.get_or_init(|| {
        let micros = std::env::var("RSLOOP_WAKE_SPIN_US")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(0);
        Duration::from_micros(micros.min(1_000))
    })
}

// After this many consecutive spin-caught wakeups, park in `block_on` anyway so
// this loop's own runtime tasks (accept loops, connect watches) and io_uring
// completions are still serviced under sustained same-connection traffic.
const MAX_CONSECUTIVE_SPINS: u32 = 64;

// Parks to skip spinning for after a spin window elapsed without catching a
// wake. Long enough that a loop whose wakes never land inside the window stops
// paying for it, short enough that the loop re-probes often enough to recover
// the low-latency path as soon as traffic turns interactive again.
const SPIN_MISS_COOLDOWN_PARKS: u32 = 8;

impl Future for WaitForWake<'_> {
    type Output = ();

    #[cfg_attr(
        feature = "profile",
        hotpath::measure(impl_type = "<WaitForWake as Future>")
    )]
    #[inline]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        if this.wake.ready_pending.load(Ordering::Acquire) {
            return Poll::Ready(());
        }
        // Register before the second check so a wake that races with
        // registration is never lost.
        this.wake.ready_waker.register(cx.waker());
        if this.wake.ready_pending.load(Ordering::Acquire) {
            return Poll::Ready(());
        }
        Poll::Pending
    }
}

const MAX_READY_ITEMS_PER_TURN: usize = 1024;
const SIGNAL_POLL_INTERVAL: Duration = Duration::from_millis(50);
const RUN_FINISH_TIMEOUT: Duration = Duration::from_secs(5);

// One combined thread-local record instead of three separate `thread_local!`
// cells: each cell access costs a dynamic TLS lookup (`_tlv_get_addr` on
// macOS), and the local-enqueue fast path is hot enough for that to show up
// in profiles.
struct ActiveLoopTls {
    core: Cell<*const LoopCore>,
    ready_queue: Cell<*mut VecDeque<ReadyItem>>,
    drain_active: Cell<bool>,
    timers: Cell<*mut TimerQueue>,
}

thread_local! {
    static ACTIVE_LOOP_TLS: ActiveLoopTls = const {
        ActiveLoopTls {
            core: Cell::new(std::ptr::null()),
            ready_queue: Cell::new(std::ptr::null_mut()),
            drain_active: Cell::new(false),
            timers: Cell::new(std::ptr::null_mut()),
        }
    };
}

/// The active timer heap belongs to this run's thread. A stable allocation
/// permits callback scheduling through TLS without a mutex or dispatcher hop.
/// The guard returns outstanding timers when a run ends, including unwinding.
struct LocalTimers<'a> {
    core: &'a LoopCore,
    heap: Box<TimerQueue>,
}

impl<'a> LocalTimers<'a> {
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LocalTimers"))]
    fn new(core: &'a LoopCore) -> Self {
        let mut heap = Box::new(TimerQueue::new());
        ACTIVE_LOOP_TLS.with(|tls| tls.timers.set(&mut *heap));
        Self { core, heap }
    }

    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LocalTimers"))]
    fn collect(&mut self, ready: &mut VecDeque<ReadyItem>) {
        if self.core.pending_timers_dirty.swap(false, Ordering::AcqRel) {
            self.heap.append_heap(
                &mut self
                    .core
                    .pending_timers
                    .lock()
                    .expect("poisoned pending timers"),
            );
        }
        // Like asyncio, amortize linear heap rebuilding over large bursts.
        // Small queues retain at most 100 tombstones; larger queues compact
        // once more than half of their entries are cancelled. These relaxed
        // atomics are statistical hints; per-timer ownership uses a mutex.
        let cancelled = self.core.cancelled_timers.load(Ordering::Relaxed);
        if cancelled > 100 && cancelled > self.heap.len() / 2 {
            self.heap.compact_cancelled(ready);
        }
        if self.heap.is_empty() {
            return;
        }
        let now = Instant::now();
        while self
            .heap
            .peek()
            .is_some_and(|entry| entry.when <= now || entry.callback.cancelled())
        {
            let entry = self.heap.pop().expect("timer heap was nonempty");
            // Even cancelled callbacks are released by the ready drain, never
            // while the heap is mutably borrowed: finalizers can schedule work.
            entry.callback.dequeue();
            ready.push_back(ReadyItem::TimerCallback(entry.callback));
        }
    }

    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LocalTimers"))]
    fn deadline(&self) -> Instant {
        let signal_deadline = Instant::now() + SIGNAL_POLL_INTERVAL;
        self.heap
            .peek()
            .map_or(signal_deadline, |entry| entry.when.min(signal_deadline))
    }
}

impl Drop for LocalTimers<'_> {
    #[cfg_attr(
        feature = "profile",
        hotpath::measure(impl_type = "<LocalTimers as Drop>")
    )]
    fn drop(&mut self) {
        ACTIVE_LOOP_TLS.with(|tls| tls.timers.set(std::ptr::null_mut()));
        if !self.heap.is_empty() {
            self.heap.drain_into(
                &mut self
                    .core
                    .pending_timers
                    .lock()
                    .expect("poisoned pending timers"),
            );
            self.core
                .pending_timers_dirty
                .store(true, Ordering::Release);
        }
    }
}

#[derive(Debug)]
pub enum LoopCoreError {
    Closed,
    Running,
    NotRunning,
    ChannelClosed,
    ThreadJoin,
}

impl fmt::Display for LoopCoreError {
    #[cfg_attr(
        feature = "profile",
        hotpath::measure(impl_type = "<LoopCoreError as fmt :: Display>")
    )]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => write!(f, "event loop is closed"),
            Self::Running => write!(f, "event loop is already running"),
            Self::NotRunning => write!(f, "event loop is not running"),
            Self::ChannelClosed => write!(f, "event loop runtime channel is closed"),
            Self::ThreadJoin => write!(f, "failed to join loop runtime thread"),
        }
    }
}

impl std::error::Error for LoopCoreError {}

pub struct SignalHandlerTemplate {
    pub callback: Py<PyAny>,
    pub args: Py<PyTuple>,
    pub context: Py<PyAny>,
    pub context_needs_run: bool,
}

/// One fd watch registration. `ready` is the single callback shared with the
/// watcher task; cancelling it neutralizes fires that are already queued.
/// `fileobj` keeps the registered file object alive and lets
/// `remove_reader()`/`remove_writer()` find the registration by identity even
/// after the file object has been closed (`fileno()` == -1).
pub struct FdWatch {
    pub fileobj: Py<PyAny>,
    pub ready: Arc<ReadyCallback>,
}

struct ActiveReadyDispatch {
    pending_ready: Arc<Mutex<PendingReady>>,
    accepting_ready: bool,
}

/// Mutable lifecycle and Python-facing configuration guarded by `LoopCore`.
pub struct LoopState {
    pub closed: bool,
    pub running: bool,
    pub stopping: bool,
    pub slow_callback_duration: f64,
    pub asyncgens_shutdown_called: bool,
    pub active_asyncgens: Option<Py<PySet>>,
    pub executor_shutdown_called: bool,
    pub signal_handlers: HashMap<i32, SignalHandlerTemplate>,
    pub previous_signal_handlers: HashMap<i32, Py<PyAny>>,
    pub reader_keepalive: HashMap<RawFd, FdWatch>,
    pub writer_keepalive: HashMap<RawFd, FdWatch>,
    pub task_factory: Option<Py<PyAny>>,
    pub exception_handler: Option<Py<PyAny>>,
    pub default_executor: Option<Py<PyAny>>,
    pub bound_callbacks: Option<[Py<PyAny>; 3]>,
}

impl crate::state_snapshot::SnapshotFlags for LoopState {
    #[cfg_attr(
        feature = "profile",
        hotpath::measure(impl_type = "<LoopState as crate :: state_snapshot :: SnapshotFlags>")
    )]
    fn snapshot_flags(&self) -> u8 {
        u8::from(self.running) | (u8::from(self.stopping) << 1) | (u8::from(self.closed) << 2)
    }
}

impl LoopState {
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopState"))]
    fn new() -> Self {
        Self {
            closed: false,
            running: false,
            stopping: false,
            slow_callback_duration: 0.1,
            asyncgens_shutdown_called: false,
            active_asyncgens: None,
            executor_shutdown_called: false,
            signal_handlers: HashMap::new(),
            previous_signal_handlers: HashMap::new(),
            reader_keepalive: HashMap::new(),
            writer_keepalive: HashMap::new(),
            task_factory: None,
            exception_handler: None,
            default_executor: None,
            bound_callbacks: None,
        }
    }
}

/// Shared event-loop owner used by Python bindings, the dispatcher, and
/// transports.
pub struct LoopCore {
    /// Mutable lifecycle and Python-facing configuration.
    pub state: crate::state_snapshot::SnapshotMutex<LoopState>,
    /// Monotonic origin used by [`LoopCore::time`].
    pub start: Instant,
    /// Whether asyncio debug diagnostics are enabled.
    pub debug_enabled: AtomicBool,
    task_factory_installed: AtomicBool,
    next_callback_id: AtomicU64,
    turn_number: AtomicU64,
    command_tx: Sender<LoopCommand>,
    runtime_thread: Mutex<Option<JoinHandle<()>>>,
    active_reactor: Mutex<Option<&'static str>>,
    runtime_waker: Mutex<Option<Waker>>,
    active_ready_dispatch: Mutex<Option<ActiveReadyDispatch>>,
    pending_timers: Mutex<BinaryHeap<TimerEntry>>,
    pending_timers_dirty: AtomicBool,
    cancelled_timers: Arc<AtomicUsize>,
    /// Handles sent through the command channel that the dispatcher has not
    /// yet moved into an active run's queue. While it is zero, an off-thread
    /// handle may join the active queue directly without overtaking an
    /// earlier handle from the same producer.
    channel_handles: AtomicUsize,
    /// A `stop()` whose queued Stop item has not run yet. Until it runs, the
    /// ready drain keeps taking newly queued work into the current turn, so a
    /// stop takes effect at the end of the turn that requested it.
    stop_requested: AtomicBool,
    /// Items the loop thread has queued for itself (its lock-free local ready
    /// queue). Only that thread writes it; off-thread producers stamp their
    /// items with it so the drain can restore scheduling order between the
    /// two queues.
    local_enqueues: AtomicU64,
    // Wakes the loop thread when a producer enqueues a ready item. Held in an
    // Shared with producers; the park future borrows it under `py.detach`.
    wake: Arc<LoopWake>,
}

impl LoopCore {
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    /// Loop-thread reactor, absent before first run and after close.
    pub(crate) fn active_reactor(&self) -> Option<&'static str> {
        *self.active_reactor.lock().expect("poisoned active reactor")
    }

    /// Creates a loop core and starts its command-dispatcher thread.
    ///
    /// Python callbacks are not run on that thread; the dispatcher only
    /// coordinates runtime work and forwards ready items to the loop thread.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub fn new() -> Arc<Self> {
        let (command_tx, command_rx) = crossbeam_channel::unbounded();
        let core = Arc::new(Self {
            state: crate::state_snapshot::SnapshotMutex::new(LoopState::new()),
            start: Instant::now(),
            debug_enabled: AtomicBool::new(false),
            task_factory_installed: AtomicBool::new(false),
            next_callback_id: AtomicU64::new(1),
            turn_number: AtomicU64::new(0),
            command_tx,
            runtime_thread: Mutex::new(None),
            active_reactor: Mutex::new(None),
            runtime_waker: Mutex::new(None),
            active_ready_dispatch: Mutex::new(None),
            pending_timers: Mutex::new(BinaryHeap::new()),
            pending_timers_dirty: AtomicBool::new(false),
            cancelled_timers: Arc::new(AtomicUsize::new(0)),
            channel_handles: AtomicUsize::new(0),
            stop_requested: AtomicBool::new(false),
            local_enqueues: AtomicU64::new(0),
            wake: Arc::new(LoopWake::new()),
        });

        let thread_core = Arc::clone(&core);
        let join_handle = thread::Builder::new()
            .name("rsloop".to_owned())
            .spawn(move || run_runtime_thread(thread_core, command_rx))
            .expect("failed to spawn loop runtime thread");

        *core
            .runtime_thread
            .lock()
            .expect("poisoned runtime thread mutex") = Some(join_handle);
        core
    }

    /// Submits a control command to the loop dispatcher.
    ///
    /// Commands originating on the active loop thread may be handled locally to
    /// avoid a channel round trip. `LoopCoreError::ChannelClosed` means the
    /// dispatcher has already terminated.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub fn send_command(&self, command: LoopCommand) -> Result<(), LoopCoreError> {
        let command = match self.try_handle_local_command(command) {
            Ok(()) => return Ok(()),
            Err(command) => command,
        };
        self.send_remote_command(command)
    }

    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    fn send_remote_command(&self, command: LoopCommand) -> Result<(), LoopCoreError> {
        self.command_tx
            .send(command)
            .map_err(|_| LoopCoreError::ChannelClosed)?;
        if let Some(waker) = self
            .runtime_waker
            .lock()
            .expect("poisoned runtime waker")
            .as_ref()
        {
            // Keep the dispatcher waker registered across commands.  A
            // consuming AtomicWaker can lose the next command when a wake is
            // delivered while the dispatcher task is already queued.
            waker.wake_by_ref();
        }
        Ok(())
    }

    #[inline]
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    fn schedule_ready_handle(
        &self,
        handle: Py<super::callbacks::PyHandle>,
    ) -> Result<(), LoopCoreError> {
        let item = ReadyItem::HandleCallback(handle);
        let item = match self.try_enqueue_local_ready(item) {
            Ok(()) => return Ok(()),
            Err(item) => item,
        };
        // Off the loop thread (call_soon_threadsafe from a server's I/O
        // threads): join the active run's queue directly, one wake instead of
        // a dispatcher-thread hop plus a second wake. Only while no handle is
        // still on the command channel: one queued before EnterRun, or sent
        // between runs, would otherwise be overtaken.
        let item = if self.channel_handles.load(Ordering::Acquire) == 0 {
            match self.try_enqueue_active_ready(item) {
                Ok(()) => return Ok(()),
                Err(item) => item,
            }
        } else {
            item
        };
        let ReadyItem::HandleCallback(handle) = item else {
            unreachable!("ready handle enqueue preserves item kind")
        };
        self.channel_handles.fetch_add(1, Ordering::AcqRel);
        self.send_remote_command(LoopCommand::ScheduleReadyHandle(handle))
            .inspect_err(|_| {
                self.channel_handles.fetch_sub(1, Ordering::AcqRel);
            })
    }

    /// The dispatcher moved `count` channel handles into the active run's
    /// queue; later handles may bypass the channel once none remain.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub(crate) fn channel_handles_forwarded(&self, count: usize) {
        if count != 0 {
            self.channel_handles.fetch_sub(count, Ordering::AcqRel);
        }
    }

    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    #[inline]
    pub(crate) fn current_turn(&self) -> u64 {
        self.turn_number.load(Ordering::Relaxed)
    }

    /// Reports whether a run session is currently active.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub fn is_running(&self) -> bool {
        self.state.flags() & 1 != 0
    }

    /// Reports whether this loop has been permanently closed.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub fn is_closed(&self) -> bool {
        self.state.flags() & 4 != 0
    }

    /// Enables or disables asyncio debug diagnostics.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub fn set_debug(&self, enabled: bool) {
        self.debug_enabled.store(enabled, Ordering::SeqCst);
    }

    /// Returns whether asyncio debug diagnostics are enabled.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub fn get_debug(&self) -> bool {
        self.debug_enabled.load(Ordering::SeqCst)
    }

    #[inline]
    /// Reports whether a custom Python task factory is installed.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub fn has_task_factory(&self) -> bool {
        self.task_factory_installed.load(Ordering::Relaxed)
    }

    #[inline]
    /// Updates the fast-path flag for custom task-factory installation.
    ///
    /// The Python object itself remains protected by [`LoopCore::state`].
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub fn set_task_factory_installed(&self, installed: bool) {
        self.task_factory_installed
            .store(installed, Ordering::Relaxed);
    }

    /// Allocates a loop-unique callback identifier.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub fn next_callback_id(&self) -> CallbackId {
        self.next_callback_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Returns elapsed monotonic seconds on this loop's clock.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub fn time(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }
}

impl LoopCore {
    /// Captures context, creates a Python handle, and schedules a callback.
    ///
    /// The callback is eligible for the next ready-queue drain.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub fn schedule_callback(
        self: &Arc<Self>,
        py: Python<'_>,
        kind: CallbackKind,
        callback: Py<PyAny>,
        args: Py<PyTuple>,
        context: Option<Py<PyAny>>,
    ) -> PyResult<Py<super::callbacks::PyHandle>> {
        let (captured, context_needs_run) = capture_callback_context(py, context)?;
        let ready = ReadyCallback::new(
            py,
            self.next_callback_id(),
            kind,
            callback,
            args,
            captured,
            context_needs_run,
        );
        let handle = Py::new(py, super::callbacks::PyHandle::new(ready))?;

        // Keep the common loop-thread path out of the generic command router;
        // fall back to the active-run queue and then the runtime channel.
        self.schedule_ready_handle(handle.clone_ref(py))
            .map_err(|err| pyo3::exceptions::PyRuntimeError::new_err(err.to_string()))?;
        Ok(handle)
    }

    /// FASTCALL entry point: no temporary argument tuple for zero/one args.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub(crate) fn schedule_callback_args(
        self: &Arc<Self>,
        py: Python<'_>,
        kind: CallbackKind,
        callback: Py<PyAny>,
        args: CallbackArgs,
        context: Option<Py<PyAny>>,
    ) -> PyResult<Py<super::callbacks::PyHandle>> {
        let (context, needs_run) = capture_callback_context(py, context)?;
        let ready = ReadyCallback::from_args(
            self.next_callback_id(),
            kind,
            callback,
            args,
            context,
            needs_run,
        );
        let handle = Py::new(py, super::callbacks::PyHandle::new(ready))?;
        self.schedule_ready_handle(handle.clone_ref(py))
            .map_err(|err| pyo3::exceptions::PyRuntimeError::new_err(err.to_string()))?;
        Ok(handle)
    }

    /// Captures context and schedules a callback after `delay`.
    ///
    /// Returns the shared callback and its absolute value on
    /// [`LoopCore::time`], which the Python `TimerHandle` exposes as
    /// `when()`.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub fn schedule_timer(
        self: &Arc<Self>,
        py: Python<'_>,
        delay: Duration,
        callback: Py<PyAny>,
        args: Py<PyTuple>,
        context: Option<Py<PyAny>>,
    ) -> PyResult<(Arc<ReadyCallback>, f64)> {
        let (captured, context_needs_run) = capture_context(py, context)?;
        let ready = Arc::new(ReadyCallback::new(
            py,
            self.next_callback_id(),
            CallbackKind::Timer,
            callback,
            args,
            captured,
            context_needs_run,
        ));
        let timer = Arc::new(TimerCallback::from_shared(
            Arc::clone(&ready),
            Arc::clone(&self.cancelled_timers),
        ));
        let when = self.enqueue_timer(delay, timer)?;
        Ok((ready, when))
    }

    /// Python timers own a detachable payload instead of the Rust API's
    /// externally borrowable immutable Arc<ReadyCallback>.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub(crate) fn schedule_cancellable_timer(
        self: &Arc<Self>,
        py: Python<'_>,
        delay: Duration,
        callback: Py<PyAny>,
        args: Py<PyTuple>,
        context: Option<Py<PyAny>>,
    ) -> PyResult<(Arc<TimerCallback>, f64)> {
        let (captured, context_needs_run) = capture_context(py, context)?;
        let ready = Arc::new(TimerCallback::new(
            ReadyCallback::new(
                py,
                self.next_callback_id(),
                CallbackKind::Timer,
                callback,
                args,
                captured,
                context_needs_run,
            ),
            Arc::clone(&self.cancelled_timers),
        ));

        let when = self.enqueue_timer(delay, Arc::clone(&ready))?;
        Ok((ready, when))
    }

    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    fn enqueue_timer(
        self: &Arc<Self>,
        delay: Duration,
        ready: Arc<TimerCallback>,
    ) -> PyResult<f64> {
        let deadline = Instant::now() + delay;
        // Derive the public timestamp from the actual heap deadline. This also
        // avoids reading the monotonic clock twice for every timer.
        let when = deadline.duration_since(self.start).as_secs_f64();
        let seq = ready.id();
        let entry = TimerEntry {
            callback: ready,
            when: deadline,
            seq,
        };
        let remote = ACTIVE_LOOP_TLS.with(|tls| {
            if std::ptr::eq(tls.core.get(), Arc::as_ptr(self)) && !tls.timers.get().is_null() {
                // SAFETY: LocalTimers owns this stable heap on the current
                // thread. No heap borrow crosses callback execution.
                unsafe { (*tls.timers.get()).push(entry, delay.is_zero()) };
                None
            } else {
                Some(entry)
            }
        });
        if let Some(entry) = remote {
            let state = self.state.lock().expect("poisoned loop state");
            if state.closed {
                return Err(pyo3::exceptions::PyRuntimeError::new_err(
                    "event loop is closed",
                ));
            }
            self.pending_timers
                .lock()
                .expect("poisoned pending timers")
                .push(entry);
            self.pending_timers_dirty.store(true, Ordering::Release);
            drop(state);
            self.wake.signal();
        }
        Ok(when)
    }

    /// Runs callbacks and I/O until [`LoopCore::schedule_stop`] is processed.
    ///
    /// The caller is the Python loop thread. While parked, the GIL is released
    /// and the thread drives the loop's `vibeio` runtime; callback drains
    /// attach to Python again before invoking user code.
    ///
    /// Returns an error if the loop is closed or already running.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub fn run_forever(self: &Arc<Self>, py: Python<'_>, loop_obj: Py<PyAny>) -> PyResult<()> {
        {
            let mut state = self.state.lock().expect("poisoned loop state");
            if state.closed {
                return Err(pyo3::exceptions::PyRuntimeError::new_err(
                    LoopCoreError::Closed.to_string(),
                ));
            }
            if state.running {
                return Err(pyo3::exceptions::PyRuntimeError::new_err(
                    LoopCoreError::Running.to_string(),
                ));
            }
            state.running = true;
            state.stopping = false;
        }

        let pending_ready = Arc::new(Mutex::new(PendingReady::default()));
        self.wake.ready_pending.store(false, Ordering::Release);
        {
            let mut active_dispatch = self
                .active_ready_dispatch
                .lock()
                .expect("poisoned active ready dispatch");
            *active_dispatch = Some(ActiveReadyDispatch {
                pending_ready: Arc::clone(&pending_ready),
                accepting_ready: false,
            });
        }
        self.send_command(LoopCommand::Run(LoopRunCommand::EnterRun {
            pending_ready: Arc::clone(&pending_ready),
            local_mark: self.local_enqueue_mark(),
        }))
        .map_err(|err| pyo3::exceptions::PyRuntimeError::new_err(err.to_string()))?;

        // The vibeio runtime that drives I/O for this loop lives on this (the
        // loop) thread. Parking below runs its reactor via `block_on`, so I/O
        // readiness and Python callbacks share one thread.
        let loop_runtime_key = Arc::as_ptr(self) as usize;
        LOOP_RUNTIMES.with(|runtimes| {
            runtimes
                .borrow_mut()
                .entry(loop_runtime_key)
                .or_insert_with(|| {
                    let builder = crate::vibeio::RuntimeBuilder::new()
                        .rsloop_profile()
                        .enable_timer(true);
                    let runtime = builder
                        .build()
                        .expect("failed to initialize loop-thread vibeio runtime");
                    *self.active_reactor.lock().expect("poisoned active reactor") =
                        Some(runtime.reactor_name());
                    std::mem::ManuallyDrop::new(runtime)
                });
        });

        ensure_running_loop(py, &loop_obj)?;
        self.mark_runtime_thread();
        let mut local_timers = LocalTimers::new(self);
        // Greenlets can copy this run's C stack out while a callback executes.
        // TLS must point to heap storage, not a queue header on that stack.
        let mut local_ready = Box::new(VecDeque::new());
        self.install_local_ready_queue(&mut *local_ready);
        // Loop-thread enqueues already merged into a generation; the items in
        // `local_ready` follow them in order.
        let mut local_taken = self.local_enqueues.load(Ordering::Relaxed);

        let mut pending_signal_error: Option<PyErr> = None;
        let mut ready_batch = VecDeque::new();
        let spin_window = wake_spin_window();
        let mut consecutive_spins: u32 = 0;
        let mut spin_cooldown: u32 = 0;
        let run_result = loop {
            self.turn_number.fetch_add(1, Ordering::Relaxed);
            // Handle destruction inside the lifecycle frame reuses its Python
            // attachment. Flush cross-thread deferred decrefs once per bounded
            // ready turn, outside queue/timer borrows so finalizers can
            // reenter.
            #[cfg(all(not(Py_LIMITED_API), not(Py_GIL_DISABLED)))]
            Python::attach(|_| {});
            self.set_ready_drain_active(true);
            let queued = local_ready.len();
            local_timers.collect(&mut local_ready);
            self.note_local_enqueues(local_ready.len() - queued);

            let mut ready_error = None;
            let mut deferred_fd_rearms = Vec::new();
            let mut processed_this_turn = 0_usize;
            loop {
                if ready_batch.is_empty() {
                    // One generation per turn, as in asyncio's `_run_once`:
                    // callbacks scheduled while this batch runs wait for the
                    // next turn, after the reactor has been polled again.
                    // Running each turn to quiescence instead let completions
                    // pile up between polls, then land in one burst: behind a
                    // SQLAlchemy pool, more connections came back in one turn
                    // than its idle queue holds before any woken waiter ran,
                    // and the overflow was closed and reopened. A pending
                    // stop() still ends the turn that requested it.
                    if processed_this_turn != 0 && !self.stop_requested.load(Ordering::Acquire) {
                        break;
                    }
                    // Every cross-thread producer raises `wake_pending` after
                    // pushing, so the pending queue only needs to be locked
                    // when the flag is set. Both queues form the next
                    // generation in the order their items were scheduled.
                    if self.wake.ready_pending.load(Ordering::Acquire) {
                        let mut pending =
                            pending_ready.lock().expect("poisoned pending ready queue");
                        merge_ready_generation(
                            &mut ready_batch,
                            &mut local_ready,
                            &mut local_taken,
                            pending.deref_mut(),
                        );
                        self.wake.ready_pending.store(false, Ordering::Release);
                    } else if !local_ready.is_empty() {
                        local_taken += local_ready.len() as u64;
                        std::mem::swap(&mut ready_batch, &mut *local_ready);
                    }

                    if ready_batch.is_empty() {
                        break;
                    }
                }

                let item = ready_batch
                    .pop_front()
                    .expect("ready batch was checked as non-empty");
                match item {
                    ReadyItem::Stop => {
                        self.stop_requested.store(false, Ordering::Release);
                        self.state.lock().expect("poisoned loop state").stopping = true;
                    }
                    ReadyItem::Callback(callback) => {
                        let should_rearm = matches!(
                            callback.kind(),
                            CallbackKind::Reader(_) | CallbackKind::Writer(_)
                        );
                        let callback_error =
                            self.execute_ready(py, Some(&loop_obj), callback.as_ref())?;
                        if should_rearm {
                            deferred_fd_rearms.push(callback);
                        }
                        if let Some(err) = callback_error {
                            ready_error = Some(err);
                            break;
                        }
                    }
                    ReadyItem::HandleCallback(handle) => {
                        if let Some(err) =
                            self.execute_ready(py, Some(&loop_obj), handle.get().ready())?
                        {
                            ready_error = Some(err);
                            break;
                        }
                    }
                    ReadyItem::TimerCallback(timer) => {
                        let owned = timer.take_ready();
                        if let Some(callback) = owned.as_ref().or_else(|| timer.shared_ready()) {
                            if let Some(err) = self.execute_ready(py, Some(&loop_obj), callback)? {
                                ready_error = Some(err);
                                break;
                            }
                        }
                    }
                    ReadyItem::FutureSetResult(payload) => {
                        let FutureCompletion { future, value } = *payload;
                        let future = future.bind(py);
                        if !crate::python_names::call_method0(
                            py,
                            future,
                            crate::python_names::done(py),
                        )?
                        .bind(py)
                        .extract::<bool>()?
                        {
                            crate::python_names::call_method1(
                                py,
                                future,
                                crate::python_names::set_result(py),
                                value.bind(py),
                            )?;
                        }
                    }
                    ReadyItem::FutureSetException(payload) => {
                        let FutureCompletion { future, value } = *payload;
                        let future = future.bind(py);
                        if !crate::python_names::call_method0(
                            py,
                            future,
                            crate::python_names::done(py),
                        )?
                        .bind(py)
                        .extract::<bool>()?
                        {
                            crate::python_names::call_method1(
                                py,
                                future,
                                crate::python_names::set_exception(py),
                                value.bind(py),
                            )?;
                        }
                    }
                    ReadyItem::StreamTransportRead(core) => {
                        core.drain_pending_read_events_with_py(py)?;
                    }
                    ReadyItem::StreamTransportWrite(core) => {
                        core.flush_pending_direct_write();
                    }
                    #[cfg(unix)]
                    ReadyItem::StartSocketReader(start) => {
                        let SocketReaderStart { fd, core, reader } = *start;
                        match reader {
                            crate::transport::stream::ReaderTarget::Tcp(stream) => {
                                assert!(self.spawn_io_tracked(
                                    fd,
                                    crate::transport::stream::run_tcp_socket_reader_task(
                                        core, stream
                                    )
                                ));
                            }
                            crate::transport::stream::ReaderTarget::Unix(stream) => {
                                assert!(self.spawn_io_tracked(
                                    fd,
                                    crate::transport::stream::run_unix_socket_reader_task(
                                        core, stream
                                    )
                                ));
                            }
                            _ => unreachable!("only socket readers run locally"),
                        }
                    }
                    ReadyItem::ProcessTransport(core) => {
                        core.drain_pending_events_with_py(py)?;
                    }
                    ReadyItem::StartServerAccept(start) => {
                        let ServerAcceptStart {
                            fd,
                            server,
                            listener,
                            task_guard,
                        } = *start;
                        // close() can race with a startup queued by a bridge
                        // worker. Dropping the guard acknowledges that startup.
                        if !server.is_closed() {
                            assert!(self.spawn_io_tracked(
                                fd,
                                crate::transport::stream::run_server_accept_task(
                                    server, listener, task_guard
                                )
                            ));
                        }
                    }
                    ReadyItem::StopServerAccept(fd) => {
                        if !self.stop_io_task(fd) {
                            // Servers started outside an active run can still
                            // belong to the dispatcher runtime.
                            let _ = self.send_remote_command(LoopCommand::Io(
                                LoopIoCommand::StopServerAccept(fd),
                            ));
                        }
                    }
                    ReadyItem::ServerAccepted(payload) => {
                        let AcceptedConnection { server, stream } = *payload;
                        if let Err(err) = crate::transport::stream::spawn_accepted_transport_with_py(
                            py, &server, stream,
                        ) {
                            server.report_error(err, "failed to accept connection");
                        }
                    }
                    #[cfg(unix)]
                    ReadyItem::ConnectCompleted(payload) => {
                        let ConnectCompletion {
                            future,
                            fd,
                            wait_errno,
                        } = *payload;
                        self.resolve_connect_completed(py, future, fd, wait_errno)?;
                    }
                    #[cfg(unix)]
                    ReadyItem::LoopWork(work) => (work.0)(py)?,
                }

                processed_this_turn += 1;
                if processed_this_turn >= MAX_READY_ITEMS_PER_TURN {
                    // stop() must not truncate callbacks already queued for
                    // this run merely because we reached the I/O budget.
                    if self.state.flags() & 2 == 0 {
                        break;
                    }
                    #[cfg(all(not(Py_LIMITED_API), not(Py_GIL_DISABLED)))]
                    Python::attach(|_| {});
                    processed_this_turn = 0;
                }
            }

            self.set_ready_drain_active(false);
            for ready in deferred_fd_rearms {
                self.rearm_fd_watch_if_needed(ready.as_ref());
            }

            if let Some(err) = ready_error {
                break Err(err);
            }

            if self.state.flags() & 2 != 0 {
                break match pending_signal_error {
                    Some(err) => Err(err),
                    None => Ok(()),
                };
            }

            if pending_signal_error.is_none()
                && let Err(err) = py.check_signals()
            {
                let _ = self.schedule_stop();
                pending_signal_error = Some(err);
                continue;
            }

            if self.pending_timers_dirty.load(Ordering::Acquire) {
                // A producer may have published a timer while the ready drain
                // cleared the ordinary wake flag. Never park before importing
                // it.
                continue;
            }
            // A missed cross-thread spin suggests progress needs the owning
            // reactor. During its cooldown, service local readiness before
            // detaching and constructing a park future. Keep successful
            // worker-thread ping-pong on its cheaper spin path. As before,
            // hot Python callback chains must also service local I/O.
            if !ready_batch.is_empty() || !local_ready.is_empty() || spin_cooldown > 0 {
                // Poll with the GIL released, as uvloop does around every
                // poll: back-to-back turns otherwise hold it for the whole
                // switch interval while threads that feed the loop
                // (call_soon_threadsafe producers) wait for it.
                py.detach(|| {
                    LOOP_RUNTIMES.with(|runtimes| {
                        runtimes.borrow()[&loop_runtime_key].poll_once();
                    });
                });
                if !ready_batch.is_empty()
                    || !local_ready.is_empty()
                    || self.wake.ready_pending.load(Ordering::Acquire)
                {
                    continue;
                }
            }

            // Wait for the next wakeup with the GIL released. When
            // `RSLOOP_WAKE_SPIN_US` enables it, first spin briefly to catch an
            // imminent cross-thread wake in user space (see
            // `wake_spin_window`). On spin timeout (or after too many
            // consecutive catches, to avoid starving this loop's own runtime
            // tasks) park by driving the runtime: its `driver.wait` runs here
            // on the loop thread and is interrupted by a
            // cross-thread wake. Keep the `!Send` runtime lookup
            // and future construction inside the closure so the
            // closure itself satisfies PyO3's `Ungil` bound without
            // bypassing PyO3's attachment bookkeeping.
            let park_deadline = local_timers.deadline();
            py.detach(|| {
                let mut caught = false;
                // A spin that times out is pure loss: the loop thread burns a
                // whole window and then parks anyway. That is cheap when the
                // loop is otherwise idle, but this thread is the bottleneck
                // whenever the protocol does real work per message (websockets,
                // ASGI), where one wasted window costs more than a callback.
                // So back off after a miss and re-probe once the cooldown ends,
                // which keeps the win on quiet ping-pong loops — there spins
                // essentially always catch — without paying for it under load.
                if spin_window.is_zero() || spin_cooldown > 0 {
                    spin_cooldown = spin_cooldown.saturating_sub(1);
                } else {
                    let spin_deadline = (Instant::now() + spin_window).min(park_deadline);
                    'spin: loop {
                        for _ in 0..64 {
                            if self.wake.ready_pending.load(Ordering::Acquire) {
                                caught = true;
                                break 'spin;
                            }
                            std::hint::spin_loop();
                        }
                        if Instant::now() >= spin_deadline {
                            spin_cooldown = SPIN_MISS_COOLDOWN_PARKS;
                            break 'spin;
                        }
                    }
                }

                if caught && consecutive_spins < MAX_CONSECUTIVE_SPINS {
                    consecutive_spins += 1;
                } else {
                    consecutive_spins = 0;
                    let wait = WaitForWake::new(&self.wake);
                    LOOP_RUNTIMES.with(|runtimes| {
                        let runtimes = runtimes.borrow();
                        let runtime = runtimes
                            .get(&loop_runtime_key)
                            .expect("loop runtime missing");
                        runtime.block_on_until(wait, park_deadline);
                    });
                }
            });
        };

        #[cfg(all(not(Py_LIMITED_API), not(Py_GIL_DISABLED)))]
        Python::attach(|_| {});
        self.set_ready_drain_active(false);
        drop(local_timers);
        self.clear_runtime_thread();
        clear_running_loop(py)?;

        // Preserve callbacks that were queued but not yet executed when the run
        // ended. This matters when a propagating BaseException (e.g. SystemExit
        // or KeyboardInterrupt) breaks out of the drain loop mid-batch:
        // FinishRun moves pending_ready back into the runtime's ready_batch.
        if !ready_batch.is_empty() || !local_ready.is_empty() {
            // The unexecuted batch is the oldest work; the next generation
            // (both queues, merged in scheduling order) follows it, and items
            // queued off-thread from here on go behind both.
            let mut leftover = std::mem::take(&mut ready_batch);
            let mut pending = pending_ready.lock().expect("poisoned pending ready queue");
            let mut queued = VecDeque::new();
            merge_ready_generation(
                &mut queued,
                &mut local_ready,
                &mut local_taken,
                pending.deref_mut(),
            );
            leftover.append(&mut queued);
            pending.items = leftover;
        }

        self.active_ready_dispatch
            .lock()
            .expect("poisoned active ready dispatch")
            .take();

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        if let Err(err) = self.send_command(LoopCommand::Run(LoopRunCommand::FinishRun { done_tx }))
        {
            self.reset_run_state_after_finish_error();
            return Err(pyo3::exceptions::PyRuntimeError::new_err(err.to_string()));
        }

        // SIGNAL_POLL_INTERVAL is only the cadence for checking Python signals
        // while the loop is parked. Finishing a run requires a round trip
        // through the runtime command queue, which can legitimately take
        // longer when watcher commands are pending or the OS delays the
        // runtime thread.
        match py.detach(move || done_rx.recv_timeout(RUN_FINISH_TIMEOUT)) {
            Ok(()) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.reset_run_state_after_finish_error();
                return Err(pyo3::exceptions::PyRuntimeError::new_err(
                    "timed out while finishing event loop run",
                ));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.reset_run_state_after_finish_error();
                return Err(pyo3::exceptions::PyRuntimeError::new_err(
                    "event loop runtime terminated unexpectedly",
                ));
            }
        }

        run_result
    }
}

impl LoopCore {
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    fn reset_run_state_after_finish_error(&self) {
        let mut state = self.state.lock().expect("poisoned loop state");
        state.running = false;
        state.stopping = false;
    }

    /// Requests a graceful stop of the active run session.
    ///
    /// Already-ready callbacks are still processed according to asyncio's
    /// stop semantics before `run_forever` returns.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub fn schedule_stop(&self) -> Result<(), LoopCoreError> {
        self.stop_requested.store(true, Ordering::Release);
        self.send_command(LoopCommand::RequestStop)
    }

    /// Permanently closes the loop and joins its dispatcher thread.
    ///
    /// Closing is idempotent, but an actively running loop returns
    /// `LoopCoreError::Running`. Tracked I/O tasks are cancelled before the
    /// on-thread runtime is dropped.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub fn close(&self) -> Result<(), LoopCoreError> {
        {
            let mut state = self.state.lock().expect("poisoned loop state");
            if state.running {
                return Err(LoopCoreError::Running);
            }
            if state.closed {
                return Ok(());
            }
            state.closed = true;
        }

        // Release Python callbacks outside the timer mutex (their finalizers
        // may re-enter the loop). No active LocalTimers exists while stopped.
        let timers =
            std::mem::take(&mut *self.pending_timers.lock().expect("poisoned pending timers"));
        self.pending_timers_dirty.store(false, Ordering::Release);
        drop(timers);

        // Drop this loop's on-thread vibeio runtime now, while the loop thread
        // (and vibeio's own thread-locals) are still alive. Letting it drop
        // during thread destruction trips a TLS-access panic. `close()` runs on
        // the loop thread with the loop stopped, so no `block_on` is active.
        let runtime_key = self as *const LoopCore as usize;
        // Cancel tracked tasks while the runtime and its driver are alive, then
        // drop the runtime after cancellation has released pending operations.
        IO_TASKS.with(|tasks| {
            if let Some(handles) = tasks.borrow_mut().remove(&runtime_key) {
                for (_, handle) in handles {
                    handle.cancel();
                }
            }
        });
        #[cfg(unix)]
        if let Some(handles) = FD_WATCH_TASKS.with(|tasks| tasks.borrow_mut().remove(&runtime_key))
        {
            for (_, handle) in handles {
                handle.cancel();
            }
        }
        LOOP_RUNTIMES.with(|runtimes| {
            if let Some(runtime) = runtimes.borrow_mut().remove(&runtime_key) {
                drop(std::mem::ManuallyDrop::into_inner(runtime));
            }
        });

        *self.active_reactor.lock().expect("poisoned active reactor") = None;
        self.send_command(LoopCommand::Close)?;
        if let Some(handle) = self
            .runtime_thread
            .lock()
            .expect("poisoned runtime thread mutex")
            .take()
        {
            handle.join().map_err(|_| LoopCoreError::ThreadJoin)?;
        }

        Ok(())
    }
}

impl LoopCore {
    /// Dispatches an asyncio error-context dictionary to the configured
    /// handler.
    ///
    /// Falls back to [`LoopCore::default_exception_handler`] when no custom
    /// handler is installed.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub fn call_exception_handler(
        &self,
        py: Python<'_>,
        loop_obj: Option<&Py<PyAny>>,
        context: Py<PyAny>,
    ) -> PyResult<()> {
        let handler = {
            self.state
                .lock()
                .expect("poisoned loop state")
                .exception_handler
                .as_ref()
                .map(|handler| handler.clone_ref(py))
        };

        if let Some(handler) = handler {
            let loop_arg = loop_obj
                .map(|loop_obj| loop_obj.clone_ref(py))
                .unwrap_or_else(|| py.None());
            handler.call1(py, (loop_arg, context))?;
            return Ok(());
        }

        self.default_exception_handler(py, context)
    }

    /// Writes an unhandled callback error and traceback to Python's
    /// `sys.stderr`.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub fn default_exception_handler(&self, py: Python<'_>, context: Py<PyAny>) -> PyResult<()> {
        let sys = py.import("sys")?;
        let stderr = sys.getattr("stderr")?;
        let context_dict = context.bind(py).cast::<PyDict>()?;
        let message = match context_dict.get_item("message")? {
            Some(item) => item
                .extract::<String>()
                .unwrap_or_else(|_| "Unhandled exception in rsloop".to_owned()),
            None => "Unhandled exception in rsloop".to_owned(),
        };

        stderr.call_method1("write", (format!("{message}\n"),))?;

        if let Some(exc) = context_dict.get_item("exception")? {
            let traceback = py.import("traceback")?;
            traceback.getattr("print_exception")?.call1((exc,))?;
        }

        Ok(())
    }

    /// Invokes one ready callback and converts callback failures into loop
    /// errors.
    ///
    /// Returns a secondary error only when reporting the original callback
    /// failure through the exception handler also fails.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub fn execute_ready<const SOURCE_WORDS: usize>(
        &self,
        py: Python<'_>,
        loop_obj: Option<&Py<PyAny>>,
        ready: &ReadyCallback<SOURCE_WORDS>,
    ) -> PyResult<Option<PyErr>> {
        if ready.cancelled() {
            return Ok(None);
        }

        match ready.invoke_discard(py) {
            Ok(_) => Ok(None),
            Err(err) => handle_callback_error(
                py,
                self,
                loop_obj,
                err,
                format!("<{:?} id={}>", ready.kind(), ready.id()),
            ),
        }
    }

    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    fn rearm_fd_watch_if_needed(self: &Arc<Self>, ready: &ReadyCallback) {
        // Readiness callbacks are one-shot at the runtime layer. Re-arm them
        // only after the current ready batch has drained so callbacks queued
        // by Future.set_result() can remove the registration first. This
        // matches asyncio's selector-cycle ordering and prevents a still-
        // readable fd from resolving the same Future twice.
        //
        // Only re-arm when this callback is still the current registration
        // for the fd: a stale fire that outlived remove_reader()/add_reader()
        // must not restart a watcher for the superseded callback.
        let (fd, writable) = match ready.kind() {
            CallbackKind::Reader(fd) => (fd, false),
            CallbackKind::Writer(fd) => (fd, true),
            _ => return,
        };
        let callback = {
            let state = self.state.lock().expect("poisoned loop state");
            let watches = if writable {
                &state.writer_keepalive
            } else {
                &state.reader_keepalive
            };
            watches
                .get(&fd)
                .filter(|watch| std::ptr::eq(Arc::as_ptr(&watch.ready), ready))
                .map(|watch| Arc::clone(&watch.ready))
        };

        if let Some(callback) = callback {
            let _ = self.start_fd_watch(fd, writable, callback);
        }
    }

    /// Arms one readiness wait for an `add_reader()` / `add_writer()`
    /// registration. While this loop runs on the calling thread the wait is a
    /// task on the loop's own runtime, so `stop_fd_watch` can drop it (and the
    /// descriptor duplicate it owns) synchronously. A registration made while
    /// the loop is stopped, or from another thread, waits on the coordination
    /// thread instead.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub(crate) fn start_fd_watch(
        self: &Arc<Self>,
        fd: RawFd,
        writable: bool,
        callback: Arc<ReadyCallback>,
    ) -> Result<(), LoopCoreError> {
        #[cfg(unix)]
        let callback = {
            let key = Arc::as_ptr(self) as usize;
            let spawned = if self.on_runtime_thread() {
                let core = Arc::clone(self);
                let ready = Arc::clone(&callback);
                LOOP_RUNTIMES.with(|runtimes| {
                    runtimes.borrow().get(&key).map(|runtime| {
                        runtime.spawn(async move {
                            if super::dispatcher::wait_fd_ready(fd, writable).await.is_ok()
                                && !ready.cancelled()
                            {
                                let _ = core.send_command(LoopCommand::ScheduleReady(ready));
                            }
                        })
                    })
                })
            } else {
                None
            };
            match spawned {
                Some(handle) => {
                    // Cancel outside the borrow: dropping the replaced wait can
                    // release Python objects whose finalizers re-enter here.
                    let replaced = FD_WATCH_TASKS.with(|tasks| {
                        tasks
                            .borrow_mut()
                            .entry(key)
                            .or_default()
                            .insert((fd, writable), handle)
                    });
                    if let Some(replaced) = replaced {
                        replaced.cancel();
                    }
                    return Ok(());
                }
                None => {
                    // Keep one owner per watch: a stale local wait must not
                    // make stop_fd_watch skip the coordination-thread wait.
                    let stale = FD_WATCH_TASKS.with(|tasks| {
                        tasks
                            .borrow_mut()
                            .get_mut(&key)
                            .and_then(|map| map.remove(&(fd, writable)))
                    });
                    if let Some(stale) = stale {
                        stale.cancel();
                    }
                    callback
                }
            }
        };
        self.send_command(LoopCommand::Io(if writable {
            LoopIoCommand::StartWriter { fd, callback }
        } else {
            LoopIoCommand::StartReader { fd, callback }
        }))
    }

    /// Stops the readiness wait armed for `fd`. A wait on this thread's loop
    /// runtime is dropped before this returns, releasing its descriptor
    /// duplicate; any other wait is cancelled through the coordination thread.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub(crate) fn stop_fd_watch(&self, fd: RawFd, writable: bool) -> Result<(), LoopCoreError> {
        #[cfg(unix)]
        {
            let key = self as *const LoopCore as usize;
            let local = FD_WATCH_TASKS.with(|tasks| {
                tasks
                    .borrow_mut()
                    .get_mut(&key)
                    .and_then(|map| map.remove(&(fd, writable)))
            });
            if let Some(handle) = local {
                handle.cancel();
                return Ok(());
            }
        }
        self.send_command(LoopCommand::Io(if writable {
            LoopIoCommand::StopWriter(fd)
        } else {
            LoopIoCommand::StopReader(fd)
        }))
    }

    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    #[inline]
    pub(crate) fn mark_runtime_thread(&self) {
        ACTIVE_LOOP_TLS.with(|tls| tls.core.set(self as *const Self));
    }

    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub(crate) fn set_runtime_waker(&self, waker: Option<Waker>) {
        *self.runtime_waker.lock().expect("poisoned runtime waker") = waker;
    }

    /// Marks the ready queue non-empty and wakes the parked loop thread. Used
    /// by cross-thread ready producers (the transitional runtime thread,
    /// signal and transport workers).
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    #[inline]
    pub(crate) fn signal_ready(&self) {
        self.wake.signal();
    }

    /// Spawns a detached I/O task on this loop's on-thread vibeio runtime. Must
    /// be called on the loop thread (asyncio contract). The task begins running
    /// the next time the loop parks in `block_on`; its completions push ready
    /// items and wake the loop **on the same thread**, with no cross-thread
    /// hop. Returns `false` if the loop has no runtime yet (spawned before
    /// first run).
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub(crate) fn spawn_io<F>(&self, future: F) -> bool
    where
        F: Future<Output = ()> + 'static,
    {
        let key = self as *const LoopCore as usize;
        LOOP_RUNTIMES.with(|runtimes| {
            let runtimes = runtimes.borrow();
            match runtimes.get(&key) {
                // Detach the JoinHandle: the task manages its own lifetime.
                Some(runtime) => {
                    runtime.spawn_detached(future);
                    true
                }
                None => false,
            }
        })
    }

    /// Spawns a cancellable I/O task (accept loop / socket reader) on this
    /// loop's runtime, tracked by `fd` so `stop_io_task` can cancel it. Any
    /// existing task registered for `fd` is cancelled first. Must run on
    /// the loop thread. Returns `false` if the loop has no runtime yet.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub(crate) fn spawn_io_tracked<F>(&self, fd: RawFd, future: F) -> bool
    where
        F: Future<Output = ()> + 'static,
    {
        let key = self as *const LoopCore as usize;
        let handle =
            LOOP_RUNTIMES.with(|runtimes| runtimes.borrow().get(&key).map(|rt| rt.spawn(future)));
        match handle {
            Some(handle) => {
                IO_TASKS.with(|tasks| {
                    if let Some(old) = tasks
                        .borrow_mut()
                        .entry(key)
                        .or_default()
                        .insert(fd, handle)
                    {
                        old.cancel();
                    }
                });
                true
            }
            None => false,
        }
    }

    /// Cancels the tracked I/O task registered for `fd`, if any. Must run on
    /// the loop thread.
    ///
    /// Returns whether a task was actually found and cancelled. `IO_TASKS` is a
    /// thread-local, so a task handed to the runtime thread instead is simply
    /// not here, and the caller has to cancel it through the command channel.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub(crate) fn stop_io_task(&self, fd: RawFd) -> bool {
        let key = self as *const LoopCore as usize;
        IO_TASKS.with(|tasks| {
            if let Some(map) = tasks.borrow_mut().get_mut(&key)
                && let Some(handle) = map.remove(&fd)
            {
                handle.cancel();
                return true;
            }
            false
        })
    }

    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    #[inline]
    pub(crate) fn install_local_ready_queue(&self, ready: *mut VecDeque<ReadyItem>) {
        ACTIVE_LOOP_TLS.with(|tls| tls.ready_queue.set(ready));
    }

    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    #[inline]
    pub(crate) fn clear_runtime_thread(&self) {
        ACTIVE_LOOP_TLS.with(|tls| {
            if std::ptr::eq(tls.core.get(), self) {
                tls.core.set(std::ptr::null());
            }
            tls.ready_queue.set(std::ptr::null_mut());
            tls.drain_active.set(false);
        });
    }

    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    #[inline]
    pub(crate) fn set_ready_drain_active(&self, active: bool) {
        ACTIVE_LOOP_TLS.with(|tls| tls.drain_active.set(active));
    }

    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    #[inline]
    pub(crate) fn on_runtime_thread(&self) -> bool {
        ACTIVE_LOOP_TLS.with(|tls| std::ptr::eq(tls.core.get(), self))
    }

    /// Resolves a TCP connect whose writability wait finished on the vibeio
    /// reactor. Runs on the loop thread so the `SO_ERROR` check and the
    /// `set_result` / `set_exception` happen with the GIL already held for the
    /// whole ready batch — no per-completion GIL handoff.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    #[cfg(unix)]
    fn resolve_connect_completed(
        &self,
        py: Python<'_>,
        future: Py<PyAny>,
        fd: RawFd,
        wait_errno: i32,
    ) -> PyResult<()> {
        let future = future.bind(py);
        let done = crate::python_names::call_method0(py, future, crate::python_names::done(py))?
            .bind(py)
            .extract::<bool>()?;
        if done {
            return Ok(());
        }

        // SO_ERROR is authoritative for the connect outcome; the wait error is
        // only a fallback for the rare case where SO_ERROR is already cleared.
        let so_error = crate::fd_ops::socket_so_error(fd)
            .unwrap_or_else(|err| err.raw_os_error().unwrap_or(libc::EBADF));
        let errno = if so_error != 0 { so_error } else { wait_errno };

        if errno == 0 || crate::fd_ops::is_already_connected_errno(errno) {
            crate::python_names::call_method1(
                py,
                future,
                crate::python_names::set_result(py),
                py.None().bind(py),
            )?;
        } else if crate::fd_ops::is_connect_in_progress_errno(errno) {
            // Spurious writability wakeup while still connecting; re-arm.
            let _ = self.send_command(LoopCommand::Io(LoopIoCommand::WatchConnect {
                fd,
                future: future.clone().unbind(),
            }));
        } else {
            let message = std::io::Error::from_raw_os_error(errno).to_string();
            let oserror = pyo3::exceptions::PyOSError::new_err((errno, message)).into_value(py);
            crate::python_names::call_method1(
                py,
                future,
                crate::python_names::set_exception(py),
                oserror.bind(py).as_any(),
            )?;
        }
        Ok(())
    }

    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    #[inline]
    fn try_handle_local_command(&self, command: LoopCommand) -> Result<(), LoopCommand> {
        match command {
            LoopCommand::Io(LoopIoCommand::StartServerAccept {
                fd,
                server,
                listener,
                task_guard,
            }) => self
                .try_enqueue_local_ready(ReadyItem::StartServerAccept(Box::new(
                    ServerAcceptStart {
                        fd,
                        server,
                        listener,
                        task_guard,
                    },
                )))
                .or_else(|item| self.try_enqueue_active_ready(item))
                .map_err(|item| match item {
                    ReadyItem::StartServerAccept(start) => {
                        let ServerAcceptStart {
                            fd,
                            server,
                            listener,
                            task_guard,
                        } = *start;
                        LoopCommand::Io(LoopIoCommand::StartServerAccept {
                            fd,
                            server,
                            listener,
                            task_guard,
                        })
                    }
                    _ => unreachable!("accept startup preserves item kind"),
                }),
            LoopCommand::Io(LoopIoCommand::StopServerAccept(fd)) => self
                .try_enqueue_local_ready(ReadyItem::StopServerAccept(fd))
                .or_else(|item| self.try_enqueue_active_ready(item))
                .map_err(|item| match item {
                    ReadyItem::StopServerAccept(fd) => {
                        LoopCommand::Io(LoopIoCommand::StopServerAccept(fd))
                    }
                    _ => unreachable!("accept stop preserves item kind"),
                }),
            #[cfg(unix)]
            LoopCommand::Io(LoopIoCommand::StartSocketReader { fd, core, reader })
                if matches!(
                    reader,
                    crate::transport::stream::ReaderTarget::Tcp(_)
                        | crate::transport::stream::ReaderTarget::Unix(_)
                ) =>
            {
                self.try_enqueue_local_ready(ReadyItem::StartSocketReader(Box::new(
                    SocketReaderStart { fd, core, reader },
                )))
                .or_else(|item| self.try_enqueue_active_ready(item))
                .map_err(|item| match item {
                    ReadyItem::StartSocketReader(start) => {
                        let SocketReaderStart { fd, core, reader } = *start;
                        LoopCommand::Io(LoopIoCommand::StartSocketReader { fd, core, reader })
                    }
                    _ => unreachable!("local reader enqueue preserves item kind"),
                })
            }
            LoopCommand::ScheduleReady(callback) => self
                .try_enqueue_local_ready(ReadyItem::Callback(callback))
                .or_else(|item| self.try_enqueue_active_ready(item))
                .map_err(|item| match item {
                    ReadyItem::TimerCallback(_) => {
                        unreachable!("ordinary enqueue cannot produce timers")
                    }
                    ReadyItem::Callback(callback) => LoopCommand::ScheduleReady(callback),
                    ReadyItem::HandleCallback(handle) => LoopCommand::ScheduleReadyHandle(handle),
                    ReadyItem::Stop => LoopCommand::RequestStop,
                    #[cfg(unix)]
                    ReadyItem::LoopWork(work) => LoopCommand::LoopWork(work),
                    ReadyItem::FutureSetResult(payload) => {
                        let FutureCompletion { future, value } = *payload;
                        LoopCommand::Future(LoopFutureCommand::SetResult { future, value })
                    }
                    ReadyItem::FutureSetException(payload) => {
                        let FutureCompletion { future, value } = *payload;
                        LoopCommand::Future(LoopFutureCommand::SetException { future, value })
                    }
                    ReadyItem::StreamTransportRead(core) => {
                        LoopCommand::Transport(LoopTransportCommand::StreamRead(core))
                    }
                    ReadyItem::StreamTransportWrite(core) => {
                        LoopCommand::Transport(LoopTransportCommand::StreamWrite(core))
                    }
                    #[cfg(unix)]
                    ReadyItem::StartSocketReader(start) => {
                        let SocketReaderStart { fd, core, reader } = *start;
                        LoopCommand::Io(LoopIoCommand::StartSocketReader { fd, core, reader })
                    }
                    ReadyItem::ProcessTransport(core) => {
                        LoopCommand::Transport(LoopTransportCommand::Process(core))
                    }
                    ReadyItem::StartServerAccept(start) => {
                        let ServerAcceptStart {
                            fd,
                            server,
                            listener,
                            task_guard,
                        } = *start;
                        LoopCommand::Io(LoopIoCommand::StartServerAccept {
                            fd,
                            server,
                            listener,
                            task_guard,
                        })
                    }
                    ReadyItem::StopServerAccept(fd) => {
                        LoopCommand::Io(LoopIoCommand::StopServerAccept(fd))
                    }
                    ReadyItem::ServerAccepted(payload) => {
                        let AcceptedConnection { server, stream } = *payload;
                        LoopCommand::Transport(LoopTransportCommand::ServerAccepted {
                            server,
                            stream,
                        })
                    }
                    #[cfg(unix)]
                    ReadyItem::ConnectCompleted(payload) => {
                        let ConnectCompletion {
                            future,
                            fd,
                            wait_errno,
                        } = *payload;
                        LoopCommand::ConnectCompleted {
                            future,
                            fd,
                            wait_errno,
                        }
                    }
                }),
            LoopCommand::ScheduleReadyHandle(handle) => self
                .try_enqueue_local_ready(ReadyItem::HandleCallback(handle))
                .or_else(|item| self.try_enqueue_active_ready(item))
                .map_err(|item| match item {
                    ReadyItem::HandleCallback(handle) => LoopCommand::ScheduleReadyHandle(handle),
                    _ => unreachable!("local handle enqueue preserves item kind"),
                }),
            LoopCommand::Future(LoopFutureCommand::SetResult { future, value }) => {
                self.try_enqueue_local_ready(ReadyItem::FutureSetResult(Box::new(
                    FutureCompletion { future, value },
                )))
                .or_else(|item| self.try_enqueue_active_ready(item))
                .map_err(|item| match item {
                    ReadyItem::FutureSetResult(payload) => {
                        let FutureCompletion { future, value } = *payload;
                        LoopCommand::Future(LoopFutureCommand::SetResult { future, value })
                    }
                    _ => {
                        unreachable!("local future result enqueue preserves item kind")
                    }
                })
            }
            LoopCommand::Future(LoopFutureCommand::SetException { future, value }) => self
                .try_enqueue_local_ready(ReadyItem::FutureSetException(Box::new(
                    FutureCompletion { future, value },
                )))
                .or_else(|item| self.try_enqueue_active_ready(item))
                .map_err(|item| match item {
                    ReadyItem::FutureSetException(payload) => {
                        let FutureCompletion { future, value } = *payload;
                        LoopCommand::Future(LoopFutureCommand::SetException { future, value })
                    }
                    _ => {
                        unreachable!("local future exception enqueue preserves item kind")
                    }
                }),
            LoopCommand::Transport(LoopTransportCommand::StreamRead(core)) => self
                .try_enqueue_local_ready(ReadyItem::StreamTransportRead(core))
                .or_else(|item| self.try_enqueue_active_ready(item))
                .map_err(|item| match item {
                    ReadyItem::StreamTransportRead(core) => {
                        LoopCommand::Transport(LoopTransportCommand::StreamRead(core))
                    }
                    _ => {
                        unreachable!("local stream read enqueue preserves item kind")
                    }
                }),
            LoopCommand::Transport(LoopTransportCommand::StreamWrite(core)) => self
                .try_enqueue_local_ready(ReadyItem::StreamTransportWrite(core))
                .or_else(|item| self.try_enqueue_active_ready(item))
                .map_err(|item| match item {
                    ReadyItem::StreamTransportWrite(core) => {
                        LoopCommand::Transport(LoopTransportCommand::StreamWrite(core))
                    }
                    _ => {
                        unreachable!("local stream write enqueue preserves item kind")
                    }
                }),
            LoopCommand::Transport(LoopTransportCommand::Process(core)) => self
                .try_enqueue_local_ready(ReadyItem::ProcessTransport(core))
                .or_else(|item| self.try_enqueue_active_ready(item))
                .map_err(|item| match item {
                    ReadyItem::ProcessTransport(core) => {
                        LoopCommand::Transport(LoopTransportCommand::Process(core))
                    }
                    _ => {
                        unreachable!("local process enqueue preserves item kind")
                    }
                }),
            LoopCommand::Transport(LoopTransportCommand::ServerAccepted { server, stream }) => {
                self.try_enqueue_local_ready(ReadyItem::ServerAccepted(Box::new(
                    AcceptedConnection { server, stream },
                )))
                .or_else(|item| self.try_enqueue_active_ready(item))
                .map_err(|item| match item {
                    ReadyItem::ServerAccepted(payload) => {
                        let AcceptedConnection { server, stream } = *payload;
                        LoopCommand::Transport(LoopTransportCommand::ServerAccepted {
                            server,
                            stream,
                        })
                    }
                    _ => {
                        unreachable!("local accepted transport enqueue preserves item kind")
                    }
                })
            }
            #[cfg(unix)]
            LoopCommand::ConnectCompleted {
                future,
                fd,
                wait_errno,
            } => self
                .try_enqueue_local_ready(ReadyItem::ConnectCompleted(Box::new(ConnectCompletion {
                    future,
                    fd,
                    wait_errno,
                })))
                .or_else(|item| self.try_enqueue_active_ready(item))
                .map_err(|item| match item {
                    ReadyItem::ConnectCompleted(payload) => {
                        let ConnectCompletion {
                            future,
                            fd,
                            wait_errno,
                        } = *payload;
                        LoopCommand::ConnectCompleted {
                            future,
                            fd,
                            wait_errno,
                        }
                    }
                    _ => unreachable!("local connect completion enqueue preserves item kind"),
                }),
            #[cfg(unix)]
            LoopCommand::LoopWork(work) => self
                .try_enqueue_local_ready(ReadyItem::LoopWork(work))
                .or_else(|item| self.try_enqueue_active_ready(item))
                .map_err(|item| match item {
                    ReadyItem::LoopWork(work) => LoopCommand::LoopWork(work),
                    _ => unreachable!("local loop work enqueue preserves item kind"),
                }),
            LoopCommand::RequestStop => self
                .try_enqueue_local_ready(ReadyItem::Stop)
                .or_else(|item| self.try_enqueue_active_ready(item))
                .map_err(|_| LoopCommand::RequestStop),
            other => Err(other),
        }
    }

    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    #[inline]
    fn try_enqueue_local_ready(&self, item: ReadyItem) -> Result<(), ReadyItem> {
        ACTIVE_LOOP_TLS.with(|tls| {
            if !std::ptr::eq(tls.core.get(), self) {
                return Err(item);
            }

            let ready = tls.ready_queue.get();
            if ready.is_null() {
                return Err(item);
            }

            // SAFETY: `ready` points to run_forever's heap-allocated queue on
            // this thread, stable even across greenlet stack switches. Neither
            // callback invocation nor runtime polling holds a mutable reference
            // to it across this call. TLS is cleared before the allocation
            // drops.
            unsafe { (*ready).push_back(item) };
            self.note_local_enqueues(1);
            if !tls.drain_active.get() {
                // I/O futures are polled with Python detached, but still on
                // this thread. Wake the park future without locking the
                // cross-thread pending queue for each transport event.
                self.wake.signal();
            }
            Ok(())
        })
    }

    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    #[inline]
    fn try_enqueue_active_ready(&self, item: ReadyItem) -> Result<(), ReadyItem> {
        let active_dispatch = self
            .active_ready_dispatch
            .lock()
            .expect("poisoned active ready dispatch");
        let Some(dispatch) = active_dispatch.as_ref() else {
            return Err(item);
        };
        if !dispatch.accepting_ready {
            return Err(item);
        }

        let mut pending = dispatch
            .pending_ready
            .lock()
            .expect("poisoned pending ready queue");
        // Read under the queue lock so marks never decrease along the queue.
        pending.push(item, self.local_enqueue_mark());
        drop(pending);
        self.wake.signal();
        Ok(())
    }

    /// Enables direct producers only after the dispatcher has forwarded work
    /// left over from the previous run. Those items are no longer counted in
    /// `channel_handles`, but must still precede newly scheduled handles.
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub(crate) fn activate_ready_dispatch(&self, pending_ready: &Arc<Mutex<PendingReady>>) {
        let mut active_dispatch = self
            .active_ready_dispatch
            .lock()
            .expect("poisoned active ready dispatch");
        // The loop may already have stopped on local work while EnterRun was
        // being processed. Never republish a queue it has retired.
        if let Some(dispatch) = active_dispatch.as_mut()
            && Arc::ptr_eq(&dispatch.pending_ready, pending_ready)
        {
            dispatch.accepting_ready = true;
        }
    }

    /// Counts items the loop thread queued for itself.
    #[inline]
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    fn note_local_enqueues(&self, count: usize) {
        // Single writer (the loop thread): a plain load/store pair, no
        // read-modify-write. Readers that are ordered after an enqueue by
        // other synchronization (a thread start, a lock, a queue) see it by
        // coherence, so relaxed accesses suffice.
        let enqueues = self.local_enqueues.load(Ordering::Relaxed);
        self.local_enqueues
            .store(enqueues + count as u64, Ordering::Relaxed);
    }

    /// Mark for an item queued off the loop thread now: it follows every
    /// loop-thread enqueue counted so far. Call with the pending queue locked.
    #[inline]
    #[cfg_attr(feature = "profile", hotpath::measure(impl_type = "LoopCore"))]
    pub(crate) fn local_enqueue_mark(&self) -> u64 {
        self.local_enqueues.load(Ordering::Relaxed)
    }
}

/// Starts the next ready generation in scheduling order.
///
/// `local` holds the loop thread's own enqueues, numbered from `local_taken`;
/// an item in `pending` stamped with mark `m` was queued off-thread after the
/// first `m` loop-thread enqueues, so it goes behind the local items numbered
/// below `m` and ahead of the rest. Each queue keeps its own order. Taking the
/// off-thread queue wholesale ahead of the local one instead let a later
/// `call_soon_threadsafe` overtake an earlier `call_soon` whenever both waited
/// for the same generation.
#[cfg_attr(feature = "profile", hotpath::measure)]
fn merge_ready_generation<T>(
    batch: &mut VecDeque<T>,
    local: &mut VecDeque<T>,
    local_taken: &mut u64,
    pending: &mut PendingReady<T>,
) {
    debug_assert!(batch.is_empty(), "a generation starts from an empty batch");
    let PendingReady { items, marks } = pending;
    if items.is_empty() {
        *local_taken += local.len() as u64;
        std::mem::swap(batch, local);
        marks.clear();
        return;
    }
    if local.is_empty() {
        std::mem::swap(batch, items);
        marks.clear();
        return;
    }
    batch.reserve(items.len() + local.len());
    for (index, &(start, mark)) in marks.iter().enumerate() {
        // Earlier segments were drained from the front: the last one is
        // whatever remains.
        let len = marks
            .get(index + 1)
            .map_or(items.len(), |next| next.0 - start);
        let due = usize::try_from(mark.saturating_sub(*local_taken))
            .unwrap_or(usize::MAX)
            .min(local.len());
        batch.extend(local.drain(..due));
        *local_taken += due as u64;
        batch.extend(items.drain(..len));
    }
    marks.clear();
    *local_taken += local.len() as u64;
    batch.append(local);
}

#[cfg(test)]
mod wake_tests {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    use futures::task::{ArcWake, noop_waker, waker};

    use super::*;

    #[test]
    fn direct_ready_dispatch_waits_for_previous_run_backlog() {
        let core = LoopCore::new();
        let pending_ready = Arc::new(Mutex::new(PendingReady::default()));
        *core.active_ready_dispatch.lock().unwrap() = Some(ActiveReadyDispatch {
            pending_ready: Arc::clone(&pending_ready),
            accepting_ready: false,
        });

        // `run_forever` has published its queue, but EnterRun has not yet
        // forwarded the previous run's unexecuted callbacks. New producers
        // must stay on the command channel during that interval.
        assert!(core.try_enqueue_active_ready(ReadyItem::Stop).is_err());
        assert!(pending_ready.lock().unwrap().items.is_empty());
        pending_ready.lock().unwrap().push(ReadyItem::Stop, 0);
        core.activate_ready_dispatch(&pending_ready);
        assert!(core.try_enqueue_active_ready(ReadyItem::Stop).is_ok());
        assert_eq!(pending_ready.lock().unwrap().items.len(), 2);

        // A delayed EnterRun must not resurrect a queue the loop has retired.
        core.active_ready_dispatch.lock().unwrap().take();
        core.activate_ready_dispatch(&pending_ready);
        assert!(core.try_enqueue_active_ready(ReadyItem::Stop).is_err());

        let next_pending = Arc::new(Mutex::new(PendingReady::default()));
        *core.active_ready_dispatch.lock().unwrap() = Some(ActiveReadyDispatch {
            pending_ready: Arc::clone(&next_pending),
            accepting_ready: false,
        });
        core.activate_ready_dispatch(&pending_ready);
        assert!(core.try_enqueue_active_ready(ReadyItem::Stop).is_err());
        core.activate_ready_dispatch(&next_pending);
        assert!(core.try_enqueue_active_ready(ReadyItem::Stop).is_ok());
        core.active_ready_dispatch.lock().unwrap().take();
        core.close().unwrap();
    }

    #[test]
    fn timer_timestamp_matches_the_heap_deadline() {
        crate::initialize_python_for_tests();
        Python::attach(|py| {
            let core = LoopCore::new();
            let (ready, when) = core
                .schedule_timer(
                    py,
                    Duration::from_secs(3600),
                    py.None(),
                    PyTuple::empty(py).unbind(),
                    None,
                )
                .expect("schedule timer");
            {
                let timers = core.pending_timers.lock().expect("pending timers");
                let entry = timers.peek().expect("scheduled timer");
                assert_eq!(entry.seq, ready.id());
                assert_eq!(when, entry.when.duration_since(core.start).as_secs_f64());
            }
            core.close().expect("close loop");
        });
    }

    #[test]
    fn public_rust_timer_api_keeps_shared_ready_callback_and_handle_contract() {
        crate::initialize_python_for_tests();
        Python::attach(|py| {
            let core = LoopCore::new();
            let callback = py
                .eval(pyo3::ffi::c_str!("lambda: 42"), None, None)
                .expect("callable")
                .unbind();
            let (ready, when): (Arc<ReadyCallback>, f64) = core
                .schedule_timer(
                    py,
                    Duration::ZERO,
                    callback,
                    PyTuple::empty(py).unbind(),
                    None,
                )
                .expect("shared Rust timer");
            let handle = Py::new(
                py,
                super::super::callbacks::PyTimerHandle::new(ready.id(), when, &ready),
            )
            .expect("public Rust handle constructor");
            assert_eq!(
                ready
                    .invoke(py)
                    .expect("invoke shared payload")
                    .extract::<i32>(py)
                    .expect("result"),
                42
            );
            handle
                .bind(py)
                .call_method0("cancel")
                .expect("cancel shared timer");
            assert!(ready.cancelled());
            let mut local = LocalTimers::new(&core);
            let mut batch = VecDeque::new();
            local.collect(&mut batch);
            let ReadyItem::TimerCallback(timer) = batch.pop_front().expect("timer") else {
                panic!("expected timer callback");
            };
            assert!(timer.cancelled());
            assert!(timer.take_ready().is_none());
            let shared = timer.shared_ready().expect("legacy shared ownership");
            assert!(std::ptr::eq(shared, ready.as_ref()));
            assert!(
                core.execute_ready(py, None, shared)
                    .expect("skip cancelled")
                    .is_none()
            );
            assert_eq!(core.cancelled_timers.load(Ordering::Relaxed), 0);
            drop(local);
            core.close().expect("close loop");
        });
    }

    #[test]
    fn cancelled_timer_burst_is_compacted_behind_an_earlier_live_timer() {
        crate::initialize_python_for_tests();
        Python::attach(|py| {
            let core = LoopCore::new();
            core.schedule_timer(
                py,
                Duration::from_secs(1800),
                py.None(),
                PyTuple::empty(py).unbind(),
                None,
            )
            .expect("sentinel");
            for _ in 0..256 {
                let (callback, _) = core
                    .schedule_cancellable_timer(
                        py,
                        Duration::from_secs(3600),
                        py.None(),
                        PyTuple::empty(py).unbind(),
                        None,
                    )
                    .expect("timer");
                callback.cancel();
                callback.cancel();
            }
            let mut local = LocalTimers::new(&core);
            let mut ready = VecDeque::new();
            local.collect(&mut ready);
            let mut remaining = BinaryHeap::new();
            local.heap.drain_into(&mut remaining);
            assert_eq!(
                remaining.len(),
                1,
                "cancelled shells retained behind sentinel"
            );
            drop(local);
            drop(remaining);
            drop(ready);
            core.close().expect("close loop");
        });
    }

    struct WakeCounter(AtomicUsize);

    impl ArcWake for WakeCounter {
        fn wake_by_ref(arc_self: &Arc<Self>) {
            arc_self.0.fetch_add(1, AtomicOrdering::SeqCst);
        }
    }

    #[test]
    fn loop_wake_coalesces_signals_until_pending_is_cleared() {
        let wake = Arc::new(LoopWake::new());
        let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let task_waker = waker(Arc::clone(&counter));
        wake.ready_waker.register(&task_waker);

        wake.signal();
        wake.signal();
        assert!(wake.ready_pending.load(Ordering::Acquire));
        assert_eq!(counter.0.load(AtomicOrdering::SeqCst), 1);

        wake.ready_pending.store(false, Ordering::Release);
        wake.ready_waker.register(&task_waker);
        wake.signal();
        assert_eq!(counter.0.load(AtomicOrdering::SeqCst), 2);
    }

    #[test]
    fn wait_for_wake_observes_a_signal_that_arrived_before_polling() {
        let wake = Arc::new(LoopWake::new());
        wake.signal();
        let mut wait = std::pin::pin!(WaitForWake::new(&wake));
        let task_waker = noop_waker();
        let mut context = Context::from_waker(&task_waker);

        assert_eq!(wait.as_mut().poll(&mut context), Poll::Ready(()));
    }

    #[test]
    fn registered_waiter_is_woken_by_a_cross_thread_signal() {
        let wake = Arc::new(LoopWake::new());
        let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
        wake.ready_waker.register(&waker(Arc::clone(&counter)));

        let producer_wake = Arc::clone(&wake);
        std::thread::spawn(move || producer_wake.signal())
            .join()
            .expect("signal producer");

        assert!(wake.ready_pending.load(Ordering::Acquire));
        assert_eq!(counter.0.load(AtomicOrdering::SeqCst), 1);
    }

    #[test]
    fn wait_for_wake_completes_when_its_timer_expires() {
        let runtime = crate::vibeio::RuntimeBuilder::new()
            .enable_timer(true)
            .build()
            .expect("timer-enabled runtime");
        let wake = Arc::new(LoopWake::new());
        let started = Instant::now();

        assert!(
            runtime
                .block_on_until(
                    WaitForWake::new(&wake),
                    Instant::now() + Duration::from_millis(2)
                )
                .is_none()
        );

        assert!(!wake.ready_pending.load(Ordering::Acquire));
        assert!(started.elapsed() >= Duration::from_millis(1));
    }

    #[test]
    fn command_channel_accepts_concurrent_producers_and_disconnects_cleanly() {
        const PRODUCERS: usize = 8;
        const COMMANDS_PER_PRODUCER: usize = 128;

        let core = LoopCore::new();
        let producers = (0..PRODUCERS)
            .map(|_| {
                let core = Arc::clone(&core);
                std::thread::spawn(move || {
                    for _ in 0..COMMANDS_PER_PRODUCER {
                        core.send_command(LoopCommand::RequestStop)
                            .expect("dispatcher should accept concurrent commands");
                    }
                })
            })
            .collect::<Vec<_>>();

        for producer in producers {
            producer.join().expect("command producer");
        }

        core.send_command(LoopCommand::Close)
            .expect("dispatcher close command");
        core.runtime_thread
            .lock()
            .expect("runtime thread mutex")
            .take()
            .expect("runtime thread")
            .join()
            .expect("runtime thread join");

        assert!(matches!(
            core.send_command(LoopCommand::RequestStop),
            Err(LoopCoreError::ChannelClosed)
        ));
    }
}

#[cfg(test)]
mod generation_order_tests {
    use super::*;

    fn merged(
        local: &[u32],
        local_taken: u64,
        pending: &[(u32, u64)],
    ) -> (Vec<u32>, u64, PendingReady<u32>) {
        let mut queue = PendingReady::default();
        for &(item, mark) in pending {
            queue.push(item, mark);
        }
        let mut local = local.iter().copied().collect::<VecDeque<_>>();
        let mut taken = local_taken;
        let mut batch = VecDeque::new();
        merge_ready_generation(&mut batch, &mut local, &mut taken, &mut queue);
        assert!(local.is_empty());
        (batch.into_iter().collect(), taken, queue)
    }

    #[test]
    fn off_thread_items_follow_the_local_items_queued_before_them() {
        // Local items 10, 11, 12 are enqueues #5, #6, #7.
        let (order, taken, rest) = merged(&[10, 11, 12], 5, &[(1, 5), (2, 6), (3, 6), (4, 8)]);
        assert_eq!(order, [1, 10, 2, 3, 11, 12, 4]);
        assert_eq!(taken, 8);
        assert!(rest.items.is_empty() && rest.marks.is_empty());
    }

    #[test]
    fn stale_marks_and_single_sources_keep_queue_order() {
        assert_eq!(merged(&[10, 11], 7, &[(1, 3), (2, 7)]).0, [1, 2, 10, 11]);
        assert_eq!(merged(&[10, 11], 7, &[]).0, [10, 11]);
        assert_eq!(merged(&[10, 11], 7, &[]).1, 9);
        assert_eq!(merged(&[], 7, &[(1, 9), (2, 9)]).0, [1, 2]);
        assert_eq!(merged(&[], 7, &[(1, 9)]).1, 7);
    }

    #[test]
    fn pending_marks_are_stored_once_per_change() {
        let mut queue = PendingReady::default();
        queue.push(1_u32, 4);
        queue.extend([2, 3], 4);
        queue.extend([], 9);
        queue.extend([4, 5], 6);
        queue.push(6, 6);
        assert_eq!(queue.marks, [(0, 4), (3, 6)]);
        assert_eq!(queue.take_items(), [1, 2, 3, 4, 5, 6]);
        assert!(queue.marks.is_empty());
    }
}
