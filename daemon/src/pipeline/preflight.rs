//! Pre-Flight Capability Gate for multi-agent pipelines.
//!
//! Validates BEFORE Stage 1 starts that online, non-draining, healthy nodes
//! satisfy every stage's required role, VRAM headroom floor, OS constraint,
//! and required MCP tools.

use crate::control::{NodeInfo, SwarmControl};
use crate::data::routing::vram_floor_bytes;
use crate::mcp::distributed::SwarmToolRouter;
use crate::pipeline::schema::{PipelineSpec, PipelineStep, StageSpec};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissingCapability {
    pub stage_id: String,
    pub kind: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreflightReport {
    pub ok: bool,
    pub checked_nodes: usize,
    pub eligible_nodes: usize,
    pub missing_capabilities: Vec<MissingCapability>,
    pub stage_assignments: HashMap<String, String>,
}

fn flatten_stages(spec: &PipelineSpec) -> Vec<&StageSpec> {
    let mut out = Vec::new();
    for step in &spec.stages {
        match step {
            PipelineStep::Stage(s) => out.push(s),
            PipelineStep::Parallel(g) => {
                for s in &g.parallel {
                    out.push(s);
                }
            }
        }
    }
    out
}

pub fn run_preflight(
    spec: &PipelineSpec,
    swarm: &SwarmControl,
    mcp_router: &SwarmToolRouter,
) -> PreflightReport {
    let all_nodes = swarm.all_nodes();
    let checked_nodes = all_nodes.len();
    let eligible: Vec<NodeInfo> = all_nodes
        .iter()
        .filter(|n| swarm.execution_ready(&n.node_id))
        .cloned()
        .collect();

    let cfg = swarm.config();
    let floor_pct = cfg.scheduling.vram_floor_percent;
    let floor_min_mb = cfg.scheduling.vram_floor_min_mb;
    let any_node_declares_roles = all_nodes.iter().any(|n| !n.roles.is_empty());

    let mut missing = Vec::new();
    let mut stage_assignments = HashMap::new();

    if spec.max_iterations == 0 {
        missing.push(MissingCapability {
            stage_id: "pipeline".into(),
            kind: "invalid_config".into(),
            detail: "max_iterations must be at least 1".into(),
        });
    }

    let sequential_stage_ids: HashSet<&str> = spec
        .stages
        .iter()
        .filter_map(|step| match step {
            PipelineStep::Stage(s) => Some(s.stage_id.as_str()),
            PipelineStep::Parallel(_) => None,
        })
        .collect();

    for stage in flatten_stages(spec) {
        if stage.max_iterations == Some(0) {
            missing.push(MissingCapability {
                stage_id: stage.stage_id.clone(),
                kind: "invalid_config".into(),
                detail: "stage max_iterations must be at least 1".into(),
            });
            continue;
        }
        if let Some(ref target) = stage.loop_back_to
            && !sequential_stage_ids.contains(target.as_str())
        {
            missing.push(MissingCapability {
                stage_id: stage.stage_id.clone(),
                kind: "invalid_loop_target".into(),
                detail: format!("loop_back_to target '{target}' does not exist"),
            });
            continue;
        }

        if eligible.is_empty() {
            missing.push(MissingCapability {
                stage_id: stage.stage_id.clone(),
                kind: "no_eligible_nodes".into(),
                detail: "no online, healthy, non-draining nodes are available".into(),
            });
            continue;
        }

        // 1. Check role & OS matching nodes.
        let mut matching: Vec<&NodeInfo> = eligible
            .iter()
            .filter(|n| {
                if let Some(ref os) = stage.required_os
                    && !n.os.eq_ignore_ascii_case(os)
                {
                    return false;
                }
                true
            })
            .collect();

        if !stage.role.trim().is_empty() {
            let role_matches: Vec<&NodeInfo> = matching
                .iter()
                .copied()
                .filter(|n| n.roles.iter().any(|r| r.eq_ignore_ascii_case(&stage.role)))
                .collect();

            if !role_matches.is_empty() {
                matching = role_matches;
            } else if spec.strict_roles || any_node_declares_roles {
                // If nodes declare roles (or strict_roles is enabled) and none of the eligible nodes match, fail!
                missing.push(MissingCapability {
                    stage_id: stage.stage_id.clone(),
                    kind: "missing_role".into(),
                    detail: format!(
                        "no online non-draining node satisfies required role '{}'",
                        stage.role
                    ),
                });
                continue;
            }
        }

        if matching.is_empty() {
            missing.push(MissingCapability {
                stage_id: stage.stage_id.clone(),
                kind: "missing_os".into(),
                detail: format!(
                    "no online non-draining node satisfies required os '{}'",
                    stage.required_os.as_deref().unwrap_or("")
                ),
            });
            continue;
        }

        // 2. Check model availability (either preferred_model or at least one model on matching nodes).
        {
            let reg = swarm.registry();
            let guard = reg.read().unwrap();
            if let Some(ref model) = stage.preferred_model
                && !model.trim().is_empty()
            {
                let model_matches: Vec<&NodeInfo> = matching
                    .iter()
                    .copied()
                    .filter(|n| guard.models_on_node(&n.node_id).iter().any(|m| m.id == *model))
                    .collect();
                if model_matches.is_empty() {
                    missing.push(MissingCapability {
                        stage_id: stage.stage_id.clone(),
                        kind: "missing_model".into(),
                        detail: format!("model '{model}' is not available on any eligible node"),
                    });
                    continue;
                }
                matching = model_matches;
            } else {
                let any_model_matches: Vec<&NodeInfo> = matching
                    .iter()
                    .copied()
                    .filter(|n| !guard.models_on_node(&n.node_id).is_empty())
                    .collect();
                if any_model_matches.is_empty() {
                    missing.push(MissingCapability {
                        stage_id: stage.stage_id.clone(),
                        kind: "missing_model".into(),
                        detail: format!(
                            "no models are registered on any eligible node for stage '{}'",
                            stage.stage_id
                        ),
                    });
                    continue;
                }
                matching = any_model_matches;
            }
        }

        // 3. Check VRAM headroom floor for GPU nodes (either already warm with preferred_model or above floor).
        let vram_ok: Vec<&NodeInfo> = matching
            .iter()
            .copied()
            .filter(|n| {
                let (total_mb, _, free_mb) = n.vram_mb();
                if total_mb == 0 {
                    return true;
                }
                let is_warm = stage.preferred_model.as_ref().is_some_and(|m| {
                    swarm.registry().read().unwrap().is_loaded_on(m, &n.node_id)
                });
                if is_warm {
                    return true;
                }
                let floor_mb = vram_floor_bytes(total_mb * 1024 * 1024, floor_pct, floor_min_mb) / (1024 * 1024);
                free_mb >= floor_mb
            })
            .collect();

        if vram_ok.is_empty() {
            missing.push(MissingCapability {
                stage_id: stage.stage_id.clone(),
                kind: "vram_floor".into(),
                detail: format!(
                    "eligible nodes for stage '{}' have insufficient free VRAM below {}% / {} MB floor",
                    stage.stage_id, floor_pct, floor_min_mb
                ),
            });
            continue;
        }

        // 4. Check required MCP tools across the active swarm tool registry.
        let mut tools_ok = true;
        for tool_ref in &stage.required_mcp_tools {
            if let Err(err) = mcp_router.resolve_target(tool_ref, stage.required_os.as_deref(), None) {
                missing.push(MissingCapability {
                    stage_id: stage.stage_id.clone(),
                    kind: "missing_mcp_tool".into(),
                    detail: err,
                });
                tools_ok = false;
            }
        }
        if !tools_ok {
            continue;
        }

        stage_assignments.insert(stage.stage_id.clone(), vram_ok[0].name.clone());
    }

    PreflightReport {
        ok: missing.is_empty(),
        checked_nodes,
        eligible_nodes: eligible.len(),
        missing_capabilities: missing,
        stage_assignments,
    }
}
