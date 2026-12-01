//! Node identity, authentication tokens, and trust state.
//!
//! Node ID = SHA-256(Ed25519 public key). Discovery never implies trust.

use anyhow::{Context, Result};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use rand::{rngs::OsRng, Rng};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Hex Ed25519 signature over `payload`.
pub fn sign_hex(signing_key: &SigningKey, payload: &[u8]) -> String {
    hex::encode(signing_key.sign(payload).to_bytes())
}

/// Verify a hex signature claimed to come from the key behind `node_id`.
/// Binds the key to the id (the id is the hash of the key) before checking.
pub fn verify_signed(node_id: &NodeId, pub_key_hex: &str, sig_hex: &str, payload: &[u8]) -> bool {
    let (Ok(key), Ok(sig)) = (hex::decode(pub_key_hex), hex::decode(sig_hex)) else {
        return false;
    };
    let (Ok(key), Ok(sig)) = (
        <[u8; 32]>::try_from(key.as_slice()),
        Signature::from_slice(&sig),
    ) else {
        return false;
    };
    let Ok(verifying_key) = VerifyingKey::from_bytes(&key) else {
        return false;
    };
    NodeId::from_public_key(&verifying_key) == *node_id
        && verifying_key.verify_strict(payload, &sig).is_ok()
}

/// Globally unique node identifier derived from the public key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct NodeId(pub [u8; 32]);

impl NodeId {
    pub fn from_public_key(key: &VerifyingKey) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(key.as_bytes());
        Self(hasher.finalize().into())
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    pub fn short(&self) -> String {
        hex::encode(&self.0[..8])
    }
}

impl std::fmt::Display for NodeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.to_hex())
    }
}

impl TryFrom<&str> for NodeId {
    type Error = anyhow::Error;
    fn try_from(s: &str) -> Result<Self> {
        let bytes = hex::decode(s).context("decoding node id hex")?;
        if bytes.len() != 32 {
            anyhow::bail!("node id must be 32 bytes");
        }
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&bytes);
        Ok(Self(arr))
    }
}

/// Persisted node identity (keypair + metadata).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeIdentity {
    pub id: NodeId,
    pub name: String,
    public_key: Vec<u8>,
    /// Ed25519 signing seed. Persisted so beacons can be signed after a
    /// restart; the file is written with mode 0600 on Unix.
    secret_key: Option<Vec<u8>>,
    created_at: i64,
}

impl NodeIdentity {
    pub fn generate(name: String) -> Result<Self> {
        let mut csprng = OsRng;
        let signing_key = SigningKey::generate(&mut csprng);
        let verifying_key = signing_key.verifying_key();
        let id = NodeId::from_public_key(&verifying_key);
        Ok(Self {
            id,
            name,
            public_key: verifying_key.as_bytes().to_vec(),
            secret_key: Some(signing_key.to_bytes().to_vec()),
            created_at: chrono::Utc::now().timestamp(),
        })
    }

    pub fn id(&self) -> NodeId {
        self.id
    }

    pub fn public_key_bytes(&self) -> &[u8] {
        &self.public_key
    }

    pub fn signing_key(&self) -> Option<SigningKey> {
        self.secret_key.as_ref().and_then(|sk| {
            let mut arr = [0u8; 32];
            if sk.len() != 32 {
                return None;
            }
            arr.copy_from_slice(sk);
            Some(SigningKey::from_bytes(&arr))
        })
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).context("creating identity directory")?;
        }
        let text = serde_json::to_string_pretty(self).context("serializing identity")?;
        std::fs::write(path, text).context("writing identity file")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                .context("restricting identity file permissions")?;
        }
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading identity {}", path.display()))?;
        let ident: NodeIdentity = serde_json::from_str(&text)
            .with_context(|| format!("parsing identity {}", path.display()))?;
        Ok(ident)
    }

    pub fn public_key_hex(&self) -> String {
        hex::encode(&self.public_key)
    }

    pub fn default_path() -> Result<PathBuf> {
        dirs_next::config_dir()
        .ok_or_else(|| anyhow::anyhow!("cannot locate config directory"))
        .map(|d| d.join("lm-swarm").join("node-identity.json"))
    }
}

/// Trust state of a peer node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrustState {
    Unknown,
    Trusted,
    Paired,
    Revoked,
}

impl TrustState {
    /// Inverse of `trust as i32`; `None` for values from a newer schema.
    pub fn from_i32(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(TrustState::Unknown),
            1 => Some(TrustState::Trusted),
            2 => Some(TrustState::Paired),
            3 => Some(TrustState::Revoked),
            _ => None,
        }
    }
}

/// Authentication challenge/response for node-to-node auth.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthChallenge {
    pub node_id: NodeId,
    pub nonce: [u8; 32],
    pub issued_at: i64,
}

impl AuthChallenge {
    pub fn new(node_id: NodeId) -> Self {
        let mut nonce = [0u8; 32];
        OsRng.fill(&mut nonce);
        Self {
            node_id,
            nonce,
            issued_at: chrono::Utc::now().timestamp(),
        }
    }
}

/// Gateway API authentication.
#[derive(Debug, Clone)]
pub struct GatewayAuth {
    pub enabled: bool,
    pub api_key: Option<String>,
    pub admin_key: Option<String>,
}

impl GatewayAuth {
    pub fn check_api_key(&self, provided: Option<&str>) -> bool {
        if !self.enabled {
            return true;
        }
        let Some(provided) = provided else {
            return false;
        };
        // With auth on and no key configured, nothing can authenticate.
        constant_time_eq(self.api_key.as_deref(), provided)
    }

    pub fn check_admin_key(&self, provided: Option<&str>) -> bool {
        if !self.enabled {
            return true;
        }
        let Some(provided) = provided else {
            return false;
        };
        constant_time_eq(self.admin_key.as_deref(), provided)
    }
}

/// Compare a configured secret with a supplied one.
///
/// Both sides are hashed first so the compare does not return early on the
/// secret's length. A missing configured key never matches.
fn constant_time_eq(expected: Option<&str>, provided: &str) -> bool {
    let Some(expected) = expected else {
        return false;
    };
    let left = Sha256::digest(expected.as_bytes());
    let right = Sha256::digest(provided.as_bytes());
    left.iter().zip(right.iter()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_round_trip() {
        let ident = NodeIdentity::generate("test-node".into()).unwrap();
        let id2 = NodeId::from_bytes(ident.id.0);
        assert_eq!(ident.id, id2);
        assert!(ident.signing_key().is_some());
    }

    #[test]
    fn auth_disabled_passes() {
        let auth = GatewayAuth {
            enabled: false,
            api_key: None,
            admin_key: None,
        };
        assert!(auth.check_api_key(None));
        assert!(auth.check_admin_key(None));
    }

    #[test]
    fn auth_enabled_requires_key() {
        let auth = GatewayAuth {
            enabled: true,
            api_key: Some("abc".into()),
            admin_key: Some("admin".into()),
        };
        assert!(!auth.check_api_key(None));
        assert!(!auth.check_api_key(Some("wrong")));
        assert!(auth.check_api_key(Some("abc")));
        assert!(!auth.check_api_key(Some("admin")));
        assert!(!auth.check_admin_key(Some("abc")));
        assert!(auth.check_admin_key(Some("admin")));
    }

    #[test]
    fn auth_enabled_without_configured_key_fails_closed() {
        let auth = GatewayAuth {
            enabled: true,
            api_key: None,
            admin_key: None,
        };
        assert!(!auth.check_api_key(Some("")));
        assert!(!auth.check_api_key(Some("anything")));
        assert!(!auth.check_admin_key(Some("anything")));
    }

    #[test]
    fn secret_key_survives_save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity.json");
        let ident = NodeIdentity::generate("n".into()).unwrap();
        ident.save(&path).unwrap();
        let loaded = NodeIdentity::load(&path).unwrap();
        assert_eq!(loaded.id, ident.id);
        assert!(loaded.signing_key().is_some());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
}
