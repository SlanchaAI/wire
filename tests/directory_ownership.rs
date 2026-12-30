//! Only the holder of a card's private key may create, move or release that
//! card's directory entry, or set the status shown for its mailbox.
//!
//! Every test drives a loopback relay over HTTP. Identities are made up.

use reqwest::Client;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

async fn boot(dir: &Path) -> String {
    let relay = wire::relay_server::Relay::new(dir.to_path_buf())
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, relay.router()).await.ok() });
    format!("http://{addr}")
}

struct Id {
    nick: String,
    seed: Vec<u8>,
    card: Value,
}

fn id(nick: &str) -> Id {
    let (sk, pk) = wire::signing::generate_keypair();
    let card = wire::agent_card::build_agent_card(nick, &pk, None, None, None);
    Id {
        nick: nick.into(),
        seed: sk.to_vec(),
        card: wire::agent_card::sign_agent_card(&card, &sk),
    }
}

#[derive(Clone)]
struct Slot {
    id: String,
    token: String,
}

async fn slot(base: &str) -> Slot {
    let v: Value = Client::new()
        .post(format!("{base}/v1/slot/allocate"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    Slot {
        id: v["slot_id"].as_str().unwrap().into(),
        token: v["slot_token"].as_str().unwrap().into(),
    }
}

async fn entry(base: &str, nick: &str) -> Option<Value> {
    let r = reqwest::get(format!("{base}/.well-known/wire/agent?handle={nick}"))
        .await
        .unwrap();
    if r.status() == 404 {
        return None;
    }
    Some(r.json().await.unwrap())
}

fn state() -> (tempfile::TempDir, PathBuf) {
    let t = tempfile::tempdir().unwrap();
    let p = t.path().to_path_buf();
    (t, p)
}

/// Put an entry on disk the way an earlier relay version wrote it, then boot.
fn seed_entry(dir: &Path, who: &Id, slot_id: &str) {
    std::fs::create_dir_all(dir.join("handles")).unwrap();
    std::fs::write(
        dir.join("handles").join(format!("{}.json", who.nick)),
        json!({"nick": who.nick, "did": who.card["did"], "card": who.card,
               "slot_id": slot_id, "relay_url": null,
               "claimed_at": "2026-01-01T00:00:00Z"})
        .to_string(),
    )
    .unwrap();
}

fn seed_slot(dir: &Path, s: &Slot) {
    std::fs::write(
        dir.join("tokens.json"),
        json!({ s.id.clone(): s.token }).to_string(),
    )
    .unwrap();
}

fn made_up_slot() -> Slot {
    Slot {
        id: "ab".repeat(16),
        token: "cd".repeat(32),
    }
}

// ---------- a card and a token are not proof of ownership ----------

#[tokio::test]
async fn stranger_with_the_public_card_cannot_move_the_entry() {
    let (_t, dir) = state();
    let (owner, home) = (id("alice"), made_up_slot());
    seed_entry(&dir, &owner, &home.id);
    seed_slot(&dir, &home);
    let base = boot(&dir).await;
    let card = entry(&base, "alice").await.unwrap()["card"].clone();
    let mine = slot(&base).await;
    let r = Client::new()
        .post(format!("{base}/v1/handle/claim"))
        .bearer_auth(&mine.token)
        .json(&json!({"nick": "alice", "slot_id": mine.id, "card": card}))
        .send()
        .await
        .unwrap();
    assert!(!r.status().is_success(), "takeover accepted");
    assert_eq!(entry(&base, "alice").await.unwrap()["slot_id"], home.id);
}

#[tokio::test]
async fn contact_holding_the_mailbox_token_cannot_release_the_entry() {
    let (_t, dir) = state();
    let (owner, home) = (id("alice"), made_up_slot());
    seed_entry(&dir, &owner, &home.id);
    seed_slot(&dir, &home);
    let base = boot(&dir).await;
    let r = Client::new()
        .delete(format!("{base}/v1/handle/claim/alice"))
        .bearer_auth(&home.token)
        .send()
        .await
        .unwrap();
    assert!(!r.status().is_success(), "release accepted");
    assert!(entry(&base, "alice").await.is_some());
}

#[tokio::test]
async fn contact_holding_the_mailbox_token_cannot_set_the_status() {
    let (_t, dir) = state();
    let (owner, home) = (id("alice"), made_up_slot());
    seed_entry(&dir, &owner, &home.id);
    seed_slot(&dir, &home);
    let base = boot(&dir).await;
    let r = Client::new()
        .post(format!("{base}/v1/slot/{}/responder-health", home.id))
        .bearer_auth(&home.token)
        .json(&json!({"status": "offline", "set_at": "2026-01-01T00:00:00Z"}))
        .send()
        .await
        .unwrap();
    assert!(!r.status().is_success(), "status change accepted");
}

/// Two keys whose DIDs are the same: a session DID holds only 32 bits of its
/// key's hash, so a match can be searched for. These two were found that way.
fn same_did_pair() -> (Id, Id) {
    use sha2::{Digest, Sha256};
    let make = |n: u32| {
        let seed: [u8; 32] = Sha256::digest(format!("made-up test key {n}")).into();
        let pk = ed25519_dalek::SigningKey::from_bytes(&seed)
            .verifying_key()
            .to_bytes();
        let card = wire::agent_card::build_agent_card("alice", &pk, None, None, None);
        Id {
            nick: "alice".into(),
            seed: seed.to_vec(),
            card: wire::agent_card::sign_agent_card(&card, &seed),
        }
    };
    (make(1435), make(24234))
}

#[tokio::test]
async fn different_key_with_the_same_did_cannot_move_the_entry() {
    let (_t, dir) = state();
    let base = boot(&dir).await;
    let (owner, other) = same_did_pair();
    assert_eq!(owner.card["did"], other.card["did"]);
    assert_ne!(owner.card["verify_keys"], other.card["verify_keys"]);
    let (home, mine) = (slot(&base).await, slot(&base).await);
    assert_eq!(claim(&base, &owner, &home).await.0, 201);
    let r = claim(&base, &other, &mine).await;
    assert_eq!(r.0, 409, "{}", r.1);
    assert_eq!(entry(&base, "alice").await.unwrap()["slot_id"], home.id);
}

// ---------- signed changes ----------

use wire::claim_proof::{Action, MAX_CLOCK_DISTANCE_MS, Subject, claim_content, now_ms, sign_at};

/// A claim signed for `relay` at `at`, which the caller can then alter.
fn signed(relay: &str, who: &Id, s: &Slot, at: u64) -> Value {
    let content = claim_content(&who.card, None, None);
    let subject = Subject {
        action: Action::Claim,
        nick: &who.nick,
        slot_id: &s.id,
        content: &content,
    };
    let key = who.seed[..32].try_into().unwrap();
    json!({"nick": who.nick, "slot_id": s.id, "card": who.card,
           "proof": sign_at(&subject, relay, &key, at)})
}

fn signed_action(relay: &str, who: &Id, action: Action, slot_id: &str, content: &Value) -> Value {
    let nick = if action == Action::Unclaim {
        who.nick.as_str()
    } else {
        ""
    };
    let subject = Subject {
        action,
        nick,
        slot_id,
        content,
    };
    let key = who.seed[..32].try_into().unwrap();
    json!(sign_at(&subject, relay, &key, now_ms()))
}

async fn send(base: &str, s: &Slot, body: &Value) -> (u16, String) {
    let r = Client::new()
        .post(format!("{base}/v1/handle/claim"))
        .bearer_auth(&s.token)
        .json(body)
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

async fn claim(base: &str, who: &Id, s: &Slot) -> (u16, String) {
    // One millisecond apart, so back-to-back claims are strictly ordered.
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    send(base, s, &signed(base, who, s, now_ms())).await
}

async fn unclaim(base: &str, nick: &str, proof: &Value) -> (u16, String) {
    let r = Client::new()
        .delete(format!("{base}/v1/handle/claim/{nick}"))
        .json(&json!({ "proof": proof }))
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

#[tokio::test]
async fn owner_can_claim_update_move_and_release() {
    let (_t, dir) = state();
    let base = boot(&dir).await;
    let mut a = id("alice");
    let (s1, s2) = (slot(&base).await, slot(&base).await);
    assert_eq!(claim(&base, &a, &s1).await.0, 201);
    // Update the card.
    a.card["profile"] = json!({"motto": "new"});
    a.card = wire::agent_card::sign_agent_card(&a.card, &a.seed);
    assert_eq!(claim(&base, &a, &s1).await.0, 201);
    let e = entry(&base, "alice").await.unwrap();
    assert_eq!(e["card"]["profile"]["motto"], "new");
    // Move to another mailbox.
    assert_eq!(claim(&base, &a, &s2).await.0, 201);
    assert_eq!(entry(&base, "alice").await.unwrap()["slot_id"], s2.id);
    // Release, then claim again.
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    let p = signed_action(&base, &a, Action::Unclaim, "", &Value::Null);
    assert_eq!(unclaim(&base, "alice", &p).await.0, 200);
    assert!(entry(&base, "alice").await.is_none());
    assert_eq!(claim(&base, &a, &s2).await.0, 201);
}

#[tokio::test]
async fn owner_can_move_an_entry_written_by_an_earlier_version() {
    let (_t, dir) = state();
    let a = id("alice");
    // Its old mailbox no longer exists, as after a fresh token table.
    seed_entry(&dir, &a, &made_up_slot().id);
    let base = boot(&dir).await;
    let s = slot(&base).await;
    assert_eq!(claim(&base, &a, &s).await.0, 201);
    assert_eq!(entry(&base, "alice").await.unwrap()["slot_id"], s.id);
}

#[tokio::test]
async fn stranger_signing_with_their_own_key_is_refused() {
    let (_t, dir) = state();
    let base = boot(&dir).await;
    let (a, b) = (id("alice"), id("bob"));
    let (sa, sb) = (slot(&base).await, slot(&base).await);
    assert_eq!(claim(&base, &a, &sa).await.0, 201);
    let forged = Id {
        nick: "alice".into(),
        seed: b.seed.clone(),
        card: a.card.clone(),
    };
    assert_eq!(claim(&base, &forged, &sb).await.0, 403);
    let p = signed_action(&base, &forged, Action::Unclaim, "", &Value::Null);
    assert_eq!(unclaim(&base, "alice", &p).await.0, 403);
    assert_eq!(entry(&base, "alice").await.unwrap()["slot_id"], sa.id);
}

#[tokio::test]
async fn used_claim_cannot_be_sent_again() {
    let (_t, dir) = state();
    let base = boot(&dir).await;
    let a = id("alice");
    let (s1, s2) = (slot(&base).await, slot(&base).await);
    let first = signed(&base, &a, &s1, now_ms());
    assert_eq!(send(&base, &s1, &first).await.0, 201);
    assert_eq!(send(&base, &s1, &first).await.0, 409);
    assert_eq!(claim(&base, &a, &s2).await.0, 201);
    assert_eq!(send(&base, &s1, &first).await.0, 409, "moved back");
    // The relay still refuses it after a restart.
    let again = boot(&dir).await;
    assert_eq!(send(&again, &s1, &first).await.0, 409);
    assert_eq!(entry(&again, "alice").await.unwrap()["slot_id"], s2.id);
}

#[tokio::test]
async fn used_claim_cannot_undo_a_release_and_used_release_cannot_repeat() {
    let (_t, dir) = state();
    let base = boot(&dir).await;
    let a = id("alice");
    let s = slot(&base).await;
    let first = signed(&base, &a, &s, now_ms());
    assert_eq!(send(&base, &s, &first).await.0, 201);
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    let release = signed_action(&base, &a, Action::Unclaim, "", &Value::Null);
    assert_eq!(unclaim(&base, "alice", &release).await.0, 200);
    assert_eq!(send(&base, &s, &first).await.0, 409);
    let again = boot(&dir).await;
    assert_eq!(send(&again, &s, &first).await.0, 409, "after a restart");
    assert_eq!(claim(&again, &a, &s).await.0, 201);
    assert_eq!(unclaim(&again, "alice", &release).await.0, 409);
    assert!(entry(&again, "alice").await.is_some());
}

/// A dishonest relay can hand a client any mailbox id it likes, then pass the
/// client's signed claim on to the relay where it owns that mailbox.
#[tokio::test]
async fn claim_signed_for_another_relay_is_refused() {
    let (_t, dir) = state();
    let relay = wire::relay_server::Relay::new(dir)
        .await
        .unwrap()
        .with_public_urls("https://relay.example")
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, relay.router()).await.ok() });
    let (a, s) = (id("alice"), slot(&base).await);
    for other in ["https://other.example", "http://relay.example", &base] {
        let r = send(&base, &s, &signed(other, &a, &s, now_ms())).await;
        assert_eq!(r.0, 403, "{other}: {}", r.1);
    }
    // Naming the right relay without signing for it does not help.
    let mut body = signed("https://other.example", &a, &s, now_ms());
    body["proof"]["relay"] = json!("https://relay.example");
    assert_eq!(send(&base, &s, &body).await.0, 403);
    assert!(entry(&base, "alice").await.is_none());
    let good = signed("https://relay.example", &a, &s, now_ms());
    assert_eq!(send(&base, &s, &good).await.0, 201);
}

#[tokio::test]
async fn claim_signed_for_another_nick_or_mailbox_is_refused() {
    let (_t, dir) = state();
    let base = boot(&dir).await;
    let a = id("alice");
    let (s1, s2) = (slot(&base).await, slot(&base).await);
    let mut other_nick = signed(
        &base,
        &Id {
            nick: "bob".into(),
            seed: a.seed.clone(),
            card: a.card.clone(),
        },
        &s1,
        now_ms(),
    );
    other_nick["nick"] = json!("alice");
    assert_eq!(send(&base, &s1, &other_nick).await.0, 403);
    let mut other_slot = signed(&base, &a, &s1, now_ms());
    other_slot["slot_id"] = json!(s2.id);
    assert_eq!(send(&base, &s2, &other_slot).await.0, 403);
    let mut hidden = signed(&base, &a, &s1, now_ms());
    hidden["discoverable"] = json!(false);
    assert_eq!(send(&base, &s1, &hidden).await.0, 403);
    assert!(entry(&base, "alice").await.is_none());
}

#[tokio::test]
async fn expired_and_future_claims_are_refused_with_the_reason() {
    let (_t, dir) = state();
    let base = boot(&dir).await;
    let (a, s) = (id("alice"), slot(&base).await);
    let far = MAX_CLOCK_DISTANCE_MS + 5_000;
    for at in [now_ms() - far, now_ms() + far] {
        let r = send(&base, &s, &signed(&base, &a, &s, at)).await;
        assert_eq!(r.0, 403);
        assert!(r.1.contains("your clock"), "{}", r.1);
    }
}

#[tokio::test]
async fn unsigned_request_from_an_older_client_says_what_to_do() {
    let (_t, dir) = state();
    let base = boot(&dir).await;
    let (a, s) = (id("alice"), slot(&base).await);
    let mut body = signed(&base, &a, &s, now_ms());
    body.as_object_mut().unwrap().remove("proof");
    let r = send(&base, &s, &body).await;
    assert_eq!(r.0, 400);
    assert!(r.1.contains("wire upgrade"), "{}", r.1);
}

// ---------- several entries on one mailbox ----------

/// A signed status record for `slot_id`.
fn status(base: &str, who: &Id, slot_id: &str, label: &str) -> Value {
    let mut record = json!({"status": label, "set_at": "2026-01-01T00:00:00Z"});
    record["proof"] = signed_action(base, who, Action::ResponderHealth, slot_id, &record);
    record
}

async fn put_status(base: &str, s: &Slot, body: &Value) -> u16 {
    Client::new()
        .post(format!("{base}/v1/slot/{}/responder-health", s.id))
        .bearer_auth(&s.token)
        .json(body)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

async fn pause() {
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
}

/// An invite carries the mailbox token, so a contact can name the mailbox in
/// their own entry before its owner has one.
#[tokio::test]
async fn contact_listing_a_mailbox_first_does_not_lock_its_owner_out() {
    let (_t, dir) = state();
    let base = boot(&dir).await;
    let (a, b) = (id("alice"), id("bob"));
    let s = slot(&base).await;
    assert_eq!(claim(&base, &b, &s).await.0, 201);
    let r = claim(&base, &a, &s).await;
    assert_eq!(r.0, 201, "{}", r.1);
}

#[tokio::test]
async fn only_the_first_entry_on_a_mailbox_sets_its_status() {
    let (_t, dir) = state();
    let base = boot(&dir).await;
    let (a, b) = (id("alice"), id("bob"));
    let s = slot(&base).await;
    assert_eq!(claim(&base, &a, &s).await.0, 201);
    assert_eq!(claim(&base, &b, &s).await.0, 201);
    // A later update by the owner does not give the place away.
    assert_eq!(claim(&base, &a, &s).await.0, 201);
    for base in [base, boot(&dir).await] {
        let r = put_status(&base, &s, &status(&base, &b, &s.id, "offline")).await;
        assert_eq!(r, 403);
        pause().await;
        let r = put_status(&base, &s, &status(&base, &a, &s.id, "online")).await;
        assert_eq!(r, 200);
    }
}

/// Before names were tied to keys, one key could hold several names.
#[tokio::test]
async fn owner_with_two_old_entries_on_one_mailbox_can_still_change_both() {
    let (_t, dir) = state();
    let (a, home) = (id("alice"), made_up_slot());
    let old_name = Id {
        nick: "old-name".into(),
        seed: a.seed.clone(),
        card: a.card.clone(),
    };
    seed_entry(&dir, &a, &home.id);
    seed_entry(&dir, &old_name, &home.id);
    seed_slot(&dir, &home);
    let base = boot(&dir).await;
    let r = claim(&base, &a, &home).await;
    assert_eq!(r.0, 201, "{}", r.1);
    let r = put_status(&base, &home, &status(&base, &a, &home.id, "online")).await;
    assert_eq!(r, 200);
    let p = signed_action(&base, &old_name, Action::Unclaim, "", &Value::Null);
    assert_eq!(unclaim(&base, "old-name", &p).await.0, 200);
}

// ---------- status ----------

#[tokio::test]
async fn owner_can_set_the_status_and_it_cannot_be_replayed() {
    let (_t, dir) = state();
    let base = boot(&dir).await;
    let (a, s) = (id("alice"), slot(&base).await);
    assert_eq!(claim(&base, &a, &s).await.0, 201);
    let offline = status(&base, &a, &s.id, "offline");
    assert_eq!(put_status(&base, &s, &offline).await, 200);
    pause().await;
    let online = status(&base, &a, &s.id, "online");
    assert_eq!(put_status(&base, &s, &online).await, 200);
    assert_eq!(put_status(&base, &s, &offline).await, 409);
    let again = boot(&dir).await;
    assert_eq!(put_status(&again, &s, &offline).await, 409, "restarted");
}

#[tokio::test]
async fn status_signed_by_another_key_or_for_another_mailbox_is_refused() {
    let (_t, dir) = state();
    let base = boot(&dir).await;
    let (a, b) = (id("alice"), id("bob"));
    let (s, other) = (slot(&base).await, slot(&base).await);
    assert_eq!(claim(&base, &a, &s).await.0, 201);
    let by_contact = status(&base, &b, &s.id, "offline");
    assert_eq!(put_status(&base, &s, &by_contact).await, 403);
    let elsewhere = status(&base, &a, &other.id, "offline");
    assert_eq!(put_status(&base, &s, &elsewhere).await, 403);
    let mut altered = status(&base, &a, &s.id, "online");
    altered["status"] = json!("offline");
    assert_eq!(put_status(&base, &s, &altered).await, 403);
}

/// An unsigned status is allowed while the mailbox has no entry. It must not
/// make the relay forget which signed ones it has seen.
#[tokio::test]
async fn unsigned_status_does_not_reopen_a_used_one() {
    let (_t, dir) = state();
    let base = boot(&dir).await;
    let (a, s) = (id("alice"), slot(&base).await);
    assert_eq!(claim(&base, &a, &s).await.0, 201);
    let used = status(&base, &a, &s.id, "offline");
    assert_eq!(put_status(&base, &s, &used).await, 200);
    pause().await;
    let p = signed_action(&base, &a, Action::Unclaim, "", &Value::Null);
    assert_eq!(unclaim(&base, "alice", &p).await.0, 200);
    let plain = json!({"status": "online", "set_at": "2026-01-01T00:00:00Z"});
    assert_eq!(put_status(&base, &s, &plain).await, 200);
    assert_eq!(claim(&base, &a, &s).await.0, 201);
    assert_eq!(put_status(&base, &s, &used).await, 409);
}

// ---------- limits and failures ----------

#[tokio::test]
async fn release_that_cannot_be_recorded_changes_nothing() {
    let (_t, dir) = state();
    let base = boot(&dir).await;
    let (a, s) = (id("alice"), slot(&base).await);
    assert_eq!(claim(&base, &a, &s).await.0, 201);
    // A folder in the way makes the write fail.
    std::fs::create_dir(dir.join("released.json")).unwrap();
    pause().await;
    let p = signed_action(&base, &a, Action::Unclaim, "", &Value::Null);
    assert_eq!(unclaim(&base, "alice", &p).await.0, 500);
    assert!(entry(&base, "alice").await.is_some());
    assert!(entry(&boot(&dir).await, "alice").await.is_some());
}

#[tokio::test]
async fn very_large_card_is_refused() {
    let (_t, dir) = state();
    let base = boot(&dir).await;
    let (mut a, s) = (id("alice"), slot(&base).await);
    a.card["profile"] = json!({"motto": "x".repeat(100_000)});
    a.card = wire::agent_card::sign_agent_card(&a.card, &a.seed);
    assert_eq!(claim(&base, &a, &s).await.0, 413);
}

/// The real server, unable to write any file past a few KB. A full disk fails
/// the same way: the file is opened and emptied, then the write is cut short.
#[cfg(unix)]
struct Cramped {
    child: std::process::Child,
    base: String,
    state: PathBuf,
}

#[cfg(unix)]
impl Cramped {
    async fn boot(home: &Path) -> Self {
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = free.local_addr().unwrap().to_string();
        drop(free);
        let child = std::process::Command::new("sh")
            .args([
                "-c",
                "trap '' XFSZ; ulimit -f 8; exec \"$0\" relay-server --bind \"$1\"",
            ])
            .args([env!("CARGO_BIN_EXE_wire"), &addr])
            .env("WIRE_HOME", home)
            .env("WIRE_HOME_FORCE", "1")
            .env_remove("WIRE_RELAY_PUBLIC_URL")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let base = format!("http://{addr}");
        for _ in 0..200 {
            if reqwest::get(format!("{base}/healthz")).await.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let state = home.join("state").join("wire-relay");
        assert!(state.exists(), "relay did not start in the test folder");
        Self { child, base, state }
    }
}

#[cfg(unix)]
impl Drop for Cramped {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn entry_survives_an_update_that_could_not_be_written() {
    let (_t, home) = state();
    let relay = Cramped::boot(&home).await;
    let (mut a, s) = (id("alice"), slot(&relay.base).await);
    assert_eq!(claim(&relay.base, &a, &s).await.0, 201);
    a.card["profile"] = json!({"motto": "x".repeat(20_000)});
    a.card = wire::agent_card::sign_agent_card(&a.card, &a.seed);
    assert_eq!(claim(&relay.base, &a, &s).await.0, 500);
    let dir = relay.state.clone();
    drop(relay);
    let base = boot(&dir).await;
    assert!(entry(&base, "alice").await.is_some(), "entry lost");
    let (stranger, mine) = (id("alice"), slot(&base).await);
    assert_eq!(claim(&base, &stranger, &mine).await.0, 409);
    assert_eq!(claim(&base, &a, &s).await.0, 201);
}

#[cfg(unix)]
#[tokio::test]
async fn token_table_survives_a_write_that_failed() {
    let (_t, home) = state();
    // Already larger than the relay can write, so its next write fails.
    let mut table: serde_json::Map<String, Value> = (0..200)
        .map(|n| (format!("{n:032x}"), json!("ef".repeat(32))))
        .collect();
    let first = made_up_slot();
    table.insert(first.id.clone(), json!(first.token));
    let dir = home.join("state").join("wire-relay");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("tokens.json"), Value::Object(table).to_string()).unwrap();
    let relay = Cramped::boot(&home).await;
    let r = Client::new()
        .post(format!("{}/v1/slot/allocate", relay.base))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 500);
    drop(relay);
    let base = boot(&dir).await;
    let r = Client::new()
        .get(format!("{base}/v1/events/{}", first.id))
        .bearer_auth(&first.token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "token table lost");
}

/// Mailboxes made at the same moment must all be in the table on disk.
#[tokio::test]
async fn simultaneous_new_mailboxes_are_all_kept() {
    let (_t, dir) = state();
    let base = boot(&dir).await;
    let made = futures::future::join_all((0..40).map(|_| slot(&base))).await;
    let body = std::fs::read_to_string(dir.join("tokens.json")).unwrap();
    let table: Value = serde_json::from_str(&body).unwrap();
    for s in made {
        assert_eq!(table[&s.id], s.token);
    }
}

/// Two relays on one machine differ only by port.
#[tokio::test]
async fn relay_without_a_public_url_accepts_only_its_own_address() {
    let (_t, dir) = state();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let relay = wire::relay_server::Relay::new(dir)
        .await
        .unwrap()
        .with_bound_address(addr);
    tokio::spawn(async move { axum::serve(listener, relay.router()).await.ok() });
    let base = format!("http://{addr}");
    let (a, s) = (id("alice"), slot(&base).await);
    let other = format!("http://127.0.0.1:{}", addr.port() ^ 1);
    let r = send(&base, &s, &signed(&other, &a, &s, now_ms())).await;
    assert_eq!(r.0, 403, "{}", r.1);
    for own in ["127.0.0.1", "localhost", "[::1]"] {
        pause().await;
        let own = format!("http://{own}:{}", addr.port());
        let r = send(&base, &s, &signed(&own, &a, &s, now_ms())).await;
        assert_eq!(r.0, 201, "{own}: {}", r.1);
    }
}

/// Two identities race for a free nick. Exactly one may win, and the stored
/// entry must be the winner's.
#[tokio::test]
async fn simultaneous_first_claims_have_one_winner() {
    let (_t, dir) = state();
    let base = boot(&dir).await;
    let ids: Vec<Id> = (0..8).map(|_| id("alice")).collect();
    let mut slots = Vec::new();
    for _ in &ids {
        slots.push(slot(&base).await);
    }
    let sent = ids.iter().zip(&slots).map(|(i, s)| claim(&base, i, s));
    let codes: Vec<u16> = futures::future::join_all(sent)
        .await
        .into_iter()
        .map(|r| r.0)
        .collect();
    assert_eq!(codes.iter().filter(|c| **c == 201).count(), 1, "{codes:?}");
    let won = codes.iter().position(|c| *c == 201).unwrap();
    assert_eq!(
        entry(&base, "alice").await.unwrap()["slot_id"],
        slots[won].id
    );
}
