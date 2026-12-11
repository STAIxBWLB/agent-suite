//! Line framing, endpoint connection and the vendored close policy.

use super::POLICY;
use serde_json::Value;
use std::{
    io::{self, BufRead, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::mpsc,
    thread,
    time::Instant,
};

/// Terminal reason and rendered text for a close code, from the vendored policy.
pub(super) fn terminal_close(code: Option<i64>, peer: &str) -> Option<(String, String)> {
    let policy: Value = serde_json::from_str(POLICY).ok()?;
    let key = code?.to_string();
    let pick = |map: &str| {
        policy[map][&key]
            .as_str()
            .map(|text| text.replace("<peer>", peer))
    };
    Some((pick("codes")?, pick("rendered")?))
}

pub(super) enum Event {
    Host(Vec<u8>),
    HostEnd,
    Line(u64, Vec<u8>),
    Closed(u64),
}

/// Read newline-delimited lines up to `limit`; `None` on overflow.
pub(super) fn read_line(
    reader: &mut impl BufRead,
    limit: usize,
) -> io::Result<Option<Option<Vec<u8>>>> {
    let mut line = Vec::new();
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Ok(if line.is_empty() {
                None
            } else {
                Some(Some(line))
            });
        }
        let (take, done) = match buffer.iter().position(|b| *b == b'\n') {
            Some(at) => (at + 1, true),
            None => (buffer.len(), false),
        };
        line.extend_from_slice(&buffer[..take]);
        reader.consume(take);
        if line.len() > limit + 1 {
            return Ok(Some(None));
        }
        if done {
            line.pop();
            return Ok(Some(Some(line)));
        }
    }
}

/// Connect and write the opening lines on a helper thread, so a full listen
/// backlog or an endpoint that never reads cannot outlast `deadline`. A late
/// helper is abandoned; its socket closes when it finishes.
pub(super) fn connect_within(
    path: PathBuf,
    opening: Vec<u8>,
    deadline: Instant,
) -> Option<UnixStream> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let result = (|| {
            let stream = UnixStream::connect(&path).ok()?;
            let left = deadline.checked_duration_since(Instant::now())?;
            stream.set_write_timeout(Some(left)).ok()?;
            (&stream).write_all(&opening).ok()?;
            // A stalled endpoint must not stop the event loop for good.
            stream
                .set_write_timeout(Some(std::time::Duration::from_secs(30)))
                .ok()?;
            Some(stream)
        })();
        let _ = sender.send(result);
    });
    receiver
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::super::inputs::{random_uuid, uuid_shaped, valid_peer};
    use super::*;

    #[test]
    fn policy_texts_come_from_the_vendored_fixture() {
        let (reason, rendered) = terminal_close(Some(4405), "codex").unwrap();
        assert_eq!(reason, "detached by the person");
        assert!(rendered.contains("no longer acts as codex"));
        assert!(terminal_close(Some(4426), "codex").is_none());
        assert!(terminal_close(None, "codex").is_none());
    }

    #[test]
    fn peer_and_uuid_shapes() {
        assert!(
            valid_peer("codex")
                && !valid_peer("Codex")
                && !valid_peer("")
                && !valid_peer(&"a".repeat(33))
        );
        assert!(uuid_shaped(&random_uuid()));
        assert!(!uuid_shaped("feedface"));
    }

    #[test]
    fn line_reader_enforces_the_limit() {
        let mut input = io::Cursor::new(b"ab\ncdef\n".to_vec());
        assert_eq!(
            read_line(&mut input, 4).unwrap(),
            Some(Some(b"ab".to_vec()))
        );
        assert_eq!(read_line(&mut input, 3).unwrap(), Some(None));
    }
}
