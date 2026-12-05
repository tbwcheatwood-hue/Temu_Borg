//! Judge consensus. A security FAIL is a veto. One reassessment round is the limit.

use crate::orchestrator::types::{JudgeKind, Verdict};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct JudgeVerdict {
    pub judge_id: String,
    pub kind: JudgeKind,
    pub verdict: Verdict,
    pub confidence: f32,
    pub findings: Vec<String>,
    pub evidence: Vec<String>,
    pub risks: Vec<String>,
    pub corrections: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Consensus {
    pub approved: bool,
    pub verdict: Verdict,
    pub agreement_ratio: f32,
    pub security_veto: bool,
    pub escalation: bool,
    pub automatic: bool,
    pub disagreements: Vec<String>,
    pub summary: String,
    /// True when every judge that returned a verdict used the same model.
    #[serde(default)]
    pub shared_model: bool,
}

/// Parse a judge reply. An explicit `VERDICT:` line wins. Keyword guessing runs only when that line is absent,
/// and only when the reply points at one class.
pub fn parse_judge_output(output: &str, judge_id: &str, kind: JudgeKind) -> JudgeVerdict {
    let mut verdict = None;
    let mut confidence = 0.5f32;
    let mut evidence = Vec::new();
    let mut risks = Vec::new();
    let mut corrections = Vec::new();
    let mut findings = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("verdict:") {
            verdict = Verdict::parse(rest);
        } else if let Some(rest) = lower.strip_prefix("confidence:") {
            if let Ok(value) = rest.trim().parse::<f32>() {
                confidence = value.clamp(0.0, 1.0);
            }
        } else if let Some(rest) = lower.strip_prefix("evidence:") {
            push_item(&mut evidence, rest);
        } else if let Some(rest) = lower.strip_prefix("risk:") {
            push_item(&mut risks, rest);
        } else if let Some(rest) = lower.strip_prefix("correction:") {
            push_item(&mut corrections, rest);
        } else if let Some(rest) = lower.strip_prefix("finding:") {
            push_item(&mut findings, rest);
        }
    }
    let verdict = verdict.unwrap_or_else(|| infer_verdict(output));
    if findings.is_empty() {
        findings.push(format!("{kind:?} review recorded"));
    }
    JudgeVerdict {
        judge_id: judge_id.to_string(),
        kind,
        verdict,
        confidence,
        findings,
        evidence,
        risks,
        corrections,
    }
}

fn push_item(into: &mut Vec<String>, rest: &str) {
    let text = rest.trim().trim_start_matches('-').trim();
    if !text.is_empty() {
        into.push(text.to_string());
    }
}

fn infer_verdict(output: &str) -> Verdict {
    let words: Vec<String> = output
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(|word| word.to_ascii_lowercase())
        .collect();
    let has = |needle: &str| words.iter().any(|word| word == needle);
    let pass = has("pass") || has("approved");
    let fail = has("fail") || has("reject") || has("incorrect");
    let conditional = has("conditional");
    match (pass, fail, conditional) {
        (true, false, false) => Verdict::Pass,
        (false, true, false) => Verdict::Fail,
        (false, false, true) => Verdict::Conditional,
        _ => Verdict::Uncertain,
    }
}

/// Local diff review used when the IDE asks for a final check. A security FAIL vetoes the turn.
pub fn review_diff(diff: &str) -> Consensus {
    let lower = diff.to_ascii_lowercase();
    let secret = lower.contains("begin private key") || lower.contains("aws_secret_access_key");
    let verdict = JudgeVerdict {
        judge_id: "diff-review".into(),
        kind: JudgeKind::Security,
        verdict: if secret { Verdict::Fail } else { Verdict::Pass },
        confidence: if secret { 0.95 } else { 0.7 },
        findings: vec![if secret { "secret material in the diff".into() } else { "no secret markers in the diff".into() }],
        evidence: Vec::new(),
        risks: if secret { vec!["credential leak".into()] } else { Vec::new() },
        corrections: if secret { vec!["remove the secret before keeping the turn".into()] } else { Vec::new() },
    };
    evaluate(&[verdict], 1)
}

/// `min_passes` counts primary judges (correctness, security, architecture), not the quality judge.
pub fn evaluate(verdicts: &[JudgeVerdict], min_passes: usize) -> Consensus {
    if verdicts.is_empty() {
        return Consensus {
            approved: false,
            verdict: Verdict::Uncertain,
            agreement_ratio: 0.0,
            security_veto: false,
            escalation: true,
            automatic: false,
            disagreements: vec!["no judge returned a verdict".into()],
            summary: "Consensus was not reached: no judge returned a verdict.".into(),
            shared_model: false,
        };
    }
    let security_veto = verdicts.iter().any(|verdict| verdict.kind == JudgeKind::Security && verdict.verdict == Verdict::Fail);
    let primary: Vec<&JudgeVerdict> = verdicts.iter().filter(|verdict| verdict.kind.primary()).collect();
    let passes = primary.iter().filter(|verdict| verdict.verdict == Verdict::Pass).count();
    let majority = majority_verdict(verdicts);
    let agreeing = verdicts.iter().filter(|verdict| verdict.verdict == majority).count();
    let ratio = agreeing as f32 / verdicts.len() as f32;
    let disagreements: Vec<String> = verdicts
        .iter()
        .filter(|verdict| verdict.verdict != majority)
        .map(|verdict| format!("{} ({}) voted {}", verdict.judge_id, verdict.kind.as_str(), verdict_name(verdict.verdict)))
        .collect();
    if security_veto {
        return Consensus {
            approved: false,
            verdict: Verdict::Fail,
            agreement_ratio: ratio,
            security_veto: true,
            escalation: true,
            automatic: false,
            disagreements,
            summary: "Security judge failed this result. Other approvals do not override that veto.".into(),
            shared_model: false,
        };
    }
    if passes >= min_passes && primary.iter().all(|verdict| verdict.verdict != Verdict::Fail) {
        let escalation = !disagreements.is_empty();
        return Consensus {
            approved: true,
            verdict: Verdict::Pass,
            agreement_ratio: ratio,
            security_veto: false,
            escalation,
            automatic: !escalation,
            disagreements,
            summary: format!("{passes} primary judge(s) passed."),
            shared_model: false,
        };
    }
    let verdict = if passes > 0 && majority == Verdict::Pass { Verdict::Conditional } else { majority };
    Consensus {
        approved: false,
        verdict,
        agreement_ratio: ratio,
        security_veto: false,
        escalation: true,
        automatic: false,
        disagreements,
        summary: format!("Consensus needs {min_passes} primary passes. Got {passes}."),
        shared_model: false,
    }
}

fn majority_verdict(verdicts: &[JudgeVerdict]) -> Verdict {
    let mut best = Verdict::Uncertain;
    let mut best_count = 0usize;
    for candidate in [Verdict::Pass, Verdict::Fail, Verdict::Conditional, Verdict::Uncertain] {
        let count = verdicts.iter().filter(|verdict| verdict.verdict == candidate).count();
        if count > best_count {
            best = candidate;
            best_count = count;
        }
    }
    best
}

fn verdict_name(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Pass => "PASS",
        Verdict::Fail => "FAIL",
        Verdict::Conditional => "CONDITIONAL",
        Verdict::Uncertain => "UNCERTAIN",
    }
}

pub fn judge_instructions(kind: JudgeKind) -> &'static str {
    match kind {
        JudgeKind::Correctness => {
            "You are an independent correctness judge. Reply with VERDICT, CONFIDENCE, FINDING, EVIDENCE, RISK, and CORRECTION lines. VERDICT is PASS, FAIL, CONDITIONAL, or UNCERTAIN."
        }
        JudgeKind::Security => {
            "You are an independent security judge. A FAIL from you blocks approval. Reply with VERDICT, CONFIDENCE, FINDING, EVIDENCE, RISK, and CORRECTION lines."
        }
        JudgeKind::Architecture => {
            "You are an independent architecture judge. Reply with VERDICT, CONFIDENCE, FINDING, EVIDENCE, RISK, and CORRECTION lines."
        }
        JudgeKind::Quality => {
            "You are a quality judge. Your vote is advisory. Reply with VERDICT, CONFIDENCE, FINDING, EVIDENCE, RISK, and CORRECTION lines."
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verdict(id: &str, kind: JudgeKind, verdict: Verdict) -> JudgeVerdict {
        JudgeVerdict {
            judge_id: id.into(),
            kind,
            verdict,
            confidence: 0.8,
            findings: vec!["noted".into()],
            evidence: vec![],
            risks: vec![],
            corrections: vec![],
        }
    }

    #[test]
    fn two_primary_passes_approve() {
        let consensus = evaluate(
            &[
                verdict("c", JudgeKind::Correctness, Verdict::Pass),
                verdict("s", JudgeKind::Security, Verdict::Pass),
                verdict("a", JudgeKind::Architecture, Verdict::Conditional),
            ],
            2,
        );
        assert!(consensus.approved);
        assert!(!consensus.security_veto);
    }

    #[test]
    fn security_fail_is_a_veto() {
        let consensus = evaluate(
            &[
                verdict("c", JudgeKind::Correctness, Verdict::Pass),
                verdict("s", JudgeKind::Security, Verdict::Fail),
                verdict("a", JudgeKind::Architecture, Verdict::Pass),
            ],
            2,
        );
        assert!(!consensus.approved);
        assert!(consensus.security_veto);
        assert_eq!(consensus.verdict, Verdict::Fail);
    }

    #[test]
    fn structured_verdict_beats_loose_words() {
        let parsed = parse_judge_output(
            "The word fail appears in the evidence.\nVERDICT: PASS\nCONFIDENCE: 0.91\nEVIDENCE: checked the branch\nRISK: none",
            "j1",
            JudgeKind::Correctness,
        );
        assert_eq!(parsed.verdict, Verdict::Pass);
        assert!((parsed.confidence - 0.91).abs() < 0.001);
        assert_eq!(parsed.evidence, vec!["checked the branch".to_string()]);
    }

    #[test]
    fn mixed_keywords_stay_uncertain() {
        let parsed = parse_judge_output("This might pass or fail.", "j", JudgeKind::Quality);
        assert_eq!(parsed.verdict, Verdict::Uncertain);
    }

    #[test]
    fn timeout_style_empty_input_escalates() {
        let consensus = evaluate(&[], 2);
        assert!(consensus.escalation);
        assert!(!consensus.approved);
    }
}
