//! The recorded cases and their messages.

use serde_json::Value;
use std::{fs, path::Path};

const FIXTURES: &str = "../../tests/transcripts/v1";

pub fn rows(file: &str) -> Vec<Value> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(FIXTURES)
        .join(file);
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

pub fn transcript_bytes(input: &Value) -> Vec<u8> {
    match input {
        Value::String(input) => input.as_bytes().to_vec(),
        Value::Array(bytes) => bytes
            .iter()
            .map(|byte| byte.as_u64().expect("fixture input byte") as u8)
            .collect(),
        Value::Object(repetition) => {
            let repeated = repetition["repeat"].as_str().unwrap();
            let count = repetition["count"].as_u64().unwrap() as usize;
            let suffix = repetition["suffix"].as_str().unwrap();
            (repeated.repeat(count) + suffix).into_bytes()
        }
        _ => panic!("unsupported transcript input: {input}"),
    }
}

pub fn messages(stream: &str) -> Vec<Value> {
    stream
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

pub fn expected_stream(case: &Value) -> &str {
    case.get("packageOutput")
        .and_then(Value::as_str)
        .or_else(|| case.get("output").and_then(Value::as_str))
        .unwrap()
}
