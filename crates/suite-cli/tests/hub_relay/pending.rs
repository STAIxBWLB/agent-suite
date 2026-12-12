//! Host frame kinds at the pending cap and while the link is down.

use super::*;

/// Connect a served session: answer the readiness ping on the first connection.
fn served(endpoint_lines: &Lines, connections: &Arc<Mutex<Vec<UnixStream>>>) -> UnixStream {
    let ping = nth(endpoint_lines, 1, "readiness ping");
    let id: serde_json::Value = serde_json::from_str(&ping).unwrap();
    let stream = connections.lock().unwrap()[0].try_clone().unwrap();
    writeln!(
        &stream,
        "{}",
        serde_json::json!({"jsonrpc":"2.0","id":id["id"],"result":{}})
    )
    .unwrap();
    settle();
    stream
}

/// At the pending cap only a new request is refused: an endpoint request and
/// the host's response to it complete, and a host notification still reaches
/// the endpoint.
#[test]
fn pending_cap_refuses_only_new_requests() {
    let fixture = Fixture::new();
    fixture.status("first", true);
    let endpoint_lines: Lines = Arc::default();
    let connections = fixture.endpoint(endpoint_lines.clone());
    let (mut child, mut stdin, stdout, _) = fixture.spawn("codex", None);
    let stream = served(&endpoint_lines, &connections);
    for id in 1..=128 {
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"t","arguments":{{}}}}}}"#).unwrap();
    }
    nth(&endpoint_lines, 129, "128th forwarded call");
    // (a) An endpoint request reaches the host, and the host's response the endpoint.
    let request = r#"{"jsonrpc":"2.0","id":"e1","method":"roots/list"}"#;
    writeln!(&stream, "{request}").unwrap();
    assert_eq!(nth(&stdout, 0, "endpoint request"), request);
    let response = r#"{"jsonrpc":"2.0","id":"e1","result":{"roots":[]}}"#;
    writeln!(stdin, "{response}").unwrap();
    assert_eq!(nth(&endpoint_lines, 130, "host response"), response);
    // (b) A host notification reaches the endpoint.
    let cancelled =
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#;
    writeln!(stdin, "{cancelled}").unwrap();
    assert_eq!(nth(&endpoint_lines, 131, "host notification"), cancelled);
    // (c) The 129th request is still refused.
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":129,"method":"ping"}}"#).unwrap();
    let reply: serde_json::Value =
        serde_json::from_str(&nth(&stdout, 1, "refused request")).unwrap();
    assert_eq!(reply["id"], 129);
    assert_eq!(reply["error"]["code"], -32000, "{reply}");
    thread::sleep(Duration::from_millis(200));
    assert_eq!(endpoint_lines.lock().unwrap().len(), 132);
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

/// A host response while the link is down is dropped, never answered.
#[test]
fn host_response_while_the_link_is_down_yields_no_output() {
    let fixture = Fixture::new();
    fixture.status("first", true);
    let endpoint_lines: Lines = Arc::default();
    let connections = fixture.endpoint(endpoint_lines.clone());
    let (mut child, mut stdin, stdout, stderr) = fixture.spawn("codex", None);
    let stream = served(&endpoint_lines, &connections);
    writeln!(
        &stream,
        r#"{{"jsonrpc":"2.0","id":null,"error":{{"code":-32000,"message":"x","data":{{"closeCode":4405}}}}}}"#
    )
    .unwrap();
    nth(&stderr, 0, "terminal reason");
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":"e1","result":{{}}}}"#).unwrap();
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":2,"method":"ping"}}"#).unwrap();
    let reply: serde_json::Value = serde_json::from_str(&nth(&stdout, 0, "ping reply")).unwrap();
    assert_eq!(reply["id"], 2, "{reply}");
    thread::sleep(Duration::from_millis(200));
    assert_eq!(stdout.lock().unwrap().len(), 1);
    drop(stdin);
    assert!(child.wait().unwrap().success());
}
