//! Circuit breakers for agents, GPUs, models, nodes, and workflows.
//!
//! Closed, open, and half-open are per resource. Opening one GPU does not open the gateway.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BreakerState {
    Closed,
    Open,
    HalfOpen,
}

#[derive(Clone, Debug)]
struct Resource {
    state: BreakerState,
    opened: Option<Instant>,
    reason: String,
    trial: bool,
    failures: u32,
}

impl Resource {
    fn closed() -> Self {
        Self { state: BreakerState::Closed, opened: None, reason: String::new(), trial: false, failures: 0 }
    }
}

#[derive(Clone, Debug)]
pub struct BreakerConfig {
    pub max_tokens: u64,
    pub max_turns: u32,
    pub repetition_ngram: usize,
    pub repetition_threshold: f32,
    pub max_wall: Duration,
    pub cooldown: Duration,
    pub max_retries: u32,
    pub max_depth: u32,
}

#[derive(Clone, Debug)]
struct AgentMeter {
    tokens: u64,
    turns: u32,
    started: Instant,
    ngrams: VecDeque<String>,
    open: bool,
    reason: String,
}

/// In-memory protection. The hardware loop updates GPU health; this type does not spawn a monitor task.
#[derive(Clone, Debug)]
pub struct Breakers {
    cfg: BreakerConfig,
    resources: HashMap<String, Resource>,
    agents: HashMap<String, AgentMeter>,
}

impl Breakers {
    pub fn new(cfg: BreakerConfig) -> Self {
        Self { cfg, resources: HashMap::new(), agents: HashMap::new() }
    }

    pub fn config(&self) -> &BreakerConfig {
        &self.cfg
    }

    pub fn states(&self) -> Vec<(String, BreakerState, String)> {
        self.resources
            .iter()
            .map(|(key, resource)| (key.clone(), resource.state, resource.reason.clone()))
            .collect()
    }

    /// `true` when the resource may accept one unit of work.
    pub fn allow(&mut self, key: &str) -> bool {
        let cooldown = self.cfg.cooldown;
        let resource = self.resources.entry(key.to_string()).or_insert_with(Resource::closed);
        match resource.state {
            BreakerState::Closed => true,
            BreakerState::Open => match resource.opened {
                Some(opened) if opened.elapsed() >= cooldown => {
                    resource.state = BreakerState::HalfOpen;
                    resource.trial = true;
                    true
                }
                _ => false,
            },
            BreakerState::HalfOpen => {
                if resource.trial {
                    false
                } else {
                    resource.trial = true;
                    true
                }
            }
        }
    }

    pub fn succeed(&mut self, key: &str) {
        let resource = self.resources.entry(key.to_string()).or_insert_with(Resource::closed);
        resource.state = BreakerState::Closed;
        resource.trial = false;
        resource.failures = 0;
        resource.reason.clear();
        resource.opened = None;
    }

    /// Open after two consecutive failures. One upstream error stays closed.
    pub fn fail(&mut self, key: &str, reason: impl Into<String>) {
        let reason = reason.into();
        let resource = self.resources.entry(key.to_string()).or_insert_with(Resource::closed);
        resource.failures = resource.failures.saturating_add(1);
        resource.reason = reason;
        if resource.failures >= 2 {
            resource.state = BreakerState::Open;
            resource.opened = Some(Instant::now());
            resource.trial = false;
        }
    }

    /// Open immediately. Used for a hot GPU and a workflow that is repeating itself.
    pub fn trip(&mut self, key: &str, reason: impl Into<String>) {
        let resource = self.resources.entry(key.to_string()).or_insert_with(Resource::closed);
        resource.failures = resource.failures.saturating_add(1);
        resource.state = BreakerState::Open;
        resource.opened = Some(Instant::now());
        resource.trial = false;
        resource.reason = reason.into();
    }

    pub fn state_of(&self, key: &str) -> BreakerState {
        self.resources.get(key).map(|resource| resource.state).unwrap_or(BreakerState::Closed)
    }

    pub fn begin_agent(&mut self, agent_id: &str) {
        // Meters for finished agents are dropped by `end_agent`; a workflow
        // that was cancelled mid-flight never gets there, so bound the map.
        if self.agents.len() >= 512 {
            self.agents.clear();
        }
        self.agents.insert(
            agent_id.to_string(),
            AgentMeter {
                tokens: 0,
                turns: 0,
                started: Instant::now(),
                ngrams: VecDeque::new(),
                open: false,
                reason: String::new(),
            },
        );
    }

    /// Drop the meter of a finished agent so the map tracks only live work.
    pub fn end_agent(&mut self, agent_id: &str) {
        self.agents.remove(agent_id);
    }

    /// Number of agents that currently hold a meter.
    pub fn live_agents(&self) -> usize {
        self.agents.len()
    }

    pub fn agent_open(&self, agent_id: &str) -> Option<&str> {
        self.agents.get(agent_id).filter(|agent| agent.open).map(|agent| agent.reason.as_str())
    }

    /// Record one completed model reply. `Ok` means the agent may continue.
    pub fn record_reply(&mut self, agent_id: &str, text: &str, tokens: u64) -> Result<(), String> {
        let cfg_tokens = self.cfg.max_tokens;
        let cfg_turns = self.cfg.max_turns;
        let ngram = self.cfg.repetition_ngram.max(1);
        let threshold = self.cfg.repetition_threshold;
        let wall = self.cfg.max_wall;
        let Some(agent) = self.agents.get_mut(agent_id) else {
            return Ok(());
        };
        if agent.open {
            return Err(agent.reason.clone());
        }
        agent.tokens = agent.tokens.saturating_add(tokens);
        agent.turns = agent.turns.saturating_add(1);
        if agent.tokens > cfg_tokens {
            agent.open = true;
            agent.reason = format!("token budget exceeded: {} > {cfg_tokens}", agent.tokens);
            return Err(agent.reason.clone());
        }
        if agent.turns > cfg_turns {
            agent.open = true;
            agent.reason = format!("turn limit exceeded: {} > {cfg_turns}", agent.turns);
            return Err(agent.reason.clone());
        }
        if agent.started.elapsed() > wall {
            agent.open = true;
            agent.reason = format!("execution time exceeded {}s", wall.as_secs());
            return Err(agent.reason.clone());
        }
        if repetitive(&mut agent.ngrams, text, ngram, threshold) {
            agent.open = true;
            agent.reason = format!("repetition detected (n-gram {ngram}, threshold {threshold})");
            return Err(agent.reason.clone());
        }
        Ok(())
    }

    pub fn depth_allowed(&self, depth: u32) -> bool {
        depth <= self.cfg.max_depth
    }

    pub fn retries_left(&self, used: u32) -> bool {
        used < self.cfg.max_retries
    }

    /// Backoff for retry `used` (0 is the first retry): 200ms, 400ms, 800ms, capped at 5s.
    pub fn backoff(used: u32) -> Duration {
        Duration::from_millis(200u64.saturating_mul(1u64 << used.min(4))).min(Duration::from_secs(5))
    }
}

fn repetitive(history: &mut VecDeque<String>, text: &str, n: usize, threshold: f32) -> bool {
    let grams = ngrams(text, n);
    if grams.is_empty() {
        return false;
    }
    for gram in grams {
        history.push_back(gram);
        while history.len() > 100 {
            history.pop_front();
        }
    }
    if history.len() < n.saturating_mul(2) {
        return false;
    }
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for gram in history.iter() {
        *counts.entry(gram.as_str()).or_default() += 1;
    }
    let max = counts.values().copied().max().unwrap_or(0) as f32;
    max / history.len() as f32 > threshold
}

/// Word n-grams, with a character n-gram fallback when the text has almost no spaces.
fn ngrams(text: &str, n: usize) -> Vec<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() >= n {
        return words.windows(n).map(|window| window.join(" ")).collect();
    }
    let chars: Vec<char> = text.chars().filter(|ch| !ch.is_whitespace()).collect();
    let width = n.saturating_mul(3).max(8);
    if chars.len() < width {
        return Vec::new();
    }
    chars.windows(width).map(|window| window.iter().collect()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> BreakerConfig {
        BreakerConfig {
            max_tokens: 100,
            max_turns: 2,
            repetition_ngram: 2,
            repetition_threshold: 0.5,
            max_wall: Duration::from_secs(60),
            cooldown: Duration::from_millis(20),
            max_retries: 2,
            max_depth: 3,
        }
    }

    #[test]
    fn token_budget_opens_the_agent() {
        let mut breakers = Breakers::new(cfg());
        breakers.begin_agent("a");
        let err = breakers.record_reply("a", "hello there", 101).unwrap_err();
        assert!(err.contains("token budget"));
        assert!(breakers.record_reply("a", "more", 1).is_err());
    }

    #[test]
    fn repetition_catches_word_and_character_loops() {
        let mut breakers = Breakers::new(cfg());
        breakers.begin_agent("a");
        let looped = "alpha alpha ".repeat(20);
        assert!(breakers.record_reply("a", &looped, 1).is_err());
        let mut tight = Breakers::new(cfg());
        tight.begin_agent("b");
        let chars = "a".repeat(80);
        assert!(tight.record_reply("b", &chars, 1).is_err());
    }

    #[test]
    fn half_open_allows_one_trial_then_closes_or_reopens() {
        let mut breakers = Breakers::new(cfg());
        breakers.fail("model:a", "upstream");
        assert_eq!(breakers.state_of("model:a"), BreakerState::Closed);
        breakers.fail("model:a", "upstream");
        assert!(!breakers.allow("model:a"));
        std::thread::sleep(Duration::from_millis(25));
        assert!(breakers.allow("model:a"));
        assert_eq!(breakers.state_of("model:a"), BreakerState::HalfOpen);
        assert!(!breakers.allow("model:a"));
        breakers.succeed("model:a");
        assert_eq!(breakers.state_of("model:a"), BreakerState::Closed);
        breakers.trip("gpu:0", "hot");
        std::thread::sleep(Duration::from_millis(25));
        assert!(breakers.allow("gpu:0"));
        breakers.fail("gpu:0", "still hot");
        assert_eq!(breakers.state_of("gpu:0"), BreakerState::Open);
    }

    #[test]
    fn delegation_and_retries_are_bounded() {
        let breakers = Breakers::new(cfg());
        assert!(breakers.depth_allowed(3));
        assert!(!breakers.depth_allowed(4));
        assert!(breakers.retries_left(1));
        assert!(!breakers.retries_left(2));
        assert!(Breakers::backoff(3) <= Duration::from_secs(5));
    }
}
