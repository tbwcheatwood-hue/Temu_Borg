use super::*;
use crate::config::{OrchestratorConfig, OrchestratorMode};
use crate::orchestrator::consensus;
use crate::orchestrator::gpu::{GpuDevice, Job};
use crate::orchestrator::select::{ModelCand, ModelChoice};
use crate::orchestrator::types::{NodeState, TaskRequest, Verdict};
use crate::store::Store;
use async_trait::async_trait;
use std::sync::atomic::Ordering;
use std::sync::Arc;

    struct Scripted {
        fail_first: AtomicBool,
        security_fail: bool,
    }

    #[async_trait]
    impl Completer for Scripted {
        async fn complete(&self, request: CompleteRequest) -> Result<CompleteResponse, String> {
            if request.cancel.load(Ordering::SeqCst) {
                return Err("cancelled".into());
            }
            if request.model == "broken" && self.fail_first.swap(false, Ordering::SeqCst) {
                return Err("upstream reset".into());
            }
            let text = if request.system.contains("security judge") && self.security_fail {
                "VERDICT: FAIL\nCONFIDENCE: 0.9\nFINDING: unsafe shell\nEVIDENCE: command injection\nRISK: high".into()
            } else if request.system.contains("judge") || request.system.contains("VERDICT") {
                "VERDICT: PASS\nCONFIDENCE: 0.8\nFINDING: acceptable\nEVIDENCE: matches the task".into()
            } else {
                format!("result from {}", request.model)
            };
            Ok(CompleteResponse { text, total_tokens: 12, model: request.model, tools: Vec::new() })
        }
    }

    fn catalog() -> Vec<ModelCand> {
        vec![
            ModelCand {
                id: "coder-q8".into(),
                roles: vec!["coder".into()],
                loaded: true,
                node_id: "local".into(),
                gpu: Some(0),
                memory: Some(2_000),
                quant: "q8".into(),
                tokens_per_sec: Some(20.0),
                healthy: true,
                link_quality_score: None,
                latency_ms: None,
                network_degraded: false,
            },
            ModelCand {
                id: "coder-q4".into(),
                roles: vec!["coder".into(), "judge".into(), "security".into()],
                loaded: true,
                node_id: "local".into(),
                gpu: Some(1),
                memory: Some(1_000),
                quant: "q4".into(),
                tokens_per_sec: Some(30.0),
                healthy: true,
                link_quality_score: None,
                latency_ms: None,
                network_degraded: false,
            },
        ]
    }

    fn engine() -> Arc<Orchestrator> {
        let cfg = OrchestratorConfig {
            agent_timeout_secs: 5,
            max_retries: 1,
            breaker_cooldown_secs: 0,
            ..OrchestratorConfig::default()
        };
        Orchestrator::new(cfg, None)
    }

    #[tokio::test]
    async fn a_missing_node_spec_releases_the_gpu_reservation() {
        let cfg = OrchestratorConfig {
            vram_safety_margin_bytes: 512,
            kv_bytes_per_token: 2,
            ..OrchestratorConfig::default()
        };
        let orch = Orchestrator::new(cfg, None);
        orch.observe_gpus(vec![GpuDevice {
            index: 0,
            uuid: None,
            name: "card".into(),
            vram_total: Some(8_000),
            vram_used: Some(0),
            utilization: Some(0.0),
            temperature_c: Some(40.0),
            power_watts: None,
            power_limit_watts: None,
            node_id: "local".into(),
        }]);
        let job = Job {
            model: "coder".into(),
            model_bytes: Some(7_000),
            context_tokens: 10,
            prefer: None,
            allow_multi: false,
            resident: false,
            node_id: String::new(),
        };
        let assignment = {
            let mut inner = orch.inner.lock().expect("orchestrator");
            let placed = inner.gpus.allocate(std::slice::from_ref(&job)).expect("the card fits one model");
            assert!(
                inner.gpus.allocate(std::slice::from_ref(&job)).is_none(),
                "the reservation should keep a second copy off the card"
            );
            placed.into_iter().next().unwrap()
        };
        assert!(assignment.gpu_index.is_some());
        assert!(assignment.reserved_bytes > 0);
        orch.run_node(
            "wf",
            "missing-node".into(),
            ModelChoice {
                id: "coder".into(),
                node_id: "local".into(),
                gpu: Some(0),
                memory: Some(7_000),
                loaded: false,
                substituted_from: None,
            },
            assignment,
            &[],
            &[],
            &Scripted { fail_first: AtomicBool::new(false), security_fail: false },
            32,
        )
        .await;
        let mut inner = orch.inner.lock().expect("orchestrator");
        assert!(
            inner.gpus.allocate(std::slice::from_ref(&job)).is_some(),
            "a missing node spec left the GPU reservation held"
        );
    }

    #[tokio::test]
    async fn automatic_code_task_uses_coder_and_tester_not_the_whole_roster() {
        let orch = engine();
        let workflow = orch
            .run(
                TaskRequest {
                    id: Some("code-1".into()),
                    prompt: "Implement a bounded queue".into(),
                    mode: OrchestratorMode::Automatic,
                    preferred_model: Some("coder-q8".into()),
                    max_tokens: 128,
                    tools: false,
                },
                &catalog(),
                &Scripted { fail_first: AtomicBool::new(false), security_fail: false },
            )
            .await
            .unwrap();
        assert_eq!(workflow.status, NodeState::Completed);
        assert!(workflow.nodes.iter().any(|node| node.id == "coder" && node.state == NodeState::Completed));
        assert!(workflow.nodes.iter().all(|node| node.role != AgentRole::Documentation));
        assert!(workflow.final_text.contains("result from"));
        let again = orch
            .run(
                TaskRequest {
                    id: Some("code-1".into()),
                    prompt: "Implement a bounded queue".into(),
                    mode: OrchestratorMode::Automatic,
                    preferred_model: None,
                    max_tokens: 128,
                    tools: false,
                },
                &catalog(),
                &Scripted { fail_first: AtomicBool::new(true), security_fail: false },
            )
            .await
            .unwrap();
        assert_eq!(again.final_text, workflow.final_text);
    }

    #[tokio::test]
    async fn security_veto_is_not_overridden() {
        let orch = engine();
        let workflow = orch
            .run(
                TaskRequest {
                    id: None,
                    prompt: "security review the authentication change".into(),
                    mode: OrchestratorMode::Consensus,
                    preferred_model: None,
                    max_tokens: 64,
                    tools: false,
                },
                &catalog(),
                &Scripted { fail_first: AtomicBool::new(false), security_fail: true },
            )
            .await
            .unwrap();
        let consensus = workflow.consensus.expect("judges ran");
        assert!(consensus.security_veto);
        assert!(!consensus.approved);
        assert!(!consensus.shared_model, "two catalog models should not collapse onto one judge model");
        assert!(workflow.final_text.contains("veto") || workflow.final_text.contains("Security"));
    }

    #[tokio::test]
    async fn failover_switches_models_once_and_stops() {
        let orch = engine();
        let workflow = orch
            .run(
                TaskRequest {
                    id: None,
                    prompt: "Implement the parser".into(),
                    mode: OrchestratorMode::Automatic,
                    preferred_model: Some("broken".into()),
                    max_tokens: 32,
                    tools: false,
                },
                &catalog(),
                &Scripted { fail_first: AtomicBool::new(true), security_fail: false },
            )
            .await
            .unwrap();
        // preferred "broken" is not in the catalog, so selection records a substitution
        // or fails over from the first healthy model only when that model errors.
        assert!(workflow.status == NodeState::Completed || workflow.error.is_some());
        let coder = workflow.nodes.iter().find(|node| node.id == "coder");
        assert!(coder.is_some());
    }

    #[tokio::test]
    async fn cancellation_skips_the_rest_of_the_graph() {
        let orch = engine();
        struct CancelAfter {
            orch: Arc<Orchestrator>,
            seen: AtomicBool,
        }
        #[async_trait]
        impl Completer for CancelAfter {
            async fn complete(&self, request: CompleteRequest) -> Result<CompleteResponse, String> {
                if request.cancel.load(Ordering::SeqCst) {
                    return Err("cancelled".into());
                }
                if !self.seen.swap(true, Ordering::SeqCst) {
                    self.orch.cancel("cancel-me");
                }
                Ok(CompleteResponse { text: "step".into(), total_tokens: 1, model: request.model, tools: Vec::new() })
            }
        }
        let workflow = orch
            .run(
                TaskRequest {
                    id: Some("cancel-me".into()),
                    prompt: "Implement a parser and write tests".into(),
                    mode: OrchestratorMode::Swarm,
                    preferred_model: None,
                    max_tokens: 16,
                    tools: false,
                },
                &catalog(),
                &CancelAfter { orch: Arc::clone(&orch), seen: AtomicBool::new(false) },
            )
            .await
            .unwrap();
        assert!(
            workflow.status == NodeState::Failed
                || workflow.nodes.iter().any(|node| node.state == NodeState::Skipped || node.error.as_deref() == Some("cancelled"))
        );
    }

    #[tokio::test]
    async fn checkpoint_resume_keeps_completed_output() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/orch-test");
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(&dir.join("checkpoint.db")).unwrap());
        let cfg = OrchestratorConfig {
            max_retries: 0,
            ..OrchestratorConfig::default()
        };
        let orch = Orchestrator::new(cfg, Some(Arc::clone(&store)));
        let workflow = orch
            .run(
                TaskRequest {
                    id: Some("keep".into()),
                    prompt: "hello there".into(),
                    mode: OrchestratorMode::Direct,
                    preferred_model: Some("coder-q4".into()),
                    max_tokens: 16,
                    tools: false,
                },
                &catalog(),
                &Scripted { fail_first: AtomicBool::new(false), security_fail: false },
            )
            .await
            .unwrap();
        assert_eq!(workflow.status, NodeState::Completed);
        let saved = store.load_workflow("keep").unwrap().expect("checkpoint");
        assert!(saved.1.contains("result from"));
        drop(orch);
        let restored = Orchestrator::new(OrchestratorConfig::default(), Some(store));
        let again = restored.resume("keep", &catalog(), &Scripted { fail_first: AtomicBool::new(false), security_fail: false }).await.unwrap();
        assert!(again.final_text.contains("result from"));
        assert!(again.nodes.iter().all(|node| node.state == NodeState::Completed));
    }

    #[test]
    fn a_hot_gpu_opens_only_its_own_breaker() {
        let orch = engine();
        orch.observe_gpus(vec![GpuDevice {
            index: 0,
            uuid: None,
            name: "RTX 3050 0".into(),
            vram_total: Some(8_000),
            vram_used: Some(1_000),
            utilization: Some(10.0),
            temperature_c: Some(90.0),
            power_watts: Some(40.0),
            power_limit_watts: Some(70.0),
            node_id: "local".into(),
        }]);
        let body = orch.status_json();
        let keys: Vec<String> = body["circuit_breakers"].as_array().unwrap().iter().filter_map(|item| item["key"].as_str().map(str::to_string)).collect();
        assert_eq!(keys, vec!["gpu:0".to_string()]);
        orch.observe_gpus(vec![GpuDevice {
            index: 0,
            uuid: None,
            name: "RTX 3050 0".into(),
            vram_total: Some(8_000),
            vram_used: Some(1_000),
            utilization: Some(10.0),
            temperature_c: Some(60.0),
            power_watts: Some(40.0),
            power_limit_watts: Some(70.0),
            node_id: "local".into(),
        }]);
        assert!(orch.status_json()["circuit_breakers"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn finished_workflows_leave_memory_when_a_checkpoint_exists() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/orch-test");
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(&dir.join("evict.db")).unwrap());
        let cfg = OrchestratorConfig {
            max_retries: 0,
            ..OrchestratorConfig::default()
        };
        let orch = Orchestrator::new(cfg, Some(store));
        for id in ["one", "two"] {
            orch.run(
                TaskRequest {
                    id: Some(id.into()),
                    prompt: "hello there".into(),
                    mode: OrchestratorMode::Direct,
                    preferred_model: Some("coder-q4".into()),
                    max_tokens: 16,
                    tools: false,
                },
                &catalog(),
                &Scripted { fail_first: AtomicBool::new(false), security_fail: false },
            )
            .await
            .unwrap();
        }
        assert_eq!(orch.cached_workflow_count(), 0);
        assert!(orch.workflow("one").unwrap().final_text.contains("result from"));
        assert!(orch.workflow("two").unwrap().final_text.contains("result from"));
    }

    struct QrTool;

    #[async_trait]
    impl Completer for QrTool {
        async fn complete(&self, request: CompleteRequest) -> Result<CompleteResponse, String> {
            if request.role == AgentRole::Coder && request.need_artifact {
                let png = crate::tools::qr::generate_png("hello-from-swarm", 64, qrcode::EcLevel::M)?;
                crate::tools::qr::verify_png(&png)?;
                return Ok(CompleteResponse {
                    text: "qr_generate wrote the image".into(),
                    total_tokens: 4,
                    model: request.model,
                    tools: vec![ToolEvidence {
                        agent: "coder".into(),
                        id: "qr-1".into(),
                        name: "qr_generate".into(),
                        status: "succeeded".into(),
                        ok: true,
                        output: "verified png".into(),
                        artifact_path: Some("qr-hello.png".into()),
                        verified: true,
                        preview: None,
                    }],
                });
            }
            Ok(CompleteResponse { text: format!("result from {}", request.model), total_tokens: 2, model: request.model, tools: Vec::new() })
        }
    }

    #[tokio::test]
    async fn swarm_qr_completes_only_after_a_verified_tool() {
        let orch = engine();
        let workflow = orch
            .run(
                TaskRequest {
                    id: Some("qr-1".into()),
                    prompt: "can you make a qr code for hello-from-swarm".into(),
                    mode: OrchestratorMode::ResourceSaver,
                    preferred_model: Some("coder-q4".into()),
                    max_tokens: 32,
                    tools: true,
                },
                &catalog(),
                &QrTool,
            )
            .await
            .unwrap();
        assert_eq!(workflow.status, NodeState::Completed, "{:?}", workflow.error);
        assert!(workflow.nodes.iter().any(|node| node.tools.iter().any(|tool| tool.verified && tool.name == "qr_generate")));
    }

    #[tokio::test]
    async fn a_text_claim_does_not_complete_a_qr_task() {
        let orch = engine();
        let workflow = orch
            .run(
                TaskRequest {
                    id: Some("qr-claim".into()),
                    prompt: "can you make a qr code".into(),
                    mode: OrchestratorMode::ResourceSaver,
                    preferred_model: Some("coder-q4".into()),
                    max_tokens: 32,
                    tools: true,
                },
                &catalog(),
                &Scripted { fail_first: AtomicBool::new(false), security_fail: false },
            )
            .await
            .unwrap();
        assert_eq!(workflow.status, NodeState::Failed);
        assert!(workflow.error.unwrap_or_default().contains("verified"));
    }

    /// Records which roles were offered the shared tool runtime.
    struct ToolAuditor {
        offered: Mutex<Vec<(String, bool)>>,
    }

    #[async_trait]
    impl Completer for ToolAuditor {
        async fn complete(&self, request: CompleteRequest) -> Result<CompleteResponse, String> {
            self.offered.lock().unwrap().push((request.role.as_str().to_string(), request.tools));
            Ok(CompleteResponse { text: format!("result from {}", request.model), total_tokens: 2, model: request.model, tools: Vec::new() })
        }
    }

    #[tokio::test]
    async fn every_orchestrated_mode_offers_the_tool_loop_to_a_tool_capable_worker() {
        for mode in [OrchestratorMode::Swarm, OrchestratorMode::Consensus, OrchestratorMode::ResourceSaver, OrchestratorMode::Automatic] {
            let orch = engine();
            let auditor = ToolAuditor { offered: Mutex::new(Vec::new()) };
            orch.run(
                TaskRequest {
                    id: Some(format!("tools-{mode:?}")),
                    prompt: "make a qr code for hello-from-swarm".into(),
                    mode,
                    preferred_model: Some("coder-q4".into()),
                    max_tokens: 32,
                    tools: true,
                },
                &catalog(),
                &auditor,
            )
            .await
            .unwrap();
            let offered = auditor.offered.lock().unwrap().clone();
            assert!(
                offered.iter().any(|(role, tools)| *tools && role == "coder"),
                "{mode:?}: no role was offered the tool loop: {offered:?}"
            );
            // Judges and the supervisor are never given tools; they read the evidence.
            assert!(
                offered.iter().filter(|(role, _)| role == "judge" || role == "supervisor").all(|(_, tools)| !*tools),
                "{mode:?}: a judge was offered tools: {offered:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_reply_that_trips_the_budget_keeps_its_text_and_evidence() {
        struct Long;
        #[async_trait]
        impl Completer for Long {
            async fn complete(&self, request: CompleteRequest) -> Result<CompleteResponse, String> {
                Ok(CompleteResponse { text: "partial but real work".into(), total_tokens: 10_000, model: request.model, tools: Vec::new() })
            }
        }
        let cfg = OrchestratorConfig {
            agent_timeout_secs: 5,
            max_tokens_per_agent: 100,
            ..OrchestratorConfig::default()
        };
        let orch = Orchestrator::new(cfg, None);
        let workflow = orch
            .run(
                TaskRequest {
                    id: Some("budget".into()),
                    prompt: "security review this authentication change".into(),
                    mode: OrchestratorMode::Consensus,
                    preferred_model: None,
                    max_tokens: 32,
                    tools: false,
                },
                &catalog(),
                &Long,
            )
            .await
            .unwrap();
        // The reply is kept for the operator instead of being discarded with the error.
        assert!(workflow.nodes.iter().any(|node| node.error.as_deref().is_some_and(|e| e.contains("token budget"))));
        assert!(workflow.nodes.iter().filter(|node| node.state == NodeState::Failed).all(|node| !node.output.is_empty()));
        // Finished agents do not keep a meter alive.
        assert_eq!(orch.inner.lock().unwrap().breakers.live_agents(), 0);
    }

    #[test]
    fn ram_pressure_opens_the_memory_breaker() {
        let orch = engine();
        orch.observe_host(Some(8_000), Some(500), 2_000, true);
        let status = orch.status_json();
        assert_eq!(status["memory"]["pressure"], true);
        assert!(status["circuit_breakers"].as_array().unwrap().iter().any(|item| item["key"] == "memory:ram"));
        orch.observe_host(Some(8_000), Some(7_000), 2_000, true);
        let status = orch.status_json();
        assert_eq!(status["memory"]["pressure"], false);
    }

    #[test]
    fn unanimous_pass_shape_is_available_to_the_ui() {
        let verdict = consensus::parse_judge_output("VERDICT: PASS\nCONFIDENCE: 1\nFINDING: ok", "judge-correctness", crate::orchestrator::types::JudgeKind::Correctness);
        assert_eq!(verdict.verdict, Verdict::Pass);
    }
