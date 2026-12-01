//! Node identity, authentication tokens, and trust state.
//!
//! Node ID = SHA-256(Ed25519 public key). Discovery never implies trust.

use anyhow::{Context, Result};
use ed25519_dalek::{SigningKey, VerifyingKey};
use rand::{rngs::OsRng, Rng};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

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
    #[serde(skip)]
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
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading identity {}", path.display()))?;
        let mut ident: NodeIdentity = serde_json::from_str(&text)
            .with_context(|| format!("parsing identity {}", path.display()))?;
        // Re-derive secret key presence; kept in memory only.
        Ok(ident)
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
        match provided {
            Some(key) => self.api_key.as_deref() == Some(key)
                || self.admin_key.as_deref() == Some(key),
            None => false,
        }
    }

    pub fn check_admin_key(&self, provided: Option<&str>) -> bool {
        if !self.enabled {
            return true;
        }
        match provided {
            Some(key) => self.admin_key.as_deref() == Some(key),
            None => false,
        }
    }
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
        assert!(!auth.check_admin_key(Some("abc")));
        assert!(auth.check_admin_key(Some("admin")));
    }
}
