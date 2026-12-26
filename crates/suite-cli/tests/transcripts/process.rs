//! Runs one MCP server process and exchanges a recorded case with it.

use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    process::{Child, Command, ExitStatus, Output, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(10);
/// No snapshot answers this method, so its reply shows that the backend runs.
const READY: &[u8] =
    b"{\"jsonrpc\":\"2.0\",\"id\":\"backend-ready\",\"method\":\"fixture/ready\"}\n";

/// The error names the problem and holds what the process wrote.
pub fn run(command: &mut Command, input: &[u8], expected_count: usize) -> Result<Output, String> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = read_lines(child.stdout.take().unwrap());
    let stderr = read_lines(child.stderr.take().unwrap());
    let mut stdin = child.stdin.take().unwrap();
    let mut received = String::new();
    let exchanged = exchange(&mut stdin, &stdout, input, expected_count, &mut received);
    drop(stdin);
    // A failed exchange still ends the process and collects its output. An
    // answer that came only after the end of the input does not repair it.
    let status = wait(&mut child);
    received.extend(rest(&stdout));
    let stderr: String = rest(&stderr).collect();
    let problem = match (exchanged, status) {
        (Ok(()), Some(status)) => {
            return Ok(Output {
                status,
                stdout: received.into_bytes(),
                stderr: stderr.into_bytes(),
            });
        }
        (Err(problem), Some(status)) => format!("{problem} ({status})"),
        (Ok(()), None) => "it did not end after the end of its input".into(),
        (Err(problem), None) => format!("{problem}, and it did not end after that"),
    };
    Err(format!("{problem}\nstdout: {received}\nstderr: {stderr}"))
}

/// Whether a backend creates the file in time. A shared one can outlive the shim.
pub fn appears(path: &Path) -> bool {
    let deadline = Instant::now() + TIMEOUT;
    while !path.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    path.exists()
}

fn read_lines(stream: impl Read + Send + 'static) -> Receiver<String> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(stream);
        let mut bytes = Vec::new();
        while let Ok(1..) = reader.read_until(b'\n', &mut bytes) {
            if bytes != b"\n"
                && sender
                    .send(String::from_utf8_lossy(&bytes).into_owned())
                    .is_err()
            {
                break;
            }
            bytes.clear();
        }
    });
    receiver
}

/// The lines until the stream closes. A descendant can hold it open.
fn rest(lines: &Receiver<String>) -> impl Iterator<Item = String> {
    let deadline = Instant::now() + TIMEOUT;
    std::iter::from_fn(move || {
        lines
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok()
    })
}

/// Sends the input and reads the answers that must come while it is open.
fn exchange(
    stdin: &mut impl Write,
    stdout: &Receiver<String>,
    input: &[u8],
    expected_count: usize,
    received: &mut String,
) -> Result<(), String> {
    let mut send = |bytes: &[u8]| {
        stdin
            .write_all(bytes)
            .and_then(|()| stdin.flush())
            .map_err(|error| format!("it did not take the input: {error}"))
    };
    // The end of the input starts the shim's shutdown grace period. Input
    // that only ends there must not also have to start the backend in it.
    let terminated = input.ends_with(b"\n");
    if !terminated {
        send(READY)?;
        let line = stdout
            .recv_timeout(TIMEOUT)
            .map_err(|error| format!("no answer to the readiness request: {error}"))?;
        let ready: Value = serde_json::from_str(&line).unwrap_or_default();
        // The shim answers for a backend that is gone with another code.
        if ready["id"] != "backend-ready" || ready["error"]["code"] != -32601 {
            return Err(format!("the backend is not ready: {line}"));
        }
    }
    send(input)?;
    if terminated {
        for index in 1..=expected_count {
            let line = stdout.recv_timeout(TIMEOUT).map_err(|error| {
                format!(
                    "no answer {index} of {expected_count} before the end of the input: {error}"
                )
            })?;
            received.push_str(&line);
        }
    }
    Ok(())
}

/// None when the process had to be killed.
fn wait(child: &mut Child) -> Option<ExitStatus> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
}
