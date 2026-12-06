//! Console capture for render commands.
//!
//! Blender reports GPU allocation failures and EEVEE render errors only on the console: the
//! Vulkan backend logs failed buffer allocations with CLOG on stderr, and EEVEE prints its info
//! text ("Error: Could not allocate shadow atlas. Most likely out of GPU memory.", "Error: Shadow
//! buffer full ...") with printf on stdout, keeping only a generic message in the render result
//! that the shim never reads. Such a render still returns success with a wrong image (missing
//! lights, shadows or geometry). Render handlers therefore run with fds 1 and 2 redirected to a
//! memfd; afterwards the text is copied to the daemon log unchanged and the known lines become
//! result warnings, or a BLENDER_ERROR when GPU memory ran out.

use ba_protocol::{CommandError, ErrorCode};
use serde_json::{Value, json};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd};

/// Lines that mean an allocation failed, so the frame is certainly incomplete.
const OUT_OF_MEMORY_MARKERS: &[&str] = &[
    "out of GPU memory",
    "out of memory issue",
    "VK_ERROR_OUT_OF_DEVICE_MEMORY",
    "VK_ERROR_OUT_OF_HOST_MEMORY",
    "VK_ERROR_DEVICE_LOST",
    "Unable to allocate",
    "Could not allocate",
    "could not be allocated",
    "allocation failed",
    "texture could not be created",
    "Not enough memory",
];

/// EEVEE errors that degrade the frame without an allocation failure.
const DEGRADED_MARKERS: &[&str] = &[
    "Shadow buffer full",
    "Too many shadow updates",
    "Reached max shadow updates",
    "Too many lights",
    "Too many AOVs",
    "Too many irradiance grids",
    "Malformed irradiance grid data",
];

/// At most this many distinct console lines are reported per call.
const MAX_MESSAGES: usize = 20;

const OUT_OF_MEMORY_HINT: &str = "The GPU ran out of memory during the render, so lights, shadows or geometry may be missing. Check free VRAM (nvidia-smi), wait for other GPU jobs to finish or lower resolution, samples, shadow resolution or volume quality, then render again. Do not use this image.";

/// GPU / EEVEE problems found in the console output of one render command.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct ConsoleReport {
    pub out_of_memory: Vec<String>,
    pub degraded: Vec<String>,
}

impl ConsoleReport {
    fn is_empty(&self) -> bool {
        self.out_of_memory.is_empty() && self.degraded.is_empty()
    }
}

/// Pick the GPU allocation and EEVEE error lines out of captured console text.
pub(crate) fn scan(text: &str) -> ConsoleReport {
    let mut report = ConsoleReport::default();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let bucket = if OUT_OF_MEMORY_MARKERS.iter().any(|m| line.contains(m)) {
            &mut report.out_of_memory
        } else if DEGRADED_MARKERS.iter().any(|m| line.contains(m)) {
            &mut report.degraded
        } else {
            continue;
        };
        if bucket.len() < MAX_MESSAGES && !bucket.iter().any(|seen| seen == line) {
            bucket.push(line.to_string());
        }
    }
    report
}

/// Merge a console report into a render result: degraded lines become warnings, allocation
/// failures turn a success into a BLENDER_ERROR that still carries the result in details.
pub(crate) fn apply(
    result: Result<Value, CommandError>,
    report: ConsoleReport,
) -> Result<Value, CommandError> {
    if report.is_empty() {
        return result;
    }
    let mut out = result?;
    let mut lines: Vec<String> = report
        .out_of_memory
        .iter()
        .chain(&report.degraded)
        .map(|line| format!("Blender reported during the render: {line}"))
        .collect();
    if let Some(Value::Array(existing)) = out.get_mut("warnings") {
        existing.extend(lines.drain(..).map(Value::String));
    } else if let Some(obj) = out.as_object_mut() {
        obj.insert("warnings".into(), json!(lines));
    }
    if report.out_of_memory.is_empty() {
        return Ok(out);
    }
    Err(CommandError::new(
        ErrorCode::BlenderError,
        format!(
            "GPU memory allocation failed during the render; the image is likely wrong: {}",
            report.out_of_memory[0]
        ),
    )
    .with_hint(OUT_OF_MEMORY_HINT)
    .with_details(json!({
        "gpu_out_of_memory": true,
        "gpu_messages": report.out_of_memory,
        "degraded_messages": report.degraded,
        "result": out,
    })))
}

/// Run a render handler with the console captured, then report what Blender printed.
pub(crate) fn run_captured(
    f: impl FnOnce() -> Result<Value, CommandError>,
) -> Result<Value, CommandError> {
    let capture = Capture::start();
    let result = f();
    let text = capture.map(Capture::finish).unwrap_or_default();
    apply(result, scan(&text))
}

/// fds 1 and 2 pointed at a memfd; restored on finish or drop.
struct Capture {
    memfd: File,
    saved: [libc::c_int; 2],
}

impl Capture {
    fn start() -> Option<Self> {
        flush_all();
        let fd = unsafe { libc::memfd_create(c"ba-render-console".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        let mut capture = Self {
            memfd: unsafe { File::from_raw_fd(fd) },
            saved: [-1, -1],
        };
        for (slot, target) in [1, 2].into_iter().enumerate() {
            let saved = unsafe { libc::dup(target) };
            if saved < 0 {
                return None;
            }
            capture.saved[slot] = saved;
            if unsafe { libc::dup2(capture.memfd.as_raw_fd(), target) } < 0 {
                return None;
            }
        }
        Some(capture)
    }

    /// Restore the console, copy the captured text to it (the daemon log) and return it.
    fn finish(mut self) -> String {
        self.restore();
        let mut bytes = Vec::new();
        if self.memfd.seek(SeekFrom::Start(0)).is_ok() {
            let _ = self.memfd.read_to_end(&mut bytes);
        }
        let mut stderr = std::io::stderr();
        let _ = stderr.write_all(&bytes);
        let _ = stderr.flush();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn restore(&mut self) {
        flush_all();
        for (slot, target) in [1, 2].into_iter().enumerate() {
            let saved = std::mem::replace(&mut self.saved[slot], -1);
            if saved >= 0 {
                unsafe {
                    libc::dup2(saved, target);
                    libc::close(saved);
                }
            }
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Flush Rust's and C's stdio buffers so nothing crosses the redirection boundary.
fn flush_all() {
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    unsafe {
        libc::fflush(std::ptr::null_mut());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EEVEE_SHADOW_OOM: &str = "Fra:263 Mem:812.00M | Rendering 24 / 24 samples\n\
        Error: Could not allocate shadow atlas. Most likely out of GPU memory.\n\
        Error: Shadow buffer full, may result in missing shadows and lower performance. (4096 / 4096)\n";

    #[test]
    fn scan_splits_allocation_failures_from_degraded_frames() {
        let report = scan(&format!(
            "{EEVEE_SHADOW_OOM}ERROR (gpu.vulkan): Unable to allocate uniform buffer [x]. Most likely an out of memory issue.\n\
             Error: Could not allocate shadow atlas. Most likely out of GPU memory.\n"
        ));
        assert_eq!(
            report.out_of_memory,
            vec![
                "Error: Could not allocate shadow atlas. Most likely out of GPU memory.",
                "ERROR (gpu.vulkan): Unable to allocate uniform buffer [x]. Most likely an out of memory issue.",
            ]
        );
        assert_eq!(report.degraded.len(), 1);
        assert!(report.degraded[0].starts_with("Error: Shadow buffer full"));
        assert!(scan("Fra:1 Saved: '/tmp/a.png'\nRendered 24 samples\n").is_empty());
    }

    #[test]
    fn out_of_memory_turns_success_into_error_with_result() {
        let ok = Ok(json!({"path": "/tmp/f.png", "warnings": []}));
        let err = apply(ok, scan(EEVEE_SHADOW_OOM)).unwrap_err();
        assert_eq!(err.code, ErrorCode::BlenderError);
        assert!(err.message.contains("shadow atlas"), "{}", err.message);
        let details = err.details.unwrap();
        assert_eq!(details["gpu_out_of_memory"], true);
        assert_eq!(details["result"]["path"], "/tmp/f.png");
        assert_eq!(details["result"]["warnings"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn degraded_lines_become_warnings() {
        let ok = Ok(json!({"path": "/tmp/f.png"}));
        let out = apply(ok, scan("Error: Too many lights in the scene.\n")).unwrap();
        assert_eq!(
            out["warnings"],
            json!(["Blender reported during the render: Error: Too many lights in the scene."])
        );
        let clean = apply(Ok(json!({"a": 1})), scan("nothing\n")).unwrap();
        assert_eq!(clean, json!({"a": 1}));
    }

    #[test]
    fn capture_reads_c_stdio_and_restores_the_console() {
        // Inject the failure the way EEVEE does (buffered C printf) plus a CLOG-style
        // stderr line, and check both reach the report while the fds come back.
        let before = unsafe { libc::dup(1) };
        assert!(before >= 0);
        let result = run_captured(|| {
            unsafe {
                libc::printf(
                    c"Error: Could not allocate shadow atlas. Most likely out of GPU memory.\n"
                        .as_ptr(),
                );
            }
            let line = b"Error: Shadow buffer full, may result in missing shadows\n";
            unsafe {
                libc::write(2, line.as_ptr().cast(), line.len());
            }
            Ok(json!({"path": "/tmp/x.png", "warnings": []}))
        });
        let err = result.unwrap_err();
        let details = err.details.unwrap();
        assert_eq!(details["gpu_messages"].as_array().unwrap().len(), 1);
        assert_eq!(details["degraded_messages"].as_array().unwrap().len(), 1);
        // fd 1 points at the original target again.
        let same = unsafe {
            let mut a: libc::stat = std::mem::zeroed();
            let mut b: libc::stat = std::mem::zeroed();
            libc::fstat(1, &mut a);
            libc::fstat(before, &mut b);
            libc::close(before);
            a.st_dev == b.st_dev && a.st_ino == b.st_ino
        };
        assert!(same);
    }
}
