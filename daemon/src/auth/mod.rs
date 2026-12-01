//! Authentication.
//!
//! - Gateway API keys (`GatewayAuth`, re-exported from `identity`).
//! - Signed node-to-node requests: every control call a node makes on another
//!   node carries an Ed25519 signature over the method, path, body hash, a
//!   timestamp and a nonce, so a peer can prove which node it is, reject
//!   replays, and reject requests outside a small time window.

pub use crate::identity::{AuthChallenge, GatewayAuth, NodeId, TrustState};

use crate::identity::{sign_hex, verify_signed};
use anyhow::{Context, Result};
use axum::http::{HeaderMap, HeaderValue};
use ed25519_dalek::SigningKey;
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const HDR_NODE_ID: &str = "x-lms-node-id";
pub const HDR_NODE_KEY: &str = "x-lms-node-key";
pub const HDR_TIMESTAMP: &str = "x-lms-timestamp";
pub const HDR_NONCE: &str = "x-lms-nonce";
pub const HDR_SIGNATURE: &str = "x-lms-signature";

/// Requests dated further from now than this (either direction) are rejected.
pub const MAX_SKEW: Duration = Duration::from_secs(60);

/// Why a signed node request was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeAuthError {
    MissingHeader(&'static str),
    BadNodeId,
    Stale,
    Replayed,
    BadSignature,
}

impl std::fmt::Display for NodeAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NodeAuthError::MissingHeader(h) => write!(f, "missing header {h}"),
            NodeAuthError::BadNodeId => write!(f, "malformed node id"),
            NodeAuthError::Stale => write!(f, "request timestamp outside the allowed window"),
            NodeAuthError::Replayed => write!(f, "nonce already used"),
            NodeAuthError::BadSignature => write!(f, "signature does not verify"),
        }
    }
}

/// The authentication headers of one node-to-node request.
#[derive(Debug, Clone)]
pub struct NodeRequestAuth {
    pub node_id: NodeId,
    pub pub_key: String,
    pub timestamp: i64,
    pub nonce: String,
    pub signature: String,
}

impl NodeRequestAuth {
    fn header(headers: &HeaderMap, name: &'static str) -> Option<String> {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    /// Read the auth headers off an incoming request.
    pub fn parse(headers: &HeaderMap) -> std::result::Result<Self, NodeAuthError> {
        let get = |name| Self::header(headers, name).ok_or(NodeAuthError::MissingHeader(name));
        let node_id = NodeId::try_from(get(HDR_NODE_ID)?.as_str())
            .map_err(|_| NodeAuthError::BadNodeId)?;
        Ok(Self {
            node_id,
            pub_key: get(HDR_NODE_KEY)?,
            timestamp: get(HDR_TIMESTAMP)?
                .parse()
                .map_err(|_| NodeAuthError::Stale)?,
            nonce: get(HDR_NONCE)?,
            signature: get(HDR_SIGNATURE)?,
        })
    }

    /// The exact bytes that are signed for a request.
    pub fn signing_input(timestamp: i64, nonce: &str, method: &str, path: &str, body: &[u8]) -> Vec<u8> {
        let body_hash = hex::encode(Sha256::digest(body));
        format!("{timestamp}\n{nonce}\n{method}\n{path}\n{body_hash}").into_bytes()
    }

    /// Build the auth headers for an outgoing request signed by this node.
    pub fn headers_for(
        signing_key: &SigningKey,
        node_id: NodeId,
        pub_key_hex: &str,
        method: &str,
        path: &str,
        body: &[u8],
    ) -> Result<HeaderMap> {
        let mut nonce_bytes = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
        let timestamp = chrono::Utc::now().timestamp();
        let nonce = hex::encode(nonce_bytes);
        let signature = sign_hex(
            signing_key,
            &Self::signing_input(timestamp, &nonce, method, path, body),
        );
        let mut headers = HeaderMap::new();
        fn insert(headers: &mut HeaderMap, name: &'static str, value: String) -> Result<()> {
            headers.insert(
                name,
                HeaderValue::from_str(&value).with_context(|| format!("building header {name}"))?,
            );
            Ok(())
        }
        insert(&mut headers, HDR_NODE_ID, node_id.to_hex())?;
        insert(&mut headers, HDR_NODE_KEY, pub_key_hex.to_string())?;
        insert(&mut headers, HDR_TIMESTAMP, timestamp.to_string())?;
        insert(&mut headers, HDR_NONCE, nonce)?;
        insert(&mut headers, HDR_SIGNATURE, signature)?;
        Ok(headers)
    }

    /// Check signature, freshness and replay. Whether the node is trusted is
    /// the caller's decision (`SwarmControl::is_schedulable_trust`).
    pub fn verify(
        &self,
        method: &str,
        path: &str,
        body: &[u8],
        nonces: &NonceCache,
    ) -> std::result::Result<(), NodeAuthError> {
        let now = chrono::Utc::now().timestamp();
        if (now - self.timestamp).unsigned_abs() > MAX_SKEW.as_secs() {
            return Err(NodeAuthError::Stale);
        }
        let payload = Self::signing_input(self.timestamp, &self.nonce, method, path, body);
        if !verify_signed(&self.node_id, &self.pub_key, &self.signature, &payload) {
            return Err(NodeAuthError::BadSignature);
        }
        // Only genuine requests are recorded, so a bad signature cannot
        // burn a nonce that the real sender has not used yet.
        if !nonces.check_and_insert(&self.node_id, &self.nonce) {
            return Err(NodeAuthError::Replayed);
        }
        Ok(())
    }
}

/// Nonces seen recently, per node, to reject replayed requests.
#[derive(Default)]
pub struct NonceCache {
    seen: Mutex<HashMap<(NodeId, String), Instant>>,
}

impl NonceCache {
    /// Returns false when the nonce was already used inside the window.
    /// Returns false when the nonce was already used inside the window.
    pub fn check_and_insert(&self, node: &NodeId, nonce: &str) -> bool {
        let mut seen = self.seen.lock().unwrap();
        let now = Instant::now();
        seen.retain(|_, at| now.duration_since(*at) < MAX_SKEW * 4);
        seen.insert((*node, nonce.to_string()), now).is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::NodeIdentity;

    fn signed(identity: &NodeIdentity, method: &str, path: &str, body: &[u8]) -> HeaderMap {
        NodeRequestAuth::headers_for(
            &identity.signing_key().unwrap(),
            identity.id(),
            &identity.public_key_hex(),
            method,
            path,
            body,
        )
        .unwrap()
    }

    #[test]
    fn signed_request_verifies_once() {
        let a = NodeIdentity::generate("a".into()).unwrap();
        let headers = signed(&a, "POST", "/api/node/models/load", br#"{"model":"m"}"#);
        let auth = NodeRequestAuth::parse(&headers).unwrap();
        let nonces = NonceCache::default();
        let body = br#"{"model":"m"}"#;
        assert!(auth.verify("POST", "/api/node/models/load", body, &nonces).is_ok());
        // Same request again is a replay.
        assert_eq!(
            auth.verify("POST", "/api/node/models/load", body, &nonces),
            Err(NodeAuthError::Replayed)
        );
    }

    #[test]
    fn tampered_body_or_path_is_rejected() {
        let a = NodeIdentity::generate("a".into()).unwrap();
        let headers = signed(&a, "POST", "/api/node/models/load", br#"{"model":"m"}"#);
        let auth = NodeRequestAuth::parse(&headers).unwrap();
        let nonces = NonceCache::default();
        assert_eq!(
            auth.verify("POST", "/api/node/models/load", br#"{"model":"other"}"#, &NonceCache::default()),
            Err(NodeAuthError::BadSignature)
        );
        assert_eq!(
            auth.verify("POST", "/api/node/models/unload", br#"{"model":"m"}"#, &nonces),
            Err(NodeAuthError::BadSignature)
        );
    }

    #[test]
    fn signature_from_other_key_does_not_verify() {
        let a = NodeIdentity::generate("a".into()).unwrap();
        let b = NodeIdentity::generate("b".into()).unwrap();
        let headers = signed(&b, "GET", "/api/node/status", b"");
        let mut auth = NodeRequestAuth::parse(&headers).unwrap();
        // Claim to be node a while signing as b.
        auth.node_id = a.id();
        auth.pub_key = a.public_key_hex();
        assert_eq!(
            auth.verify("GET", "/api/node/status", b"", &NonceCache::default()),
            Err(NodeAuthError::BadSignature)
        );
    }

    #[test]
    fn stale_request_is_rejected() {
        let a = NodeIdentity::generate("a".into()).unwrap();
        let headers = signed(&a, "GET", "/api/node/status", b"");
        let mut auth = NodeRequestAuth::parse(&headers).unwrap();
        auth.timestamp -= 3600;
        assert_eq!(
            auth.verify("GET", "/api/node/status", b"", &NonceCache::default()),
            Err(NodeAuthError::Stale)
        );
    }

    #[test]
    fn missing_headers_are_reported() {
        let err = NodeRequestAuth::parse(&HeaderMap::new()).unwrap_err();
        assert_eq!(err, NodeAuthError::MissingHeader(HDR_NODE_ID));
    }
}
