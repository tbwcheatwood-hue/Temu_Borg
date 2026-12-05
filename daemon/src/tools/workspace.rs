//! Deterministic workspace tool belt.
//!
//! Every path is resolved through the sandbox jail. Listings honor `.gitignore`
//! and never walk `.git/`, `node_modules/`, `target/`, or `.temu_borg/`.
//! Reads are line-numbered and capped so a 6 GB GPU is not asked to cache a
//! whole tree.

use super::sandbox::{self, CommandReport, SandboxPolicy};
use regex::Regex;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::time::Duration;

pub const MAX_READ_LINES: usize = 250;
pub const MAX_LIST_RESULTS: usize = 200;
pub const MAX_SEARCH_MATCHES: usize = 80;
const MAX_SEARCH_FILE: u64 = 1_048_576;
const LINE_CAP: usize = 400;

pub fn list_files(root: &Path, glob: &str, max_results: usize) -> Result<String, String> {
    let max_results = clamp_positive(max_results, MAX_LIST_RESULTS, 500);
    let pattern = if glob.trim().is_empty() { "**/*" } else { glob.trim() };
    let rules = load_ignore(root);
    let mut found = Vec::new();
    let mut truncated = false;
    walk_files(root, &rules, &mut |rel| {
        if !glob_match(pattern, rel) {
            return Ok(());
        }
        if found.len() >= max_results {
            truncated = true;
            return Err("cap".into());
        }
        found.push(rel.to_string());
        Ok(())
    })?;
    found.sort();
    if found.is_empty() {
        return Ok("(no files)".into());
    }
    if truncated {
        found.push("[truncated]".into());
    }
    Ok(found.join("\n"))
}

pub fn search_code(root: &Path, pattern: &str, path: &str, max_matches: usize) -> Result<String, String> {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return Err("regex is empty".into());
    }
    if pattern.len() > 200 {
        return Err("regex is too long".into());
    }
    let re = Regex::new(pattern).map_err(|e| format!("invalid regex: {e}"))?;
    let max_matches = clamp_positive(max_matches, 40, MAX_SEARCH_MATCHES);
    let start = if path.trim().is_empty() { "." } else { path.trim() };
    let anchor = sandbox::resolve(root, start)?;
    let rules = load_ignore(root);
    let mut hits = Vec::new();
    let mut truncated = false;
    let mut consider = |rel: &str, file: &Path| -> Result<(), String> {
        if hits.len() >= max_matches {
            truncated = true;
            return Err("cap".into());
        }
        if file.metadata().map(|m| m.len() > MAX_SEARCH_FILE).unwrap_or(true) {
            return Ok(());
        }
        let opened = File::open(file).map_err(|e| e.to_string())?;
        let reader = BufReader::new(opened);
        for (idx, line) in reader.lines().enumerate() {
            if hits.len() >= max_matches {
                truncated = true;
                return Err("cap".into());
            }
            let Ok(line) = line else {
                return Ok(());
            };
            if line.contains('\0') {
                return Ok(());
            }
            if re.is_match(&line) {
                hits.push(format!("{rel}:{}: {}", idx + 1, clip_line(&line, 200)));
            }
        }
        Ok(())
    };
    if anchor.is_file() {
        let rel = rel_from(root, &anchor);
        if !ignored(&rules, &rel, false) {
            let _ = consider(&rel, &anchor);
        }
    } else if anchor.is_dir() {
        let root_canon = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
        let prefix = rel_from(&root_canon, &anchor);
        walk_files(root, &rules, &mut |rel| {
            if prefix != "." && rel != prefix && !rel.starts_with(&(prefix.clone() + "/")) {
                return Ok(());
            }
            let file = root.join(rel);
            consider(rel, &file)
        })?;
    } else {
        return Err(format!("{start} does not exist"));
    }
    if hits.is_empty() {
        return Ok("(no matches)".into());
    }
    if truncated {
        hits.push("[truncated]".into());
    }
    Ok(hits.join("\n"))
}

pub fn read_file_window(root: &Path, user_path: &str, start_line: usize, end_line: usize) -> Result<String, String> {
    let path = sandbox::resolve(root, user_path)?;
    if !path.is_file() {
        return Err(format!("{user_path} is not a file"));
    }
    let start = start_line.max(1);
    let mut end = end_line.max(start);
    if end - start + 1 > MAX_READ_LINES {
        end = start + MAX_READ_LINES - 1;
    }
    let file = File::open(&path).map_err(|e| e.to_string())?;
    let reader = BufReader::new(file);
    let mut total = 0usize;
    let mut body = String::new();
    for (idx, line) in reader.lines().enumerate() {
        total = idx + 1;
        let Ok(line) = line else {
            return Err(format!("{user_path} is not valid UTF-8"));
        };
        if total >= start && total <= end {
            body.push_str(&format!("{total}|{}\n", clip_line(&line, LINE_CAP)));
        }
    }
    if total == 0 {
        return Ok("total_lines: 0\nshowing: 0-0\n".into());
    }
    let shown_end = end.min(total);
    let shown_start = if start > total { total } else { start };
    Ok(format!("total_lines: {total}\nshowing: {shown_start}-{shown_end}\n{body}"))
}

pub fn edit_block(root: &Path, user_path: &str, search: &str, replace: &str, max_write: usize) -> Result<String, String> {
    if search.is_empty() {
        return Err("search_block is empty; write_file replaces a whole file".into());
    }
    let path = sandbox::resolve(root, user_path)?;
    if !path.is_file() {
        return Err(format!("{user_path} is not a file"));
    }
    let len = path.metadata().map(|m| m.len() as usize).unwrap_or(0);
    if len > max_write {
        return Err(format!("{user_path} exceeds {max_write} bytes"));
    }
    let current = std::fs::read_to_string(&path).map_err(|e| format!("{user_path} is not valid UTF-8: {e}"))?;
    let updated = apply_search(&current, search, replace)?;
    if updated.len() > max_write {
        return Err(format!("edited content exceeds {max_write} bytes"));
    }
    sandbox::write_file(root, user_path, &updated, max_write)?;
    Ok(format!("edited {user_path}"))
}

pub fn delete_file(root: &Path, user_path: &str) -> Result<String, String> {
    let path = sandbox::resolve(root, user_path)?;
    if path.is_dir() {
        return Err("refusing to delete a directory; delete_file removes one file".into());
    }
    if !path.is_file() {
        return Err(format!("{user_path} does not exist"));
    }
    std::fs::remove_file(&path).map_err(|e| e.to_string())?;
    Ok(format!("deleted {user_path}"))
}

pub async fn run_command_report(
    policy: &SandboxPolicy,
    command: &str,
    cwd: Option<&str>,
    timeout_secs: Option<u64>,
) -> Result<CommandReport, String> {
    let timeout = timeout_secs.map(|secs| Duration::from_secs(secs.clamp(1, 600)));
    sandbox::run_command_json(policy, command, cwd, timeout).await
}

fn apply_search(current: &str, search: &str, replace: &str) -> Result<String, String> {
    let exact = current.matches(search).count();
    if exact == 1 {
        return Ok(current.replacen(search, replace, 1));
    }
    if exact > 1 {
        return Err(ambiguous_message(current, search, exact));
    }
    match whitespace_span(current, search) {
        WsFind::Unique { start, end } => {
            let mut updated = String::with_capacity(current.len() + replace.len());
            updated.push_str(&current[..start]);
            updated.push_str(replace);
            updated.push_str(&current[end..]);
            Ok(updated)
        }
        WsFind::Ambiguous(count) => Err(ambiguous_message(current, search, count)),
        WsFind::Missing => Err(missing_message(current, search)),
    }
}

enum WsFind {
    Unique { start: usize, end: usize },
    Ambiguous(usize),
    Missing,
}

fn whitespace_span(haystack: &str, needle: &str) -> WsFind {
    let hay = token_spans(haystack);
    let needle_tokens: Vec<&str> = needle.split_whitespace().collect();
    if needle_tokens.is_empty() || hay.len() < needle_tokens.len() {
        return WsFind::Missing;
    }
    let mut hits = Vec::new();
    for i in 0..=hay.len() - needle_tokens.len() {
        let matched = hay[i..i + needle_tokens.len()]
            .iter()
            .zip(needle_tokens.iter())
            .all(|(token, want)| token.text == *want);
        if matched {
            hits.push(i);
        }
    }
    match hits.len() {
        0 => WsFind::Missing,
        1 => {
            let start_tok = &hay[hits[0]];
            let end_tok = &hay[hits[0] + needle_tokens.len() - 1];
            WsFind::Unique { start: start_tok.start, end: end_tok.end }
        }
        n => WsFind::Ambiguous(n),
    }
}

struct Tok<'a> {
    text: &'a str,
    start: usize,
    end: usize,
}

fn token_spans(text: &str) -> Vec<Tok<'_>> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        spans.push(Tok { text: &text[start..i], start, end: i });
    }
    spans
}

fn ambiguous_message(file: &str, search: &str, count: usize) -> String {
    format!(
        "search_block matched {count} times; provide a longer unique snippet.\n{}",
        context_block(file, search)
    )
}

fn missing_message(file: &str, search: &str) -> String {
    format!("search_block was not found.\n{}", context_block(file, search))
}

fn context_block(file: &str, search: &str) -> String {
    let mut out = String::from("--- search_block ---\n");
    for (n, line) in search.lines().take(8).enumerate() {
        out.push_str(&format!("{:>4}|{}\n", n + 1, clip_line(line, 200)));
    }
    let probe = search.split_whitespace().next().unwrap_or("");
    let lines: Vec<&str> = file.lines().collect();
    let idx = if probe.is_empty() {
        0
    } else {
        lines.iter().position(|line| line.contains(probe)).unwrap_or(0)
    };
    let from = idx.saturating_sub(2);
    let to = (idx + 4).min(lines.len());
    out.push_str("--- nearby file context ---\n");
    for (offset, line) in lines[from..to].iter().enumerate() {
        out.push_str(&format!("{:>4}|{}\n", from + offset + 1, clip_line(line, 200)));
    }
    out
}

struct Rule {
    negated: bool,
    dir_only: bool,
    anchored: bool,
    body: String,
}

fn load_ignore(root: &Path) -> Vec<Rule> {
    let mut rules = Vec::new();
    for name in [".git", "node_modules", "target", ".temu_borg"] {
        rules.push(Rule { negated: false, dir_only: true, anchored: false, body: name.into() });
    }
    let Ok(text) = std::fs::read_to_string(root.join(".gitignore")) else {
        return rules;
    };
    for raw in text.lines() {
        let mut line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let negated = if let Some(rest) = line.strip_prefix('!') {
            line = rest.trim();
            true
        } else {
            false
        };
        if line.is_empty() {
            continue;
        }
        let dir_only = line.ends_with('/');
        let body = line.trim_end_matches('/').trim_start_matches('/');
        if body.is_empty() {
            continue;
        }
        let anchored = raw.trim().trim_start_matches('!').trim().starts_with('/');
        rules.push(Rule {
            negated,
            dir_only,
            anchored,
            body: body.to_string(),
        });
    }
    rules
}

fn ignored(rules: &[Rule], rel: &str, is_dir: bool) -> bool {
    if rel.is_empty() || rel == "." {
        return false;
    }
    let mut skip = false;
    let mut acc = String::new();
    for (idx, part) in rel.split('/').enumerate() {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(part);
        let at_end = idx + 1 == rel.split('/').count();
        let as_dir = !at_end || is_dir;
        if rule_hit(rules, &acc, as_dir) {
            skip = true;
        }
    }
    skip
}

fn rule_hit(rules: &[Rule], rel: &str, is_dir: bool) -> bool {
    let mut matched = false;
    for rule in rules {
        if rule.dir_only && !is_dir {
            continue;
        }
        if rule_matches(rule, rel) {
            matched = !rule.negated;
        }
    }
    matched
}

fn rule_matches(rule: &Rule, rel: &str) -> bool {
    if rule.anchored {
        return glob_match(&rule.body, rel) || rel == rule.body;
    }
    if rule.body.contains('/') {
        return rel == rule.body || rel.ends_with(&format!("/{}", rule.body)) || glob_match(&rule.body, rel);
    }
    rel.split('/').any(|part| part == rule.body || glob_match(&rule.body, part))
}

fn walk_files(root: &Path, rules: &[Rule], visit: &mut dyn FnMut(&str) -> Result<(), String>) -> Result<(), String> {
    let root = std::fs::canonicalize(root).map_err(|e| format!("workspace unavailable: {e}"))?;
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) => return Err(e.to_string()),
        };
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            let meta = entry.metadata().ok();
            let file_type = entry.file_type().map_err(|e| e.to_string())?;
            if file_type.is_symlink() {
                continue;
            }
            let path = entry.path();
            let rel = rel_from(&root, &path);
            let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
            if ignored(rules, &rel, is_dir) {
                continue;
            }
            if is_dir {
                stack.push(path);
            } else if meta.as_ref().map(|m| m.is_file()).unwrap_or(false) {
                match visit(&rel) {
                    Ok(()) => {}
                    Err(message) if message == "cap" => return Ok(()),
                    Err(message) => return Err(message),
                }
            }
        }
    }
    Ok(())
}

fn rel_from(root: &Path, path: &Path) -> String {
    let rel = path
        .strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    if rel.is_empty() { ".".into() } else { rel }
}

pub(crate) fn glob_match(pattern: &str, text: &str) -> bool {
    if pattern.is_empty() || pattern == "**" || pattern == "**/*" {
        return !text.is_empty();
    }
    match_glob(pattern.as_bytes(), text.as_bytes())
}

fn match_glob(pat: &[u8], text: &[u8]) -> bool {
    if pat.is_empty() {
        return text.is_empty();
    }
    if pat.starts_with(b"**") {
        let rest = if pat.len() > 2 && pat[2] == b'/' { &pat[3..] } else { &pat[2..] };
        if rest.is_empty() {
            return true;
        }
        if match_glob(rest, text) {
            return true;
        }
        let mut i = 0;
        while i < text.len() {
            i += 1;
            if match_glob(rest, &text[i..]) {
                return true;
            }
        }
        return false;
    }
    if pat[0] == b'*' {
        let rest = &pat[1..];
        if match_glob(rest, text) {
            return true;
        }
        let mut i = 0;
        while i < text.len() && text[i] != b'/' {
            i += 1;
            if match_glob(rest, &text[i..]) {
                return true;
            }
        }
        return false;
    }
    if text.is_empty() {
        return false;
    }
    if pat[0] == b'?' {
        if text[0] == b'/' {
            return false;
        }
        return match_glob(&pat[1..], &text[1..]);
    }
    if pat[0] == text[0] {
        return match_glob(&pat[1..], &text[1..]);
    }
    false
}

fn clamp_positive(value: usize, default: usize, max: usize) -> usize {
    if value == 0 { default } else { value.min(max) }
}

fn clip_line(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        text.chars().take(max_chars).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::builtin::{run, Builtin};
    use serde_json::json;

    fn policy(root: &Path) -> SandboxPolicy {
        SandboxPolicy {
            root: root.to_path_buf(),
            denied: vec![],
            command_timeout: Duration::from_secs(30),
            max_output: 64 * 1024,
            max_write: 1_000_000,
            bwrap: false,
            allow_host_shell: true,
        }
    }

    #[test]
    fn edit_exact_whitespace_ambiguous_and_missing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha beta\nkeep\n").unwrap();
        edit_block(dir.path(), "a.txt", "alpha beta", "gamma", 10_000).unwrap();
        assert_eq!(std::fs::read_to_string(dir.path().join("a.txt")).unwrap(), "gamma\nkeep\n");

        std::fs::write(dir.path().join("b.txt"), "alpha   beta\nkeep\n").unwrap();
        edit_block(dir.path(), "b.txt", "alpha beta", "gamma", 10_000).unwrap();
        assert_eq!(std::fs::read_to_string(dir.path().join("b.txt")).unwrap(), "gamma\nkeep\n");

        std::fs::write(dir.path().join("c.txt"), "one\none\n").unwrap();
        let err = edit_block(dir.path(), "c.txt", "one", "two", 10_000).unwrap_err();
        assert!(err.contains("matched 2 times"), "{err}");
        assert!(err.contains("nearby file context"), "{err}");

        let missing = edit_block(dir.path(), "c.txt", "absent_token", "x", 10_000).unwrap_err();
        assert!(missing.contains("was not found"), "{missing}");
        assert!(missing.contains("nearby file context"), "{missing}");
    }

    #[test]
    fn rejects_path_traversal_for_reads_writes_and_deletes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("inside.txt"), "ok\n").unwrap();
        assert!(read_file_window(dir.path(), "../outside.txt", 1, 10).is_err());
        assert!(edit_block(dir.path(), "../outside.txt", "a", "b", 1000).is_err());
        assert!(sandbox::write_file(dir.path(), "../outside.txt", "nope", 1000).is_err());
        assert!(delete_file(dir.path(), "../outside.txt").is_err());
        assert!(read_file_window(dir.path(), "/etc/passwd", 1, 5).is_err());
        let window = read_file_window(dir.path(), "inside.txt", 1, 10).unwrap();
        assert!(window.contains("total_lines: 1"), "{window}");
        assert!(window.contains("1|ok"), "{window}");
    }

    #[test]
    fn list_files_respects_gitignore_and_caps() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::create_dir_all(dir.path().join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(dir.path().join("target")).unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "secret.txt\n").unwrap();
        std::fs::write(dir.path().join("secret.txt"), "hide").unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(dir.path().join("node_modules/pkg/index.js"), "x").unwrap();
        std::fs::write(dir.path().join("target/out"), "x").unwrap();
        std::fs::write(dir.path().join(".git/config"), "x").unwrap();
        let listed = list_files(dir.path(), "**/*", 50).unwrap();
        assert!(listed.contains("src/main.rs"), "{listed}");
        assert!(!listed.contains("secret.txt"), "{listed}");
        assert!(!listed.contains("node_modules"), "{listed}");
        assert!(!listed.contains("target/"), "{listed}");
        assert!(listed.lines().all(|line| line != ".git" && !line.starts_with(".git/") && line != ".git/config"), "{listed}");
    }

    #[tokio::test]
    async fn run_command_times_out_and_truncates_tail() {
        let dir = tempfile::tempdir().unwrap();
        let guard = policy(dir.path());
        let started = std::time::Instant::now();
        let timed = run_command_report(&guard, "sleep 30", None, Some(1)).await.unwrap();
        assert!(timed.timed_out, "{timed:?}");
        assert_eq!(timed.exit_code, -1);
        assert!(started.elapsed() < Duration::from_secs(8), "elapsed {:?}", started.elapsed());

        let script = "python3 -c 'print(\"\\n\".join(str(i) for i in range(150)))'";
        let report = run_command_report(&guard, script, None, Some(20)).await.unwrap();
        assert_eq!(report.exit_code, 0, "{}", report.stderr_tail);
        let lines: Vec<&str> = report.stdout_tail.lines().collect();
        assert_eq!(lines.len(), 100, "tail lines {}", lines.len());
        assert_eq!(lines[0], "50");
        assert_eq!(lines[99], "149");

        let result = run(Builtin::RunCommand, "c", &json!({"cmd": "printf hi", "timeout_secs": 5}), &guard).await;
        let parsed: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert!(result.ok, "{}", result.output);
        assert_eq!(parsed["stdout_tail"], "hi");
        assert_eq!(parsed["timed_out"], false);
    }
}
