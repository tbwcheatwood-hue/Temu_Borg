//! The managed digest block in a workspace `AGENTS.md`.
//!
//! `AGENTS.md` is read by every coding agent, so the block stays small: pinned
//! rules plus the best procedural and semantic entries, then a pointer at the
//! full ledger. Everything outside the two sentinel markers is never touched.

use super::{MemoryKind, SyncError};
use crate::store::MemoryRecord;

pub const START_MARKER: &str = "<!-- temu-borg:memory:start -->";
pub const END_MARKER: &str = "<!-- temu-borg:memory:end -->";

/// Hard ceiling for the block body, in characters. Guidance, not a tokenizer:
/// it keeps the digest far below the point where it would bloat a KV cache.
pub const DIGEST_BUDGET: usize = 2400;

/// One body line, length-capped so a huge memory cannot eat the budget.
fn summarize(body: &str) -> String {
    let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return String::new();
    }
    let mut short: String = flat.chars().take(160).collect();
    if short.len() < flat.len() {
        short.push('…');
    }
    short
}

fn rank(memory: &MemoryRecord) -> (u8, String, String) {
    let kind = MemoryKind::parse(&memory.kind).unwrap_or(MemoryKind::Semantic);
    let weight = match kind {
        MemoryKind::Pinned => 0,
        MemoryKind::Procedural => 1,
        MemoryKind::Semantic => 2,
        MemoryKind::Episodic => 3,
    };
    (weight, memory.title.trim().to_lowercase(), memory.id.clone())
}

/// Render the block body (without markers) for `workspace`.
pub fn render_digest(workspace: &str, memories: &[MemoryRecord]) -> String {
    let mut rows: Vec<&MemoryRecord> = memories
        .iter()
        .filter(|memory| {
            let kind = MemoryKind::parse(&memory.kind).unwrap_or(MemoryKind::Semantic);
            memory.pinned || matches!(kind, MemoryKind::Procedural | MemoryKind::Semantic)
        })
        .collect();
    rows.sort_by_key(|memory| rank(memory));

    let mut out = String::new();
    out.push_str(&format!(
        "**Workspace memory digest** for `{workspace}`. Read this before you change code here.\n"
    ));
    let pointer = format!(
        "Full history ({} entries, editable): `.temu-borg/memory.md`.\n",
        memories.len()
    );

    for memory in rows {
        let kind = MemoryKind::parse(&memory.kind).unwrap_or(MemoryKind::Semantic);
        let detail = summarize(&memory.body);
        let line = if detail.is_empty() {
            format!("- **{}** _(pinned {})_\n", memory.title.trim(), kind.as_str())
        } else {
            format!(
                "- **{}** _({})_ — {}\n",
                memory.title.trim(),
                if memory.pinned { "pinned" } else { kind.as_str() },
                detail
            )
        };
        // Always keep room for the closing pointer line.
        if out.chars().count() + line.chars().count() + pointer.chars().count() > DIGEST_BUDGET {
            continue;
        }
        out.push_str(&line);
    }

    out.push('\n');
    out.push_str(&pointer);
    out
}

fn count_marker(haystack: &str, needle: &str) -> usize {
    haystack.matches(needle).count()
}

fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Insert or replace the managed block in `existing`.
///
/// * Both markers once: only the bytes between them change.
/// * No markers: the block is appended after one blank line separator.
/// * One marker, or a marker twice: `SyncError::MalformedAgentsMarkers`.
pub fn upsert_block(existing: &str, digest: &str) -> Result<String, SyncError> {
    let existing = normalize_newlines(existing);
    let digest = normalize_newlines(digest);
    let digest_body = digest.trim_end();
    let starts = count_marker(&existing, START_MARKER);
    let ends = count_marker(&existing, END_MARKER);

    if starts == 0 && ends == 0 {
        let mut out = existing;
        if !out.is_empty() {
            if !out.ends_with('\n') {
                out.push('\n');
            }
            if !out.ends_with("\n\n") {
                out.push('\n');
            }
        }
        out.push_str(START_MARKER);
        out.push('\n');
        out.push_str(digest_body);
        out.push('\n');
        out.push_str(END_MARKER);
        out.push('\n');
        return Ok(out);
    }

    if starts != 1 || ends != 1 {
        let detail = format!(
            "start marker appears {starts} time(s) and end marker appears {ends} time(s); expected exactly one of each"
        );
        return Err(SyncError::MalformedAgentsMarkers { detail });
    }

    let start_at = existing.find(START_MARKER).unwrap_or(0);
    let after_start = start_at + START_MARKER.len();
    let end_at = existing.find(END_MARKER).unwrap_or(after_start);
    if end_at < after_start {
        return Err(SyncError::MalformedAgentsMarkers {
            detail: "end marker appears before the start marker".into(),
        });
    }

    let mut out = String::new();
    out.push_str(&existing[..after_start]);
    out.push('\n');
    out.push_str(digest_body);
    out.push('\n');
    out.push_str(&existing[end_at..]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str, kind: &str, title: &str, body: &str, pinned: bool) -> MemoryRecord {
        let tags: Vec<String> = Vec::new();
        MemoryRecord {
            id: id.into(),
            workspace: "/tmp/ws".into(),
            kind: kind.into(),
            title: title.into(),
            body: body.into(),
            content_hash: MemoryRecord::compute_content_hash(kind, title, body, &tags),
            tags,
            pinned,
            last_synced_hash: None,
            last_synced_at: None,
            sync_source: "api".into(),
            created_at: 1,
            updated_at: 2,
        }
    }

    #[test]
    fn digest_has_pinned_and_rules_but_no_episodes() {
        let rows = vec![
            record("a", "procedural", "Run the gate", "cargo test --workspace before you commit.", false),
            record("b", "episodic", "Upgrade day", "Shipped v2.", false),
            record("c", "semantic", "Path jail", "Writes stay inside the root.", true),
        ];
        let digest = render_digest("/tmp/ws", &rows);
        assert!(digest.contains("Run the gate"));
        assert!(digest.contains("Path jail"));
        assert!(!digest.contains("Upgrade day"));
        assert!(digest.contains("`.temu-borg/memory.md`"));
        assert!(digest.contains("3 entries"));
    }

    #[test]
    fn digest_respects_the_budget() {
        let rows: Vec<MemoryRecord> = (0..80)
            .map(|i| {
                record(
                    &format!("id{i}"),
                    "procedural",
                    &format!("Rule {i}"),
                    &"x".repeat(400),
                    false,
                )
            })
            .collect();
        let digest = render_digest("/tmp/ws", &rows);
        assert!(digest.chars().count() <= DIGEST_BUDGET + 1);
        assert!(digest.contains(".temu-borg/memory.md"));
    }

    #[test]
    fn appending_to_a_plain_agents_file_preserves_every_byte() {
        let human = "# AGENTS.md\n\nHuman rule one.\n\n## Build\n\ncargo test\n";
        let out = upsert_block(human, "digest line").expect("appends");
        assert!(out.starts_with(human));
        assert!(out.ends_with(&format!("{END_MARKER}\n")));
        assert!(out.contains("digest line"));
        let body = &out[human.len()..];
        assert!(body.starts_with('\n'), "one blank separator line: {body:?}");
        assert!(!body.starts_with("\n\n"));
    }

    #[test]
    fn replacing_the_block_leaves_surrounding_text_identical() {
        let human_prefix = "# AGENTS.md\n\nBefore.\n\n";
        let human_suffix = "\n\nAfter the block.\n";
        let existing = format!("{human_prefix}{START_MARKER}\nold digest\n{END_MARKER}{human_suffix}");
        let out = upsert_block(&existing, "new digest").expect("replaces");
        assert!(out.starts_with(human_prefix));
        assert!(out.ends_with(human_suffix));
        assert!(out.contains("new digest"));
        assert!(!out.contains("old digest"));
        assert_eq!(count_marker(&out, START_MARKER), 1);
        assert_eq!(count_marker(&out, END_MARKER), 1);
    }

    #[test]
    fn crlf_input_is_normalized_to_lf() {
        let existing = "# AGENTS\r\n\r\nRule.\r\n";
        let out = upsert_block(existing, "d").expect("appends");
        assert!(!out.contains('\r'));
        assert!(out.starts_with("# AGENTS\n\nRule.\n\n"));
    }

    #[test]
    fn malformed_markers_are_refused() {
        let missing_end = format!("{START_MARKER}\nbody\n");
        let err = upsert_block(&missing_end, "d").expect_err("refuses");
        assert!(matches!(err, SyncError::MalformedAgentsMarkers { .. }));
        assert!(err.message().contains("start marker appears 1"));

        let doubled = format!("{START_MARKER}\na\n{START_MARKER}\n{END_MARKER}\n");
        let err = upsert_block(&doubled, "d").expect_err("refuses");
        assert!(matches!(err, SyncError::MalformedAgentsMarkers { .. }));

        let end_only = format!("body\n{END_MARKER}\n");
        assert!(upsert_block(&end_only, "d").is_err());
    }

    #[test]
    fn empty_file_gets_only_the_block() {
        let out = upsert_block("", "hello").expect("writes");
        assert_eq!(out, format!("{START_MARKER}\nhello\n{END_MARKER}\n"));
    }
}
