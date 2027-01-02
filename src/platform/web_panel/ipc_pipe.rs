//! Win32 one-way anonymous pipe helpers with bounded 64 KiB line framing.

use crate::core::web_panel::{IpcFrameError, WEB_PANEL_IPC_MAX_FRAME_BYTES};
use std::ffi::c_void;
use windows::Win32::Foundation::{
    CloseHandle, SetHandleInformation, ERROR_BROKEN_PIPE, HANDLE, HANDLE_FLAG_INHERIT,
};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows::Win32::System::Pipes::CreatePipe;

/// Owned Win32 `HANDLE` wrapper that is `Send` and closes the handle exactly once on `Drop`.
#[derive(Debug)]
pub struct OwnedHandle(HANDLE);

// SAFETY: Win32 kernel pipe/process/job handles are process-global objects safe to
// transfer across threads as long as ownership is unique.
unsafe impl Send for OwnedHandle {}

impl OwnedHandle {
    pub fn new(handle: HANDLE) -> Self {
        Self(handle)
    }

    pub fn raw(&self) -> HANDLE {
        self.0
    }

    pub fn as_usize(&self) -> usize {
        self.0 .0 as usize
    }

    /// Reconstruct from a numeric handle value inherited by a child process.
    pub fn from_inherited_raw(raw: usize) -> Option<Self> {
        if raw == 0 {
            return None;
        }
        Some(Self(HANDLE(raw as *mut c_void)))
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0 .0.is_null() {
            // SAFETY: `self.0` is exclusively owned by this `OwnedHandle` and closed once.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// Create a one-way anonymous pipe where ONLY the requested end (`inherit_read` or
/// `inherit_write`) is marked inheritable for `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`.
pub fn create_one_way_pipe(
    inherit_read: bool,
    inherit_write: bool,
) -> Result<(OwnedHandle, OwnedHandle), String> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: true.into(),
    };
    let mut read_h = HANDLE::default();
    let mut write_h = HANDLE::default();
    // SAFETY: `sa`, `read_h`, and `write_h` are valid stack locals.
    unsafe {
        CreatePipe(&mut read_h, &mut write_h, Some(&sa), 64 * 1024)
            .map_err(|e| format!("CreatePipe failed: {e}"))?;
    }
    let read_owned = OwnedHandle::new(read_h);
    let write_owned = OwnedHandle::new(write_h);

    if !inherit_read {
        // SAFETY: `read_owned.raw()` is a valid pipe handle.
        unsafe {
            SetHandleInformation(read_owned.raw(), HANDLE_FLAG_INHERIT.0, Default::default())
                .map_err(|e| format!("SetHandleInformation(read) failed: {e}"))?;
        }
    }
    if !inherit_write {
        // SAFETY: `write_owned.raw()` is a valid pipe handle.
        unsafe {
            SetHandleInformation(write_owned.raw(), HANDLE_FLAG_INHERIT.0, Default::default())
                .map_err(|e| format!("SetHandleInformation(write) failed: {e}"))?;
        }
    }
    Ok((read_owned, write_owned))
}

/// Write all bytes to a Win32 pipe handle synchronously (called on a dedicated writer thread).
pub fn write_all_pipe(handle: HANDLE, mut data: &[u8]) -> Result<(), String> {
    while !data.is_empty() {
        let mut written = 0u32;
        // SAFETY: `data` is a valid slice; `written` is a local out-parameter.
        unsafe {
            WriteFile(handle, Some(data), Some(&mut written), None)
                .map_err(|e| format!("WriteFile failed: {e}"))?;
        }
        if written == 0 {
            return Err("WriteFile wrote 0 bytes (pipe closed)".to_string());
        }
        data = &data[written as usize..];
    }
    Ok(())
}

/// Buffered line reader over a Win32 anonymous pipe that enforces the strict 64 KiB
/// frame limit without unbounded allocation.
pub struct BoundedPipeLineReader {
    handle: OwnedHandle,
    buf: Vec<u8>,
    scratch: [u8; 4096],
}

impl BoundedPipeLineReader {
    pub fn new(handle: OwnedHandle) -> Self {
        Self {
            handle,
            buf: Vec::with_capacity(4096),
            scratch: [0u8; 4096],
        }
    }

    /// Read the next `\n`-terminated frame (bounded by `WEB_PANEL_IPC_MAX_FRAME_BYTES`).
    /// If a line exceeds `WEB_PANEL_IPC_MAX_FRAME_BYTES`, drains remaining bytes through the
    /// terminating `\n` (or EOF) so subsequent frames remain synchronized, then returns
    /// `Err(IpcFrameError::FrameTooLarge { .. })`.
    /// Returns `Ok(None)` cleanly on pipe EOF / `ERROR_BROKEN_PIPE`.
    pub fn read_line(&mut self) -> Result<Option<Vec<u8>>, IpcFrameError> {
        loop {
            if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=pos).collect();
                if line.len() > WEB_PANEL_IPC_MAX_FRAME_BYTES {
                    return Err(IpcFrameError::FrameTooLarge {
                        len: line.len(),
                        max: WEB_PANEL_IPC_MAX_FRAME_BYTES,
                    });
                }
                return Ok(Some(line));
            }
            if self.buf.len() >= WEB_PANEL_IPC_MAX_FRAME_BYTES {
                // Drain remaining bytes of this oversized line until `\n` or EOF so
                // the pipe stays synchronized for subsequent valid frames.
                let mut total_len = self.buf.len();
                self.buf.clear();
                loop {
                    let mut read_bytes = 0u32;
                    // SAFETY: `self.scratch` is a valid mutable buffer and `self.handle` is owned.
                    let res = unsafe {
                        ReadFile(
                            self.handle.raw(),
                            Some(&mut self.scratch),
                            Some(&mut read_bytes),
                            None,
                        )
                    };
                    match res {
                        Ok(()) => {
                            if read_bytes == 0 {
                                break;
                            }
                            let chunk = &self.scratch[..read_bytes as usize];
                            if let Some(nl) = chunk.iter().position(|&b| b == b'\n') {
                                total_len = total_len.saturating_add(nl + 1);
                                // Preserve any bytes belonging to the next frame after `\n`.
                                self.buf.extend_from_slice(&chunk[nl + 1..]);
                                break;
                            }
                            total_len = total_len.saturating_add(chunk.len());
                        }
                        Err(_) => {
                            // EOF / broken pipe while draining; report FrameTooLarge for this
                            // frame and let the next `read_line()` observe EOF.
                            break;
                        }
                    }
                }
                return Err(IpcFrameError::FrameTooLarge {
                    len: total_len,
                    max: WEB_PANEL_IPC_MAX_FRAME_BYTES,
                });
            }

            let mut read_bytes = 0u32;
            // SAFETY: `self.scratch` is a valid mutable stack/struct buffer and `self.handle` is owned.
            let res = unsafe {
                ReadFile(
                    self.handle.raw(),
                    Some(&mut self.scratch),
                    Some(&mut read_bytes),
                    None,
                )
            };
            match res {
                Ok(()) => {
                    if read_bytes == 0 {
                        if self.buf.is_empty() {
                            return Ok(None);
                        }
                        let tail = std::mem::take(&mut self.buf);
                        return Ok(Some(tail));
                    }
                    self.buf
                        .extend_from_slice(&self.scratch[..read_bytes as usize]);
                }
                Err(e) => {
                    if e.code() == ERROR_BROKEN_PIPE.to_hresult() {
                        return Ok(None);
                    }
                    return Err(IpcFrameError::InvalidJson(format!("ReadFile failed: {e}")));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_pipe_reader_drains_oversized_frame_and_reads_next_valid_line() {
        let (read_h, write_h) = create_one_way_pipe(false, false).expect("create_one_way_pipe");
        let writer = std::thread::spawn(move || {
            let mut oversized = vec![b'x'; WEB_PANEL_IPC_MAX_FRAME_BYTES + 8192];
            oversized.push(b'\n');
            write_all_pipe(write_h.raw(), &oversized).expect("write oversized frame");
            let valid = b"{\"v\":1,\"type\":\"HostReady\",\"pid\":42,\"runtime_version\":null,\"comctl_v6\":true}\n";
            write_all_pipe(write_h.raw(), valid).expect("write valid frame");
            drop(write_h);
        });

        let mut reader = BoundedPipeLineReader::new(read_h);
        match reader.read_line() {
            Err(IpcFrameError::FrameTooLarge { len, max }) => {
                assert_eq!(max, WEB_PANEL_IPC_MAX_FRAME_BYTES);
                assert_eq!(len, WEB_PANEL_IPC_MAX_FRAME_BYTES + 8193);
            }
            other => panic!("expected FrameTooLarge for oversized frame, got {other:?}"),
        }

        let next = reader
            .read_line()
            .expect("read_line after oversized frame must succeed")
            .expect("must receive following valid JSON line");
        assert_eq!(
            next,
            b"{\"v\":1,\"type\":\"HostReady\",\"pid\":42,\"runtime_version\":null,\"comctl_v6\":true}\n"
        );
        assert_eq!(
            reader.read_line().expect("clean EOF"),
            None,
            "pipe EOF must return Ok(None)"
        );
        writer.join().expect("writer thread");
    }
}
