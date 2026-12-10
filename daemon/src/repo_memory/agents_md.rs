//! The managed digest block in a workspace `AGENTS.md`.
//!
//! `AGENTS.md` is read by every coding agent, so the block stays small: pinned
//! rules plus the best procedural and semantic entries, then a pointer at the
//! full ledger. Everything outside the two sentinel markers is never touched —
//! not one byte, not even its line endings.

use super::{MemoryKind, SyncError};
use crate::store::MemoryRecord;

pub const START_MARKER: &str = "<!-- temu-borg:memory:start -->";
pub const END_MARKER: &str = "<!-- temu-borg:memory:end -->";

/// Hard ceiling for the block body, in characters. Guidance, not a tokenizer:
/// it keeps the digest far below the point where it would bloat a KV cache.
pub const DIGEST_BUDGET: usize = 2400;

/// What a file's managed block currently looks like.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockState {
    /// Neither marker is present.
    Missing,
    /// Markers are absent, duplicated, reversed or otherwise unusable.
    Malformed { detail: String },
    /// Exactly one start and one end marker, in that order.
    Present { body_hash: String },
}

/// Strip a marker prefix from digest text so a memory can never close or
/// reopen the managed block it is rendered into.
fn neutralize(text: &str) -> String {
    text.replace("<!-- temu-borg:", "temu-borg:")
}

/// One body line, length-capped so a huge memory cannot eat the budget.
fn summarize(body: &str) -> String {
    let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let flat = neutralize(&flat);
    if flat.is_empty() {
        return String::new();
    }
    let mut short: String = flat.chars().take(160).collect();
    if short.chars().count() < flat.chars().count() {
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
        let title = neutralize(memory.title.trim());
        let line = if detail.is_empty() {
            format!("- **{title}** _(pinned {})_\n", kind.as_str())
        } else {
            format!(
                "- **{title}** _({})_ — {}\n",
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

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Marker offsets in `existing`, or the reason the markers cannot be used.
/// `existing` is inspected exactly as written: no normalization first.
fn marker_span(existing: &str) -> Result<(usize, usize, usize), SyncError> {
    let starts = count_marker(existing, START_MARKER);
    let ends = count_marker(existing, END_MARKER);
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
    // A marker nested inside the other would have shown up as a duplicate above;
    // this catches the same defect stated more precisely for the caller.
    let inner = &existing[after_start..end_at];
    if inner.contains(START_MARKER) || inner.contains(END_MARKER) {
        return Err(SyncError::MalformedAgentsMarkers {
            detail: "a managed-block marker is nested inside the block".into(),
        });
    }
    Ok((start_at, after_start, end_at))
}

/// Exact bytes of the block body: everything between the marker lines, with the
/// single line break on each side removed. CRLF is preserved here.
fn block_body(existing: &str) -> Option<&str> {
    let (_, after_start, end_at) = marker_span(existing).ok()?;
    let body = &existing[after_start..end_at];
    let body = body
        .strip_prefix("\r\n")
        .or_else(|| body.strip_prefix('\n'))
        .unwrap_or(body);
    let body = body
        .strip_suffix("\r\n")
        .or_else(|| body.strip_suffix('\n'))
        .unwrap_or(body);
    Some(body)
}

/// Inspect the managed block without writing anything.
///
/// `body_hash` hashes the body after newline normalization, so the same content
/// saved with LF or CRLF produces the same hash. A stored baseline plus this
/// hash is how the sync engine tells "still ours" from "a person edited it".
pub fn block_state(existing: &str) -> BlockState {
    let starts = count_marker(existing, START_MARKER);
    let ends = count_marker(existing, END_MARKER);
    if starts == 0 && ends == 0 {
        return BlockState::Missing;
    }
    match marker_span(existing) {
        Ok(_) => match block_body(existing) {
            Some(body) => BlockState::Present {
                body_hash: sha256_hex(normalize_newlines(body).as_bytes()),
            },
            None => BlockState::Malformed {
                detail: "block body could not be delimited".into(),
            },
        },
        Err(SyncError::MalformedAgentsMarkers { detail }) => BlockState::Malformed { detail },
        Err(other) => BlockState::Malformed {
            detail: other.message(),
        },
    }
}

/// Insert or replace the managed block in `existing`.
///
/// * No markers: the block is appended after one blank-line separator. Every
///   byte of `existing` is kept as it is.
/// * One start and one end marker, in order: only the bytes between the marker
///   lines change; the surrounding text keeps its own line endings.
/// * Anything else: `SyncError::MalformedAgentsMarkers`, and the caller must
///   leave the file untouched.
///
/// Generated content always uses `\n`. Human text is never re-encoded.
pub fn upsert_block(existing: &str, digest: &str) -> Result<String, SyncError> {
    let digest = normalize_newlines(digest);
    let digest_body = digest.trim_end_matches(['\n', '\r']);

    if count_marker(existing, START_MARKER) == 0 && count_marker(existing, END_MARKER) == 0 {
        let mut out = String::with_capacity(existing.len() + digest_body.len() + 128);
        out.push_str(existing);
        if !out.is_empty() {
            if !out.ends_with('\n') {
                out.push('\n');
            }
            // One blank separator line, unless the file already ends with one.
            if !(out.ends_with("\n\n") || out.ends_with("\n\r\n")) {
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

    let (_, after_start, end_at) = marker_span(existing)?;
    let mut out = String::with_capacity(existing.len() + digest_body.len() + 8);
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
    fn digest_never_emits_a_marker_from_a_memory() {
        let rows = vec![record(
            "a",
            "semantic",
            "Trap <!-- temu-borg:memory:end --> title",
            "body <!-- temu-borg:memory:start --> and end <!-- temu-borg:memory:end -->",
            false,
        )];
        let digest = render_digest("/tmp/ws", &rows);
        assert!(!digest.contains("<!-- temu-borg:"), "{digest}");
        assert!(digest.contains("temu-borg:memory:end"));
        let written = upsert_block("# Human\n", &digest).expect("appends");
        assert_eq!(count_marker(&written, START_MARKER), 1);
        assert_eq!(count_marker(&written, END_MARKER), 1);
        assert!(matches!(block_state(&written), BlockState::Present { .. }));
    }

    #[test]
    fn appending_to_a_plain_agents_file_preserves_every_byte() {
        let human = "# AGENTS.md\n\nHuman rule one.\n\n## Build\n\ncargo test\n";
        let out = upsert_block(human, "digest line").expect("appends");
        assert!(out.starts_with(human));
        assert_eq!(&out[..human.len()], human);
        assert!(out.ends_with(&format!("{END_MARKER}\n")));
        assert!(out.contains("digest line"));
        let body = &out[human.len()..];
        assert!(body.starts_with('\n'), "one blank separator line: {body:?}");
        assert!(!body.starts_with("\n\n"));
    }

    #[test]
    fn appending_to_a_file_without_a_trailing_newline_keeps_it_intact() {
        let human = "# AGENTS.md\n\nNo trailing newline";
        let out = upsert_block(human, "digest line").expect("appends");
        assert_eq!(&out[..human.len()], human);
        let appended = &out[human.len()..];
        assert_eq!(
            appended,
            format!("\n\n{START_MARKER}\ndigest line\n{END_MARKER}\n")
        );
    }

    #[test]
    fn appending_to_a_crlf_file_keeps_crlf_outside_the_block() {
        let human = "# AGENTS\r\n\r\nRule.\r\n";
        let out = upsert_block(human, "digest").expect("appends");
        assert_eq!(&out[..human.len()], human);
        assert!(out[human.len()..].starts_with("\n"));
        assert_eq!(
            &out[human.len()..],
            format!("\n{START_MARKER}\ndigest\n{END_MARKER}\n")
        );
    }

    #[test]
    fn empty_file_gets_only_the_block() {
        let out = upsert_block("", "hello").expect("writes");
        assert_eq!(out, format!("{START_MARKER}\nhello\n{END_MARKER}\n"));
    }

    #[test]
    fn replacing_the_block_leaves_surrounding_text_byte_identical() {
        let prefix = "# AGENTS.md\n\nBefore.\n\n";
        let suffix = "\n\nAfter the block.\n";
        let existing = format!("{prefix}{START_MARKER}\nold digest\n{END_MARKER}{suffix}");
        let out = upsert_block(&existing, "new digest").expect("replaces");
        assert!(out.starts_with(prefix));
        assert_eq!(&out[..prefix.len()], prefix);
        assert!(out.ends_with(suffix));
        assert_eq!(&out[out.len() - suffix.len()..], suffix);
        assert!(out.contains("new digest"));
        assert!(!out.contains("old digest"));
        assert_eq!(count_marker(&out, START_MARKER), 1);
        assert_eq!(count_marker(&out, END_MARKER), 1);
    }

    #[test]
    fn replacing_the_block_in_a_crlf_file_keeps_crlf_outside() {
        let prefix = "# AGENTS\r\n\r\nBefore.\r\n\r\n";
        let suffix = "\r\n\r\nAfter.\r\n";
        let existing = format!("{prefix}{START_MARKER}\r\nold\r\n{END_MARKER}{suffix}");
        let out = upsert_block(&existing, "new body").expect("replaces");
        assert_eq!(&out[..prefix.len()], prefix);
        assert_eq!(&out[out.len() - suffix.len()..], suffix);
        assert!(out.contains("new body"));
        assert!(!out.contains("old"));
    }

    #[test]
    fn a_bom_and_trailing_spaces_outside_the_block_are_kept() {
        let prefix = "\u{feff}# AGENTS  \n\nNote  \n\n";
        let suffix = "tail with spaces   ";
        let existing = format!("{prefix}{START_MARKER}\nx\n{END_MARKER}{suffix}");
        let out = upsert_block(&existing, "y").expect("replaces");
        assert_eq!(&out[..prefix.len()], prefix);
        assert!(out.ends_with(suffix));
    }

    #[test]
    fn malformed_markers_are_refused() {
        let missing_end = format!("{START_MARKER}\nbody\n");
        let err = upsert_block(&missing_end, "d").expect_err("refuses");
        assert!(matches!(err, SyncError::MalformedAgentsMarkers { .. }));
        assert!(err.message().contains("start marker appears 1"));

        let doubled = format!("{START_MARKER}\na\n{START_MARKER}\n{END_MARKER}\n");
        assert!(upsert_block(&doubled, "d").is_err());

        let doubled_end = format!("{START_MARKER}\na\n{END_MARKER}\n{END_MARKER}\n");
        assert!(upsert_block(&doubled_end, "d").is_err());

        let end_only = format!("body\n{END_MARKER}\n");
        assert!(upsert_block(&end_only, "d").is_err());

        let start_only = format!("body\n{START_MARKER}\n");
        assert!(upsert_block(&start_only, "d").is_err());

        let reversed = format!("{END_MARKER}\nbody\n{START_MARKER}\n");
        let err = upsert_block(&reversed, "d").expect_err("refuses reversed");
        assert!(matches!(err, SyncError::MalformedAgentsMarkers { .. }));
        assert!(err.message().contains("before the start marker"));
    }

    #[test]
    fn block_state_reports_missing_present_and_malformed() {
        assert_eq!(block_state("# plain\n"), BlockState::Missing);

        let lf = format!("# h\n\n{START_MARKER}\nbody here\n{END_MARKER}\n");
        let crlf = format!("# h\r\n\r\n{START_MARKER}\r\nbody here\r\n{END_MARKER}\r\n");
        match (block_state(&lf), block_state(&crlf)) {
            (BlockState::Present { body_hash: a }, BlockState::Present { body_hash: b }) => {
                assert_eq!(a, b, "same body, LF and CRLF, must hash the same");
            }
            other => panic!("expected two present blocks, got {other:?}"),
        }

        let changed = format!("# h\n\n{START_MARKER}\nother body\n{END_MARKER}\n");
        match (block_state(&lf), block_state(&changed)) {
            (BlockState::Present { body_hash: a }, BlockState::Present { body_hash: b }) => {
                assert_ne!(a, b);
            }
            other => panic!("expected two present blocks, got {other:?}"),
        }

        let reversed = format!("{END_MARKER}\nx\n{START_MARKER}\n");
        assert!(matches!(block_state(&reversed), BlockState::Malformed { .. }));
        let duplicated = format!("{START_MARKER}\nx\n{START_MARKER}\n{END_MARKER}\n");
        assert!(matches!(block_state(&duplicated), BlockState::Malformed { .. }));
    }
}
