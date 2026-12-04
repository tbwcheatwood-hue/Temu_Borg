//! Lightweight, dependency-free YAML/JSON parser for pipeline specifications.

use anyhow::{anyhow, Result};
use serde_json::{Map, Number, Value};

/// Parse either JSON or standard indentation-based YAML into `serde_json::Value`.
pub fn parse_yaml_or_json(input: &str) -> Result<Value> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("pipeline specification is empty"));
    }
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return serde_json::from_str(trimmed).map_err(|e| anyhow!("invalid JSON pipeline: {e}"));
    }
    let lines = preprocess_lines(trimmed);
    if lines.is_empty() {
        return Err(anyhow!("pipeline specification contains no data"));
    }
    let (val, _) = parse_block(&lines, 0, lines[0].indent)?;
    Ok(val)
}

#[derive(Debug, Clone)]
struct Line {
    indent: usize,
    text: String,
    raw_no_indent: String,
}

fn strip_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut prev_space = true;
    for (idx, ch) in line.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double && prev_space => return &line[..idx],
            _ => {}
        }
        prev_space = ch.is_whitespace();
    }
    line
}

fn preprocess_lines(input: &str) -> Vec<Line> {
    let mut out = Vec::new();
    for raw in input.lines() {
        let stripped = strip_comment(raw);
        let trimmed_end = stripped.trim_end();
        if trimmed_end.trim().is_empty() || trimmed_end.trim() == "---" || trimmed_end.trim() == "..." {
            continue;
        }
        let indent = trimmed_end.len() - trimmed_end.trim_start_matches(' ').len();
        let text = trimmed_end[indent..].to_string();
        out.push(Line {
            indent,
            raw_no_indent: trimmed_end[indent..].to_string(),
            text,
        });
    }
    out
}

fn parse_block(lines: &[Line], start: usize, base_indent: usize) -> Result<(Value, usize)> {
    if start >= lines.len() {
        return Ok((Value::Null, start));
    }
    if lines[start].text.starts_with("- ") || lines[start].text == "-" {
        parse_sequence(lines, start, base_indent)
    } else {
        parse_mapping(lines, start, base_indent)
    }
}

fn parse_sequence(lines: &[Line], mut idx: usize, base_indent: usize) -> Result<(Value, usize)> {
    let mut arr = Vec::new();
    while idx < lines.len() {
        let line = &lines[idx];
        if line.indent < base_indent {
            break;
        }
        if line.indent > base_indent {
            break;
        }
        let rest = if line.text == "-" {
            ""
        } else if let Some(r) = line.text.strip_prefix("- ") {
            r.trim_start()
        } else {
            break;
        };

        if rest.is_empty() {
            idx += 1;
            if idx < lines.len() && lines[idx].indent > base_indent {
                let (val, next) = parse_block(lines, idx, lines[idx].indent)?;
                arr.push(val);
                idx = next;
            } else {
                arr.push(Value::Null);
            }
            continue;
        }

        if let Some((k, v)) = split_key_value(rest) {
            let mut map = Map::new();
            let key = unquote(k.trim());
            let item_indent = base_indent + 2;
            idx += 1;
            let val = if v.is_empty() {
                if idx < lines.len() && lines[idx].indent > item_indent - 1 {
                    let (nested, next) = parse_block(lines, idx, lines[idx].indent)?;
                    idx = next;
                    nested
                } else {
                    Value::Null
                }
            } else if v == "|" || v == ">" {
                let (text, next) = parse_block_scalar(lines, idx, base_indent, v == ">");
                idx = next;
                Value::String(text)
            } else {
                parse_scalar(v)
            };
            map.insert(key, val);

            while idx < lines.len() && lines[idx].indent >= item_indent {
                if lines[idx].indent == base_indent && (lines[idx].text.starts_with("- ") || lines[idx].text == "-") {
                    break;
                }
                let sub_indent = lines[idx].indent;
                if let Some((sk, sv)) = split_key_value(&lines[idx].text) {
                    let skey = unquote(sk.trim());
                    idx += 1;
                    let sval = if sv.is_empty() {
                        if idx < lines.len() && lines[idx].indent > sub_indent {
                            let (nested, next) = parse_block(lines, idx, lines[idx].indent)?;
                            idx = next;
                            nested
                        } else {
                            Value::Null
                        }
                    } else if sv == "|" || sv == ">" {
                        let (text, next) = parse_block_scalar(lines, idx, sub_indent, sv == ">");
                        idx = next;
                        Value::String(text)
                    } else {
                        parse_scalar(sv)
                    };
                    map.insert(skey, sval);
                } else {
                    break;
                }
            }
            arr.push(Value::Object(map));
        } else {
            arr.push(parse_scalar(rest));
            idx += 1;
        }
    }
    Ok((Value::Array(arr), idx))
}

fn parse_mapping(lines: &[Line], mut idx: usize, base_indent: usize) -> Result<(Value, usize)> {
    let mut map = Map::new();
    while idx < lines.len() {
        let line = &lines[idx];
        if line.indent < base_indent {
            break;
        }
        if line.indent > base_indent {
            break;
        }
        if line.text.starts_with("- ") || line.text == "-" {
            break;
        }
        let Some((k, v)) = split_key_value(&line.text) else {
            return Err(anyhow!("expected 'key: value' at '{}'", line.text));
        };
        let key = unquote(k.trim());
        idx += 1;
        let val = if v.is_empty() {
            if idx < lines.len() && lines[idx].indent > base_indent {
                let (nested, next) = parse_block(lines, idx, lines[idx].indent)?;
                idx = next;
                nested
            } else {
                Value::Null
            }
        } else if v == "|" || v == ">" {
            let (text, next) = parse_block_scalar(lines, idx, base_indent, v == ">");
            idx = next;
            Value::String(text)
        } else {
            parse_scalar(v)
        };
        map.insert(key, val);
    }
    Ok((Value::Object(map), idx))
}

fn parse_block_scalar(lines: &[Line], mut idx: usize, parent_indent: usize, folded: bool) -> (String, usize) {
    let mut out = Vec::new();
    let mut block_indent: Option<usize> = None;
    while idx < lines.len() {
        let line = &lines[idx];
        if line.indent <= parent_indent {
            break;
        }
        let bi = *block_indent.get_or_insert(line.indent);
        let pad = " ".repeat(line.indent.saturating_sub(bi));
        out.push(format!("{pad}{}", line.raw_no_indent));
        idx += 1;
    }
    let joined = if folded { out.join(" ") } else { out.join("\n") };
    (joined, idx)
}

fn split_key_value(s: &str) -> Option<(&str, &str)> {
    let mut in_single = false;
    let mut in_double = false;
    for (idx, ch) in s.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            ':' if !in_single && !in_double => {
                let after = &s[idx + 1..];
                if after.is_empty() || after.starts_with(' ') || after.starts_with('\t') {
                    return Some((&s[..idx], after.trim()));
                }
            }
            _ => {}
        }
    }
    None
}

fn unquote(s: &str) -> String {
    if ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\''))) && s.len() >= 2 {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

fn parse_scalar(raw: &str) -> Value {
    let s = raw.trim();
    if s.is_empty() || s == "null" || s == "~" {
        return Value::Null;
    }
    if s == "true" {
        return Value::Bool(true);
    }
    if s == "false" {
        return Value::Bool(false);
    }
    if (s.starts_with('[') && s.ends_with(']')) || (s.starts_with('{') && s.ends_with('}')) {
        if let Ok(v) = serde_json::from_str::<Value>(s) {
            return v;
        }
        if s.starts_with('[') && s.ends_with(']') {
            let inner = s[1..s.len() - 1].trim();
            if inner.is_empty() {
                return Value::Array(Vec::new());
            }
            return Value::Array(inner.split(',').map(|p| parse_scalar(p.trim())).collect());
        }
    }
    if (s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')) {
        return Value::String(unquote(s));
    }
    if let Ok(i) = s.parse::<i64>() {
        return Value::Number(Number::from(i));
    }
    if let Ok(f) = s.parse::<f64>()
        && let Some(num) = Number::from_f64(f)
    {
        return Value::Number(num);
    }
    Value::String(s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_yaml_pipeline_spec() {
        let yaml = r#"
name: demo
max_iterations: 3
stages:
  - stage_id: architect
    role: architect
    preferred_model: qwen2.5
    required_mcp_tools: [read_file, list_dir]
    system_prompt: |
      Design the module cleanly.
    timeout_ms: 15000
    max_tokens: 1024
"#;
        let val = parse_yaml_or_json(yaml).unwrap();
        assert_eq!(val["name"], "demo");
        assert_eq!(val["max_iterations"], 3);
        assert_eq!(val["stages"][0]["stage_id"], "architect");
        assert_eq!(val["stages"][0]["required_mcp_tools"][0], "read_file");
        assert_eq!(val["stages"][0]["timeout_ms"], 15000);
    }
}
