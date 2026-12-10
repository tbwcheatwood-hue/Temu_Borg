//! Thermal and power aware routing math.
//!
//! Everything here is pure: it reads a normalized [`GpuInfo`] list plus
//! [`ThermalRoutingConfig`] and returns a penalty the router subtracts from a
//! node's score. No reading is invented; a missing temperature, wattage or
//! throttle flag contributes nothing.

use crate::config::ThermalRoutingConfig;
use crate::hardware::traits::GpuInfo;

/// Points to subtract from a node's routing score because of heat or a power
/// ceiling, plus a short human-readable cause list.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ThermalPenalty {
    pub penalty: f64,
    pub reason: Option<String>,
}

/// Coarse state for a topology badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThermalLevel {
    /// No GPU reading at all, or every reading is comfortably inside limits.
    #[default]
    Ok,
    /// Hot, but the driver has not reported a throttle yet.
    Hot,
    /// A thermal or power throttle is active right now.
    Throttled,
}

impl ThermalLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            ThermalLevel::Ok => "ok",
            ThermalLevel::Hot => "hot",
            ThermalLevel::Throttled => "throttled",
        }
    }
}

/// What a rig card or inspector shows for a node's GPUs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ThermalBadge {
    pub level: ThermalLevel,
    pub label: String,
    pub temperature_c: Option<f32>,
    pub watts: Option<f32>,
    pub limit_watts: Option<f32>,
    pub reasons: Vec<String>,
}

/// Temperature at which a card counts as hot even without a throttle flag.
pub const HOT_BADGE_CELSIUS: f32 = 80.0;

fn is_thermal_reason(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    lower.contains("thermal") || lower.contains("hw_slowdown") || lower.contains("hw slowdown")
}

fn is_power_reason(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    lower.contains("power")
}

/// Penalty for the worst GPU on this node.
///
/// The full `throttle_penalty` applies to an active thermal throttle, the full
/// `power_cap_penalty` to an active power cap (both add up when both are
/// active), plus `hot_penalty_per_degree` for every degree above
/// `hot_temperature_c`.
pub fn thermal_penalty(gpus: &[GpuInfo], cfg: &ThermalRoutingConfig) -> ThermalPenalty {
    if !cfg.enabled || gpus.is_empty() {
        return ThermalPenalty::default();
    }
    let mut worst = ThermalPenalty::default();
    for gpu in gpus {
        let mut penalty = 0.0;
        let mut reasons: Vec<String> = Vec::new();
        if gpu.thermally_throttled {
            penalty += cfg.throttle_penalty.max(0.0);
            let named: Vec<String> = gpu
                .throttle_reasons
                .iter()
                .filter(|reason| is_thermal_reason(reason))
                .cloned()
                .collect();
            if named.is_empty() {
                reasons.push("thermal_throttle".to_string());
            } else {
                reasons.extend(named);
            }
        }
        if gpu.power_capped {
            penalty += cfg.power_cap_penalty.max(0.0);
            let named = gpu
                .throttle_reasons
                .iter()
                .find(|reason| is_power_reason(reason))
                .cloned()
                .unwrap_or_else(|| "power_cap".to_string());
            reasons.push(named);
        }
        if let Some(temp) = gpu.temperature_c
            && temp > cfg.hot_temperature_c
        {
            let over = f64::from(temp - cfg.hot_temperature_c);
            penalty += cfg.hot_penalty_per_degree.max(0.0) * over;
            reasons.push(format!("temp {:.0}C", temp));
        }
        if penalty > worst.penalty {
            worst = ThermalPenalty {
                penalty,
                reason: (!reasons.is_empty()).then(|| reasons.join(",")),
            };
        }
    }
    worst
}

/// Pick the GPU that carries the worst reading (highest temperature, then a
/// throttle, then a power cap) and summarize it for the UI.
pub fn thermal_badge(gpus: &[GpuInfo]) -> ThermalBadge {
    let hottest = gpus.iter().max_by(|a, b| {
        let key = |gpu: &GpuInfo| {
            (
                gpu.temperature_c.unwrap_or(f32::MIN),
                u8::from(gpu.thermally_throttled),
                u8::from(gpu.power_capped),
            )
        };
        key(a)
            .partial_cmp(&key(b))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let Some(gpu) = hottest else {
        return ThermalBadge::default();
    };
    let throttled = gpus
        .iter()
        .any(|gpu| gpu.thermally_throttled || gpu.power_capped);
    let level = if throttled {
        ThermalLevel::Throttled
    } else if gpu.temperature_c.is_some_and(|t| t >= HOT_BADGE_CELSIUS) {
        ThermalLevel::Hot
    } else {
        ThermalLevel::Ok
    };
    let label = match (level, gpu.temperature_c) {
        (ThermalLevel::Throttled, Some(t)) => format!("throttled {t:.0}C"),
        (ThermalLevel::Throttled, None) => "throttled".to_string(),
        (ThermalLevel::Hot, Some(t)) => format!("hot {t:.0}C"),
        (ThermalLevel::Hot, None) => "hot".to_string(),
        (_, Some(t)) => format!("{t:.0}C"),
        (_, None) => String::new(),
    };
    ThermalBadge {
        level,
        label,
        temperature_c: gpu.temperature_c,
        watts: gpu.power_watts,
        limit_watts: gpu.power_limit_watts,
        reasons: gpu.throttle_reasons.clone(),
    }
}

/// `"128/220 W"` when both numbers exist, otherwise nothing.
pub fn wattage_label(gpu: &GpuInfo) -> Option<String> {
    match (gpu.power_watts, gpu.power_limit_watts) {
        (Some(draw), Some(limit)) => Some(format!("{draw:.0}/{limit:.0} W")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu(temp: Option<f32>, thermally: bool, capped: bool) -> GpuInfo {
        GpuInfo {
            temperature_c: temp,
            thermally_throttled: thermally,
            power_capped: capped,
            throttle_reasons: Vec::new(),
            ..GpuInfo::default()
        }
    }

    #[test]
    fn no_gpus_and_a_disabled_router_produce_no_penalty() {
        let cfg = ThermalRoutingConfig::default();
        assert_eq!(thermal_penalty(&[], &cfg), ThermalPenalty::default());
        let disabled = ThermalRoutingConfig {
            enabled: false,
            ..ThermalRoutingConfig::default()
        };
        assert_eq!(
            thermal_penalty(&[gpu(Some(95.0), true, true)], &disabled),
            ThermalPenalty::default()
        );
    }

    #[test]
    fn a_cool_card_costs_nothing() {
        let cfg = ThermalRoutingConfig::default();
        let penalty = thermal_penalty(&[gpu(Some(62.0), false, false)], &cfg);
        assert_eq!(penalty.penalty, 0.0);
        assert!(penalty.reason.is_none());
    }

    #[test]
    fn an_active_throttle_costs_the_full_throttle_penalty() {
        let cfg = ThermalRoutingConfig::default();
        let penalty = thermal_penalty(&[gpu(Some(70.0), true, false)], &cfg);
        assert_eq!(penalty.penalty, cfg.throttle_penalty);
        assert_eq!(penalty.reason.as_deref(), Some("thermal_throttle"));
    }

    #[test]
    fn a_power_cap_costs_the_power_penalty() {
        let cfg = ThermalRoutingConfig::default();
        let penalty = thermal_penalty(&[gpu(Some(70.0), false, true)], &cfg);
        assert_eq!(penalty.penalty, cfg.power_cap_penalty);
        assert_eq!(penalty.reason.as_deref(), Some("power_cap"));
    }

    #[test]
    fn heat_above_the_limit_scales_with_degrees() {
        let cfg = ThermalRoutingConfig::default();
        let penalty = thermal_penalty(&[gpu(Some(cfg.hot_temperature_c + 4.0), false, false)], &cfg);
        assert_eq!(penalty.penalty, cfg.hot_penalty_per_degree * 4.0);
        assert_eq!(
            penalty.reason.as_deref(),
            Some(format!("temp {:.0}C", cfg.hot_temperature_c + 4.0).as_str())
        );
    }

    #[test]
    fn throttle_and_power_cap_compound_and_named_reasons_win() {
        let cfg = ThermalRoutingConfig::default();
        let mut hot = gpu(Some(cfg.hot_temperature_c + 2.0), true, true);
        hot.throttle_reasons = vec![
            "hw_thermal_slowdown".into(),
            "sw_power_cap".into(),
            "gpu_idle".into(),
        ];
        let penalty = thermal_penalty(&[hot], &cfg);
        let expected =
            cfg.throttle_penalty + cfg.power_cap_penalty + cfg.hot_penalty_per_degree * 2.0;
        assert!((penalty.penalty - expected).abs() < 1e-9);
        let reason = penalty.reason.unwrap_or_default();
        assert!(reason.contains("hw_thermal_slowdown"), "{reason}");
        assert!(reason.contains("sw_power_cap"), "{reason}");
        assert!(reason.contains("temp"), "{reason}");
    }

    #[test]
    fn the_worst_gpu_decides_the_penalty() {
        let cfg = ThermalRoutingConfig::default();
        let cool = gpu(Some(55.0), false, false);
        let hot = gpu(Some(92.0), true, false);
        let penalty = thermal_penalty(&[cool, hot], &cfg);
        assert!(penalty.penalty >= cfg.throttle_penalty);
    }

    #[test]
    fn badge_levels_follow_temperature_and_flags() {
        assert_eq!(thermal_badge(&[]).level, ThermalLevel::Ok);
        assert_eq!(
            thermal_badge(&[gpu(Some(60.0), false, false)]).level,
            ThermalLevel::Ok
        );
        let hot = thermal_badge(&[gpu(Some(HOT_BADGE_CELSIUS + 1.0), false, false)]);
        assert_eq!(hot.level, ThermalLevel::Hot);
        assert!(hot.label.starts_with("hot "));
        let throttled = thermal_badge(&[gpu(Some(70.0), true, false), gpu(Some(50.0), false, false)]);
        assert_eq!(throttled.level, ThermalLevel::Throttled);
        assert!(throttled.label.starts_with("throttled"));
        assert_eq!(throttled.temperature_c, Some(70.0));
    }

    #[test]
    fn wattage_label_needs_both_numbers() {
        let mut card = gpu(Some(60.0), false, false);
        assert_eq!(wattage_label(&card), None);
        card.power_watts = Some(128.4);
        assert_eq!(wattage_label(&card), None);
        card.power_limit_watts = Some(220.0);
        assert_eq!(wattage_label(&card).as_deref(), Some("128/220 W"));
    }
}
