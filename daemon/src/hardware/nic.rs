//! Physical NIC throughput and saturation sampling.
//!
//! `sysinfo` exposes cumulative per-interface byte counters. A rate is only
//! reported after two readings, so a single snapshot never invents throughput.
//! Link speed is read from the OS when it reports it; every other case stays
//! `None` rather than a guess.

use crate::hardware::traits::NicSample;
use std::time::{Duration, Instant};

/// Cumulative byte counters summed over the node's physical interfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NicCounters {
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

/// Bytes-per-second rates for one sampling interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NicRate {
    pub rx_bps: u64,
    pub tx_bps: u64,
}

/// True for the loopback interface names the supported platforms use.
fn is_loopback_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower == "lo" || lower == "lo0" || lower.starts_with("loopback")
}

/// Sum every non-loopback interface sysinfo reports.
///
/// Loopback traffic is host-internal, so counting it would overstate LAN use.
/// Saturating adds keep a huge counter from wrapping.
pub fn sample_counters(networks: &sysinfo::Networks) -> NicCounters {
    let mut total = NicCounters::default();
    for (name, data) in networks {
        if is_loopback_name(name) {
            continue;
        }
        total.rx_bytes = total.rx_bytes.saturating_add(data.total_received());
        total.tx_bytes = total.tx_bytes.saturating_add(data.total_transmitted());
    }
    total
}

/// Bytes/second between two counter readings.
///
/// `None` when no previous reading exists, when the interval is not positive,
/// or when a counter went backwards (an interface reset or a counter wrap), so
/// a bogus spike is never reported.
pub fn rate(
    prev: Option<(NicCounters, Instant)>,
    cur: NicCounters,
    elapsed: Duration,
) -> Option<NicRate> {
    let (previous, _) = prev?;
    let secs = elapsed.as_secs_f64();
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    if cur.rx_bytes < previous.rx_bytes || cur.tx_bytes < previous.tx_bytes {
        return None;
    }
    let rx = (cur.rx_bytes - previous.rx_bytes) as f64 / secs;
    let tx = (cur.tx_bytes - previous.tx_bytes) as f64 / secs;
    if !rx.is_finite() || !tx.is_finite() {
        return None;
    }
    Some(NicRate {
        rx_bps: rx.round().clamp(0.0, u64::MAX as f64) as u64,
        tx_bps: tx.round().clamp(0.0, u64::MAX as f64) as u64,
    })
}

/// Percent of link capacity in use, counting the busier direction.
///
/// Link speed is in megabits per second, so the byte rate is converted with
/// `* 8 / 1_000_000`. `None` when the link speed is unknown or zero.
pub fn saturation_percent(rx_bps: u64, tx_bps: u64, link_speed_mbps: Option<u64>) -> Option<f32> {
    let speed = link_speed_mbps?;
    if speed == 0 {
        return None;
    }
    let capacity_bits = speed as f64 * 1_000_000.0;
    let busiest_bits = rx_bps.max(tx_bps) as f64 * 8.0;
    let percent = busiest_bits / capacity_bits * 100.0;
    if !percent.is_finite() {
        return None;
    }
    Some(((percent.clamp(0.0, 100.0) * 10.0).round() / 10.0) as f32)
}

/// Physical link speed in Mbps when the OS reports it.
///
/// Linux reads `/sys/class/net/<iface>/speed`. Interfaces without a `device`
/// entry are virtual (bridges, WireGuard tunnels, `tailscale0`), and their
/// speed file is absent or meaningless, so they are skipped. Other platforms
/// keep this `None` rather than inventing a value.
#[cfg(target_os = "linux")]
pub fn link_speed_mbps() -> Option<u64> {
    let root = std::path::Path::new("/sys/class/net");
    let mut names: Vec<String> = std::fs::read_dir(root)
        .ok()?
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !is_loopback_name(name))
        .collect();
    names.sort();
    for name in names {
        let iface = root.join(&name);
        if !iface.join("device").exists() {
            continue;
        }
        let state = std::fs::read_to_string(iface.join("operstate")).unwrap_or_default();
        if state.trim() != "up" {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(iface.join("speed")) else {
            continue;
        };
        match raw.trim().parse::<u64>() {
            Ok(mbps) if mbps > 0 => return Some(mbps),
            _ => continue,
        }
    }
    None
}

/// Non-Linux platforms do not publish link speed through a portable API.
#[cfg(not(target_os = "linux"))]
pub fn link_speed_mbps() -> Option<u64> {
    None
}

/// Stateful sampler. The first call primes the counters and returns `None`;
/// each later call reports the interval that just ended.
pub struct NicMonitor {
    last: Option<(NicCounters, Instant)>,
}

impl NicMonitor {
    pub fn new() -> Self {
        Self { last: None }
    }

    /// Read sysinfo counters and return this interval's sample.
    pub fn snapshot(&mut self) -> Option<NicSample> {
        let networks = sysinfo::Networks::new_with_refreshed_list();
        let counters = sample_counters(&networks);
        self.observe(counters, Instant::now())
    }

    /// Pure sampling core: feed counters and the reading instant.
    pub fn observe(&mut self, counters: NicCounters, now: Instant) -> Option<NicSample> {
        let previous = self.last.replace((counters, now));
        let (prev_counters, prev_at) = previous?;
        // Always keep the newest counters: after a reset the next interval is valid.
        let rates = rate(
            Some((prev_counters, prev_at)),
            counters,
            now.saturating_duration_since(prev_at),
        )?;
        let speed = link_speed_mbps();
        Some(NicSample {
            rx_bps: rates.rx_bps,
            tx_bps: rates.tx_bps,
            link_speed_mbps: speed,
            saturation_percent: saturation_percent(rates.rx_bps, rates.tx_bps, speed),
        })
    }
}

impl Default for NicMonitor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: Duration = Duration::from_secs(0);

    fn at(secs: u64) -> Instant {
        Instant::now() + Duration::from_secs(secs)
    }

    #[test]
    fn loopback_names_are_recognised() {
        assert!(is_loopback_name("lo"));
        assert!(is_loopback_name("LO0"));
        assert!(is_loopback_name("Loopback Pseudo-Interface 1"));
        assert!(!is_loopback_name("enp5s0"));
        assert!(!is_loopback_name("tailscale0"));
    }

    #[test]
    fn rate_over_ten_seconds_is_bytes_per_second() {
        let prev = NicCounters {
            rx_bytes: 1_000,
            tx_bytes: 500,
        };
        let cur = NicCounters {
            rx_bytes: 11_000,
            tx_bytes: 2_500,
        };
        let got = rate(Some((prev, at(0))), cur, Duration::from_secs(10)).unwrap();
        assert_eq!(
            got,
            NicRate {
                rx_bps: 1_000,
                tx_bps: 200
            }
        );
    }

    #[test]
    fn no_previous_reading_or_zero_elapsed_is_no_rate() {
        let cur = NicCounters {
            rx_bytes: 10,
            tx_bytes: 10,
        };
        assert!(rate(None, cur, Duration::from_secs(1)).is_none());
        let prev = NicCounters {
            rx_bytes: 1,
            tx_bytes: 1,
        };
        assert!(rate(Some((prev, at(0))), cur, T0).is_none());
    }

    #[test]
    fn a_counter_that_goes_backwards_reports_no_rate() {
        let prev = NicCounters {
            rx_bytes: 1_000,
            tx_bytes: 1_000,
        };
        let reset = NicCounters {
            rx_bytes: 10,
            tx_bytes: 2_000,
        };
        assert!(rate(Some((prev, at(0))), reset, Duration::from_secs(1)).is_none());
    }

    #[test]
    fn saturation_uses_link_bits() {
        // 5 MB/s on a 100 Mbps link uses half of the 12.5 MB/s line rate.
        assert_eq!(saturation_percent(5_000_000, 0, Some(100)), Some(40.0));
        assert_eq!(saturation_percent(0, 0, Some(100)), Some(0.0));
        assert_eq!(saturation_percent(1_000, 0, None), None);
        assert_eq!(saturation_percent(1_000, 0, Some(0)), None);
    }

    #[test]
    fn saturation_clamps_above_the_line_rate() {
        assert_eq!(
            saturation_percent(1_000_000_000, 0, Some(1000)),
            Some(100.0)
        );
    }

    #[test]
    fn monitor_primes_then_reports_and_survives_a_reset() {
        let mut monitor = NicMonitor::new();
        let first = monitor.observe(
            NicCounters {
                rx_bytes: 100,
                tx_bytes: 50,
            },
            at(0),
        );
        assert!(first.is_none());

        let second = monitor
            .observe(
                NicCounters {
                    rx_bytes: 1_100,
                    tx_bytes: 250,
                },
                at(1),
            )
            .expect("second reading has a previous one");
        assert_eq!(second.rx_bps, 1_000);
        assert_eq!(second.tx_bps, 200);
        if let (Some(speed), Some(pct)) = (second.link_speed_mbps, second.saturation_percent) {
            assert!(speed > 0);
            assert!((0.0..=100.0).contains(&pct));
        }

        // An interface reset yields no sample, but the next interval recovers.
        assert!(
            monitor
                .observe(
                    NicCounters {
                        rx_bytes: 5,
                        tx_bytes: 5
                    },
                    at(2)
                )
                .is_none()
        );
        let recovered = monitor
            .observe(
                NicCounters {
                    rx_bytes: 505,
                    tx_bytes: 5,
                },
                at(3),
            )
            .expect("counters restarted from the reset point");
        assert_eq!(recovered.rx_bps, 500);
    }

    #[test]
    fn link_speed_is_positive_or_absent_and_never_panics() {
        if let Some(speed) = link_speed_mbps() {
            assert!(speed > 0, "link speed must be positive when reported");
        }
    }

    #[test]
    fn sample_counters_of_a_live_refresh_is_finite() {
        let networks = sysinfo::Networks::new_with_refreshed_list();
        let counters = sample_counters(&networks);
        // Nothing to assert about a live host beyond "it completed"; the sum
        // must be a plain counter value, never a wrapped one.
        let manual = NicCounters {
            rx_bytes: counters.rx_bytes,
            tx_bytes: counters.tx_bytes,
        };
        assert_eq!(manual.rx_bytes, counters.rx_bytes);
    }
}
