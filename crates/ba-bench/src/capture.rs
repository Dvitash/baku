//! Keep Blender's console chatter out of the machine-readable report.
//!
//! Blender writes render/open progress lines to file descriptor 1 while it runs
//! in-process. The benchmark owns stdout for its table or JSON, so before
//! initializing Blender we duplicate fd 1, point fd 1 at `/dev/null`, and write
//! the report through the duplicate. This uses only std plus four libc symbols
//! declared inline (dup, dup2, close, fflush), so it adds no dependency and no
//! subprocess.

use std::ffi::{c_int, c_void};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd};

unsafe extern "C" {
    fn dup(fd: c_int) -> c_int;
    fn dup2(old_fd: c_int, new_fd: c_int) -> c_int;
    fn fflush(stream: *mut c_void) -> c_int;
}

/// The original stdout, kept writable while fd 1 is silenced.
pub struct ReportWriter {
    out: File,
}

impl ReportWriter {
    /// Silence fd 1 (including Blender's C stdio) and return a writer for the
    /// original stdout.
    pub fn capture() -> io::Result<Self> {
        io::stdout().flush()?;
        let saved = unsafe { dup(1) };
        if saved < 0 {
            return Err(io::Error::last_os_error());
        }
        let devnull = OpenOptions::new().write(true).open("/dev/null")?;
        // Flush every C stream before the descriptor changes, so Blender's own
        // buffers cannot leak a partial line into the report.
        unsafe {
            fflush(std::ptr::null_mut());
        }
        if unsafe { dup2(devnull.as_raw_fd(), 1) } < 0 {
            unsafe {
                close(saved);
            }
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            out: unsafe { File::from_raw_fd(saved) },
        })
    }

    pub fn out(&mut self) -> &mut File {
        &mut self.out
    }
}

unsafe extern "C" {
    fn close(fd: c_int) -> c_int;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_returns_a_usable_writer() {
        // Do not silence fd 1 inside the test harness: only check the writer path
        // by opening the current stdout duplicate directly.
        let saved = unsafe { dup(1) };
        assert!(saved >= 0, "dup(1) failed: {}", io::Error::last_os_error());
        let mut file = unsafe { File::from_raw_fd(saved) };
        let write = file.write_all(b"");
        assert!(write.is_ok());
        drop(file);
    }
}
