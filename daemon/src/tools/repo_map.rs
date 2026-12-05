//! In-memory workspace map. No embeddings and no extra model.
//!
//! The map is a file list plus top-level symbols, cached per workspace and
//! refreshed one file at a time after a tool edits it.

use super::workspace;
use regex::Regex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
const SCAN_CAP: usize = 400;
const FILE_CAP: u64 = 256 * 1024;

struct FileEntry {
    rel: String,
    symbols: Vec<String>,
}

struct Cached {
    files: Vec<FileEntry>,
}

fn cache() -> &'static Mutex<HashMap<PathBuf, Cached>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Cached>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Compact map, at most `budget` bytes.
pub fn compact(root: &Path, budget: usize) -> String {
    let Ok(root) = std::fs::canonicalize(root) else {
        return String::new();
    };
    let mut guard = cache().lock().unwrap_or_else(|err| err.into_inner());
    if !guard.contains_key(&root) {
        guard.insert(root.clone(), scan(&root));
    }
    let Some(cached) = guard.get(&root) else {
        return String::new();
    };
    render(&cached.files, budget.clamp(32, 4096))
}

/// Refresh one relative path after `write_file`, `edit_file`, or `delete_file`.
pub fn note_change(root: &Path, rel: &str) {
    let Ok(root) = std::fs::canonicalize(root) else {
        return;
    };
    let rel = rel.trim().trim_start_matches("./").replace('\\', "/");
    if rel.is_empty() || rel.contains("..") {
        return;
    }
    let mut guard = cache().lock().unwrap_or_else(|err| err.into_inner());
    let Some(cached) = guard.get_mut(&root) else {
        return;
    };
    cached.files.retain(|entry| entry.rel != rel);
    let path = root.join(&rel);
    if path.is_file()
        && let Some(entry) = read_entry(&path, &rel)
    {
        cached.files.push(entry);
        cached.files.sort_by(|a, b| a.rel.cmp(&b.rel));
    }
}

fn scan(root: &Path) -> Cached {
    let listed = workspace::list_files(root, "**/*", SCAN_CAP).unwrap_or_default();
    let mut files = Vec::new();
    for rel in listed.lines() {
        if rel.is_empty() || rel == "(no files)" || rel == "[truncated]" {
            continue;
        }
        let path = root.join(rel);
        if let Some(entry) = read_entry(&path, rel) {
            files.push(entry);
        }
    }
    files.sort_by(|a, b| a.rel.cmp(&b.rel));
    Cached { files }
}

fn read_entry(path: &Path, rel: &str) -> Option<FileEntry> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > FILE_CAP {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    Some(FileEntry { rel: rel.to_string(), symbols: symbols(path, &text) })
}

fn symbols(path: &Path, text: &str) -> Vec<String> {
    let ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or("").to_ascii_lowercase();
    let mut found = Vec::new();
    for line in text.lines().take(4000) {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') {
            continue;
        }
        match ext.as_str() {
            "rs" => {
                if let Some(symbol) = rust_symbol(trimmed) {
                    found.push(symbol);
                }
            }
            "ts" | "tsx" | "js" | "jsx" | "mjs" => {
                if let Some(symbol) = script_symbol(trimmed) {
                    found.push(symbol);
                }
            }
            "py" => {
                if let Some(symbol) = python_symbol(trimmed) {
                    found.push(symbol);
                }
            }
            _ => {}
        }
        if found.len() == 24 {
            break;
        }
    }
    found
}

fn rust_symbol(line: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(fn|struct|enum|trait)\s+([A-Za-z_][A-Za-z0-9_]*)")
            .expect("rust symbol regex")
    });
    let caps = re.captures(line)?;
    Some(format!("{} {}", &caps[1], &caps[2]))
}

fn script_symbol(line: &str) -> Option<String> {
    static FN: OnceLock<Regex> = OnceLock::new();
    static CLASS: OnceLock<Regex> = OnceLock::new();
    static VAL: OnceLock<Regex> = OnceLock::new();
    let function = FN.get_or_init(|| Regex::new(r"^export\s+(?:async\s+)?function\s+([A-Za-z_][A-Za-z0-9_]*)").expect("fn"));
    let class = CLASS.get_or_init(|| Regex::new(r"^export\s+class\s+([A-Za-z_][A-Za-z0-9_]*)").expect("class"));
    let value = VAL.get_or_init(|| Regex::new(r"^export\s+(?:const|interface|type)\s+([A-Za-z_][A-Za-z0-9_]*)").expect("value"));
    if let Some(caps) = function.captures(line) {
        return Some(format!("function {}", &caps[1]));
    }
    if let Some(caps) = class.captures(line) {
        return Some(format!("class {}", &caps[1]));
    }
    if let Some(caps) = value.captures(line) {
        return Some(format!("value {}", &caps[1]));
    }
    None
}

fn python_symbol(line: &str) -> Option<String> {
    static DEF: OnceLock<Regex> = OnceLock::new();
    static CLASS: OnceLock<Regex> = OnceLock::new();
    let def = DEF.get_or_init(|| Regex::new(r"^(?:async\s+)?def\s+([A-Za-z_][A-Za-z0-9_]*)").expect("def"));
    let class = CLASS.get_or_init(|| Regex::new(r"^class\s+([A-Za-z_][A-Za-z0-9_]*)").expect("class"));
    if let Some(caps) = def.captures(line) {
        return Some(format!("def {}", &caps[1]));
    }
    if let Some(caps) = class.captures(line) {
        return Some(format!("class {}", &caps[1]));
    }
    None
}

fn render(files: &[FileEntry], budget: usize) -> String {
    let mut out = String::new();
    for file in files {
        let line = if file.symbols.is_empty() {
            file.rel.clone()
        } else {
            format!("{}: {}", file.rel, file.symbols.join(", "))
        };
        if out.len() + line.len() + 1 > budget {
            let marker = "\n…";
            if !out.is_empty() && out.len() + marker.len() <= budget {
                out.push_str(marker);
            }
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gitignore_symbols_and_incremental_refresh() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::create_dir_all(dir.path().join("node_modules/pkg")).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "secret.py\n").unwrap();
        std::fs::write(dir.path().join("secret.py"), "def hidden():\n    pass\n").unwrap();
        std::fs::write(dir.path().join("node_modules/pkg/index.js"), "export function buried() {}\n").unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "pub fn alpha() {}\npub struct Kept {}\n").unwrap();
        std::fs::write(dir.path().join("app.ts"), "export function Widget() {}\nexport class Pane {}\n").unwrap();
        std::fs::write(dir.path().join("main.py"), "def run():\n    pass\nclass App:\n    pass\n").unwrap();
        let map = compact(dir.path(), 1800);
        assert!(map.contains("fn alpha"), "{map}");
        assert!(map.contains("struct Kept"), "{map}");
        assert!(map.contains("function Widget"), "{map}");
        assert!(map.contains("class Pane"), "{map}");
        assert!(map.contains("def run"), "{map}");
        assert!(map.contains("class App"), "{map}");
        assert!(!map.contains("hidden"), "{map}");
        assert!(!map.contains("buried"), "{map}");
        assert!(!map.contains("node_modules"), "{map}");
        assert!(map.len() <= 1800, "{}", map.len());

        std::fs::write(dir.path().join("src/lib.rs"), "pub fn beta() {}\n").unwrap();
        note_change(dir.path(), "src/lib.rs");
        let next = compact(dir.path(), 1800);
        assert!(next.contains("fn beta"), "{next}");
        assert!(!next.contains("fn alpha"), "{next}");

        std::fs::remove_file(dir.path().join("main.py")).unwrap();
        note_change(dir.path(), "main.py");
        let after = compact(dir.path(), 1800);
        assert!(!after.contains("main.py"), "{after}");
    }

    #[test]
    fn budget_stops_the_map() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..30 {
            std::fs::write(dir.path().join(format!("f{n}.rs")), format!("fn item_{n}() {{}}\n")).unwrap();
        }
        let map = compact(dir.path(), 200);
        assert!(map.len() <= 200, "{}", map.len());
        assert!(map.contains('…') || map.lines().count() < 30, "{map}");
    }
}
