//! Model choice with a visited set so failover cannot recurse.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Clone, Debug)]
pub struct ModelCand {
    pub id: String,
    pub roles: Vec<String>,
    pub loaded: bool,
    pub node_id: String,
    pub gpu: Option<u32>,
    pub memory: Option<u64>,
    pub quant: String,
    pub tokens_per_sec: Option<f64>,
    pub healthy: bool,
    pub link_quality_score: Option<f32>,
    pub latency_ms: Option<f32>,
    pub network_degraded: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelChoice {
    pub id: String,
    pub node_id: String,
    pub gpu: Option<u32>,
    pub memory: Option<u64>,
    /// The weights are already in GPU memory, so admission must not reserve them again.
    pub loaded: bool,
    /// Set when the chosen model is not the one originally requested.
    pub substituted_from: Option<String>,
}

const QUANT_LADDER: &[&str] = &["q8", "q6", "q5", "q4", "q3", "q2"];

/// Plan and repair roles prefer the largest healthy model. Routine roles keep the normal score.
pub fn select_for_turn(
    role: &str,
    preferred: Option<&str>,
    catalog: &[ModelCand],
    visited: &HashSet<String>,
    resource_saver: bool,
) -> Option<ModelChoice> {
    let role_l = role.to_ascii_lowercase();
    let heavy = ["planner", "architect", "debugging", "debug", "judge", "security"].iter().any(|hint| role_l.contains(hint));
    if resource_saver || !heavy {
        return select(role, preferred, catalog, visited, resource_saver);
    }
    let mut matches: Vec<&ModelCand> = catalog
        .iter()
        .filter(|model| model.healthy && !visited.contains(&model.id))
        .filter(|model| {
            model.roles.iter().any(|item| item.eq_ignore_ascii_case(role) || item.to_ascii_lowercase().contains(&role_l))
        })
        .collect();
    if matches.is_empty() {
        return select(role, preferred, catalog, visited, false);
    }
    matches.sort_by_key(|model| std::cmp::Reverse(model.memory.unwrap_or(0)));
    let chosen = matches[0];
    let substituted_from = preferred.filter(|id| *id != chosen.id).map(|id| id.to_string());
    Some(choice(chosen, substituted_from))
}

/// Pick a model for `role`. `visited` models are skipped. The caller inserts a model after it fails.
pub fn select(
    role: &str,
    preferred: Option<&str>,
    catalog: &[ModelCand],
    visited: &HashSet<String>,
    resource_saver: bool,
) -> Option<ModelChoice> {
    let healthy: Vec<&ModelCand> = catalog.iter().filter(|model| model.healthy && !visited.contains(&model.id)).collect();
    if healthy.is_empty() {
        return None;
    }
    if let Some(preferred) = preferred
        && let Some(model) = healthy.iter().find(|model| model.id == preferred)
    {
        return Some(choice(model, None));
    }
    let role_l = role.to_ascii_lowercase();
    let mut ranked: Vec<&ModelCand> = healthy.clone();
    ranked.sort_by_key(|cand| std::cmp::Reverse(score(cand, &role_l, resource_saver)));
    let chosen = ranked.first().copied()?;
    let substituted_from = preferred.filter(|id| *id != chosen.id).map(|id| id.to_string());
    Some(choice(chosen, substituted_from))
}

/// Next smaller quant, then any other healthy model. Cycles are rejected by `visited`.
pub fn failover(failed: &str, catalog: &[ModelCand], visited: &HashSet<String>, resource_saver: bool) -> Option<ModelChoice> {
    if let Some(smaller) = smaller_quant(failed) {
        let mut seen = visited.clone();
        seen.insert(failed.to_string());
        if let Some(choice) = select("", Some(&smaller), catalog, &seen, resource_saver) {
            return Some(ModelChoice { substituted_from: Some(failed.to_string()), ..choice });
        }
    }
    let mut seen = visited.clone();
    seen.insert(failed.to_string());
    select("", None, catalog, &seen, resource_saver).map(|choice| ModelChoice {
        substituted_from: Some(failed.to_string()),
        ..choice
    })
}

fn choice(model: &ModelCand, substituted_from: Option<String>) -> ModelChoice {
    ModelChoice {
        id: model.id.clone(),
        node_id: model.node_id.clone(),
        gpu: model.gpu,
        memory: model.memory,
        loaded: model.loaded,
        substituted_from,
    }
}

fn score(model: &ModelCand, role: &str, resource_saver: bool) -> i64 {
    let mut score = 0i64;
    if model.roles.iter().any(|item| item.eq_ignore_ascii_case(role) || item.to_ascii_lowercase().contains(role)) {
        score += 1_000;
    }
    let id = model.id.to_ascii_lowercase();
    if role_hint(role).iter().any(|hint| id.contains(hint)) {
        score += 200;
    }
    if model.loaded {
        // A resident model beats a name hint. An explicit role assignment still wins.
        score += 400;
    }
    if resource_saver {
        score -= (model.memory.unwrap_or(u64::MAX / 8) / 1024) as i64;
    } else if let Some(tps) = model.tokens_per_sec {
        score += tps as i64;
    }
    if let Some(lq) = model.link_quality_score {
        score += (lq.clamp(0.0, 1.0) * 150.0) as i64;
    }
    if let Some(lat) = model.latency_ms
        && lat > 25.0
    {
        score -= ((lat - 25.0).min(200.0)) as i64;
    }
    if model.network_degraded {
        score -= 250;
    }
    score
}

fn role_hint(role: &str) -> &'static [&'static str] {
    match role {
        "coder" | "debugging" | "testing" => &["code", "coder", "dev"],
        "architect" => &["reason", "architect", "think"],
        "research" | "analyst" => &["research", "instruct", "chat"],
        "security" => &["secure", "guard", "safe"],
        "judge" => &["judge", "instruct"],
        _ => &["instruct", "chat"],
    }
}

fn smaller_quant(model: &str) -> Option<String> {
    let lower = model.to_ascii_lowercase();
    for (index, quant) in QUANT_LADDER.iter().enumerate() {
        if lower.contains(quant)
            && let Some(next) = QUANT_LADDER.get(index + 1)
        {
            return Some(replace_quant(&lower, quant, next));
        }
    }
    None
}

fn replace_quant(model: &str, from: &str, to: &str) -> String {
    let start = model.find(from).unwrap_or(0);
    let mut out = String::new();
    out.push_str(&model[..start]);
    out.push_str(to);
    out.push_str(&model[start + from.len()..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(id: &str, memory: u64, roles: &[&str]) -> ModelCand {
        ModelCand {
            id: id.into(),
            roles: roles.iter().map(|role| (*role).to_string()).collect(),
            loaded: true,
            node_id: "n".into(),
            gpu: Some(0),
            memory: Some(memory),
            quant: id.to_string(),
            tokens_per_sec: Some(10.0),
            healthy: true,
            link_quality_score: None,
            latency_ms: None,
            network_degraded: false,
        }
    }

    #[test]
    fn preferred_model_wins_until_it_has_been_visited() {
        let catalog = vec![cand("small", 1, &["coder"]), cand("large", 9, &["coder"])];
        let choice = select("coder", Some("large"), &catalog, &HashSet::new(), false).unwrap();
        assert_eq!(choice.id, "large");
        assert!(choice.substituted_from.is_none());
        let mut visited = HashSet::new();
        visited.insert("large".into());
        let next = failover("large", &catalog, &visited, false).unwrap();
        assert_eq!(next.id, "small");
        assert_eq!(next.substituted_from.as_deref(), Some("large"));
        visited.insert(next.id.clone());
        assert!(failover("small", &catalog, &visited, false).is_none());
    }

    #[test]
    fn failover_does_not_return_to_a_visited_model() {
        let catalog = vec![cand("demo-q8", 4, &[]), cand("demo-q4", 2, &[])];
        let mut visited = HashSet::new();
        let first = failover("demo-q8", &catalog, &visited, false).unwrap();
        assert_eq!(first.id, "demo-q4");
        visited.insert("demo-q8".into());
        visited.insert(first.id);
        assert!(failover("demo-q4", &catalog, &visited, false).is_none());
    }

    #[test]
    fn a_second_judge_prefers_a_model_that_has_not_been_used() {
        let catalog = vec![cand("alpha", 4, &["judge"]), cand("beta", 4, &["judge"])];
        let first = select("judge", None, &catalog, &HashSet::new(), false).unwrap();
        let mut used = HashSet::new();
        used.insert(first.id.clone());
        let second = select("judge", None, &catalog, &used, false).unwrap();
        assert_ne!(first.id, second.id);
        assert!(select("judge", None, &catalog, &{
            let mut both = used.clone();
            both.insert(second.id.clone());
            both
        }, false).is_none());
    }

    #[test]
    fn a_loaded_model_beats_an_unloaded_name_hint() {
        let mut unloaded = cand("qwen-coder", 9_000, &[]);
        unloaded.loaded = false;
        let loaded = cand("deepseek-instruct", 4_000, &[]);
        let choice = select("coder", None, &[unloaded, loaded], &HashSet::new(), false).unwrap();
        assert_eq!(choice.id, "deepseek-instruct");
        assert!(choice.loaded);
    }

    #[test]
    fn resource_saver_prefers_the_smaller_model() {
        let catalog = vec![cand("big-instruct", 8_000, &[]), cand("tiny-instruct", 400, &[])];
        let choice = select("synthesizer", None, &catalog, &HashSet::new(), true).unwrap();
        assert_eq!(choice.id, "tiny-instruct");
    }
}
