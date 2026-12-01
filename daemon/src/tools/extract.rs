//! Pull a tool call out of plain model text.
//!
//! Local models that cannot use a server's tool API still follow a
//! structured prompt. This recovers the call from fenced JSON, tagged
//! blocks, or the first balanced object, and repairs a few unambiguous
//! formatting mistakes before parsing.

use super::format::ToolCall;
use serde_json::Value;

const PAIRS: &[(&str, &str)] = &[
    ("<tool_call>", "</tool_call>"),
    ("<function_call>", "</function_call>"),
    ("<toolcall>", "</toolcall>"),
    ("<tools>", "</tools>"),
    ("<tool>", "</tool>"),
];

/// First tool intent in `text`, if one can be recovered.
pub fn extract_call(text: &str, id: &str) -> Option<ToolCall> {
    // Reasoning traces are not tool calls. Search only what remains after them.
    search(&strip_think(text), id)
}

fn search(source: &str, id: &str) -> Option<ToolCall> {
    if let Some(call) = from_tagged(source, id) {
        return Some(call);
    }
    if let Some(call) = from_fences(source, id) {
        return Some(call);
    }
    if let Some(value) = parse_relaxed(source.trim()) {
        if let Some(call) = as_call(&value, id) {
            return Some(call);
        }
    }
    scan_objects(source, id)
}

fn strip_think(text: &str) -> String {
    let mut out = text.to_string();
    for (open, close) in [("<think>", "</think>"), ("<thinking>", "</thinking>")] {
        loop {
            let lower = out.to_ascii_lowercase();
            let Some(start) = lower.find(open) else { break };
            let after = start + open.len();
            if let Some(end) = lower[after..].find(close) {
                out.replace_range(start..after + end + close.len(), "");
            } else {
                out.replace_range(start.., "");
                break;
            }
        }
    }
    out
}

fn from_tagged(text: &str, id: &str) -> Option<ToolCall> {
    let lower = text.to_ascii_lowercase();
    for (open, close) in PAIRS {
        let mut search = 0;
        while let Some(start) = find_tag(&lower[search..], open) {
            let abs = search + start + open.len();
            if let Some(end) = find_tag(&lower[abs..], close) {
                let inner = text[abs..abs + end].trim();
                if let Some(value) = parse_relaxed(inner) {
                    if let Some(call) = as_call(&value, id) {
                        return Some(call);
                    }
                }
                if let Some(call) = loose_tagged(inner, id) {
                    return Some(call);
                }
                search = abs + end + close.len();
            } else {
                break;
            }
        }
    }
    None
}

/// Match a tag without treating `<tool` as the start of `<tools>` or `<tool_call>`.
fn find_tag(haystack: &str, tag: &str) -> Option<usize> {
    let mut search = 0;
    while let Some(pos) = haystack[search..].find(tag) {
        let abs = search + pos;
        let after = abs + tag.len();
        let next = haystack[after..].chars().next();
        if next.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
            search = abs + tag.len();
            continue;
        }
        return Some(abs);
    }
    None
}

fn loose_tagged(inner: &str, id: &str) -> Option<ToolCall> {
    let inner = inner.trim();
    let mut parts = inner.splitn(2, char::is_whitespace);
    let name = parts.next()?.trim();
    if !is_name(name) {
        return None;
    }
    let rest = parts.next().unwrap_or("").trim();
    let arguments = if rest.is_empty() {
        Value::Object(Default::default())
    } else if let Some(v) = parse_relaxed(rest) {
        if v.is_object() {
            v
        } else {
            return None;
        }
    } else {
        return None;
    };
    Some(ToolCall::new(id, name, arguments))
}

fn from_fences(text: &str, id: &str) -> Option<ToolCall> {
    let mut rest = text;
    while let Some(start) = rest.find("```") {
        let after = &rest[start + 3..];
        let after = after.strip_prefix("json").unwrap_or(after);
        let after = after.strip_prefix("JSON").unwrap_or(after);
        let after = after.trim_start_matches(['\r', '\n']);
        let end = after.find("```")?;
        if let Some(call) = as_call(&parse_relaxed(after[..end].trim())?, id) {
            return Some(call);
        }
        rest = &after[end + 3..];
    }
    None
}

fn scan_objects(text: &str, id: &str) -> Option<ToolCall> {
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '{' {
            i += 1;
            continue;
        }
        if let Some(end) = balanced_end(&chars, i) {
            let slice: String = chars[i..=end].iter().collect();
            if let Some(value) = parse_relaxed(&slice) {
                if let Some(call) = as_call(&value, id) {
                    return Some(call);
                }
            }
            i = end + 1;
        } else {
            break;
        }
    }
    None
}

fn balanced_end(chars: &[char], start: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escape = false;
    for (idx, ch) in chars.iter().enumerate().skip(start) {
        if escape {
            escape = false;
            continue;
        }
        match ch {
            '\\' if in_str => escape = true,
            '"' => in_str = !in_str,
            '{' if !in_str => depth += 1,
            '}' if !in_str => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn as_call(value: &Value, id: &str) -> Option<ToolCall> {
    let obj = value.as_object()?;
    if let Some(name) = obj.get("tool").and_then(|v| v.as_str()) {
        if is_name(name) {
            let args = obj.get("arguments").or_else(|| obj.get("args"));
            return Some(call_from(id, name, args));
        }
    }
    if let Some(name) = obj.get("name").and_then(|v| v.as_str()) {
        if is_name(name) && (obj.contains_key("arguments") || obj.contains_key("args")) {
            let args = obj.get("arguments").or_else(|| obj.get("args"));
            return Some(call_from(id, name, args));
        }
    }
    if let Some(func) = obj.get("function").and_then(|v| v.as_object()) {
        if let Some(name) = func.get("name").and_then(|v| v.as_str()) {
            if is_name(name) {
                return Some(call_from(id, name, func.get("arguments").or_else(|| func.get("args"))));
            }
        }
    }
    None
}

fn call_from(id: &str, name: &str, args: Option<&Value>) -> ToolCall {
    match coerce_args(args.cloned()) {
        Ok(arguments) => ToolCall::new(id, name, arguments),
        Err(raw) => ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: Value::Null,
            arguments_raw: raw,
            parse_error: Some("arguments were not a JSON object".into()),
        },
    }
}

fn coerce_args(value: Option<Value>) -> Result<Value, String> {
    match value {
        None | Some(Value::Null) => Ok(Value::Object(Default::default())),
        Some(Value::Object(map)) => Ok(Value::Object(map)),
        Some(Value::String(s)) => match parse_relaxed(&s) {
            Some(Value::Object(map)) => Ok(Value::Object(map)),
            _ => Err(s),
        },
        Some(other) => Err(other.to_string()),
    }
}

fn is_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    !name.is_empty()
        && name.len() <= 80
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Parse JSON, repairing a few defects small models emit.
pub fn parse_relaxed(input: &str) -> Option<Value> {
    let text = input.trim();
    if text.is_empty() {
        return None;
    }
    let repaired = repair(text);
    serde_json::from_str(&repaired).ok()
}

fn repair(input: &str) -> String {
    let mut s = input
        .replace('\u{FF5B}', "{")
        .replace('\u{FF5D}', "}")
        .replace('\u{FF1A}', ":")
        .replace('\u{FF0C}', ",")
        .replace(['\u{201C}', '\u{201D}'], "\"")
        .replace(['\u{2018}', '\u{2019}'], "'");
    s = strip_trailing_commas(&s);
    if let Ok(v) = serde_json::from_str::<Value>(&s) {
        return serde_json::to_string(&v).unwrap_or(s);
    }
    if s.contains('\'') && !s.contains("\\\"") {
        let swapped = swap_single_quotes(&s);
        if serde_json::from_str::<Value>(&swapped).is_ok() {
            s = swapped;
        }
    }
    if serde_json::from_str::<Value>(&s).is_err() {
        let quoted = quote_bare_keys(&s);
        if serde_json::from_str::<Value>(&quoted).is_ok() {
            s = quoted;
        }
    }
    s
}

fn strip_trailing_commas(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::new();
    let mut in_str = false;
    let mut escape = false;
    for (i, ch) in chars.iter().enumerate() {
        if escape {
            escape = false;
            out.push(*ch);
            continue;
        }
        if *ch == '\\' && in_str {
            escape = true;
            out.push(*ch);
            continue;
        }
        if *ch == '"' {
            in_str = !in_str;
            out.push(*ch);
            continue;
        }
        if !in_str && *ch == ',' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && (chars[j] == '}' || chars[j] == ']') {
                continue;
            }
        }
        out.push(*ch);
    }
    out
}

fn swap_single_quotes(input: &str) -> String {
    let mut out = String::new();
    let mut in_single = false;
    for ch in input.chars() {
        if ch == '\'' {
            in_single = !in_single;
            out.push('"');
        } else {
            out.push(ch);
        }
    }
    let _ = in_single;
    out
}

fn quote_bare_keys(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    let mut in_str = false;
    let mut escape = false;
    while i < chars.len() {
        let ch = chars[i];
        if escape {
            escape = false;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '\\' && in_str {
            escape = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' {
            in_str = !in_str;
            out.push(ch);
            i += 1;
            continue;
        }
        if !in_str && (ch == '{' || ch == ',') {
            out.push(ch);
            i += 1;
            while i < chars.len() && chars[i].is_whitespace() {
                out.push(chars[i]);
                i += 1;
            }
            if i < chars.len() && (chars[i].is_ascii_alphabetic() || chars[i] == '_') {
                let start = i;
                i += 1;
                while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let mut j = i;
                while j < chars.len() && chars[j].is_whitespace() {
                    j += 1;
                }
                if j < chars.len() && chars[j] == ':' {
                    out.push('"');
                    for c in &chars[start..i] {
                        out.push(*c);
                    }
                    out.push('"');
                    continue;
                }
                for c in &chars[start..i] {
                    out.push(*c);
                }
                continue;
            }
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fenced_and_tagged_and_repaired_json() {
        let a = extract_call("```json\n{\"tool\":\"read_file\",\"args\":{\"path\":\"a.rs\",}}\n```", "1").unwrap();
        assert_eq!(a.name, "read_file");
        assert_eq!(a.arguments["path"], "a.rs");

        let b = extract_call("<tool_call>\n{'tool': 'list_dir', 'args': {'path': '.'}}\n</tool_call>", "2").unwrap();
        assert_eq!(b.name, "list_dir");

        let qwen = extract_call("<tools>\n{\n  \"name\": \"list_dir\",\n  \"arguments\": {\n    \"path\": \".\"\n  }\n}\n</tools>", "4").unwrap();
        assert_eq!(qwen.name, "list_dir");
        assert_eq!(qwen.arguments["path"], ".");

        let c = extract_call("note {name: \"write_file\", arguments: {path: \"b.txt\", content: \"hi\"}}", "3").unwrap();
        assert_eq!(c.name, "write_file");
        assert_eq!(c.arguments["content"], "hi");
    }

    #[test]
    fn ignores_think_blocks_and_prose() {
        let raw = "<think>{\"tool\":\"read_file\",\"args\":{\"path\":\"secret\"}}</think>\nhello there";
        assert!(extract_call(raw, "1").is_none());
    }
}
