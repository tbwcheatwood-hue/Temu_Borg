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

/// A fenced or tagged reply that names a tool but is not valid JSON.
///
/// The agent loop returns this as a tool result so the model can correct the
/// call instead of ending the turn.
pub fn structured_parse_error(text: &str, id: &str) -> Option<ToolCall> {
    let source = strip_think(text);
    if !extract_calls(&source, id).is_empty() {
        return None;
    }
    if !looks_like_broken_call(&source) {
        return None;
    }
    let raw: String = source.chars().take(500).collect();
    Some(ToolCall {
        id: id.to_string(),
        name: "tool_call".into(),
        arguments: Value::Null,
        arguments_raw: raw,
        parse_error: Some(
            "could not parse a tool call. Reply with one JSON object {\"tool\":\"<name>\",\"arguments\":{...}} and no other text."
                .into(),
        ),
    })
}

/// First tool intent in `text`, if one can be recovered.
pub fn extract_call(text: &str, id: &str) -> Option<ToolCall> {
    extract_calls(text, id).into_iter().next()
}

/// Every tool intent in `text`. Tagged blocks, fenced JSON, a bare object or
/// array, and a `tool_calls` list are all accepted. Identical calls collapse
/// to one so a fenced copy of the same object is not executed twice.
pub fn extract_calls(text: &str, id_prefix: &str) -> Vec<ToolCall> {
    let source = strip_think(text);
    let mut found = Vec::new();
    found.extend(tagged_all(&source));
    found.extend(xml_function_all(&source));
    found.extend(fence_all(&source));
    found.extend(bracket_all(&source));
    if found.is_empty()
        && let Some(value) = parse_relaxed(source.trim())
    {
        found.extend(values_to_calls(&value));
    }
    if found.is_empty() {
        // A call recovered by scanning for the first balanced object is only
        // trusted when there is no significant prose outside it. A model that
        // is talking about a tool (e.g. "I will call {\"tool\":...}") is not
        // making a tool call. Tagged/fenced/bracket forms and whole-document
        // JSON are explicit and bypass this check.
        if prose_outside_objects(&source) == 0 {
            found.extend(scan_all(&source));
        }
    }
    dedup_calls(found, id_prefix)
}

/// Returns true when the visible reply looks like a malformed or unclosed tool call
/// rather than a normal plain-text response.
pub(crate) fn looks_like_broken_call(text: &str) -> bool {
    let cleaned = strip_think(text);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("<tool_call")
        || lower.contains("<function_call")
        || lower.contains("<toolcall")
        || lower.contains("[tool_call]")
        || lower.contains("<function=")
    {
        return true;
    }
    (trimmed.starts_with('{') || trimmed.starts_with("```"))
        && (lower.contains("\"tool\"")
            || lower.contains("\"arguments\"")
            || lower.contains("\"args\"")
            || (lower.contains("\"name\"") && lower.contains("\"function\"")))
}

/// Characters that sit outside JSON objects. A long answer that merely
/// mentions a call stays prose; a reply that is the call itself does not.
pub fn prose_outside_objects(text: &str) -> usize {
    let source = strip_think(text);
    let chars: Vec<char> = source.chars().collect();
    let mut i = 0;
    let mut n = 0usize;
    while i < chars.len() {
        if chars[i] == '{'
            && let Some(end) = balanced_end(&chars, i)
        {
            i = end + 1;
            continue;
        }
        if !chars[i].is_whitespace() {
            n += 1;
        }
        i += 1;
    }
    n
}

fn dedup_calls(found: Vec<ToolCall>, id_prefix: &str) -> Vec<ToolCall> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for call in found {
        if call.name.is_empty() {
            continue;
        }
        let key = format!("{}\n{}", call.name, call.arguments_raw);
        if !seen.insert(key) {
            continue;
        }
        out.push(call);
    }
    let single = out.len() == 1;
    for (n, call) in out.iter_mut().enumerate() {
        call.id = if single {
            id_prefix.to_string()
        } else {
            format!("{id_prefix}_{n}")
        };
    }
    out
}

fn values_to_calls(value: &Value) -> Vec<ToolCall> {
    if let Some(items) = value.as_array() {
        let mut out = Vec::new();
        for item in items {
            out.extend(values_to_calls(item));
        }
        return out;
    }
    if let Some(call) = as_call(value, "call") {
        return vec![call];
    }
    let Some(items) = value.get("tool_calls").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        if let Some(call) = as_call(item, "call") {
            out.push(call);
        } else {
            out.extend(values_to_calls(item));
        }
    }
    out
}

fn tagged_all(text: &str) -> Vec<ToolCall> {
    let lower = text.to_ascii_lowercase();
    let mut out = Vec::new();
    for (open, close) in PAIRS {
        let mut search_from = 0;
        while let Some(start) = find_tag(&lower[search_from..], open) {
            let abs = search_from + start + open.len();
            let Some(end) = find_tag(&lower[abs..], close) else { break };
            let inner = text[abs..abs + end].trim();
            if let Some(value) = parse_relaxed(inner) {
                out.extend(values_to_calls(&value));
            } else {
                let xml = xml_function_all(inner);
                if !xml.is_empty() {
                    out.extend(xml);
                } else if let Some(call) = loose_tagged(inner, "call") {
                    out.push(call);
                }
            }
            search_from = abs + end + close.len();
        }
    }
    out
}

fn xml_function_all(text: &str) -> Vec<ToolCall> {
    let lower = text.to_ascii_lowercase();
    let open_prefix = "<function=";
    let close_tag = "</function>";
    let mut search_from = 0;
    let mut out = Vec::new();
    while let Some(rel_start) = lower[search_from..].find(open_prefix) {
        let name_start = search_from + rel_start + open_prefix.len();
        let Some(rel_gt) = lower[name_start..].find('>') else {
            break;
        };
        let raw_name = text[name_start..name_start + rel_gt].trim();
        let body_start = name_start + rel_gt + 1;
        let Some(rel_end) = find_tag(&lower[body_start..], close_tag) else {
            break;
        };
        if is_name(raw_name) {
            let body = &text[body_start..body_start + rel_end];
            let args = parse_xml_parameters(body);
            out.push(ToolCall::new("call", raw_name, Value::Object(args)));
        }
        search_from = body_start + rel_end + close_tag.len();
    }
    out
}

fn parse_xml_parameters(body: &str) -> serde_json::Map<String, Value> {
    let lower = body.to_ascii_lowercase();
    let open_prefix = "<parameter=";
    let close_tag = "</parameter>";
    let mut search_from = 0;
    let mut args = serde_json::Map::new();
    while let Some(rel_start) = lower[search_from..].find(open_prefix) {
        let key_start = search_from + rel_start + open_prefix.len();
        let Some(rel_gt) = lower[key_start..].find('>') else {
            break;
        };
        let key = body[key_start..key_start + rel_gt].trim();
        let val_start = key_start + rel_gt + 1;
        let Some(rel_end) = find_tag(&lower[val_start..], close_tag) else {
            break;
        };
        if is_name(key) {
            let raw_val = &body[val_start..val_start + rel_end];
            args.insert(key.to_string(), parse_xml_param_value(raw_val));
        }
        search_from = val_start + rel_end + close_tag.len();
    }
    args
}

fn parse_xml_param_value(raw: &str) -> Value {
    let stripped = raw
        .strip_prefix("\r\n")
        .or_else(|| raw.strip_prefix('\n'))
        .unwrap_or(raw);
    let stripped = stripped
        .strip_suffix("\r\n")
        .or_else(|| stripped.strip_suffix('\n'))
        .unwrap_or(stripped);
    let trimmed = stripped.trim();
    if (trimmed.starts_with('{')
        || trimmed.starts_with('[')
        || matches!(trimmed, "true" | "false" | "null")
        || trimmed
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit() || c == '-'))
        && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
        && !parsed.is_string()
    {
        return parsed;
    }
    Value::String(stripped.to_string())
}

fn fence_all(text: &str) -> Vec<ToolCall> {
    let mut rest = text;
    let mut out = Vec::new();
    while let Some(start) = rest.find("```") {
        let mut after = &rest[start + 3..];
        after = after.trim_start();
        if let Some(stripped) = after.strip_prefix("json").or_else(|| after.strip_prefix("JSON")) {
            after = stripped.trim_start();
        }
        let Some(end) = after.find("```") else { break };
        if let Some(value) = parse_relaxed(after[..end].trim()) {
            out.extend(values_to_calls(&value));
        }
        rest = &after[end + 3..];
    }
    out
}

fn bracket_all(text: &str) -> Vec<ToolCall> {
    let lower = text.to_ascii_lowercase();
    let open = "[tool_call]";
    let close = "[/tool_call]";
    let mut search_from = 0;
    let mut out = Vec::new();
    while let Some(start) = lower[search_from..].find(open) {
        let abs = search_from + start + open.len();
        let Some(end) = lower[abs..].find(close) else { break };
        let inner = text[abs..abs + end].trim();
        if let Some(value) = parse_relaxed(inner) {
            out.extend(values_to_calls(&value));
        }
        search_from = abs + end + close.len();
    }
    out
}

fn scan_all(text: &str) -> Vec<ToolCall> {
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    let mut out = Vec::new();
    while i < chars.len() {
        if chars[i] != '{' {
            i += 1;
            continue;
        }
        if let Some(end) = balanced_end(&chars, i) {
            let slice: String = chars[i..=end].iter().collect();
            if let Some(value) = parse_relaxed(&slice) {
                let calls = values_to_calls(&value);
                if !calls.is_empty() {
                    out.extend(calls);
                    i = end + 1;
                    continue;
                }
            }
            i += 1;
        } else {
            break;
        }
    }
    out
}

pub(crate) fn strip_think(text: &str) -> String {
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
    } else {
        parse_relaxed(rest).filter(|v| v.is_object())?
    };
    Some(ToolCall::new(id, name, arguments))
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
    if let Some(name) = obj.get("tool").and_then(|v| v.as_str())
        && is_name(name)
    {
        let args = obj.get("arguments").or_else(|| obj.get("args"));
        return Some(call_from(id, name, args));
    }
    if let Some(name) = obj.get("name").and_then(|v| v.as_str())
        && is_name(name)
        && (obj.contains_key("arguments") || obj.contains_key("args"))
    {
        let args = obj.get("arguments").or_else(|| obj.get("args"));
        return Some(call_from(id, name, args));
    }
    if let Some(func) = obj.get("function").and_then(|v| v.as_object())
        && let Some(name) = func.get("name").and_then(|v| v.as_str())
        && is_name(name)
    {
        return Some(call_from(id, name, func.get("arguments").or_else(|| func.get("args"))));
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

        let c = extract_call("note {name: \"write_file\", arguments: {path: \"b.txt\", content: \"hi\"}}", "3");
        assert!(c.is_none(), "prose before a JSON object is not a tool call");
    }

    #[test]
    fn recovers_a_tool_calls_list_and_a_bracket_wrapper_once() {
        let wrapped = r#"{"tool_calls":[{"name":"list_dir","arguments":{"path":"."}},{"name":"list_dir","arguments":{"path":"."}}]}"#;
        let calls = extract_calls(wrapped, "c");
        assert_eq!(calls.len(), 1, "the same call is not dispatched twice");
        assert_eq!(calls[0].name, "list_dir");
        assert_eq!(calls[0].arguments["path"], ".");

        let bracket = "[TOOL_CALL]\n{\"tool\":\"read_file\",\"arguments\":{\"path\":\"a.txt\"}}\n[/TOOL_CALL]";
        let calls = extract_calls(bracket, "b");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "read_file");
        assert_eq!(calls[0].id, "b");
    }

    #[test]
    fn extracts_a_tool_call_that_follows_a_think_block() {
        let raw = "<think>I should edit the file, not describe it.</think>\n```json\n{\"tool\":\"edit_file\",\"arguments\":{\"path\":\"a.rs\",\"search_block\":\"old\",\"replace_block\":\"new\",}}\n```";
        let call = extract_call(raw, "t").unwrap();
        assert_eq!(call.name, "edit_file");
        assert_eq!(call.arguments["path"], "a.rs");
        assert_eq!(call.arguments["search_block"], "old");
        assert!(call.parse_error.is_none());
    }

    #[test]
    fn broken_fence_is_a_structured_parse_error() {
        let raw = "```json\n{\"tool\":\"read_file\",\"arguments\":{\"path\":\n```";
        assert!(extract_call(raw, "e").is_none());
        let err = structured_parse_error(raw, "e").unwrap();
        assert_eq!(err.name, "tool_call");
        assert!(err.parse_error.unwrap().contains("could not parse"));
    }

    #[test]
    fn ignores_think_blocks_and_prose() {
        let raw = "<think>{\"tool\":\"read_file\",\"args\":{\"path\":\"secret\"}}</think>\nhello there";
        assert!(extract_call(raw, "1").is_none());
    }

    #[test]
    fn prose_mentioning_a_json_tool_is_not_a_call() {
        // The model is talking about a tool, not calling one. Significant
        // prose outside the JSON object means it is not a tool call.
        let raw = "I will read the file by calling {\"tool\": \"read_file\", \"arguments\": {\"path\": \"secret.txt\"}} now.";
        assert!(extract_call(raw, "1").is_none());
    }

    #[test]
    fn bare_object_without_prose_is_still_a_call() {
        // A reply that is exactly the JSON object (no prose outside) is a call.
        let raw = "{\"tool\": \"read_file\", \"arguments\": {\"path\": \"a.txt\"}}";
        let call = extract_call(raw, "1").unwrap();
        assert_eq!(call.name, "read_file");
    }

    #[test]
    fn parses_xml_function_calls_wrapped_and_bare() {
        let wrapped = "<tool_call>\n<function=list_dir>\n<parameter=path>.</parameter>\n</function>\n</tool_call>";
        let calls = extract_calls(wrapped, "x");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "list_dir");
        assert_eq!(calls[0].arguments["path"], ".");

        let bare = "<function=qr_generate><parameter=text>hi</parameter><parameter=size>256</parameter></function>";
        let calls = extract_calls(bare, "y");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "qr_generate");
        assert_eq!(calls[0].arguments["text"], "hi");
        assert_eq!(calls[0].arguments["size"], 256);
    }

    #[test]
    fn detects_broken_calls_without_flagging_plain_prose() {
        assert!(!looks_like_broken_call("Hello!"));
        assert!(!looks_like_broken_call("Here is JSON: {\"name\": \"Alice\"}"));
        assert!(!looks_like_broken_call("<think>{\"tool\":\"list_dir\"}</think>Hello!"));
        assert!(!looks_like_broken_call(
            "I will read the file by calling {\"tool\": \"read_file\", \"arguments\": {\"path\": \"secret.txt\"}} now."
        ));
        assert!(looks_like_broken_call("<tool_call>{\"tool\":\"list_dir\", bad"));
        assert!(looks_like_broken_call("{\"tool\":\"list_dir\",\"arguments\":{"));
    }
}
