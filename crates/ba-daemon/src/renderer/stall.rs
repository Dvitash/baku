//! Liveness is not progress. The renderer's writer thread heartbeats whatever Blender does, so
//! a worker stuck inside a GPU wait (a Cycles Metal kernel that is never built) stays "alive"
//! forever. This is the separate deadline on what a multi-frame render produces.
//!
//! Blender reports nothing inside a frame to the library, so only what can be measured is
//! timed: once a render has written its first frame, every later frame, and each step of the
//! work after its last (frame stats, the MP4 encode), must come within
//! `max(floor, MULTIPLE x the slowest frame of this render)`, the floor being
//! config.render_stall_secs (default 300 s). Nothing before the first frame is timed (loading,
//! kernel compiles, the frame itself), so a single frame never is: a slow 8K still and a hang
//! look the same. Time queued for GPU admission never counts.
use super::worker_log::Destination;
use ba_protocol::{CommandError, ErrorCode, ProgressEvent};
use serde_json::json;
use std::time::Duration;

/// A frame may take this many times the slowest one before it: frames of one shot differ, a
/// close-up or heavy motion blur can cost several times a wide shot.
const MULTIPLE: u32 = 10;

/// What the author measures progress with: wall time, or in tests heartbeats, so a stall is
/// a count of frames on the wire rather than a duration.
#[derive(Clone, Copy)]
pub(super) enum Clock {
    Wall(std::time::Instant),
    #[cfg(test)]
    Beats(u32, Duration),
}
impl Clock {
    pub(super) fn wall() -> Self {
        Self::Wall(std::time::Instant::now())
    }
    pub(super) fn now(&self) -> Duration {
        match self {
            Self::Wall(start) => start.elapsed(),
            #[cfg(test)]
            Self::Beats(count, unit) => *unit * *count,
        }
    }
    pub(super) fn beat(&mut self) {
        #[cfg(test)]
        if let Self::Beats(count, _) = self {
            *count += 1
        }
    }
}

/// One render's progress deadline.
pub(super) struct Watch {
    floor: Duration,
    frames: Option<(i32, i32)>,
    started: Duration,
    since: Duration,
    waiting: bool,
    /// The slowest interval up to a written frame, the first (with setup) included.
    slowest: Duration,
    last: Option<ProgressEvent>,
}
impl Watch {
    /// `floor` zero disables the deadline.
    pub(super) fn new(floor: Duration, frames: Option<(i32, i32)>) -> Self {
        Self {
            floor,
            frames,
            started: Duration::ZERO,
            since: Duration::ZERO,
            waiting: false,
            slowest: Duration::ZERO,
            last: None,
        }
    }
    /// The render was sent at `now`.
    pub(super) fn begin(&mut self, now: Duration) {
        self.started = now;
        self.since = now;
    }
    /// A progress event from the renderer; `queued` while it waits for GPU admission. A
    /// written frame sets the pace; any other step resets the clock without changing it.
    pub(super) fn progress(&mut self, now: Duration, event: &ProgressEvent, queued: bool) {
        if queued {
            self.waiting = true;
            return;
        }
        self.waiting = false;
        if event.stage == "render" {
            self.slowest = self.slowest.max(now.saturating_sub(self.since));
            self.last = Some(event.clone());
        }
        self.since = now;
    }
    fn limit(&self) -> Duration {
        self.floor.max(self.slowest * MULTIPLE)
    }
    /// Whether the render, past its first frame, has gone over its limit without progress.
    pub(super) fn expired(&self, now: Duration) -> bool {
        !self.floor.is_zero()
            && self.last.is_some()
            && !self.waiting
            && now.saturating_sub(self.since) > self.limit()
    }
    /// The frame the render is stuck on, when the range is regular and frames remain.
    fn frame(&self) -> Option<i32> {
        let last = self.last.as_ref()?;
        if last.total_frames > 0 && last.frames_done >= last.total_frames {
            return None;
        }
        let (_, step) = self.frames?;
        Some(last.frame.saturating_add(step))
    }
    /// The TIMEOUT a stalled render ends with.
    pub(super) fn stalled(
        &self,
        now: Duration,
        pid: u32,
        log: Option<&Destination>,
    ) -> CommandError {
        let secs = |d: Duration| (d.as_secs_f64() * 10.0).round() / 10.0;
        let quiet = now.saturating_sub(self.since);
        let frame = self.frame();
        let done = self
            .last
            .as_ref()
            .is_some_and(|e| e.total_frames > 0 && e.frames_done >= e.total_frames);
        let mut message = match frame {
            Some(frame) => format!("GPU render stalled on frame {frame}"),
            None if done => "GPU render stalled after its last frame".to_owned(),
            None => "GPU render stalled".to_owned(),
        };
        message += &format!(
            ": no progress for {} s (limit {} s)",
            secs(quiet),
            secs(self.limit())
        );
        if let Some(last) = &self.last {
            message += &format!(
                "; last frame written: {} ({} of {})",
                last.frame, last.frames_done, last.total_frames
            );
        }
        message += &format!(
            ", {} s into the render. Stopped renderer {pid}",
            secs(now.saturating_sub(self.started))
        );
        let file = match log {
            Some(Destination::File(path)) => {
                message += &format!("; its log: {}", path.display());
                Some(path)
            }
            Some(Destination::DaemonLog) => {
                message += &format!(
                    "; its stderr lines went to the daemon log, prefixed \"renderer {pid}:\""
                );
                None
            }
            None => None,
        };
        CommandError::new(ErrorCode::Timeout, message)
            .with_hint("The authoring scene is intact; a retry starts a fresh renderer. If its frames need longer, raise config render_stall_secs (0 disables).")
            .with_details(json!({
                "stalled": true,
                "frame": frame,
                "last_frame": self.last.as_ref().map(|e| e.frame),
                "frames_done": self.last.as_ref().map_or(0, |e| e.frames_done),
                "total_frames": self.last.as_ref().map(|e| e.total_frames),
                "no_progress_secs": secs(quiet),
                "limit_secs": secs(self.limit()),
                "elapsed_secs": secs(now.saturating_sub(self.started)),
                "worker_pid": pid,
                "worker_log": file,
                "stderr": match log {
                    Some(Destination::File(_)) => "worker_log",
                    Some(Destination::DaemonLog) => "daemon_log",
                    None => "inherited",
                },
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }
    fn event(stage: &str, frame: i32, done: i32) -> ProgressEvent {
        ProgressEvent {
            job_id: "render".into(),
            frame,
            frames_done: done,
            total_frames: 10,
            progress: done as f32 / 10.,
            stage: stage.into(),
        }
    }
    fn written(frame: i32, done: i32) -> ProgressEvent {
        event("render", frame, done)
    }

    #[test]
    fn nothing_before_the_first_frame_is_timed() {
        let mut w = Watch::new(secs(300), Some((255, 1)));
        w.begin(secs(0));
        // Loading, kernel compiles and an 8K first frame: no limit at all.
        assert!(!w.expired(secs(86_400)));
        w.progress(secs(100), &event("running", 0, 0), false);
        assert!(!w.expired(secs(86_400)));
    }

    #[test]
    fn after_the_first_frame_the_floor_or_ten_slowest_frames() {
        let mut w = Watch::new(secs(300), Some((255, 1)));
        w.begin(secs(0));
        // The first interval holds setup: it only lengthens the limit, to 1000 s.
        w.progress(secs(100), &written(255, 1), false);
        assert!(!w.expired(secs(1100)));
        assert!(w.expired(secs(1101)));
        let mut now = 100;
        for i in 0..8 {
            now += 4;
            w.progress(secs(now), &written(256 + i, 2 + i), false);
        }
        assert!(w.expired(secs(now + 1001)));
        let err = w.stalled(
            secs(now + 1001),
            42,
            Some(&Destination::File("/logs/s.renderer-42.log".into())),
        );
        assert_eq!(err.code, ErrorCode::Timeout);
        assert!(
            err.message.starts_with("GPU render stalled on frame 264:"),
            "{}",
            err.message
        );
        assert!(
            err.message.contains("last frame written: 263 (9 of 10)"),
            "{}",
            err.message
        );
        assert!(err.message.contains("/logs/s.renderer-42.log"));
        let details = err.details.unwrap();
        assert_eq!(details["frame"], 264);
        assert_eq!(details["worker_pid"], 42);
        assert_eq!(details["limit_secs"], 1000.0);
        assert_eq!(details["stderr"], "worker_log");
        // Its file could not be made: the message says where the lines went instead.
        let err = w.stalled(secs(now + 1001), 42, Some(&Destination::DaemonLog));
        assert!(
            err.message
                .ends_with("its stderr lines went to the daemon log, prefixed \"renderer 42:\""),
            "{}",
            err.message
        );
        let details = err.details.unwrap();
        assert_eq!(details["worker_log"], Value::Null);
        assert_eq!(details["stderr"], "daemon_log");
        // Cheap frames give the floor.
        let mut fast = Watch::new(secs(300), Some((1, 1)));
        fast.begin(secs(0));
        fast.progress(secs(2), &written(1, 1), false);
        assert!(!fast.expired(secs(2 + 300)));
        assert!(fast.expired(secs(2 + 301)));
    }

    #[test]
    fn work_after_the_last_frame_is_progress_without_setting_the_pace() {
        let mut w = Watch::new(secs(300), Some((1, 1)));
        w.begin(secs(0));
        w.progress(secs(10), &written(1, 9), false);
        w.progress(secs(20), &written(2, 10), false);
        // Stats and encode steps far apart in total, each within the limit (300 s).
        let mut now = 20;
        for stage in ["stats", "stats", "encode", "encode"] {
            now += 290;
            assert!(!w.expired(secs(now)));
            w.progress(secs(now), &event(stage, 2, 10), false);
        }
        assert_eq!(w.limit(), secs(300));
        // A stuck encode: after the last frame, so no frame number.
        let err = w.stalled(secs(now + 301), 1, None);
        assert!(w.expired(secs(now + 301)));
        assert!(
            err.message
                .starts_with("GPU render stalled after its last frame:"),
            "{}",
            err.message
        );
    }

    #[test]
    fn admission_waits_never_count_and_zero_disables() {
        let mut w = Watch::new(secs(300), Some((1, 2)));
        w.begin(secs(0));
        w.progress(secs(10), &written(1, 1), false);
        w.progress(secs(20), &event("gpu_wait", 1, 1), true);
        assert!(!w.expired(secs(20 + 86_400)));
        w.progress(secs(90_000), &event("running", 1, 1), false);
        assert!(!w.expired(secs(90_000 + 300)));
        assert!(w.expired(secs(90_000 + 301)));
        assert_eq!(w.frame(), Some(3));
        let mut off = Watch::new(Duration::ZERO, None);
        off.begin(secs(0));
        off.progress(secs(1), &written(1, 1), false);
        assert!(!off.expired(secs(u32::MAX as u64)));
    }
}
