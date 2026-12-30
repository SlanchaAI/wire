//! Signed proof that a directory change comes from the card's own key.
//!
//! A mailbox token is shared with every contact and a card is public, so
//! neither shows who owns a directory entry. The key holder signs the change
//! itself. The signature covers the action, the nick, the mailbox, the relay,
//! the time and a hash of the content, so a relay can refuse a proof that was
//! made for something else, for another relay, or too long ago.

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// How far a proof's time may be from the relay's clock, in either direction.
pub const MAX_CLOCK_DISTANCE_MS: u64 = 5 * 60 * 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Claim,
    Unclaim,
    ResponderHealth,
}

impl Action {
    fn as_str(self) -> &'static str {
        match self {
            Action::Claim => "claim",
            Action::Unclaim => "unclaim",
            Action::ResponderHealth => "responder-health",
        }
    }
}

/// The `proof` field of a signed request.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Proof {
    /// Origin the client believes it is talking to, e.g. `https://wireup.net`.
    pub relay: String,
    pub issued_at_ms: u64,
    pub signature: String,
}

/// What the proof is about. `nick` is empty for a mailbox-only action and
/// `slot_id` is empty when no mailbox is involved.
#[derive(Clone, Copy)]
pub struct Subject<'a> {
    pub action: Action,
    pub nick: &'a str,
    pub slot_id: &'a str,
    pub content: &'a Value,
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `scheme://host[:port]`, lowercase, without the default port, path or
/// userinfo. `None` unless the input is an http(s) URL with a host.
pub fn origin(url: &str) -> Option<String> {
    let u = reqwest::Url::parse(url).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    Some(u.origin().ascii_serialization())
}

/// The part of a claim that the proof covers besides the nick and mailbox.
pub fn claim_content(card: &Value, relay_url: Option<&str>, discoverable: Option<bool>) -> Value {
    json!({"card": card, "relay_url": relay_url, "discoverable": discoverable})
}

fn signing_bytes(subject: &Subject, relay: &str, issued_at_ms: u64) -> Vec<u8> {
    // serde_json maps are sorted (see `canonical.rs`), so both sides build the
    // same bytes. `context` keeps this from passing as a card or an event.
    let content = serde_json::to_vec(subject.content).unwrap_or_default();
    serde_json::to_vec(&json!({
        "context": "wire-relay-directory-v1",
        "action": subject.action.as_str(),
        "nick": subject.nick,
        "slot_id": subject.slot_id,
        "relay": relay,
        "issued_at_ms": issued_at_ms,
        "content_sha256": hex::encode(Sha256::digest(content)),
    }))
    .unwrap_or_default()
}

pub fn sign_at(subject: &Subject, relay_url: &str, seed: &[u8; 32], issued_at_ms: u64) -> Proof {
    let relay = origin(relay_url).unwrap_or_else(|| relay_url.to_string());
    let sig = SigningKey::from_bytes(seed).sign(&signing_bytes(subject, &relay, issued_at_ms));
    Proof {
        relay,
        issued_at_ms,
        signature: crate::signing::b64encode(&sig.to_bytes()),
    }
}

pub fn sign(subject: &Subject, relay_url: &str, seed: &[u8; 32]) -> Proof {
    sign_at(subject, relay_url, seed, now_ms())
}

/// Which relay names a proof may carry.
#[derive(Clone, Debug, Default)]
pub struct RelayNames {
    names: Vec<String>,
    /// The operator listed them, rather than the relay deriving its own address.
    configured: bool,
}

impl RelayNames {
    /// Comma-separated public URLs. An empty list accepts any loopback URL,
    /// which only suits a relay embedded in a test. A server that listens on a
    /// port uses `bound` instead.
    pub fn parse(list: &str) -> Result<Self, String> {
        let names: Vec<String> = list
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| origin(s).ok_or_else(|| format!("{s:?} is not an http(s) URL")))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            configured: !names.is_empty(),
            names,
        })
    }

    /// The address a relay listens on, for one with no public URL. Two relays
    /// on one machine differ by port, so the port is part of the name.
    pub fn bound(addr: std::net::SocketAddr) -> Self {
        let port = addr.port();
        let ip = addr.ip();
        let urls = if ip.is_loopback() || ip.is_unspecified() {
            vec![
                format!("http://127.0.0.1:{port}"),
                format!("http://localhost:{port}"),
                format!("http://[::1]:{port}"),
            ]
        } else {
            vec![format!("http://{addr}")]
        };
        Self {
            names: urls.iter().filter_map(|u| origin(u)).collect(),
            configured: false,
        }
    }

    /// No public URL was given.
    pub fn is_unset(&self) -> bool {
        !self.configured
    }

    fn accepts(&self, relay: &str) -> bool {
        if !self.names.is_empty() {
            return self.names.iter().any(|n| n == relay);
        }
        origin(relay).as_deref() == Some(relay)
            && reqwest::Url::parse(relay)
                .ok()
                .and_then(|u| u.host_str().map(crate::endpoints::is_loopback_host))
                .unwrap_or(false)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    WrongRelay,
    OutsideTimeWindow,
    BadSignature,
}

/// The cheap checks, which need neither a key nor stored state.
pub fn check_relay_and_time(proof: &Proof, names: &RelayNames, now_ms: u64) -> Result<(), Refusal> {
    if !names.accepts(&proof.relay) {
        return Err(Refusal::WrongRelay);
    }
    if proof.issued_at_ms.abs_diff(now_ms) > MAX_CLOCK_DISTANCE_MS {
        return Err(Refusal::OutsideTimeWindow);
    }
    Ok(())
}

/// Check everything except reuse, which needs the relay's stored state.
pub fn verify(
    proof: &Proof,
    subject: &Subject,
    key: &[u8; 32],
    names: &RelayNames,
    now_ms: u64,
) -> Result<(), Refusal> {
    check_relay_and_time(proof, names, now_ms)?;
    let sig: [u8; 64] = crate::signing::b64decode(&proof.signature)
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or(Refusal::BadSignature)?;
    let bytes = signing_bytes(subject, &proof.relay, proof.issued_at_ms);
    VerifyingKey::from_bytes(key)
        .and_then(|vk| vk.verify_strict(&bytes, &Signature::from_bytes(&sig)))
        .map_err(|_| Refusal::BadSignature)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_drops_everything_but_scheme_host_and_port() {
        for u in [
            "https://wireup.net",
            "https://WIREUP.net:443/",
            "https://someone@wireup.net/v1",
        ] {
            assert_eq!(origin(u).as_deref(), Some("https://wireup.net"));
        }
        assert_eq!(
            origin("http://10.0.0.5:8771").as_deref(),
            Some("http://10.0.0.5:8771")
        );
        assert_eq!(origin("unix:///tmp/x"), None);
        assert_eq!(origin("wireup.net"), None);
    }

    #[test]
    fn unset_names_accept_loopback_only() {
        let n = RelayNames::default();
        assert!(n.accepts("http://127.0.0.1:8771"));
        assert!(n.accepts("http://localhost:1"));
        assert!(!n.accepts("https://wireup.net"));
        assert!(!n.accepts("http://127.0.0.1.example.com"));
        assert!(!n.accepts("http://127.0.0.1@example.com"));
    }

    #[test]
    fn bound_address_accepts_its_own_port_only() {
        for bind in ["127.0.0.1:8771", "0.0.0.0:8771", "[::1]:8771"] {
            let n = RelayNames::bound(bind.parse().unwrap());
            assert!(n.is_unset());
            for own in ["127.0.0.1", "localhost", "[::1]"] {
                assert!(n.accepts(&format!("http://{own}:8771")), "{bind} {own}");
            }
            assert!(!n.accepts("http://127.0.0.1:8772"));
        }
        let n = RelayNames::bound("10.0.0.5:8771".parse().unwrap());
        assert!(n.accepts("http://10.0.0.5:8771"));
        assert!(!n.accepts("http://127.0.0.1:8771"));
    }

    #[test]
    fn set_names_accept_exactly_those() {
        let n = RelayNames::parse("https://wireup.net/, http://10.0.0.5:8771").unwrap();
        assert!(n.accepts("https://wireup.net"));
        assert!(n.accepts("http://10.0.0.5:8771"));
        assert!(!n.accepts("http://wireup.net"));
        assert!(!n.accepts("http://127.0.0.1:8771"));
        assert!(RelayNames::parse("wireup.net").is_err());
    }

    #[test]
    fn every_signed_field_matters() {
        let (sk, pk) = crate::signing::generate_keypair();
        let seed: [u8; 32] = sk[..32].try_into().unwrap();
        let key: [u8; 32] = pk[..32].try_into().unwrap();
        let names = RelayNames::parse("https://a.example,https://b.example").unwrap();
        let (c1, c2) = (json!({"x": 1}), json!({"x": 2}));
        let s = Subject {
            action: Action::Claim,
            nick: "alice",
            slot_id: "s1",
            content: &c1,
        };
        let p = sign_at(&s, "https://a.example", &seed, 1_000_000);
        let check = |p: &Proof, s: &Subject| verify(p, s, &key, &names, 1_000_000);
        assert_eq!(check(&p, &s), Ok(()));
        for other in [
            Subject {
                action: Action::Unclaim,
                ..s
            },
            Subject { nick: "bob", ..s },
            Subject { slot_id: "s2", ..s },
            Subject { content: &c2, ..s },
        ] {
            assert_eq!(check(&p, &other), Err(Refusal::BadSignature));
        }
        let mut q = p.clone();
        q.relay = "https://b.example".into();
        assert_eq!(check(&q, &s), Err(Refusal::BadSignature));
        let mut q = p.clone();
        q.issued_at_ms += 1;
        assert_eq!(check(&q, &s), Err(Refusal::BadSignature));
        let at = |now| verify(&p, &s, &key, &names, now);
        assert_eq!(at(1_000_000 + MAX_CLOCK_DISTANCE_MS), Ok(()));
        assert_eq!(
            at(1_000_001 + MAX_CLOCK_DISTANCE_MS),
            Err(Refusal::OutsideTimeWindow)
        );
    }
}
