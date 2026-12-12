//! The relay never blocks on the hub socket, and its write queue is bounded.

use super::*;
use std::io::Read;

/// An endpoint that answers the readiness ping and then stops reading.
fn stalled(fixture: &Fixture) -> (Child, Lines, UnixStream, std::sync::mpsc::Sender<Vec<u8>>) {
    let listener = UnixListener::bind(&fixture.socket).unwrap();
    fs::set_permissions(&fixture.socket, fs::Permissions::from_mode(0o600)).unwrap();
    let (child, stdin, stdout, _) = fixture.spawn("codex", None);
    let (stream, _) = listener.accept().unwrap();
    // Read the hello and the ping byte by byte, so nothing later is consumed.
    let mut opening = Vec::new();
    let mut byte = [0u8];
    while opening.iter().filter(|b| **b == b'\n').count() < 2 {
        (&stream).read_exact(&mut byte).unwrap();
        opening.push(byte[0]);
    }
    let text = String::from_utf8(opening).unwrap();
    let ping: serde_json::Value = serde_json::from_str(text.lines().nth(1).unwrap()).unwrap();
    writeln!(
        &stream,
        "{}",
        serde_json::json!({"jsonrpc":"2.0","id":ping["id"],"result":{}})
    )
    .unwrap();
    settle();
    // Host lines go through a thread: the relay under test must not be able
    // to stall the test by not reading stdin.
    let (host, lines) = std::sync::mpsc::channel::<Vec<u8>>();
    thread::spawn(move || {
        let mut stdin = stdin;
        for line in lines {
            if stdin.write_all(&line).is_err() {
                return;
            }
        }
    });
    (child, stdout, stream, host)
}

fn call(id: u64, bytes: usize) -> Vec<u8> {
    let payload = "x".repeat(bytes);
    format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"tools/call\",\"params\":{{\"name\":\"t\",\"arguments\":{{\"p\":\"{payload}\"}}}}}}\n"
    )
    .into_bytes()
}

/// Wait until a host line with this id appears.
fn reply(stdout: &Lines, id: u64, within: Duration) -> serde_json::Value {
    let deadline = Instant::now() + within;
    loop {
        if let Some(found) = stdout.lock().unwrap().iter().find_map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).ok()?;
            (value["id"] == id).then_some(value)
        }) {
            return found;
        }
        assert!(
            Instant::now() < deadline,
            "no reply for {id} within {within:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

/// Flood a stalled hub with more than the socket buffer plus the 1 MiB
/// backlog, then refuse a further request at once.
fn flood(host: &std::sync::mpsc::Sender<Vec<u8>>, stdout: &Lines) {
    for id in 1..=80 {
        host.send(call(id, 40 * 1024)).unwrap();
    }
    host.send(b"{\"jsonrpc\":\"2.0\",\"id\":1000,\"method\":\"ping\"}\n".to_vec())
        .unwrap();
    let started = Instant::now();
    let refused = reply(stdout, 1000, Duration::from_secs(10));
    assert_eq!(refused["error"]["code"], -32000, "{refused}");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn stalled_hub_refuses_new_requests_and_still_relays_its_lines() {
    let fixture = Fixture::new();
    fixture.status("first", true);
    let (mut child, stdout, stream, host) = stalled(&fixture);
    flood(&host, &stdout);
    let push = r#"{"jsonrpc":"2.0","method":"notifications/message","params":{"level":"info"}}"#;
    writeln!(&stream, "{push}").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !stdout.lock().unwrap().iter().any(|line| line == push) {
        assert!(
            Instant::now() < deadline,
            "endpoint line did not reach the host"
        );
        thread::sleep(Duration::from_millis(10));
    }
    drop(host);
    stream.shutdown(std::net::Shutdown::Both).unwrap();
    assert!(child.wait().unwrap().success());
}

/// Over the backlog a notification is not dropped silently: the link closes
/// and the calls already queued get the lost-outcome error.
#[test]
fn notification_over_the_backlog_closes_the_link() {
    let fixture = Fixture::new();
    fixture.status("first", true);
    let (mut child, stdout, stream, host) = stalled(&fixture);
    flood(&host, &stdout);
    host.send(
        br#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}
"#
        .to_vec(),
    )
    .unwrap();
    let lost = reply(&stdout, 1, Duration::from_secs(10));
    assert_eq!(lost["error"]["code"], -32000, "{lost}");
    assert!(
        lost["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("outcome may be unknown")),
        "{lost}"
    );
    drop(host);
    drop(stream);
    assert!(child.wait().unwrap().success());
}

/// Failed reconnects while the host floods stdin neither deadlock nor stop
/// the relay from answering.
#[test]
fn reconnect_failures_under_a_host_flood_do_not_deadlock() {
    let fixture = Fixture::new();
    fixture.status("first", true);
    let endpoint_lines: Lines = Arc::default();
    let connections = fixture.endpoint(endpoint_lines.clone());
    let (mut child, stdin, stdout, _) = fixture.spawn("codex", None);
    let ping = nth(&endpoint_lines, 1, "readiness ping");
    let id: serde_json::Value = serde_json::from_str(&ping).unwrap();
    let stream = connections.lock().unwrap()[0].try_clone().unwrap();
    writeln!(
        &stream,
        "{}",
        serde_json::json!({"jsonrpc":"2.0","id":id["id"],"result":{}})
    )
    .unwrap();
    settle();
    // Every later connect fails.
    fs::remove_file(&fixture.socket).unwrap();
    stream.shutdown(std::net::Shutdown::Both).unwrap();
    let writer = thread::spawn(move || {
        let mut stdin = stdin;
        for _ in 0..5000 {
            stdin
                .write_all(
                    b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n",
                )
                .unwrap();
        }
        stdin
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"ping\"}\n")
            .unwrap();
        stdin
    });
    let answered = reply(&stdout, 5, Duration::from_secs(15));
    assert_eq!(answered["error"]["code"], -32000, "{answered}");
    drop(writer.join().unwrap());
    assert!(child.wait().unwrap().success());
}

/// A notification followed at once by stdin EOF still reaches the hub.
#[test]
fn notification_right_before_eof_reaches_the_hub() {
    let fixture = Fixture::new();
    fixture.status("first", true);
    let endpoint_lines: Lines = Arc::default();
    let connections = fixture.endpoint(endpoint_lines.clone());
    let (mut child, mut stdin, _, _) = fixture.spawn("codex", None);
    let ping = nth(&endpoint_lines, 1, "readiness ping");
    let id: serde_json::Value = serde_json::from_str(&ping).unwrap();
    let stream = connections.lock().unwrap()[0].try_clone().unwrap();
    writeln!(
        &stream,
        "{}",
        serde_json::json!({"jsonrpc":"2.0","id":id["id"],"result":{}})
    )
    .unwrap();
    settle();
    let cancelled =
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":3}}"#;
    writeln!(stdin, "{cancelled}").unwrap();
    drop(stdin);
    assert!(child.wait().unwrap().success());
    assert_eq!(
        nth(&endpoint_lines, 2, "notification before EOF"),
        cancelled
    );
}
