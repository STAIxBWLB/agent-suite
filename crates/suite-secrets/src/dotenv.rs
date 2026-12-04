//! The dotenv subset `env` secrets use: `KEY=VALUE` lines, optional `export `,
//! `#` comments and one level of single or double quotes. Errors name the line
//! number, never its text.

use crate::Result;

pub fn parse(bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let mut variables: Vec<(String, Vec<u8>)> = Vec::new();
    for (number, line) in bytes.split(|byte| *byte == b'\n').enumerate() {
        let line = line.strip_suffix(b"\r").unwrap_or(line).trim_ascii();
        if line.is_empty() || line.starts_with(b"#") {
            continue;
        }
        let line = line
            .strip_prefix(b"export ")
            .unwrap_or(line)
            .trim_ascii_start();
        let invalid = || format!("line {}: expected KEY=VALUE", number + 1);
        let split = line
            .iter()
            .position(|byte| *byte == b'=')
            .ok_or_else(invalid)?;
        let key = std::str::from_utf8(line[..split].trim_ascii()).map_err(|_| invalid())?;
        if !valid_key(key) {
            return Err(format!("line {}: invalid variable name", number + 1).into());
        }
        let raw = line[split + 1..].trim_ascii();
        let value = match raw {
            // A quoted value ends at its closing quote; only a comment may follow.
            [quote @ (b'"' | b'\''), rest @ ..] => {
                let close = rest
                    .iter()
                    .position(|byte| byte == quote)
                    .ok_or_else(|| format!("line {}: unclosed quote", number + 1))?;
                let after = rest[close + 1..].trim_ascii_start();
                if !after.is_empty() && !after.starts_with(b"#") {
                    return Err(format!(
                        "line {}: unexpected text after a quoted value",
                        number + 1
                    )
                    .into());
                }
                rest[..close].to_vec()
            }
            _ => {
                // An unquoted value ends at ` #`.
                let end = raw
                    .windows(2)
                    .position(|pair| pair == b" #")
                    .unwrap_or(raw.len());
                raw[..end].trim_ascii_end().to_vec()
            }
        };
        if value.contains(&0) {
            return Err(format!("line {}: a value cannot contain NUL", number + 1).into());
        }
        variables.retain(|(known, _)| known != key);
        variables.push((key.to_owned(), value));
    }
    Ok(variables)
}

pub fn get(bytes: &[u8], key: &str) -> Result<Vec<u8>> {
    parse(bytes)?
        .into_iter()
        .find_map(|(name, value)| (name == key).then_some(value))
        // The name is never echoed: it may be a value pasted into the wrong place.
        .ok_or_else(|| "the requested variable is not set".into())
}

pub fn valid_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_supported_subset() {
        let text = b"# comment\nA=1\nexport B = \"two words\"\nC='x#y'\nD=plain # note\r\nA=3\n\n";
        assert_eq!(
            parse(text).unwrap(),
            [
                ("B".into(), b"two words".to_vec()),
                ("C".into(), b"x#y".to_vec()),
                ("D".into(), b"plain".to_vec()),
                ("A".into(), b"3".to_vec()),
            ]
        );
        assert_eq!(get(text, "D").unwrap(), b"plain");
        let quoted = parse(b"Q=\"a #b\" # note\n").unwrap();
        assert_eq!(quoted, [("Q".into(), b"a #b".to_vec())]);
        assert!(parse(b"Q=\"open\n").is_err());
        assert!(parse(b"Q=\"a\"b\n").is_err());
        assert!(get(text, "E").is_err());
    }

    #[test]
    fn errors_name_the_line_not_its_text() {
        let error = parse(b"A=1\nhunter2-secret\n").unwrap_err().to_string();
        assert_eq!(error, "line 2: expected KEY=VALUE");
        assert!(parse(b"1A=x").is_err());
    }
}
