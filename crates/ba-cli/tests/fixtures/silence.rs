//! Shorten only the child process's silence limit. Release binaries ignore the switch.
pub const LIMIT: std::time::Duration = if cfg!(debug_assertions) {
    std::time::Duration::from_secs(3)
} else {
    ba_protocol::SILENCE_LIMIT
};

pub fn shorten(command: &mut std::process::Command) {
    command.env("BA_TEST_SHORT_SILENCE", "1");
}
