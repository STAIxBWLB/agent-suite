use super::*;
use serde_json::{Value, to_value};

fn directory() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/cli-output/fixtures/v1")
}

fn string(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn size(value: &Value) -> Option<usize> {
    value.as_u64().map(|number| number as usize)
}

fn fixture(value: &Value, result: impl serde::Serialize, field: &str) {
    assert_eq!(
        to_value(result).unwrap(),
        value[field],
        "{} ({field})",
        value["id"]
    );
}

#[test]
fn color_error_and_span_fixtures() {
    for (name, test) in [
        ("color.json", color_case as fn(&Value)),
        ("error-line.json", error_case),
        ("span-wrap.json", span_case),
    ] {
        let cases: Vec<Value> =
            serde_json::from_slice(&std::fs::read(directory().join(name)).unwrap()).unwrap();
        for case in &cases {
            test(case);
        }
    }
}

fn color_case(case: &Value) {
    let env = &case["env"];
    let result = resolve_color(
        case["flag"].as_str(),
        "tool",
        env["isTTY"].as_bool().unwrap(),
        |key| env[key].as_str().map(str::to_owned),
    );
    match result {
        Ok(resolved) => fixture(case, resolved, "expected"),
        Err(error) => fixture(case, error, "expectedError"),
    }
}

fn render(lines: &[Vec<Span>], color: bool, styles: &BTreeMap<String, String>) -> Vec<String> {
    lines
        .iter()
        .map(|line| paint(line, color, styles))
        .collect()
}

fn error_case(case: &Value) {
    let options = &case["options"];
    let lines = error_spans(
        string(&case["tool"]),
        string(&case["what"]),
        string(&case["why"]),
        options["tty"].as_bool().unwrap(),
        options["ascii"] == true,
        options["next"].as_str(),
        size(&case["columns"]),
    );
    fixture(case, &lines, "spans");
    fixture(case, render(&lines, false, &BTreeMap::new()), "expected");
    fixture(case, render(&lines, true, &BTreeMap::new()), "colored");
}

fn span_case(case: &Value) {
    let spans: Vec<Span> = serde_json::from_value(case["input"].clone()).unwrap();
    let lines = wrap_spans(
        &spans,
        size(&case["columns"]),
        size(&case["hang"]).unwrap_or(4),
    );
    let styles = serde_json::from_value(case["styles"].clone()).unwrap_or_default();
    fixture(case, &lines, "expected");
    fixture(case, render(&lines, true, &styles), "colored");
}

fn quote_headers(text: &str) -> String {
    static HEADER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?im)^(\s*(?:\[agent-hub\b|--- from ))").unwrap());
    HEADER.replace_all(text, "> ${1}").into_owned()
}

#[test]
fn report_fixtures() {
    for file in std::fs::read_dir(directory().join("report")).unwrap() {
        let file = file.unwrap();
        assert_eq!(file.path().extension().unwrap(), "json");
        let case: Value = serde_json::from_slice(&std::fs::read(file.path()).unwrap()).unwrap();
        let input = &case["input"];
        let options = &input["reportOptions"];
        let sanitizer: Option<fn(&str) -> String> = match input["sanitizer"].as_str() {
            Some("quote-headers") => Some(quote_headers as fn(&str) -> String),
            Some("drop-cr") => Some(|text: &str| text.replace('\r', "")),
            None => None,
            Some(value) => panic!("unknown fixture sanitizer {value}"),
        };
        let columns = size(&input["columns"]);
        let mut report = Report::new(
            columns,
            input["ascii"] == true,
            ReportOptions {
                sanitizer,
                styles: serde_json::from_value(input["styles"].clone()).unwrap_or_default(),
                unwrap_next: options["wrapNext"] == false,
                sanitize_first: options["sanitizeFirst"] == true,
                sanitize_chunks: options["sanitizeChunks"] == true,
                keep_tokens_whole: options["keepTokensWhole"] == true,
                codepoint: options["split"] == "codepoint",
            },
        );
        for op in input["operations"].as_array().unwrap() {
            let text = string(&op["text"]);
            let name = string(&op["name"]);
            match string(&op["op"]) {
                "append" => report.append(serde_json::from_value(op["lines"].clone()).unwrap()),
                "bullet" => report.bullet(string(&op["marker"]), text, op["nested"] == true),
                "header" => report.header(string(&op["tool"]), name, op["context"].as_str()),
                "kv" => {
                    let rows = op["rows"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|row| {
                            let value = match &row[1] {
                                Value::String(text) => text.clone(),
                                Value::Null => String::new(),
                                value => value.to_string(),
                            };
                            (string(&row[0]).to_owned(), value)
                        })
                        .collect::<Vec<_>>();
                    report.kv(
                        &rows,
                        size(&op["indent"]).unwrap_or(2),
                        op["options"]["colon"] != false,
                        op["options"]["omitEmpty"] == true,
                    );
                }
                "line" => {
                    if op.get("lines").is_some() {
                        fixture(
                            op,
                            wrap(text, columns, 0, str::to_owned, false, false),
                            "lines",
                        );
                    }
                    report.line(text);
                }
                "next" => report.next(string(&op["command"])),
                "note" => report.note(text, op["role"].as_str().unwrap_or("hint")),
                "section" => report.section(name, op["count"].as_str()),
                "summary" => {
                    let counts = &op["counts"];
                    let count = |key: &str| size(&counts[key]).unwrap_or(0);
                    report.summary(
                        count("failed"),
                        count("warnings"),
                        count("unknown"),
                        count("ok"),
                    );
                }
                "table" => {
                    let head: Vec<String> = serde_json::from_value(op["head"].clone()).unwrap();
                    let rows: Vec<Vec<TableCell>> =
                        serde_json::from_value(op["rows"].clone()).unwrap();
                    let options = op
                        .get("options")
                        .map(|options| serde_json::from_value(options.clone()).unwrap())
                        .unwrap_or_default();
                    report
                        .table(
                            &head,
                            &rows,
                            size(&op["flexible"]).unwrap_or(head.len().saturating_sub(1)),
                            &options,
                        )
                        .unwrap();
                }
                other => panic!("unknown report operation {other}"),
            }
        }
        fixture(&case, report.render(false), "plain");
        fixture(&case, report.render(true), "colored");
    }
}
