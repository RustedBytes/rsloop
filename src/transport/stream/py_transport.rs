//! The `StreamTransport` object Python holds.
//!
//! `PyStreamTransport` is a thin handle over `StreamTransportCore`; this module
//! carries the asyncio `Transport` surface (`write`, `writelines`, `close`,
//! `abort`, the `get_extra_info` accessors) plus `write_data`, the shared entry
//! point that accepts any buffer Python hands us.

use std::net::Shutdown;

use pyo3::{
    exceptions::PyRuntimeError,
    prelude::*,
    types::{PyBytes, PyString},
};

#[cfg(unix)]
use super::io_targets::shutdown_unix_stream;
use super::{
    PyStreamTransport, WriterCommand,
    io_targets::{TaskedDirectWriter, shutdown_tcp_stream},
    stop_socket_reader_nowait,
};

/// The initialized prefix owns its Python references; unused slots require no
/// INCREF/DECREF and allocation is reserved for arbitrary longer iterables.
struct InlineWriteSegments<'py> {
    items: [std::mem::MaybeUninit<Bound<'py, PyBytes>>; 16],
    len: usize,
}
impl<'py> InlineWriteSegments<'py> {
    fn new() -> Self {
        Self {
            items: std::array::from_fn(|_| std::mem::MaybeUninit::uninit()),
            len: 0,
        }
    }
    fn push(&mut self, value: Bound<'py, PyBytes>) {
        self.items[self.len].write(value);
        self.len += 1;
    }
    fn as_slice(&self) -> &[Bound<'py, PyBytes>] {
        // SAFETY: push initializes each prefix element before increasing len;
        // MaybeUninit<T> has T's layout, and this immutable borrow retains it.
        unsafe { std::slice::from_raw_parts(self.items.as_ptr().cast(), self.len) }
    }
}
impl Drop for InlineWriteSegments<'_> {
    fn drop(&mut self) {
        for item in &mut self.items[..self.len] {
            // SAFETY: exactly the initialized prefix contains owned values.
            unsafe {
                item.assume_init_drop();
            }
        }
    }
}

impl PyStreamTransport {
    pub(crate) fn write_data(&self, py: Python<'_>, data: &Bound<'_, PyAny>) -> PyResult<()> {
        let (closing, writable, backpressure_active) = self.core.write_status();
        if closing {
            return Ok(());
        }
        if !writable {
            return Err(PyRuntimeError::new_err("transport is not writable"));
        }

        let converted = if self.core.has_text_encoding
            && let Some(encoding) = self.core.get_extra(py, "text_encoding")
        {
            if data.is_instance_of::<PyString>() {
                let errors = self
                    .core
                    .get_extra(py, "text_errors")
                    .unwrap_or_else(|| PyString::new(py, "strict").unbind().into_any());
                data.call_method1("encode", (encoding, errors))?
            } else {
                py.import("builtins")?.getattr("bytes")?.call1((data,))?
            }
        } else if let Ok(bytes) = data.cast::<PyBytes>() {
            self.core
                .try_write_bytes_with_status(bytes, backpressure_active)
                .map_err(|err| PyRuntimeError::new_err(err.to_string()))?;
            return Ok(());
        } else {
            py.import("builtins")?.getattr("bytes")?.call1((data,))?
        };
        let bytes = converted.cast::<PyBytes>()?;
        self.core
            .try_write_bytes(bytes)
            .map_err(|err| PyRuntimeError::new_err(err.to_string()))?;
        Ok(())
    }
}

#[pymethods]
impl PyStreamTransport {
    fn write(&self, py: Python<'_>, data: &Bound<'_, PyAny>) -> PyResult<()> {
        self.write_data(py, data)
    }

    pub(super) fn writelines(&self, py: Python<'_>, seq: &Bound<'_, PyAny>) -> PyResult<()> {
        if self.core.has_text_encoding {
            for item in seq.try_iter()? {
                self.write_data(py, &item?)?;
            }
            return Ok(());
        }
        let (closing, writable, _) = self.core.write_status();
        if closing {
            return Ok(());
        }
        if !writable {
            return Err(PyRuntimeError::new_err("transport is not writable"));
        }

        // Validate and snapshot the entire iterable before sending anything.
        // Keep immutable segments separate for scatter/gather socket writes.
        let mut bytes_type = None;
        // Keep metadata for the bounded scatter/gather batch on the stack.
        // Larger arbitrary iterables retain the heap-backed fallback.
        let mut inline = InlineWriteSegments::new();
        let mut overflow: Option<Vec<Bound<'_, PyBytes>>> = None;
        let mut len = 0_usize;
        for item in seq.try_iter()? {
            let item = item?;
            let bytes = if let Ok(bytes) = item.cast::<PyBytes>() {
                bytes.clone()
            } else {
                let converter = match &bytes_type {
                    Some(converter) => converter,
                    None => bytes_type.insert(py.import("builtins")?.getattr("bytes")?),
                };
                converter.call1((item,))?.cast_into::<PyBytes>()?
            };
            len = len.checked_add(bytes.as_bytes().len()).ok_or_else(|| {
                pyo3::exceptions::PyOverflowError::new_err("writelines is too large")
            })?;
            if !bytes.as_bytes().is_empty() {
                if let Some(segments) = overflow.as_mut() {
                    segments.push(bytes);
                } else if inline.len < inline.items.len() {
                    inline.push(bytes);
                } else {
                    let mut segments = Vec::with_capacity(inline.items.len() * 2);
                    segments.extend(inline.as_slice().iter().cloned());
                    segments.push(bytes);
                    overflow = Some(segments);
                }
            }
        }
        let segments = overflow.as_deref().unwrap_or(inline.as_slice());
        self.core
            .try_write_segments(segments, len)
            .map_err(|err| PyRuntimeError::new_err(err.to_string()))?;
        Ok(())
    }

    fn close(&self) -> PyResult<()> {
        self.core.flush_pending_direct_write();
        #[cfg(windows)]
        self.core.queue_pending_direct_write();
        self.core.set_closing();
        if let Some(fd) = self.core.runtime_socket_fd() {
            let _ = stop_socket_reader_nowait(&self.core, fd);
        }
        if self.core.direct_writer.is_none() {
            let _ = self.core.writer_tx.send(WriterCommand::Close);
            return Ok(());
        }
        if self.core.writer_is_still_lazy() {
            if let Some(writer) = &self.core.direct_writer {
                let writer = writer.lock().expect("poisoned direct tasked writer");
                if let Some(writer) = writer.as_ref() {
                    // `close()` is graceful: stop producing bytes, then let
                    // the kernel deliver everything already accepted into its
                    // send buffer. `shutdown(Both)` can discard that tail on
                    // some platforms and is reserved for `abort()`.
                    let _ = writer.shutdown_write();
                }
            }
            let _ = self.core.writer_tx.send(WriterCommand::Stop);
            let _ = self.core.connection_lost(None);
            return Ok(());
        }

        let _ = self.core.writer_tx.send(WriterCommand::Close);
        Ok(())
    }

    fn abort(&self) -> PyResult<()> {
        self.core.discard_pending_direct_write();
        self.core.set_closing();
        if let Some(fd) = self.core.runtime_socket_fd() {
            let _ = stop_socket_reader_nowait(&self.core, fd);
        }
        if self.core.direct_writer.is_none() {
            let _ = self.core.writer_tx.send(WriterCommand::Abort);
            return Ok(());
        }
        if let Some(writer) = &self.core.direct_writer {
            let writer = writer.lock().expect("poisoned direct tasked writer");
            if let Some(writer) = writer.as_ref() {
                let _ = writer.shutdown_close();
            }
        }
        let _ = self.core.writer_tx.send(WriterCommand::Abort);
        let _ = self.core.connection_lost(None);
        Ok(())
    }

    fn is_closing(&self) -> bool {
        self.core.is_closing()
    }

    fn can_write_eof(&self) -> bool {
        self.core.can_write_eof()
    }

    fn write_eof(&self) -> PyResult<()> {
        if !self.core.can_write_eof() {
            return Err(PyRuntimeError::new_err(
                "transport does not support write_eof",
            ));
        }
        self.core.flush_pending_direct_write();
        #[cfg(windows)]
        self.core.queue_pending_direct_write();
        self.core.mark_write_eof();
        if self.core.direct_writer.is_some() && self.core.writer_is_still_lazy() {
            if let Some(writer) = &self.core.direct_writer {
                let writer = writer.lock().expect("poisoned direct tasked writer");
                match writer.as_ref() {
                    Some(TaskedDirectWriter::Tcp(stream)) => {
                        let _ = shutdown_tcp_stream(stream, Shutdown::Write);
                    }
                    #[cfg(unix)]
                    Some(TaskedDirectWriter::Unix(stream)) => {
                        let _ = shutdown_unix_stream(stream, Shutdown::Write);
                    }
                    None => {}
                }
            }
            if self.core.close_on_write_eof() {
                let _ = self.core.connection_lost(None);
            }
            return Ok(());
        }
        let _ = self.core.writer_tx.send(WriterCommand::WriteEof);
        Ok(())
    }

    #[pyo3(signature=(name, default=None))]
    fn get_extra_info(&self, py: Python<'_>, name: &str, default: Option<Py<PyAny>>) -> Py<PyAny> {
        self.core
            .get_extra(py, name)
            .unwrap_or_else(|| default.unwrap_or_else(|| py.None()))
    }

    fn get_protocol(&self, py: Python<'_>) -> Py<PyAny> {
        self.core.get_protocol(py)
    }

    fn set_protocol(&self, py: Python<'_>, protocol: Py<PyAny>) {
        self.core
            .set_protocol(py, protocol)
            .expect("failed to update transport protocol");
    }

    fn pause_reading(&self) {
        self.core.pause_reading();
    }

    fn resume_reading(&self) {
        self.core.resume_reading();
    }

    fn is_reading(&self) -> bool {
        self.core.is_reading()
    }

    fn get_write_buffer_size(&self) -> usize {
        self.core.get_write_buffer_size()
    }

    fn get_write_buffer_limits(&self) -> (usize, usize) {
        self.core.get_write_buffer_limits()
    }

    #[pyo3(signature=(high=None, low=None))]
    fn set_write_buffer_limits(&self, high: Option<usize>, low: Option<usize>) -> PyResult<()> {
        self.core.set_write_buffer_limits(high, low)
    }

    fn __repr__(&self) -> String {
        format!("<StreamTransport closing={}>", self.is_closing())
    }
}
