//! Optional llama.cpp backend.
//!
//! This is not LM Studio. Speculative decoding and RPC tensor offload are
//! reported only when the binary, the model file, and (for speculative
//! decoding) a measured tokens/sec benefit are actually present. A missing
//! binary produces no completion and no invented metrics.

use crate::identity::TrustState;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;

/// How speculative decoding is being used. `RemoteCoordinated` and
/// `Experimental` are never returned: this build does not coordinate a
/// remote draft model, and it does not run an unmeasured experiment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeculativeStatus {
    Native,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LlamaPlan {
    pub speculative: SpeculativeStatus,
    pub distributed: bool,
    /// `None` when llama-server must not be launched.
    pub argv: Option<Vec<String>>,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct LlamaBins {
    pub server: Option<PathBuf>,
    pub rpc: Option<PathBuf>,
}

/// Trusted peer that is actually listening with `rpc-server`.
#[derive(Debug, Clone)]
pub struct RpcPeer {
    pub addr: SocketAddr,
    pub trust: TrustState,
}

/// Decide the llama-server command line.
///
/// `measured_draft_benefit_tps` is tokens/sec gained by a previous real
/// completion that used the draft model. `None` means no measurement yet,
/// so `-md` is omitted.
pub fn plan(
    bins: &LlamaBins,
    model: &Path,
    draft: Option<&Path>,
    measured_draft_benefit_tps: Option<f64>,
    listen_port: u16,
    rpc_peers: &[RpcPeer],
) -> LlamaPlan {
    let Some(server) = bins.server.as_ref() else {
        return LlamaPlan {
            speculative: SpeculativeStatus::Unavailable,
            distributed: false,
            argv: None,
            reason: "llama-server binary is not installed".into(),
        };
    };
    if !model.is_file() {
        return LlamaPlan {
            speculative: SpeculativeStatus::Unavailable,
            distributed: false,
            argv: None,
            reason: format!("model file does not exist: {}", model.display()),
        };
    }

    let mut argv = vec![
        server.display().to_string(),
        "-m".into(),
        model.display().to_string(),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        listen_port.to_string(),
    ];

    let speculative = match draft {
        Some(path) if path.is_file() && measured_draft_benefit_tps.is_some_and(|b| b > 0.0) => {
            argv.push("-md".into());
            argv.push(path.display().to_string());
            SpeculativeStatus::Native
        }
        Some(_) => SpeculativeStatus::Unavailable,
        None => SpeculativeStatus::Unavailable,
    };

    let mut distributed = false;
    for peer in rpc_peers {
        let trusted = matches!(peer.trust, TrustState::Trusted | TrustState::Paired);
        if trusted && peer.addr.port() != 0 && bins.rpc.is_some() {
            argv.push("--rpc".into());
            argv.push(peer.addr.to_string());
            distributed = true;
        }
    }

    LlamaPlan {
        speculative,
        distributed,
        argv: Some(argv),
        reason: if distributed {
            "llama-server with trusted rpc peers".into()
        } else if speculative == SpeculativeStatus::Native {
            "local speculative decoding with a measured benefit".into()
        } else {
            "llama-server without speculative decoding".into()
        },
    }
}

/// Resolve a binary name on `PATH`. Does not invent a path.
pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn locate(configured: Option<&str>, fallback_name: &str) -> Option<PathBuf> {
    match configured.map(str::trim).filter(|s| !s.is_empty()) {
        Some(path) => {
            let path = PathBuf::from(path);
            path.is_file().then_some(path)
        }
        None => which(fallback_name),
    }
}

/// Record a measured draft benefit from a real completion's token rate.
/// Returns `None` when either side was not measured.
pub fn draft_benefit(baseline_tps: Option<f64>, draft_tps: Option<f64>) -> Option<f64> {
    match (baseline_tps, draft_tps) {
        (Some(base), Some(draft)) if base.is_finite() && draft.is_finite() => Some(draft - base),
        _ => None,
    }
}

/// A `.gguf` may be launched only when it is a real file inside `model_dir`.
/// A missing directory, a missing file, or a path outside the directory is refused.
pub fn model_path_allowed(model_dir: Option<&Path>, model: &Path) -> bool {
    let Some(dir) = model_dir else {
        return false;
    };
    let Ok(root) = dir.canonicalize() else {
        return false;
    };
    let Ok(file) = model.canonicalize() else {
        return false;
    };
    file.is_file() && file.starts_with(&root)
}

/// True when the running process was started with this exact argv.
pub fn child_reusable(current: Option<&[String]>, next: &[String]) -> bool {
    current.is_some_and(|argv| argv == next)
}

/// Arguments for a loopback `rpc-server`. It is not bound on every interface.
pub fn rpc_listen_args(port: u16) -> Vec<String> {
    vec!["-H".into(), "127.0.0.1".into(), "-p".into(), port.to_string()]
}

/// Spawn helper used by the daemon. Tests do not call this.
pub fn command(argv: &[String]) -> Option<Command> {
    let (bin, args) = argv.split_first()?;
    let mut cmd = Command::new(bin);
    cmd.args(args);
    Some(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bins(dir: &Path) -> LlamaBins {
        LlamaBins {
            server: Some(dir.join("llama-server")),
            rpc: Some(dir.join("rpc-server")),
        }
    }

    fn touch(path: &Path) {
        std::fs::write(path, b"x").unwrap();
    }

    #[test]
    fn missing_binary_does_not_launch_and_reports_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("m.gguf");
        touch(&model);
        let plan = plan(
            &LlamaBins { server: None, rpc: None },
            &model,
            None,
            None,
            18080,
            &[],
        );
        assert!(plan.argv.is_none());
        assert_eq!(plan.speculative, SpeculativeStatus::Unavailable);
        assert!(!plan.distributed);
    }

    #[test]
    fn draft_is_omitted_until_a_real_benefit_is_measured() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("m.gguf");
        let draft = dir.path().join("draft.gguf");
        touch(&model);
        touch(&draft);
        let bins = bins(dir.path());
        touch(bins.server.as_ref().unwrap());
        touch(bins.rpc.as_ref().unwrap());

        let without = plan(&bins, &model, Some(&draft), None, 18080, &[]);
        let argv = without.argv.unwrap();
        assert!(!argv.iter().any(|a| a == "-md"));
        assert_eq!(without.speculative, SpeculativeStatus::Unavailable);

        let with = plan(&bins, &model, Some(&draft), Some(4.5), 18080, &[]);
        let argv = with.argv.unwrap();
        assert!(argv.windows(2).any(|w| w[0] == "-md" && w[1] == draft.display().to_string()));
        assert_eq!(with.speculative, SpeculativeStatus::Native);
    }

    #[test]
    fn rpc_flags_include_only_trusted_peers() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("m.gguf");
        touch(&model);
        let bins = bins(dir.path());
        touch(bins.server.as_ref().unwrap());
        touch(bins.rpc.as_ref().unwrap());
        let peers = vec![
            RpcPeer {
                addr: "10.0.0.5:50052".parse().unwrap(),
                trust: TrustState::Trusted,
            },
            RpcPeer {
                addr: "10.0.0.6:50052".parse().unwrap(),
                trust: TrustState::Unknown,
            },
            RpcPeer {
                addr: "10.0.0.7:50052".parse().unwrap(),
                trust: TrustState::Revoked,
            },
            RpcPeer {
                addr: "10.0.0.8:50052".parse().unwrap(),
                trust: TrustState::Paired,
            },
        ];
        let plan = plan(&bins, &model, None, None, 18080, &peers);
        let argv = plan.argv.unwrap();
        let addrs: Vec<&str> = argv
            .windows(2)
            .filter(|w| w[0] == "--rpc")
            .map(|w| w[1].as_str())
            .collect();
        assert!(plan.distributed);
        assert_eq!(addrs, vec!["10.0.0.5:50052", "10.0.0.8:50052"]);
    }

    #[test]
    fn benefit_requires_both_measurements() {
        assert_eq!(draft_benefit(None, Some(10.0)), None);
        assert_eq!(draft_benefit(Some(8.0), None), None);
        assert_eq!(draft_benefit(Some(8.0), Some(11.0)), Some(3.0));
        assert_eq!(draft_benefit(Some(11.0), Some(9.0)), Some(-2.0));
    }

    #[test]
    fn model_paths_must_stay_inside_the_configured_directory() {
        let dir = tempfile::tempdir().unwrap();
        let inside = dir.path().join("m.gguf");
        touch(&inside);
        let outside_dir = tempfile::tempdir().unwrap();
        let outside = outside_dir.path().join("other.gguf");
        touch(&outside);
        assert!(model_path_allowed(Some(dir.path()), &inside));
        assert!(!model_path_allowed(Some(dir.path()), &outside));
        assert!(!model_path_allowed(Some(dir.path()), &dir.path().join("missing.gguf")));
        assert!(!model_path_allowed(None, &inside));
    }

    #[test]
    fn a_running_child_is_reused_only_for_the_same_argv() {
        let argv = vec!["llama-server".into(), "-m".into(), "a.gguf".into()];
        let other = vec!["llama-server".into(), "-m".into(), "b.gguf".into()];
        assert!(child_reusable(Some(&argv), &argv));
        assert!(!child_reusable(Some(&argv), &other));
        assert!(!child_reusable(None, &argv));
    }

    #[test]
    fn rpc_server_listens_on_loopback() {
        let args = rpc_listen_args(50052);
        assert!(args.iter().any(|arg| arg == "127.0.0.1"));
        assert!(args.iter().all(|arg| arg != "0.0.0.0"));
    }
}
