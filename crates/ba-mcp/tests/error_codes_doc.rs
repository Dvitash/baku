//! docs/PROTOCOL.md section 5 is the one table of error codes: it must list every
//! `ErrorCode` and every code the MCP client raises itself, and nothing else.

use ba_mcp::client::{CODE_CONNECTION_ERROR, CODE_DAEMON_ERROR, CODE_PROTOCOL_ERROR, CODE_TIMEOUT};
use ba_protocol::ErrorCode;
use std::collections::BTreeSet;

/// Fails to compile when a variant is added, so [`ErrorCode::ALL`] stays complete.
fn listed_in_all(code: ErrorCode) -> bool {
    match code {
        ErrorCode::AuthError
        | ErrorCode::ParseError
        | ErrorCode::UnknownCommand
        | ErrorCode::ValidationError
        | ErrorCode::NotFound
        | ErrorCode::InvalidState
        | ErrorCode::DriverUnsafe
        | ErrorCode::BlenderError
        | ErrorCode::JobCancelled
        | ErrorCode::Timeout
        | ErrorCode::InternalError => ErrorCode::ALL.contains(&code),
    }
}

#[test]
fn protocol_doc_lists_every_error_code() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/PROTOCOL.md");
    let doc = std::fs::read_to_string(path).unwrap();
    let section = doc
        .split("## 5. Standard Error Codes")
        .nth(1)
        .and_then(|rest| rest.split("\n## ").next())
        .expect("section 5");
    let documented: BTreeSet<String> = section
        .lines()
        .filter_map(|line| line.strip_prefix("| `"))
        .filter_map(|rest| rest.split('`').next())
        .map(str::to_string)
        .collect();

    let mut expected: BTreeSet<String> = ErrorCode::ALL
        .iter()
        .inspect(|code| assert!(listed_in_all(**code)))
        .map(|code| code.as_str().to_string())
        .collect();
    expected.extend(
        [
            CODE_CONNECTION_ERROR,
            CODE_TIMEOUT,
            CODE_DAEMON_ERROR,
            CODE_PROTOCOL_ERROR,
        ]
        .map(str::to_string),
    );
    assert_eq!(documented, expected, "docs/PROTOCOL.md section 5");
    for row in section.lines().filter(|line| line.starts_with("| `")) {
        assert_eq!(
            row.matches(" | ").count(),
            3,
            "code, meaning, fix, retryable: {row}"
        );
        let retryable = row.trim_end_matches(" |").rsplit(" | ").next().unwrap();
        let code = row[3..].split('`').next().unwrap();
        assert_eq!(
            retryable == "yes",
            ba_mcp::result::retryable(code),
            "{code}: Retryable column"
        );
    }
}
