//! Per-GPU admission. Two cards are never treated as one VRAM pool.

use crate::hardware::traits::GpuInfo;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GpuDevice {
    pub index: u32,
    pub uuid: Option<String>,
    pub name: String,
    pub vram_total: Option<u64>,
    pub vram_used: Option<u64>,
    pub utilization: Option<f32>,
    pub temperature_c: Option<f32>,
    pub power_watts: Option<f32>,
    pub power_limit_watts: Option<f32>,
    pub node_id: String,
}

impl GpuDevice {
    pub fn from_info(node_id: &str, gpu: &GpuInfo) -> Self {
        Self {
            index: gpu.index,
            uuid: gpu.uuid.clone(),
            name: gpu.name.clone().unwrap_or_else(|| format!("gpu{}", gpu.index)),
            vram_total: gpu.vram_total_bytes,
            vram_used: gpu.vram_used_bytes,
            utilization: gpu.utilization_percent,
            temperature_c: gpu.temperature_c,
            power_watts: gpu.power_watts,
            power_limit_watts: gpu.power_limit_watts,
            node_id: node_id.to_string(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct GpuPolicy {
    pub safety_margin: u64,
    pub temp_limit: f32,
    pub temp_resume: f32,
    pub power_limit: Option<f32>,
    pub kv_bytes_per_token: u64,
    pub multi_gpu_backend: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assignment {
    pub gpu_index: Option<u32>,
    pub node_id: String,
    pub reserved_bytes: u64,
    pub affinity: bool,
    pub fallback: bool,
    /// Set only when `multi_gpu_backend` is on and each listed GPU can hold the full estimate.
    pub multi_gpu: Vec<u32>,
    pub reason: String,
    pub admitted: bool,
    /// Bytes this placement expects system RAM to hold. Zero when the card holds the estimate.
    pub ram_bytes: u64,
    /// LM Studio `--gpu` value when this placement spills to RAM. `None` for a normal VRAM fit.
    pub gpu_offload: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Job {
    pub model: String,
    pub model_bytes: Option<u64>,
    pub context_tokens: u32,
    pub prefer: Option<u32>,
    pub allow_multi: bool,
    /// Weights are already resident, so the fit check must not charge them again.
    pub resident: bool,
    /// Empty means any observed card. A model that lives on one node must not reserve another node's GPU.
    pub node_id: String,
}

#[derive(Clone, Debug)]
struct Slot {
    device: GpuDevice,
    reserved: u64,
    hot: bool,
}

#[derive(Clone, Debug)]
struct HostBudget {
    total: Option<u64>,
    available: Option<u64>,
    reserve: u64,
    /// True only when the installed LM Studio accepts `--gpu` as an offload ratio.
    offload: bool,
    ram_reserved: u64,
}

/// Tracks each GPU separately. Reservations are additive on one card, never across cards.
#[derive(Clone, Debug)]
pub struct GpuScheduler {
    policy: GpuPolicy,
    slots: Vec<Slot>,
    affinity: HashMap<String, u32>,
    host: HostBudget,
}

impl GpuScheduler {
    pub fn new(policy: GpuPolicy) -> Self {
        Self {
            policy,
            slots: Vec::new(),
            affinity: HashMap::new(),
            host: HostBudget { total: None, available: None, reserve: 2 * 1024 * 1024 * 1024, offload: false, ram_reserved: 0 },
        }
    }

    /// Record measured system RAM. `offload` is true only after the LM Studio CLI
    /// has shown that `--gpu` is an offload ratio. Unknown RAM does not enable spill.
    pub fn observe_host(&mut self, total: Option<u64>, available: Option<u64>, reserve: u64, offload: bool) {
        self.host.total = total;
        self.host.available = available;
        if reserve > 0 {
            self.host.reserve = reserve;
        }
        self.host.offload = offload;
    }

    pub fn host_snapshot(&self) -> (Option<u64>, Option<u64>, u64, bool, u64) {
        (self.host.total, self.host.available, self.host.reserve, self.host.offload, self.host.ram_reserved)
    }

    pub fn ram_pressure(&self) -> bool {
        match self.host.available {
            Some(available) => available < self.host.reserve,
            None => false,
        }
    }

    pub fn policy(&self) -> &GpuPolicy {
        &self.policy
    }

    pub fn devices(&self) -> Vec<GpuDevice> {
        self.slots.iter().map(|slot| slot.device.clone()).collect()
    }

    pub fn hot(&self) -> Vec<u32> {
        self.slots.iter().filter(|slot| slot.hot).map(|slot| slot.device.index).collect()
    }

    /// Replace live readings. Reservations and affinity stay. A GPU that disappears
    /// drops its reservation because the card is no longer schedulable.
    pub fn observe(&mut self, devices: Vec<GpuDevice>) {
        let mut next = Vec::new();
        for device in devices {
            let previous = self.slots.iter().find(|slot| slot.device.index == device.index && slot.device.node_id == device.node_id);
            let mut hot = previous.map(|slot| slot.hot).unwrap_or(false);
            if let Some(temp) = device.temperature_c {
                if temp >= self.policy.temp_limit {
                    hot = true;
                } else if temp <= self.policy.temp_resume {
                    hot = false;
                }
            }
            if let (Some(limit), Some(power)) = (self.policy.power_limit, device.power_watts)
                && power > limit
            {
                hot = true;
            }
            let reserved = previous.map(|slot| slot.reserved).unwrap_or(0);
            next.push(Slot { device, reserved, hot });
        }
        self.slots = next;
    }

    pub fn release(&mut self, node_id: &str, index: u32, bytes: u64) {
        if let Some(slot) = self.slots.iter_mut().find(|slot| {
            slot.device.index == index && (node_id.is_empty() || slot.device.node_id == node_id)
        }) {
            slot.reserved = slot.reserved.saturating_sub(bytes);
        }
    }

    pub fn release_ram(&mut self, bytes: u64) {
        self.host.ram_reserved = self.host.ram_reserved.saturating_sub(bytes);
    }

    /// Assign every job, or none of them. Callers run the wave one job at a time when this returns `None`.
    pub fn allocate(&mut self, jobs: &[Job]) -> Option<Vec<Assignment>> {
        if self.slots.is_empty() {
            return Some(
                jobs.iter()
                    .map(|job| Assignment {
                        gpu_index: None,
                        node_id: String::new(),
                        reserved_bytes: 0,
                        affinity: false,
                        fallback: false,
                        multi_gpu: Vec::new(),
                        reason: format!("{} has no GPU telemetry; the existing router places it", job.model),
                        admitted: true,
                        ram_bytes: 0,
                        gpu_offload: None,
                    })
                    .collect(),
            );
        }
        let mut tentative: Vec<(usize, u64)> = Vec::new();
        let mut tentative_ram = 0u64;
        let mut out = Vec::new();
        for job in jobs {
            let Some(assignment) = self.pick(job, &tentative, tentative_ram) else {
                return None;
            };
            tentative_ram = tentative_ram.saturating_add(assignment.ram_bytes);
            if let Some(index) = assignment.gpu_index {
                let slot_index = self.position_of(&assignment.node_id, index)?;
                tentative.push((slot_index, assignment.reserved_bytes));
                if assignment.multi_gpu.len() > 1 {
                    for extra in &assignment.multi_gpu {
                        if *extra == index {
                            continue;
                        }
                        let extra_index = self.position_of(&assignment.node_id, *extra)?;
                        tentative.push((extra_index, assignment.reserved_bytes));
                    }
                }
            }
            out.push(assignment);
        }
        for (slot_index, bytes) in &tentative {
            self.slots[*slot_index].reserved = self.slots[*slot_index].reserved.saturating_add(*bytes);
        }
        self.host.ram_reserved = self.host.ram_reserved.saturating_add(tentative_ram);
        for (job, assignment) in jobs.iter().zip(out.iter()) {
            if let Some(index) = assignment.gpu_index {
                self.affinity.insert(job.model.clone(), index);
            }
        }
        Some(out)
    }

    fn pick(&self, job: &Job, tentative: &[(usize, u64)], tentative_ram: u64) -> Option<Assignment> {
        if !job.node_id.is_empty() && !self.slots.iter().any(|slot| slot.device.node_id == job.node_id) {
            return Some(self.unplaced(job, "that node has no GPU reading yet; the existing router places it"));
        }
        if job.resident {
            return Some(self.resident_assignment(job));
        }
        let need = self.need_bytes(job);
        let prefer = job.prefer.or_else(|| self.affinity.get(&job.model).copied());
        let affinity = self.affinity.get(&job.model).copied() == prefer && prefer.is_some();
        let mut ranked: Vec<usize> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| !slot.hot && (job.node_id.is_empty() || slot.device.node_id == job.node_id))
            .filter_map(|(index, _slot)| {
                let free = self.free_after(index, tentative)?;
                if let Some(need) = need
                    && free < need
                {
                    return None;
                }
                Some(index)
            })
            .collect();
        if ranked.is_empty() && need.is_none() {
            // Size is unknown and every measured GPU is hot or has no free-byte reading.
            // Leave placement to the existing router instead of inventing a fit.
            return Some(self.unplaced(job, "no GPU accepted an unknown-size placement"));
        }
        if ranked.is_empty()
            && let Some(need) = need
            && let Some(assignment) = self.offload_assignment(job, need, tentative, tentative_ram)
        {
            return Some(assignment);
        }
        ranked.sort_by(|a, b| {
            let free_a = self.free_after(*a, tentative).unwrap_or(0);
            let free_b = self.free_after(*b, tentative).unwrap_or(0);
            free_b.cmp(&free_a).then_with(|| {
                let temp_a = self.slots[*a].device.temperature_c.unwrap_or(0.0);
                let temp_b = self.slots[*b].device.temperature_c.unwrap_or(0.0);
                temp_a.total_cmp(&temp_b).then_with(|| self.slots[*a].device.index.cmp(&self.slots[*b].device.index))
            })
        });
        let preferred = prefer.and_then(|index| ranked.iter().find(|slot| self.slots[**slot].device.index == index).copied());
        let (slot_index, fallback) = if let Some(found) = preferred {
            (found, false)
        } else if prefer.is_some() {
            (*ranked.first()?, true)
        } else {
            (*ranked.first()?, false)
        };
        let mut multi = Vec::new();
        if job.allow_multi && self.policy.multi_gpu_backend && need.is_some() {
            let node = &self.slots[slot_index].device.node_id;
            let fitting: Vec<u32> = ranked
                .iter()
                .filter(|index| self.slots[**index].device.node_id == *node)
                .map(|index| self.slots[*index].device.index)
                .take(2)
                .collect();
            if fitting.len() == 2 {
                multi = fitting;
            }
        }
        let device = &self.slots[slot_index].device;
        let reserved = if multi.len() == 2 { need.unwrap_or(0) } else { need.unwrap_or(0) };
        let reason = if multi.len() == 2 {
            format!(
                "backend multi-GPU on {:?} ; each card reserved {reserved} bytes separately",
                multi
            )
        } else if fallback {
            format!("fallback to GPU {} because the preferred GPU cannot take this placement", device.index)
        } else if affinity {
            format!("affinity kept {} on GPU {}", job.model, device.index)
        } else if need.is_none() {
            format!("GPU {} selected; model size is unknown so no VRAM was reserved", device.index)
        } else {
            format!("GPU {} has room for {reserved} bytes plus the safety margin", device.index)
        };
        Some(Assignment {
            gpu_index: Some(device.index),
            node_id: device.node_id.clone(),
            reserved_bytes: if need.is_none() { 0 } else { reserved },
            affinity,
            fallback,
            multi_gpu: multi,
            reason,
            admitted: true,
            ram_bytes: 0,
            gpu_offload: None,
        })
    }

    fn position_of(&self, node_id: &str, index: u32) -> Option<usize> {
        self.slots.iter().position(|slot| {
            slot.device.index == index && (node_id.is_empty() || slot.device.node_id == node_id)
        })
    }

    pub fn slot_heat(&self) -> Vec<(String, u32, bool)> {
        self.slots
            .iter()
            .map(|slot| (slot.device.node_id.clone(), slot.device.index, slot.hot))
            .collect()
    }

    /// Spill the part that does not fit on one card into measured system RAM.
    /// The ratio is the LM Studio `--gpu` offload ratio. The two cards are not added together.
    fn offload_assignment(&self, job: &Job, need: u64, tentative: &[(usize, u64)], tentative_ram: u64) -> Option<Assignment> {
        if !self.host.offload {
            return None;
        }
        let mut ranked: Vec<usize> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| !slot.hot && (job.node_id.is_empty() || slot.device.node_id == job.node_id))
            .map(|(index, _)| index)
            .collect();
        ranked.sort_by(|a, b| {
            let free_a = self.free_after(*a, tentative).unwrap_or(0);
            let free_b = self.free_after(*b, tentative).unwrap_or(0);
            free_b.cmp(&free_a).then_with(|| self.slots[*a].device.index.cmp(&self.slots[*b].device.index))
        });
        let slot_index = *ranked.first()?;
        let free = self.free_after(slot_index, tentative).unwrap_or(0);
        let gpu_budget = free.min(need);
        let overflow = need.saturating_sub(gpu_budget);
        let available = self.host.available?;
        let room = available.saturating_sub(self.host.reserve).saturating_sub(self.host.ram_reserved).saturating_sub(tentative_ram);
        if room < overflow {
            return None;
        }
        let arg = Self::gpu_offload_arg(gpu_budget, need);
        let device = &self.slots[slot_index].device;
        Some(Assignment {
            gpu_index: Some(device.index),
            node_id: device.node_id.clone(),
            reserved_bytes: gpu_budget,
            affinity: false,
            fallback: true,
            multi_gpu: Vec::new(),
            reason: format!(
                "GPU {} keeps {gpu_budget} bytes; LM Studio --gpu {arg} leaves {overflow} bytes in system RAM. The cards are not summed, and layer placement stays with LM Studio",
                device.index
            ),
            admitted: true,
            ram_bytes: overflow,
            gpu_offload: Some(arg),
        })
    }

    fn resident_assignment(&self, job: &Job) -> Assignment {
        let slot = job.prefer.and_then(|index| self.slots.iter().find(|slot| slot.device.index == index && !slot.hot));
        let Some(slot) = slot else {
            return self.unplaced(job, "model is already loaded; the existing router keeps its placement");
        };
        Assignment {
            gpu_index: Some(slot.device.index),
            node_id: slot.device.node_id.clone(),
            reserved_bytes: 0,
            affinity: true,
            fallback: false,
            multi_gpu: Vec::new(),
            reason: format!("{} is already loaded on GPU {}; its weights are not reserved again", job.model, slot.device.index),
            admitted: true,
            ram_bytes: 0,
            gpu_offload: None,
        }
    }

    fn unplaced(&self, job: &Job, reason: &str) -> Assignment {
        Assignment {
            gpu_index: None,
            node_id: String::new(),
            reserved_bytes: 0,
            affinity: false,
            fallback: false,
            multi_gpu: Vec::new(),
            reason: format!("{}: {reason}", job.model),
            admitted: true,
            ram_bytes: 0,
            gpu_offload: None,
        }
    }

pub fn gpu_offload_arg(gpu_budget: u64, model_memory: u64) -> String {
    if model_memory == 0 || gpu_budget >= model_memory {
        return "max".into();
    }
    let ratio = gpu_budget as f64 / model_memory as f64;
    if ratio <= 0.01 {
        "off".into()
    } else {
        format!("{ratio:.2}")
    }
}

    fn need_bytes(&self, job: &Job) -> Option<u64> {
        let kv = u64::from(job.context_tokens).saturating_mul(self.policy.kv_bytes_per_token);
        match job.model_bytes {
            Some(bytes) => Some(bytes.saturating_add(kv)),
            None if job.context_tokens > 0 => Some(kv),
            None => None,
        }
    }

    /// Free bytes on one GPU after hardware use, existing reservations, tentative reservations, and the margin.
    fn free_after(&self, slot_index: usize, tentative: &[(usize, u64)]) -> Option<u64> {
        let slot = &self.slots[slot_index];
        let total = slot.device.vram_total?;
        let used = slot.device.vram_used.unwrap_or(0);
        let extra: u64 = tentative.iter().filter(|(index, _)| *index == slot_index).map(|(_, bytes)| *bytes).sum();
        Some(
            total
                .saturating_sub(used)
                .saturating_sub(slot.reserved)
                .saturating_sub(extra)
                .saturating_sub(self.policy.safety_margin),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> GpuPolicy {
        GpuPolicy {
            safety_margin: 512,
            temp_limit: 85.0,
            temp_resume: 75.0,
            power_limit: Some(70.0),
            kv_bytes_per_token: 2,
            multi_gpu_backend: false,
        }
    }

    fn card(index: u32, total: u64, used: u64, temp: f32) -> GpuDevice {
        GpuDevice {
            index,
            uuid: Some(format!("GPU-{index}")),
            name: format!("RTX 3050 {index}"),
            vram_total: Some(total),
            vram_used: Some(used),
            utilization: Some(10.0),
            temperature_c: Some(temp),
            power_watts: Some(40.0),
            power_limit_watts: Some(70.0),
            node_id: "local".into(),
        }
    }

    fn job(model: &str, bytes: u64) -> Job {
        Job {
            model: model.into(),
            model_bytes: Some(bytes),
            context_tokens: 10,
            prefer: None,
            allow_multi: false,
            resident: false,
            node_id: String::new(),
        }
    }

    #[test]
    fn a_loaded_model_is_admitted_when_free_vram_is_inside_the_margin() {
        let mut gpu = GpuScheduler::new(GpuPolicy { safety_margin: 2_000, ..policy() });
        gpu.observe(vec![card(0, 6_000, 5_500, 30.0), card(1, 6_000, 5_500, 30.0)]);
        let mut resident = job("coder", 4_000);
        resident.resident = true;
        resident.prefer = Some(0);
        let placed = gpu.allocate(&[resident]).unwrap();
        assert_eq!(placed[0].gpu_index, Some(0));
        assert_eq!(placed[0].reserved_bytes, 0);
        assert!(gpu.allocate(&[job("other", 4_000)]).is_none());
    }

    #[test]
    fn ram_offload_uses_one_card_and_stops_when_ram_is_reserved() {
        let mut gpu = GpuScheduler::new(GpuPolicy { safety_margin: 1_000, ..policy() });
        gpu.observe(vec![card(0, 6_000, 5_500, 30.0), card(1, 6_000, 1_000, 30.0)]);
        gpu.observe_host(Some(32_000), Some(20_000), 2_000, true);
        let placed = gpu.allocate(&[job("big", 8_000)]).unwrap();
        assert_eq!(placed[0].gpu_index, Some(1));
        assert!(placed[0].ram_bytes > 0);
        assert!(placed[0].gpu_offload.is_some());
        assert!(placed[0].reason.contains("not summed"));
        gpu.observe_host(Some(32_000), Some(2_500), 2_000, true);
        assert!(gpu.allocate(&[job("bigger", 8_000)]).is_none());
    }

    #[test]
    fn two_cards_are_not_one_pool() {
        let mut gpu = GpuScheduler::new(policy());
        gpu.observe(vec![card(0, 4_000, 0, 40.0), card(1, 4_000, 0, 40.0)]);
        let placed = gpu.allocate(&[job("big", 7_000)]);
        assert!(placed.is_none());
    }

    #[test]
    fn independent_models_land_on_separate_cards() {
        let mut gpu = GpuScheduler::new(policy());
        gpu.observe(vec![card(0, 8_000, 0, 40.0), card(1, 8_000, 0, 50.0)]);
        let placed = gpu.allocate(&[job("a", 3_000), job("b", 3_000)]).unwrap();
        assert_ne!(placed[0].gpu_index, placed[1].gpu_index);
        assert!(placed.iter().all(|item| item.multi_gpu.is_empty()));
    }

    #[test]
    fn affinity_reuses_the_card_that_already_holds_the_model() {
        let mut gpu = GpuScheduler::new(policy());
        gpu.observe(vec![card(0, 8_000, 0, 60.0), card(1, 8_000, 0, 40.0)]);
        let first = gpu.allocate(&[job("coder", 1_000)]).unwrap();
        gpu.release(&first[0].node_id, first[0].gpu_index.unwrap(), first[0].reserved_bytes);
        let second = gpu.allocate(&[job("coder", 1_000)]).unwrap();
        assert_eq!(second[0].gpu_index, first[0].gpu_index);
        assert!(second[0].affinity);
    }

    #[test]
    fn a_hot_card_stops_taking_new_work_and_resumes_below_the_threshold() {
        let mut gpu = GpuScheduler::new(policy());
        gpu.observe(vec![card(0, 8_000, 0, 90.0), card(1, 8_000, 0, 40.0)]);
        let placed = gpu.allocate(&[job("coder", 1_000)]).unwrap();
        assert_eq!(placed[0].gpu_index, Some(1));
        gpu.observe(vec![card(0, 8_000, 0, 80.0), card(1, 8_000, 100, 40.0)]);
        assert_eq!(gpu.hot(), vec![0]);
        gpu.observe(vec![card(0, 8_000, 0, 70.0), card(1, 8_000, 7_000, 40.0)]);
        assert!(gpu.hot().is_empty());
        let resumed = gpu.allocate(&[job("other", 1_000)]).unwrap();
        assert_eq!(resumed[0].gpu_index, Some(0));
    }

    #[test]
    fn fallback_leaves_a_card_that_cannot_fit() {
        let mut gpu = GpuScheduler::new(policy());
        gpu.observe(vec![card(0, 8_000, 7_000, 40.0), card(1, 8_000, 0, 40.0)]);
        let mut preferred = job("coder", 1_000);
        preferred.prefer = Some(0);
        let placed = gpu.allocate(&[preferred]).unwrap();
        assert_eq!(placed[0].gpu_index, Some(1));
        assert!(placed[0].fallback);
    }

    #[test]
    fn explicit_multi_gpu_reserves_the_full_estimate_on_each_card() {
        let mut policy = policy();
        policy.multi_gpu_backend = true;
        let mut gpu = GpuScheduler::new(policy);
        gpu.observe(vec![card(0, 8_000, 0, 40.0), card(1, 8_000, 0, 40.0)]);
        let mut work = job("wide", 6_000);
        work.allow_multi = true;
        let placed = gpu.allocate(&[work]).unwrap();
        assert_eq!(placed[0].multi_gpu, vec![0, 1]);
        let again = gpu.allocate(&[job("wide", 2_000)]);
        assert!(again.is_none(), "both cards already hold a full reservation");
    }

    #[test]
    fn unknown_vram_does_not_count_as_free_capacity() {
        let mut gpu = GpuScheduler::new(policy());
        let mut blank = card(0, 0, 0, 40.0);
        blank.vram_total = None;
        blank.vram_used = None;
        gpu.observe(vec![blank, card(1, 8_000, 0, 40.0)]);
        let placed = gpu.allocate(&[job("coder", 3_000)]).unwrap();
        assert_eq!(placed[0].gpu_index, Some(1));
    }
}
