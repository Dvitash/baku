//! Length-prefixed JSON framing used on every daemon socket.
//!
//! A frame is a 4-byte big-endian payload length followed by exactly that many
//! bytes of UTF-8 JSON. The framing layer is deliberately tiny: it owns only
//! byte accounting, the 32 MiB safety limit and clean-EOF semantics. JSON
//! validation and command dispatch live one layer up.

use std::io::{self, Read, Write};

/// Hard upper bound for one JSON payload (32 MiB).
pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

/// Bytes in the big-endian length prefix.
pub const LENGTH_PREFIX_BYTES: usize = 4;

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// Write a 4-byte big-endian length-prefixed JSON frame.
///
/// Serialization happens before any bytes are written, so a serialization or
/// size failure leaves the stream untouched and usable for another request.
pub fn write_frame<W: Write, T: serde::Serialize>(w: &mut W, msg: &T) -> io::Result<()> {
    write_frame_with_limit(w, msg, MAX_FRAME_BYTES)
}

/// Write a frame, rejecting payloads larger than `limit` bytes.
pub fn write_frame_with_limit<W: Write, T: serde::Serialize>(
    w: &mut W,
    msg: &T,
    limit: usize,
) -> io::Result<()> {
    let payload = serde_json::to_vec(msg)
        .map_err(|e| invalid_data(format!("could not serialize frame: {e}")))?;
    if payload.is_empty() {
        return Err(invalid_data("refusing to write an empty frame"));
    }
    if payload.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "frame is {} bytes, exceeding the {} byte limit",
                payload.len(),
                limit
            ),
        ));
    }
    if payload.len() > u32::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "frame is {} bytes, which does not fit a u32 length prefix",
                payload.len()
            ),
        ));
    }

    w.write_all(&(payload.len() as u32).to_be_bytes())?;
    w.write_all(&payload)?;
    w.flush()
}

/// Read one frame. Returns `Ok(None)` only when the peer closed the stream
/// cleanly on a frame boundary; a partial prefix or payload is an error.
pub fn read_frame<R: Read, T: serde::de::DeserializeOwned>(r: &mut R) -> io::Result<Option<T>> {
    read_frame_with_limit(r, MAX_FRAME_BYTES)
}

/// Read one frame, rejecting declared payloads larger than `limit` bytes.
pub fn read_frame_with_limit<R: Read, T: serde::de::DeserializeOwned>(
    r: &mut R,
    limit: usize,
) -> io::Result<Option<T>> {
    let mut len_buf = [0u8; LENGTH_PREFIX_BYTES];
    let mut got = 0usize;
    while got < LENGTH_PREFIX_BYTES {
        match r.read(&mut len_buf[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!(
                        "truncated frame length prefix: got {got} of {LENGTH_PREFIX_BYTES} bytes"
                    ),
                ));
            }
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }

    let declared = u32::from_be_bytes(len_buf) as usize;
    if declared == 0 {
        return Err(invalid_data("invalid frame length 0"));
    }
    if declared > limit {
        return Err(invalid_data(format!(
            "invalid frame length {declared}: exceeds the {limit} byte limit"
        )));
    }

    let mut payload = vec![0u8; declared];
    if let Err(e) = r.read_exact(&mut payload) {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("truncated JSON payload: expected {declared} bytes"),
            ));
        }
        return Err(e);
    }

    let msg = serde_json::from_slice(&payload)
        .map_err(|e| invalid_data(format!("invalid JSON frame: {e}")))?;
    Ok(Some(msg))
}

/// Serialize a message into one complete length-prefixed frame.
///
/// Kept public so callers that batch frames (for example `ba batch`) can build
/// a byte buffer without a second copy at the socket layer.
pub fn encode_frame<T: serde::Serialize>(msg: &T) -> io::Result<Vec<u8>> {
    let payload = serde_json::to_vec(msg)
        .map_err(|e| invalid_data(format!("could not serialize frame: {e}")))?;
    if payload.is_empty() || payload.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "frame is {} bytes, outside the allowed 1..={} byte range",
                payload.len(),
                MAX_FRAME_BYTES
            ),
        ));
    }
    let mut out = Vec::with_capacity(LENGTH_PREFIX_BYTES + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}
