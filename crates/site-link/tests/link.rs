//! The site end of the link, driven frame by frame with no network: claims, proofs, binds,
//! relayed requests, revocation and unlinking.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Map, Value, json};
use site_accounts::{Accounts, ManualClock, MemoryMailer, mail};
use site_link::proto::{self, Claim, ErrorObj, Frame, Software};
use site_link::{CodeKind, Link, LinkError, LinkKey, Out, ZoneSession};
use tokio::sync::mpsc::UnboundedReceiver;

const T0: i64 = 1_800_000_000;

struct Site {
    dir: PathBuf,
    accounts: Accounts,
    clock: Arc<ManualClock>,
    mail: Arc<MemoryMailer>,
    link: Arc<Link>,
    path: PathBuf,
}

impl Drop for Site {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn site(tag: &str) -> Site {
    let dir = std::env::temp_dir().join(format!("site-link-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("site.db");
    let clock = Arc::new(ManualClock::at(T0));
    let mail = Arc::new(MemoryMailer::new());
    let accounts =
        Accounts::open(&path, "https://example.org", clock.clone(), mail.clone()).expect("open");
    let link =
        Arc::new(Link::open(&path, LinkKey::from_bytes([5; 32]), clock.clone()).expect("link"));
    Site {
        dir,
        accounts,
        clock,
        mail,
        link,
        path,
    }
}

impl Site {
    /// A confirmed account; its id.
    fn member(&self, name: &str, email: &str) -> i64 {
        self.accounts
            .sign_up(name, email, "correct horse")
            .expect("sign up");
        let t = self
            .mail
            .last_token(email, mail::CONFIRM_PATH)
            .expect("link");
        self.accounts.verify_email(&t).expect("verify").account.id
    }

    fn code(&self, account: i64, kind: CodeKind) -> String {
        let c = self.link.new_code(account, kind).expect("code");
        assert_eq!(c.code.len(), 9, "shown as two groups of four");
        proto::normalize_code(&c.code).expect("a code")
    }

    fn zone(&self) -> Zone {
        let (session, rx) = self.link.session().expect("room for a connection");
        Zone { session, rx }
    }

    /// Links a new zone with a claim from `account`, typed by `name`; the zone id and secret.
    fn linked(&self, account: i64, name: Option<&str>) -> (Zone, String, [u8; 32]) {
        let mut z = self.zone();
        let code = self.code(account, CodeKind::Claim);
        let out = z.say(&hello(None, Some((&code, name))));
        let Some(Frame::Welcome {
            zone_id,
            secret,
            binding,
        }) = out.first().cloned()
        else {
            panic!("welcome: {out:?}");
        };
        assert_eq!(binding.is_some(), name.is_some());
        let secret = proto::unhex32(&secret).expect("secret");
        (z, zone_id, secret)
    }
}

struct Zone {
    session: ZoneSession,
    rx: UnboundedReceiver<Out>,
}

impl Zone {
    /// Sends a frame; returns the frames the site sent back (and whether it closed).
    fn say_raw(&mut self, text: &str) -> (Vec<Frame>, bool) {
        let open = self.session.on_text(text);
        let (frames, closed) = self.drain();
        assert_eq!(
            open, !closed,
            "on_text says close exactly when Close is queued"
        );
        (frames, closed)
    }

    fn say(&mut self, f: &Frame) -> Vec<Frame> {
        self.say_raw(&f.to_text()).0
    }

    fn drain(&mut self) -> (Vec<Frame>, bool) {
        let mut frames = Vec::new();
        let mut closed = false;
        while let Ok(o) = self.rx.try_recv() {
            match o {
                Out::Text(t) => {
                    frames.push(proto::parse_frame(&t, proto::MAX_FRAME).expect("frame"))
                }
                Out::Close => closed = true,
                Out::Pause(_) => {}
            }
        }
        (frames, closed)
    }

    /// Reconnects with a proof made from `secret`; the site's answer and whether it closed.
    fn prove(&mut self, zone_id: &str, secret: &[u8]) -> (Vec<Frame>, bool) {
        self.prove_offering(zone_id, secret, site_link::READ_OPS)
    }

    /// [`Zone::prove`], for a zone that offers only `ops`.
    fn prove_offering(&mut self, zone_id: &str, secret: &[u8], ops: &[&str]) -> (Vec<Frame>, bool) {
        let out = self.say(&hello_offering(Some(zone_id), None, ops));
        let Some(Frame::Challenge { nonce }) = out.first().cloned() else {
            panic!("challenge: {out:?}");
        };
        self.say_raw(
            &Frame::Auth {
                proof: proto::auth_proof(secret, zone_id, &nonce),
            }
            .to_text(),
        )
    }
}

fn hello(zone_id: Option<&str>, claim: Option<(&str, Option<&str>)>) -> Frame {
    hello_offering(zone_id, claim, site_link::READ_OPS)
}

/// A `hello` that lists `ops`.
fn hello_offering(
    zone_id: Option<&str>,
    claim: Option<(&str, Option<&str>)>,
    ops: &[&str],
) -> Frame {
    Frame::Hello {
        protocol: 1,
        software: Software {
            name: "test-zone".into(),
            version: "1.0.0".into(),
        },
        ops: ops.iter().map(|s| s.to_string()).collect(),
        scopes: vec!["read".into()],
        zone_id: zone_id.map(str::to_owned),
        claim: claim.map(|(code, name)| Claim {
            code: code.to_owned(),
            name: name.map(str::to_owned),
        }),
    }
}

fn error_code(f: &[Frame]) -> Option<&str> {
    match f.first() {
        Some(Frame::Error { error }) | Some(Frame::BindFailed { error, .. }) => {
            Some(error.code.as_str())
        }
        _ => None,
    }
}

#[test]
fn a_claim_links_the_zone_to_its_account_and_binds_the_claimer() {
    let s = site("claim");
    let nova = s.member("Nova", "nova@example.org");
    let (_z, zone_id, _) = s.linked(nova, Some("Nova"));
    assert!(proto::is_identifier(&zone_id));

    let zones = s.link.zones(nova).expect("zones");
    assert_eq!(zones.len(), 1);
    let z = &zones[0];
    assert!(z.owner && z.online);
    assert_eq!(z.software, "test-zone 1.0.0");
    assert_eq!(z.scopes, ["read"]);
    assert_eq!(z.bindings.len(), 1);
    assert_eq!(z.bindings[0].name, "Nova");

    // A config claim binds nobody.
    let (_z2, _, _) = s.linked(nova, None);
    assert_eq!(s.link.zones(nova).expect("zones").len(), 2);
}

#[test]
fn a_code_works_once_and_not_after_ten_minutes() {
    let s = site("codes");
    let nova = s.member("Nova", "nova@example.org");
    let code = s.code(nova, CodeKind::Claim);
    let mut z = s.zone();
    assert!(matches!(
        z.say(&hello(None, Some((&code, None)))).first(),
        Some(Frame::Welcome { .. })
    ));
    let mut again = s.zone();
    let (out, closed) = again.say_raw(&hello(None, Some((&code, None))).to_text());
    assert_eq!((error_code(&out), closed), (Some("unknown_code"), true));

    let late = s.code(nova, CodeKind::Claim);
    s.clock.advance(601);
    let (out, closed) = s
        .zone()
        .say_raw(&hello(None, Some((&late, None))).to_text());
    assert_eq!((error_code(&out), closed), (Some("expired_code"), true));

    // A bind code is not a claim code.
    let bind = s.code(nova, CodeKind::Bind);
    let (out, _) = s
        .zone()
        .say_raw(&hello(None, Some((&bind, None))).to_text());
    assert_eq!(error_code(&out), Some("unknown_code"));
}

#[test]
fn a_linked_zone_proves_its_secret_on_every_connection() {
    let s = site("proof");
    let nova = s.member("Nova", "nova@example.org");
    let (first, zone_id, secret) = s.linked(nova, None);
    drop(first);
    assert!(
        !s.link.online(&zone_id),
        "offline once its connection is gone"
    );

    let mut z = s.zone();
    let (out, closed) = z.prove(&zone_id, &secret);
    assert_eq!(
        out,
        vec![Frame::Ready {
            zone_id: zone_id.clone(),
            arena_after: Some(0),
            arena_changes: Some(true),
        }]
    );
    assert!(!closed);
    assert_eq!(z.session.zone_id(), Some(zone_id.as_str()));
    assert!(s.link.online(&zone_id));
    assert!(s.link.zones(nova).expect("zones")[0].seen_at.is_some());

    let (out, closed) = s.zone().prove(&zone_id, &[1; 32]);
    assert_eq!((error_code(&out), closed), (Some("unauthorized"), true));
    let (out, closed) = s.zone().prove("z_unknown", &secret);
    assert_eq!((error_code(&out), closed), (Some("unauthorized"), true));

    // The secret is sealed with the link key: another key can't use the stored secret.
    let other =
        Arc::new(Link::open(&s.path, LinkKey::from_bytes([6; 32]), s.clock.clone()).expect("link"));
    let (session, rx) = other.session().expect("room");
    let mut z = Zone { session, rx };
    let (out, _) = z.prove(&zone_id, &secret);
    assert_eq!(error_code(&out), Some("unauthorized"));
}

#[test]
fn bad_or_unexpected_frames_close_the_connection() {
    let s = site("bad");
    let mut z = s.zone();
    let (_, closed) = z.say_raw("not json");
    assert!(closed);

    let mut z = s.zone();
    let (out, closed) = z.say_raw(r#"{"type":"from_the_future"}"#);
    assert!(out.is_empty() && !closed, "unknown types are ignored");
    let (_, closed) = z.say_raw(&Frame::Unlink.to_text());
    assert!(closed, "nothing but hello before the connection is ready");

    let mut z = s.zone();
    let mut h = serde_json::to_value(hello(Some("z1"), None)).expect("v");
    h["protocol"] = json!(2);
    let (out, closed) = z.say_raw(&h.to_string());
    assert_eq!(
        (error_code(&out), closed),
        (Some("unsupported_protocol"), true)
    );
}

#[test]
fn a_bind_code_binds_the_player_who_types_it_to_its_account() {
    let s = site("bind");
    let nova = s.member("Nova", "nova@example.org");
    let vega = s.member("Vega", "vega@example.org");
    let rigel = s.member("Rigel", "rigel@example.org");
    let (mut z, zone_id, _) = s.linked(nova, Some("Nova"));
    assert!(s.link.zones(vega).expect("zones").is_empty());

    let code = s.code(vega, CodeKind::Bind);
    let out = z.say(&Frame::Bind {
        reference: "r1".into(),
        code,
        name: "Vega".into(),
    });
    let Some(Frame::Bound { reference, binding }) = out.first().cloned() else {
        panic!("bound: {out:?}");
    };
    assert_eq!(reference, "r1");
    let zones = s.link.zones(vega).expect("zones");
    assert_eq!(zones.len(), 1);
    assert!(!zones[0].owner);
    assert_eq!(zones[0].bindings[0].binding, binding);

    // The same name bound again (for another account) moves the binding.
    let code = s.code(rigel, CodeKind::Bind);
    z.say(&Frame::Bind {
        reference: "r2".into(),
        code,
        name: "VEGA".into(),
    });
    assert!(s.link.zones(vega).expect("zones").is_empty());
    assert_eq!(
        s.link.zones(rigel).expect("zones")[0].bindings[0].name,
        "VEGA"
    );

    let out = z.say(&Frame::Bind {
        reference: "r3".into(),
        code: "ABCD1234".into(),
        name: "Vega".into(),
    });
    assert_eq!(error_code(&out), Some("unknown_code"));

    // The zone forgets a binding.
    let b = s.link.zones(nova).expect("zones")[0].bindings[0]
        .binding
        .clone();
    z.say(&Frame::Unbind { binding: b });
    assert!(s.link.zones(nova).expect("zones")[0].bindings.is_empty());
    let _ = zone_id;
}

/// Runs `request` on a task, answers it as the zone with `answer`, and returns the result.
async fn relay(
    s: &Site,
    z: &mut Zone,
    account: i64,
    zone_id: &str,
    op: &str,
    answer: impl FnOnce(String, String) -> Frame,
) -> Result<Map<String, Value>, LinkError> {
    let link = s.link.clone();
    let (zid, op2) = (zone_id.to_owned(), op.to_owned());
    let task =
        tokio::spawn(async move { link.request(account, &zid, None, &op2, Map::new()).await });
    let (id, binding) = loop {
        tokio::task::yield_now().await;
        if let (frames, _) = z.drain()
            && let Some(Frame::Req {
                id, binding, op: o, ..
            }) = frames.into_iter().next()
        {
            assert_eq!(o, op);
            break (id, binding);
        }
    };
    assert!(z.session.on_text(&answer(id, binding).to_text()));
    task.await.expect("task")
}

#[tokio::test]
async fn requests_are_relayed_for_the_accounts_binding_and_answered() {
    let s = site("relay");
    let nova = s.member("Nova", "nova@example.org");
    let (mut z, zone_id, _) = s.linked(nova, Some("Nova"));
    let mine = s.link.zones(nova).expect("zones")[0].bindings[0]
        .binding
        .clone();

    let got = relay(&s, &mut z, nova, &zone_id, "list_arenas", |id, binding| {
        assert_eq!(binding, mine);
        let mut ok = Map::new();
        ok.insert("arenas".into(), json!([]));
        Frame::Res {
            id,
            ok: Some(ok),
            error: None,
        }
    })
    .await;
    assert_eq!(got.expect("ok")["arenas"], json!([]));

    let got = relay(&s, &mut z, nova, &zone_id, "get_settings", |id, _| {
        Frame::Res {
            id,
            ok: None,
            error: Some(ErrorObj::new("forbidden", "")),
        }
    })
    .await;
    assert_eq!(got, Err(LinkError::Zone(ErrorObj::new("forbidden", ""))));

    let r = s
        .link
        .request(nova, &zone_id, None, "set_settings", Map::new());
    assert_eq!(r.await, Err(LinkError::UnknownOp));
}

#[tokio::test]
async fn a_request_needs_a_binding_a_connected_zone_and_room() {
    let s = site("needs");
    let nova = s.member("Nova", "nova@example.org");
    let vega = s.member("Vega", "vega@example.org");
    let (z, zone_id, _) = s.linked(nova, None);
    let ask = |who| s.link.request(who, &zone_id, None, "zone_info", Map::new());
    assert_eq!(
        ask(nova).await,
        Err(LinkError::NoBinding),
        "owner, no binding"
    );
    assert_eq!(ask(vega).await, Err(LinkError::NotFound), "not their zone");
    drop(z);

    let (z, zone_id, _) = s.linked(nova, Some("Nova"));
    let mut waiting = Vec::new();
    for _ in 0..site_link::MAX_IN_FLIGHT {
        let link = s.link.clone();
        let zid = zone_id.clone();
        waiting.push(tokio::spawn(async move {
            link.request(nova, &zid, None, "zone_info", Map::new())
                .await
        }));
    }
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    let busy = s
        .link
        .request(nova, &zone_id, None, "zone_info", Map::new());
    assert_eq!(busy.await, Err(LinkError::Busy));
    drop(z); // the zone goes away: everything waiting ends
    for w in waiting {
        assert_eq!(w.await.expect("task"), Err(LinkError::Offline));
    }
    let r = s
        .link
        .request(nova, &zone_id, None, "zone_info", Map::new());
    assert_eq!(r.await, Err(LinkError::Offline));
}

#[tokio::test(start_paused = true)]
async fn a_zone_that_does_not_answer_times_out() {
    let s = site("timeout");
    let nova = s.member("Nova", "nova@example.org");
    let (_z, zone_id, _) = s.linked(nova, Some("Nova"));
    let r = s
        .link
        .request(nova, &zone_id, None, "zone_info", Map::new());
    assert_eq!(r.await, Err(LinkError::Timeout));
}

#[tokio::test]
async fn the_zone_pack_ops_are_relayed_and_the_zone_s_refusal_passed_on() {
    let s = site("zone-packs");
    let nova = s.member("Nova", "nova@example.org");
    let (mut z, zone_id, _) = s.linked(nova, Some("Nova"));
    for op in ["list_zone_packs", "configure_zone_pack"] {
        // (an op the site does not relay never reaches the zone: refused, not waited for)
        let r = s
            .link
            .request(nova, &zone_id, Some("no such binding"), op, Map::new());
        assert_ne!(r.await, Err(LinkError::UnknownOp), "{op}");
        let got = relay(&s, &mut z, nova, &zone_id, op, |id, _| {
            let mut ok = Map::new();
            ok.insert("packs".into(), json!([]));
            Frame::Res {
                id,
                ok: Some(ok),
                error: None,
            }
        })
        .await;
        assert_eq!(got.expect(op)["packs"], json!([]), "{op}");
        // without the `features` scope the zone refuses it, and the site passes that on
        let got = relay(&s, &mut z, nova, &zone_id, op, |id, _| Frame::Res {
            id,
            ok: None,
            error: Some(ErrorObj::new("scope_denied", "")),
        })
        .await;
        assert_eq!(
            got,
            Err(LinkError::Zone(ErrorObj::new("scope_denied", ""))),
            "{op}"
        );
    }
}

#[test]
fn an_owner_zone_pack_change_keeps_its_pack_and_keys_never_their_text() {
    // zone-link 0.41.0: {"what": "zone_pack", "pack_id", "settings": {key: text or null}}
    assert!(proto::CHANGE_WHATS.contains(&"zone_pack"));
    let change = json!({"what": "zone_pack", "pack_id": "example.hud",
                        "settings": {"look.title": "Hello there", "look.accent": null},
                        "extra": "not kept"});
    let Value::Object(change) = change else {
        unreachable!()
    };
    assert_eq!(
        proto::change_summary(&change),
        json!({"what": "zone_pack", "pack_id": "example.hud",
               "keys": ["look.accent", "look.title"]})
    );
    // bounded: at most 64 keys, each cut to 48 characters, so it fits in CHANGE_MAX with its pack
    let many: Map<String, Value> = (0..100)
        .map(|i| (format!("look.{i:03}{}", "x".repeat(80)), json!("v")))
        .collect();
    let change: Map<String, Value> = [
        ("what".to_owned(), json!("zone_pack")),
        ("pack_id".to_owned(), json!("example.hud")),
        ("settings".to_owned(), Value::Object(many)),
    ]
    .into_iter()
    .collect();
    let summary = proto::change_summary(&change);
    assert_eq!(summary["pack_id"], "example.hud");
    let keys = summary["keys"].clone();
    let keys = keys.as_array().expect("keys");
    assert_eq!(keys.len(), 64);
    assert!(
        keys.iter()
            .all(|k| k.as_str().is_some_and(|k| k.chars().count() == 48))
    );
}

#[test]
fn the_owner_script_and_timer_changes_are_known_kinds() {
    // change_summary keeps a summary of both (zone-link 0.27.0 and 0.32.0)
    for what in ["script", "timers"] {
        assert!(proto::CHANGE_WHATS.contains(&what), "{what}");
    }
}

#[test]
fn configure_zone_pack_is_a_change_only_without_preview() {
    let preview: Map<String, Value> = [("preview".to_owned(), json!(true))].into_iter().collect();
    let none = Map::new();
    for op in ["configure_zone_pack", "configure_feature"] {
        assert!(site_link::changes_features(op, &none), "{op}");
        assert!(!site_link::changes_features(op, &preview), "{op}");
    }
    assert!(!site_link::changes_features("list_zone_packs", &none));
    assert_eq!(
        site_link::timeout_for("configure_zone_pack", &none),
        site_link::CHANGE_TIMEOUT
    );
    assert_eq!(
        site_link::timeout_for("configure_zone_pack", &preview),
        site_link::REQUEST_TIMEOUT
    );
    assert_eq!(
        site_link::timeout_for("list_zone_packs", &none),
        site_link::REQUEST_TIMEOUT
    );
    // configure_feature keeps the change timeout either way, as before
    assert_eq!(
        site_link::timeout_for("configure_feature", &preview),
        site_link::CHANGE_TIMEOUT
    );
}

#[test]
fn the_owner_look_ops_are_arena_ops_and_a_dry_run_is_a_read() {
    let dry: Map<String, Value> = [("dry_run".to_owned(), json!(true))].into_iter().collect();
    let wet: Map<String, Value> = [("dry_run".to_owned(), json!(false))].into_iter().collect();
    let none = Map::new();
    for op in site_link::OWNER_LOOK_OPS {
        assert!(site_link::ARENA_OPS.contains(op), "{op}");
    }
    // arena_zone_packs reads (zone-link 0.41.0)
    assert!(!site_link::changes_arenas("arena_zone_packs", &none));
    assert!(!site_link::owner_writes("arena_zone_packs", &none));
    assert_eq!(
        site_link::timeout_for("arena_zone_packs", &none),
        site_link::REQUEST_TIMEOUT
    );
    // the ops that take dry_run change and count as owner writes only without it
    for op in site_link::DRY_RUN_OPS {
        assert!(site_link::ARENA_OPS.contains(op), "{op}");
        for args in [&none, &wet] {
            assert!(!site_link::dry_runs(op, args), "{op}");
            assert!(site_link::changes_arenas(op, args), "{op}");
            assert!(site_link::owner_writes(op, args), "{op}");
            assert_eq!(
                site_link::timeout_for(op, args),
                site_link::CHANGE_TIMEOUT,
                "{op}"
            );
        }
        assert!(site_link::dry_runs(op, &dry), "{op}");
        assert!(!site_link::changes_arenas(op, &dry), "{op}");
        assert!(!site_link::owner_writes(op, &dry), "{op}");
        assert_eq!(
            site_link::timeout_for(op, &dry),
            site_link::REQUEST_TIMEOUT,
            "{op}"
        );
    }
    // dry_run means nothing to an op that doesn't take it
    assert!(!site_link::dry_runs("set_arena_timers", &dry));
    assert!(site_link::owner_writes("set_arena_timers", &dry));
}

#[tokio::test(start_paused = true)]
async fn a_silent_zone_times_out_configure_zone_pack_at_the_change_timeout_only_without_preview() {
    let s = site("zone-pack-timeout");
    let nova = s.member("Nova", "nova@example.org");
    let (_z, zone_id, _) = s.linked(nova, Some("Nova"));
    for (preview, wait) in [
        (false, site_link::CHANGE_TIMEOUT),
        (true, site_link::REQUEST_TIMEOUT),
    ] {
        let mut args = Map::new();
        args.insert("preview".into(), json!(preview));
        let started = tokio::time::Instant::now();
        let r = s
            .link
            .request(nova, &zone_id, None, "configure_zone_pack", args)
            .await;
        assert_eq!(r, Err(LinkError::Timeout), "{preview}");
        let took = started.elapsed();
        assert!(
            took >= wait && took < wait + std::time::Duration::from_secs(1),
            "{preview}: {took:?}"
        );
    }
}

#[test]
fn revoking_a_zone_tells_it_and_refuses_it_after() {
    let s = site("revoke");
    let nova = s.member("Nova", "nova@example.org");
    let vega = s.member("Vega", "vega@example.org");
    let (mut z, zone_id, secret) = s.linked(nova, Some("Nova"));
    assert_eq!(s.link.revoke(vega, &zone_id), Err(LinkError::NotFound));
    s.link.revoke(nova, &zone_id).expect("revoke");
    let (frames, closed) = z.drain();
    assert_eq!((frames, closed), (vec![Frame::Revoked], true));
    assert!(s.link.zones(nova).expect("zones").is_empty());
    let (out, _) = s.zone().prove(&zone_id, &secret);
    assert_eq!(error_code(&out), Some("unauthorized"));
}

#[test]
fn a_zone_that_unlinks_is_forgotten() {
    let s = site("unlink");
    let nova = s.member("Nova", "nova@example.org");
    let (mut z, zone_id, secret) = s.linked(nova, Some("Nova"));
    let (_, closed) = z.say_raw(&Frame::Unlink.to_text());
    assert!(closed);
    assert!(s.link.zones(nova).expect("zones").is_empty());
    let (out, _) = s.zone().prove(&zone_id, &secret);
    assert_eq!(error_code(&out), Some("unauthorized"));
}

#[test]
fn an_account_can_drop_its_own_binding_on_the_site() {
    let s = site("unbind");
    let nova = s.member("Nova", "nova@example.org");
    let vega = s.member("Vega", "vega@example.org");
    let (_z, _, _) = s.linked(nova, Some("Nova"));
    let b = s.link.zones(nova).expect("zones")[0].bindings[0]
        .binding
        .clone();
    assert_eq!(s.link.unbind(vega, &b), Err(LinkError::NotFound));
    s.link.unbind(nova, &b).expect("unbind");
    assert!(s.link.zones(nova).expect("zones")[0].bindings.is_empty());
}

fn wrong_bind(z: &mut Zone, n: usize) -> (Vec<Frame>, bool) {
    z.say_raw(
        &Frame::Bind {
            reference: format!("w{n}"),
            code: format!("ABCD{n:04}"),
            name: format!("P{n}"),
        }
        .to_text(),
    )
}

#[test]
fn a_connection_is_closed_after_five_wrong_bind_codes_and_each_is_answered_late() {
    let s = site("bind-tries");
    let nova = s.member("Nova", "nova@example.org");
    let (mut z, _, _) = s.linked(nova, None);
    for n in 1..site_link::BIND_TRIES_PER_CONNECTION as usize {
        z.session.on_text(
            &Frame::Bind {
                reference: format!("w{n}"),
                code: format!("ABCD{n:04}"),
                name: "Vega".into(),
            }
            .to_text(),
        );
        let mut paused = false;
        let mut failed = false;
        while let Ok(o) = z.rx.try_recv() {
            match o {
                Out::Pause(d) => {
                    assert!(!failed, "the pause comes before the answer");
                    assert_eq!(d, site_link::BIND_FAIL_PAUSE);
                    paused = true;
                }
                Out::Text(t) => {
                    let f = proto::parse_frame(&t, proto::MAX_FRAME).expect("frame");
                    assert!(matches!(f, Frame::BindFailed { .. }), "{f:?}");
                    failed = true;
                }
                Out::Close => panic!("closed after {n} wrong codes"),
            }
        }
        assert!(paused && failed);
    }
    let (out, closed) = wrong_bind(&mut z, 99);
    assert_eq!(error_code(&out), Some("unknown_code"));
    assert!(closed, "the fifth wrong code closes the connection");
}

#[test]
fn a_zone_that_sends_too_many_wrong_bind_codes_is_barred_for_an_hour() {
    let s = site("bind-zone");
    let nova = s.member("Nova", "nova@example.org");
    let vega = s.member("Vega", "vega@example.org");
    let (_, zone_id, secret) = s.linked(nova, None);
    let mut n = 0;
    // Reconnecting does not reset the zone's count.
    while n < site_link::BIND_TRIES_PER_ZONE as usize {
        let mut z = s.zone();
        let (_, closed) = z.prove(&zone_id, &secret);
        assert!(!closed);
        for _ in 0..site_link::BIND_TRIES_PER_CONNECTION - 1 {
            if n == site_link::BIND_TRIES_PER_ZONE as usize {
                break;
            }
            n += 1;
            wrong_bind(&mut z, n);
        }
    }
    let mut z = s.zone();
    z.prove(&zone_id, &secret);
    let code = s.code(vega, CodeKind::Bind);
    let (out, closed) = z.say_raw(
        &Frame::Bind {
            reference: "r".into(),
            code,
            name: "Vega".into(),
        }
        .to_text(),
    );
    assert_eq!(error_code(&out), Some("too_many_tries"));
    assert!(closed);
    assert!(
        s.link.zones(vega).expect("zones").is_empty(),
        "a right code does not help"
    );

    s.clock.advance(site_link::BIND_WINDOW);
    let mut z = s.zone();
    z.prove(&zone_id, &secret);
    let out = z.say(&Frame::Bind {
        reference: "r".into(),
        code: s.code(vega, CodeKind::Bind),
        name: "Vega".into(),
    });
    assert!(matches!(out.first(), Some(Frame::Bound { .. })), "{out:?}");
}

#[test]
fn connections_that_are_not_ready_are_capped() {
    let s = site("unready");
    let nova = s.member("Nova", "nova@example.org");
    let (_, zone_id, secret) = s.linked(nova, None);
    let mut waiting: Vec<_> = (0..site_link::MAX_UNREADY - 1).map(|_| s.zone()).collect();
    let mut last = s.zone();
    assert!(s.link.session().is_none(), "no room for another");
    // A connection that becomes ready makes room.
    last.prove(&zone_id, &secret);
    let extra = s.zone();
    assert!(s.link.session().is_none());
    // So does one that goes away.
    drop(extra);
    waiting.pop();
    assert!(s.link.session().is_some());
    drop(waiting);
}

#[test]
fn housekeeping_removes_expired_codes() {
    let s = site("tidy");
    let nova = s.member("Nova", "nova@example.org");
    s.code(nova, CodeKind::Bind);
    assert_eq!(s.link.tidy().expect("tidy"), 0, "a code still good stays");
    s.clock.advance(site_link::CODE_SECONDS);
    assert_eq!(s.link.tidy().expect("tidy"), 1);
}

#[test]
fn one_players_wrong_codes_bar_only_that_player() {
    let s = site("bind-name");
    let nova = s.member("Nova", "nova@example.org");
    let vega = s.member("Vega", "vega@example.org");
    let rigel = s.member("Rigel", "rigel@example.org");
    let (_, zone_id, secret) = s.linked(nova, None);
    let bind = |z: &mut Zone, code: String, name: &str| {
        z.say_raw(
            &Frame::Bind {
                reference: "r".into(),
                code,
                name: name.into(),
            }
            .to_text(),
        )
    };
    let mut z = s.zone();
    z.prove(&zone_id, &secret);
    for n in 0..site_link::BIND_TRIES_PER_NAME {
        let (out, _) = bind(&mut z, format!("WXYZ{n:04}"), "vega");
        assert_eq!(error_code(&out), Some("unknown_code"));
    }
    // The connection closed at its fifth wrong code; the zone dials again.
    let mut z = s.zone();
    z.prove(&zone_id, &secret);
    let (out, closed) = bind(&mut z, s.code(vega, CodeKind::Bind), "Vega");
    assert_eq!(
        error_code(&out),
        Some("too_many_tries"),
        "Vega is barred, any case"
    );
    assert!(!closed, "the zone stays connected");
    assert!(s.link.zones(vega).expect("zones").is_empty());
    let (out, _) = bind(&mut z, s.code(rigel, CodeKind::Bind), "Rigel");
    assert!(
        matches!(out.first(), Some(Frame::Bound { .. })),
        "another player binds: {out:?}"
    );

    s.clock.advance(site_link::BIND_WINDOW);
    let (out, _) = bind(&mut z, s.code(vega, CodeKind::Bind), "Vega");
    assert!(
        matches!(out.first(), Some(Frame::Bound { .. })),
        "after the hour: {out:?}"
    );
}

#[test]
fn an_expired_code_is_not_counted_as_a_guess() {
    let s = site("bind-expired");
    let nova = s.member("Nova", "nova@example.org");
    let vega = s.member("Vega", "vega@example.org");
    let (mut z, _, _) = s.linked(nova, None);
    for _ in 0..site_link::BIND_TRIES_PER_CONNECTION + 1 {
        let code = s.code(vega, CodeKind::Bind);
        s.clock.advance(site_link::CODE_SECONDS);
        let (out, closed) = z.say_raw(
            &Frame::Bind {
                reference: "r".into(),
                code,
                name: "Vega".into(),
            }
            .to_text(),
        );
        assert_eq!(error_code(&out), Some("expired_code"));
        assert!(!closed, "expired codes do not count toward the limits");
    }
}

#[test]
fn a_bind_with_a_name_over_the_spec_limit_closes_the_connection() {
    let s = site("bind-long");
    let nova = s.member("Nova", "nova@example.org");
    let vega = s.member("Vega", "vega@example.org");
    let (mut z, _, _) = s.linked(nova, None);
    let frame = |name: &str| {
        format!(
            r#"{{"type":"bind","ref":"r","code":"{}","name":"{name}"}}"#,
            s.code(vega, CodeKind::Bind)
        )
    };
    // The longest name binds (so the frame below is right in every other way)...
    let (out, closed) = z.say_raw(&frame(&"V".repeat(proto::NAME_MAX)));
    assert!(
        matches!(out.first(), Some(Frame::Bound { .. })) && !closed,
        "{out:?}"
    );
    // ...and one character more closes the connection, binding nothing.
    let (out, closed) = z.say_raw(&frame(&"W".repeat(proto::NAME_MAX + 1)));
    assert!(out.is_empty() && closed, "{out:?}");
    assert_eq!(s.link.zones(vega).expect("zones")[0].bindings.len(), 1);
}

// --- arenas (zone-link 0.3.0) -------------------------------------------------------------------

fn arena_event(seq: u64, arena: &str, kind: &str, owner: &str, reason: Option<&str>) -> Frame {
    let Value::Object(event) = json!({
        "seq": seq, "at": T0 + seq as i64, "arena": arena, "kind": kind, "owner": owner,
        "by": if kind == "requested" { json!(owner) } else { json!("rhea") },
        "reason": reason,
    }) else {
        unreachable!()
    };
    Frame::ArenaEvent {
        event,
        record: None,
    }
}

#[test]
fn arena_events_are_kept_and_say_which_arenas_are_active() {
    let s = site("arena-events");
    let nova = s.member("Nova", "nova@example.org");
    let (mut z, zone_id, _) = s.linked(nova, Some("Nova"));
    for f in [
        arena_event(1, "duel-pit", "requested", "nova", None),
        arena_event(2, "duel-pit", "approved", "nova", None),
        arena_event(3, "duel-pit", "created", "nova", None),
        arena_event(4, "racing", "requested", "orion", None),
        arena_event(
            5,
            "racing",
            "declined",
            "orion",
            Some("Too close to an existing arena."),
        ),
        arena_event(6, "flagwar", "requested", "lyra", None),
        arena_event(7, "flagwar", "approved", "lyra", None),
        arena_event(8, "flagwar", "created", "lyra", None),
        arena_event(9, "flagwar", "suspended", "lyra", Some("Offensive map.")),
        arena_event(10, "duel-pit", "transferred", "orion", None),
        // A repeat of an event the site has changes nothing.
        arena_event(3, "duel-pit", "created", "nova", None),
    ] {
        let (out, closed) = z.say_raw(&f.to_text());
        assert!(!closed && out.is_empty(), "{out:?}");
    }
    let list = s
        .link
        .public_arenas(&zone_id)
        .expect("list")
        .expect("linked");
    assert_eq!(list.len(), 1, "{list:?}");
    assert_eq!(
        (
            list[0].name.as_str(),
            list[0].owner.as_str(),
            list[0].created
        ),
        ("duel-pit", "orion", Some(T0 + 3)),
        "the transfer moved it, the suspended and declined ones are not listed"
    );
    let log = s
        .link
        .public_arena_log(&zone_id, None, 0)
        .expect("log")
        .expect("linked");
    assert_eq!(
        log.iter().map(|e| e.seq).collect::<Vec<_>>(),
        (1..=10).collect::<Vec<_>>()
    );
    assert_eq!(
        log[4].reason.as_deref(),
        Some("Too close to an existing arena.")
    );
    let later = s
        .link
        .public_arena_log(&zone_id, Some("flagwar"), 6)
        .expect("log")
        .expect("linked");
    assert_eq!(
        later.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![7, 8, 9]
    );
    assert!(
        s.link
            .public_arenas("no-such-zone")
            .expect("list")
            .is_none()
    );

    // An answer's records give the pitch, which events do not carry.
    let answer = json!({"arena": {"name": "duel-pit", "owner": "Orion", "state": "active",
        "template": "default", "pitch": "One on one, warbirds only.", "reason": null}});
    s.link
        .note_arena_records(&zone_id, answer.as_object().expect("object"));
    let list = s
        .link
        .public_arenas(&zone_id)
        .expect("list")
        .expect("linked");
    assert_eq!(list[0].pitch.as_deref(), Some("One on one, warbirds only."));
}

#[test]
fn a_malformed_arena_event_closes_the_connection() {
    let s = site("arena-malformed");
    let nova = s.member("Nova", "nova@example.org");
    let (mut z, zone_id, _) = s.linked(nova, Some("Nova"));
    let (_, closed) = z.say_raw(&arena_event(1, "duel-pit", "created", "Nova", None).to_text());
    assert!(closed, "an owner in upper case is malformed");
    let log = s
        .link
        .public_arena_log(&zone_id, None, 0)
        .expect("log")
        .expect("linked");
    assert!(log.is_empty());
}

#[test]
fn arena_events_are_kept_up_to_a_bound_per_zone_and_go_with_the_zone() {
    let s = site("arena-prune");
    let nova = s.member("Nova", "nova@example.org");
    let (mut z, zone_id, _) = s.linked(nova, Some("Nova"));
    let n = site_link::ARENA_EVENTS_KEPT as u64 + 5;
    for seq in 1..=n {
        let kind = if seq % 2 == 1 { "suspended" } else { "revived" };
        assert!(
            z.session
                .on_text(&arena_event(seq, "duel-pit", kind, "nova", Some("x")).to_text())
        );
    }
    let mut seqs = Vec::new();
    let mut after = 0;
    loop {
        let page = s
            .link
            .public_arena_log(&zone_id, None, after)
            .expect("log")
            .expect("linked");
        assert!(page.len() <= site_link::ARENA_LOG_PAGE as usize);
        let Some(last) = page.last() else { break };
        after = last.seq;
        seqs.extend(page.iter().map(|e| e.seq));
    }
    assert_eq!(seqs.len() as i64, site_link::ARENA_EVENTS_KEPT);
    assert_eq!(
        (seqs[0], *seqs.last().expect("last")),
        (6, n),
        "the oldest went"
    );
    // The last event (an odd seq) suspended it.
    assert!(
        s.link
            .public_arenas(&zone_id)
            .expect("list")
            .expect("linked")
            .is_empty()
    );

    let (_, closed) = z.say_raw(&Frame::Unlink.to_text());
    assert!(closed);
    assert!(
        s.link
            .public_arena_log(&zone_id, None, 0)
            .expect("log")
            .is_none()
    );
    let left: i64 = rusqlite::Connection::open(&s.path)
        .expect("db")
        .query_row("SELECT count(*) FROM link_arena_events", [], |r| r.get(0))
        .expect("count");
    assert_eq!(left, 0, "the zone's events went with it");
}

#[test]
fn a_request_after_a_decline_keeps_the_new_pitch_whatever_the_order() {
    let s = site("arena-rerequest");
    let nova = s.member("Nova", "nova@example.org");
    let (mut z, zone_id, _) = s.linked(nova, Some("Nova"));
    let pitch = |p: &str, state: &str| {
        json!({"arena": {"name": "duel-pit", "owner": "nova", "state": state,
            "template": "default", "pitch": p, "reason": null}})
    };
    // The first request, answered and then its event, as a zone sends them; then a decline.
    s.link.note_arena_records(
        &zone_id,
        pitch("First idea.", "requested").as_object().expect("o"),
    );
    for f in [
        arena_event(1, "duel-pit", "requested", "nova", None),
        arena_event(2, "duel-pit", "declined", "nova", Some("Too vague.")),
    ] {
        assert!(z.session.on_text(&f.to_text()));
    }
    // The second request: the answer comes first, then its event.
    s.link.note_arena_records(
        &zone_id,
        pitch("Duels, warbirds only.", "requested")
            .as_object()
            .expect("o"),
    );
    for f in [
        arena_event(3, "duel-pit", "requested", "nova", None),
        arena_event(4, "duel-pit", "approved", "nova", None),
        arena_event(5, "duel-pit", "created", "nova", None),
    ] {
        assert!(z.session.on_text(&f.to_text()));
    }
    let list = s
        .link
        .public_arenas(&zone_id)
        .expect("list")
        .expect("linked");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].pitch.as_deref(), Some("Duels, warbirds only."));
    assert_eq!(list[0].created, Some(T0 + 5));
}

#[test]
fn an_event_that_reuses_a_seq_is_not_kept() {
    let s = site("arena-reset");
    let nova = s.member("Nova", "nova@example.org");
    let (mut z, zone_id, _) = s.linked(nova, Some("Nova"));
    assert!(
        z.session
            .on_text(&arena_event(1, "duel-pit", "requested", "nova", None).to_text())
    );
    // The zone's log started again: seq 1 is another event now.
    assert!(
        z.session
            .on_text(&arena_event(1, "racing", "requested", "orion", None).to_text())
    );
    let log = s
        .link
        .public_arena_log(&zone_id, None, 0)
        .expect("log")
        .expect("linked");
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].arena, "duel-pit");
}

#[test]
fn a_zone_that_dials_again_is_asked_for_the_events_after_the_last_one_kept_and_for_changes() {
    let s = site("arena-catch-up");
    let nova = s.member("Nova", "nova@example.org");
    let (mut z, zone_id, secret) = s.linked(nova, Some("Nova"));
    assert_eq!(s.link.last_arena_seq(&zone_id), 0);
    assert!(!s.link.sends_records(&zone_id));
    for f in [
        arena_event(1, "duel-pit", "requested", "nova", None),
        arena_event(7, "duel-pit", "approved", "nova", None),
        arena_event(4, "racing", "requested", "orion", None),
    ] {
        let (out, closed) = z.say_raw(&f.to_text());
        assert!(!closed && out.is_empty(), "{out:?}");
    }
    assert_eq!(
        s.link.last_arena_seq(&zone_id),
        7,
        "the highest, not the last sent"
    );
    drop(z);

    let mut z = s.zone();
    let (out, closed) = z.prove(&zone_id, &secret);
    assert!(!closed);
    assert_eq!(
        out,
        vec![Frame::Ready {
            zone_id: zone_id.clone(),
            arena_after: Some(7),
            arena_changes: Some(true),
        }]
    );

    // A frame with the arena's record: the connection sends them, and the record is the
    // arena as it is now, pitch and all.
    let Frame::ArenaEvent { event, .. } = arena_event(8, "duel-pit", "created", "nova", None)
    else {
        unreachable!()
    };
    let Value::Object(record) = json!({"name": "duel-pit", "owner": "nova", "state": "active",
        "template": "default", "pitch": "One on one.", "reason": null})
    else {
        unreachable!()
    };
    let f = Frame::ArenaEvent {
        event,
        record: Some(record),
    };
    let (out, closed) = z.say_raw(&f.to_text());
    assert!(!closed && out.is_empty(), "{out:?}");
    assert!(s.link.sends_records(&zone_id));
    let list = s
        .link
        .public_arenas(&zone_id)
        .expect("list")
        .expect("linked");
    assert_eq!(list[0].pitch.as_deref(), Some("One on one."), "{list:?}");
    assert_eq!(s.link.last_arena_seq(&zone_id), 8);

    // An answer's record is then not used: the zone's frames already say it.
    let Value::Object(answer) = json!({"arena": {"name": "duel-pit", "owner": "nova",
        "state": "active", "template": "default", "pitch": "Older.", "reason": null}})
    else {
        unreachable!()
    };
    s.link.note_arena_records(&zone_id, &answer);
    let list = s
        .link
        .public_arenas(&zone_id)
        .expect("list")
        .expect("linked");
    assert_eq!(list[0].pitch.as_deref(), Some("One on one."));
}

/// A hello that offers the arena ops, `arena_log` among them.
fn arena_hello(zone_id: Option<&str>, claim: Option<(&str, Option<&str>)>) -> Frame {
    let Frame::Hello {
        protocol,
        software,
        zone_id,
        claim,
        ..
    } = hello(zone_id, claim)
    else {
        unreachable!()
    };
    Frame::Hello {
        protocol,
        software,
        ops: site_link::ARENA_OPS.iter().map(|s| s.to_string()).collect(),
        scopes: vec!["read".into(), "arenas".into()],
        zone_id,
        claim,
    }
}

/// The next request the site sends, once its tasks have run.
async fn next_req(z: &mut Zone) -> (String, String, Map<String, Value>) {
    for _ in 0..200 {
        tokio::task::yield_now().await;
        let (frames, _) = z.drain();
        if let Some(Frame::Req { id, op, args, .. }) = frames.into_iter().next() {
            return (id, op, args);
        }
    }
    panic!("no request came")
}

fn events(range: std::ops::RangeInclusive<u64>, changed: &[u64]) -> Value {
    let list: Vec<Value> = range
        .map(|seq| {
            if changed.contains(&seq) {
                json!({"seq": seq, "at": T0 + seq as i64, "arena": "duel-pit", "kind": "changed",
                       "owner": "nova", "by": "nova", "reason": null,
                       "change": {"what": "file_removed", "name": "walls.lvz"}})
            } else {
                let Frame::ArenaEvent { event, .. } = arena_event(
                    seq,
                    "duel-pit",
                    if seq == 1 { "requested" } else { "approved" },
                    "nova",
                    None,
                ) else {
                    unreachable!()
                };
                Value::Object(event)
            }
        })
        .collect();
    json!({ "events": list })
}

fn answer(z: &mut Zone, id: String, ok: Value) {
    let f = Frame::Res {
        id,
        ok: ok.as_object().cloned(),
        error: None,
    };
    let (out, closed) = z.say_raw(&f.to_text());
    assert!(!closed, "{out:?}");
}

async fn settle(s: &Site, zone_id: &str) {
    for _ in 0..200 {
        if !s.link.filling(zone_id) {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("the log is still being read");
}

#[tokio::test]
async fn the_log_is_read_after_a_welcome_and_at_each_gap_changes_and_all() {
    let s = site("arena-fill");
    let nova = s.member("Nova", "nova@example.org");
    let mut z = s.zone();
    let code = s.code(nova, CodeKind::Claim);
    let out = z.say(&arena_hello(None, Some((&code, Some("Nova")))));
    let Some(Frame::Welcome { zone_id, .. }) = out.first().cloned() else {
        panic!("welcome: {out:?}");
    };
    // The welcome connection is sent no changes, so the site reads the log.
    let (id, op, args) = next_req(&mut z).await;
    assert_eq!(op, "arena_log");
    assert_eq!(
        Value::Object(args),
        json!({"after": 0, "with_changes": true})
    );
    answer(&mut z, id, events(1..=3, &[2]));
    settle(&s, &zone_id).await;
    let log = s
        .link
        .public_arena_log(&zone_id, None, 0)
        .expect("log")
        .expect("linked");
    assert_eq!(log.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2, 3]);
    assert_eq!(
        log[1].change,
        Some(json!({"what": "file_removed", "name": "walls.lvz"}))
    );

    // A live event after a gap (changes it was not sent): the site reads what it missed.
    let Frame::ArenaEvent { event, .. } = arena_event(6, "duel-pit", "approved", "nova", None)
    else {
        unreachable!()
    };
    let (out, closed) = z.say_raw(
        &Frame::ArenaEvent {
            event,
            record: None,
        }
        .to_text(),
    );
    assert!(!closed && out.is_empty(), "{out:?}");
    let (id, _, args) = next_req(&mut z).await;
    assert_eq!(
        Value::Object(args),
        json!({"after": 3, "with_changes": true})
    );
    answer(&mut z, id, events(4..=5, &[4, 5]));
    settle(&s, &zone_id).await;
    let log = s
        .link
        .public_arena_log(&zone_id, None, 0)
        .expect("log")
        .expect("linked");
    assert_eq!(
        log.iter().map(|e| e.seq).collect::<Vec<_>>(),
        (1..=6).collect::<Vec<_>>()
    );

    // No gap, no read.
    let Frame::ArenaEvent { event, .. } = arena_event(7, "duel-pit", "approved", "nova", None)
    else {
        unreachable!()
    };
    z.say_raw(
        &Frame::ArenaEvent {
            event,
            record: None,
        }
        .to_text(),
    );
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert!(z.drain().0.is_empty(), "nothing asked");
}

#[tokio::test]
async fn a_catch_up_that_sends_all_it_may_is_read_on_until_level() {
    let s = site("arena-catch-up-max");
    let nova = s.member("Nova", "nova@example.org");
    let mut z = s.zone();
    let code = s.code(nova, CodeKind::Claim);
    let out = z.say(&arena_hello(None, Some((&code, Some("Nova")))));
    let Some(Frame::Welcome {
        zone_id, secret, ..
    }) = out.first().cloned()
    else {
        panic!("welcome: {out:?}");
    };
    // A zone before 0.4.0 refuses with_changes: the site asks again without it.
    let (id, _, _) = next_req(&mut z).await;
    let f = Frame::Res {
        id,
        ok: None,
        error: Some(ErrorObj::new(
            "bad_request",
            "Unknown argument with_changes.",
        )),
    };
    z.say_raw(&f.to_text());
    let (id, _, args) = next_req(&mut z).await;
    assert_eq!(Value::Object(args), json!({"after": 0}));
    answer(&mut z, id, json!({"events": []}));
    settle(&s, &zone_id).await;
    drop(z);

    let secret = proto::unhex32(&secret).expect("secret");
    let mut z = s.zone();
    let out = z.say(&arena_hello(Some(&zone_id), None));
    let Some(Frame::Challenge { nonce }) = out.first().cloned() else {
        panic!("challenge: {out:?}");
    };
    let out = z.say(&Frame::Auth {
        proof: proto::auth_proof(&secret, &zone_id, &nonce),
    });
    assert!(
        matches!(
            out.first(),
            Some(Frame::Ready {
                arena_after: Some(0),
                ..
            })
        ),
        "{out:?}"
    );
    let max = site_link::CATCH_UP_MAX as u64;
    for seq in 1..=max {
        let Frame::ArenaEvent { event, .. } =
            arena_event(seq, "duel-pit", "approved", "nova", None)
        else {
            unreachable!()
        };
        let (out, closed) = z.say_raw(
            &Frame::ArenaEvent {
                event,
                record: None,
            }
            .to_text(),
        );
        assert!(!closed && out.is_empty(), "{seq}: {out:?}");
        if seq == max - 1 {
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
            assert!(z.drain().0.is_empty(), "nothing asked before the last");
        }
    }
    let (id, op, args) = next_req(&mut z).await;
    assert_eq!(op, "arena_log");
    assert_eq!(
        Value::Object(args),
        json!({"after": max, "with_changes": true})
    );
    // A full page: it reads on.
    answer(&mut z, id, events(max + 1..=max + 200, &[]));
    let (id, _, args) = next_req(&mut z).await;
    assert_eq!(
        Value::Object(args),
        json!({"after": max + 200, "with_changes": true})
    );
    answer(&mut z, id, events(max + 201..=max + 210, &[]));
    settle(&s, &zone_id).await;
    assert_eq!(s.link.last_arena_seq(&zone_id), max + 210);
}

fn directory(
    s: &Site,
    zone: Option<&str>,
    q: Option<&str>,
    after: Option<&str>,
    limit: usize,
) -> (Vec<String>, Option<String>) {
    let dq = site_link::DirectoryQuery {
        zone: zone.map(str::to_owned),
        q: q.map(str::to_owned),
        name: None,
        after: after.map(|a| site_link::DirectoryCursor::parse(a).expect("cursor")),
        limit,
        viewer: None,
        owner: None,
    };
    let (list, next) = s.link.directory(&dq).expect("directory");
    (
        list.into_iter()
            .map(|e| format!("{}/{}", e.zone.id, e.arena))
            .collect(),
        next,
    )
}

/// Two zones: zone 1 has duel-pit (active, at T0+3), racing (only requested), flagwar
/// (suspended) and ctf (active, at T0+12); zone 2 has maze (active, at T0+8).
fn directory_site(tag: &str) -> (Site, Zone, String, Zone, String) {
    let s = site(tag);
    // Every event is in the site's past: a later one would count as now.
    s.clock.advance(100);
    let nova = s.member("Nova", "nova@example.org");
    let (mut z1, zone1, _) = s.linked(nova, Some("Nova"));
    let (mut z2, zone2, _) = s.linked(nova, Some("Nova"));
    for f in [
        arena_event(1, "duel-pit", "requested", "nova", None),
        arena_event(2, "duel-pit", "approved", "nova", None),
        arena_event(3, "duel-pit", "created", "nova", None),
        arena_event(4, "racing", "requested", "orion", None),
        arena_event(5, "flagwar", "requested", "lyra", None),
        arena_event(6, "flagwar", "created", "lyra", None),
        arena_event(7, "flagwar", "suspended", "lyra", Some("Offensive map.")),
        arena_event(10, "ctf", "requested", "vega", None),
        arena_event(12, "ctf", "created", "vega", None),
    ] {
        assert!(z1.session.on_text(&f.to_text()));
    }
    for f in [
        arena_event(7, "maze", "requested", "rhea", None),
        arena_event(8, "maze", "created", "rhea", None),
    ] {
        assert!(z2.session.on_text(&f.to_text()));
    }
    (s, z1, zone1, z2, zone2)
}

#[test]
fn the_directory_lists_only_active_owned_arenas_most_recently_changed_first() {
    let (s, _z1, zone1, _z2, zone2) = directory_site("directory");
    let (all, next) = directory(&s, None, None, None, 50);
    assert_eq!(
        all,
        vec![
            format!("{zone1}/ctf"),
            format!("{zone2}/maze"),
            format!("{zone1}/duel-pit")
        ],
        "requested and suspended arenas are not listed"
    );
    assert_eq!(next, None);
    assert_eq!(
        directory(&s, Some(&zone2), None, None, 50).0,
        vec![format!("{zone2}/maze")]
    );
    assert!(
        directory(&s, Some("no-such-zone"), None, None, 50)
            .0
            .is_empty()
    );
    let (list, _) = s
        .link
        .directory(&site_link::DirectoryQuery {
            limit: 50,
            ..Default::default()
        })
        .expect("dir");
    let duel = list
        .iter()
        .find(|e| e.arena == "duel-pit")
        .expect("duel-pit");
    assert_eq!(
        (duel.owner.as_str(), duel.created_at, duel.changed_at),
        ("nova", Some(T0 + 3), T0 + 3)
    );
    assert_eq!(
        (duel.zone.name.clone(), duel.players, duel.join.clone()),
        (None, None, None),
        "unknown until a zone says"
    );
}

#[test]
fn the_directory_searches_names_and_pitches_without_regard_to_case() {
    let (s, _z1, zone1, _z2, zone2) = directory_site("directory-search");
    // A pitch, as a relayed answer's record gives it.
    s.link.note_arena_records(
        &zone2,
        json!({"arena": {"name": "maze", "owner": "rhea", "state": "active",
        "template": "default", "pitch": "A Twisty LABYRINTH.", "reason": null}})
        .as_object()
        .expect("ok"),
    );
    assert_eq!(
        directory(&s, None, Some("labyrinth"), None, 50).0,
        vec![format!("{zone2}/maze")]
    );
    assert_eq!(
        directory(&s, None, Some("DUEL"), None, 50).0,
        vec![format!("{zone1}/duel-pit")]
    );
    assert_eq!(
        directory(&s, None, Some("t"), None, 50).0.len(),
        3,
        "ctf, maze's pitch, duel-pit"
    );
    assert!(
        directory(&s, None, Some("flagwar"), None, 50).0.is_empty(),
        "suspended: never found"
    );
    assert!(
        directory(&s, None, Some("%"), None, 50).0.is_empty(),
        "no pattern characters"
    );
}

/// A `changed` event for an arena's privacy (zone-link 0.16.0), as `set_arena_privacy` logs it.
fn privacy_event(seq: u64, arena: &str, owner: &str, privacy: &str) -> Frame {
    let Value::Object(event) = json!({
        "seq": seq, "at": T0 + seq as i64, "arena": arena, "kind": "changed", "owner": owner,
        "by": owner, "reason": null,
        "change": {"what": "privacy", "privacy": privacy, "invited": 0},
    }) else {
        unreachable!()
    };
    Frame::ArenaEvent {
        event,
        record: None,
    }
}

fn exact(s: &Site, name: &str) -> Vec<String> {
    let (list, _) = s
        .link
        .directory(&site_link::DirectoryQuery {
            name: Some(name.to_owned()),
            limit: 50,
            ..Default::default()
        })
        .expect("dir");
    list.into_iter().map(|e| e.arena).collect()
}

fn public_names(s: &Site, zone_id: &str) -> Vec<String> {
    s.link
        .public_arenas(zone_id)
        .expect("list")
        .expect("linked")
        .into_iter()
        .map(|a| a.name)
        .collect()
}

#[test]
fn hidden_and_invite_only_arenas_are_left_out_of_the_public_lists() {
    let (s, mut z1, zone1, mut z2, zone2) = directory_site("directory-privacy");
    for f in [
        privacy_event(13, "ctf", "vega", "hidden"),
        privacy_event(14, "duel-pit", "nova", "open"),
    ] {
        assert!(z1.session.on_text(&f.to_text()));
    }
    assert!(
        z2.session
            .on_text(&privacy_event(9, "maze", "rhea", "invite").to_text())
    );
    assert_eq!(
        directory(&s, None, None, None, 50).0,
        vec![format!("{zone1}/duel-pit")],
        "a hidden and an invite-only arena are not listed; an open one is"
    );
    assert!(directory(&s, None, Some("ctf"), None, 50).0.is_empty());
    assert_eq!(public_names(&s, &zone1), vec!["duel-pit"]);
    assert!(public_names(&s, &zone2).is_empty());
    // Anyone who knows a hidden arena's name may enter it: a lookup by its exact name finds it.
    // An invite-only arena is not found even so.
    assert_eq!(exact(&s, "CTF"), vec!["ctf"]);
    assert!(exact(&s, "maze").is_empty());

    // A transfer keeps the privacy; set open again, it is listed again.
    assert!(
        z1.session
            .on_text(&arena_event(15, "ctf", "transferred", "orion", None).to_text())
    );
    assert!(public_names(&s, &zone1).iter().all(|n| n != "ctf"));
    assert!(
        z1.session
            .on_text(&privacy_event(16, "ctf", "orion", "open").to_text())
    );
    assert_eq!(public_names(&s, &zone1), vec!["ctf", "duel-pit"]);

    // A new request for a declined name is a new record, which starts open.
    for f in [
        privacy_event(10, "maze", "rhea", "hidden"),
        arena_event(11, "maze", "suspended", "rhea", Some("x")),
        arena_event(12, "maze", "revived", "rhea", None),
    ] {
        assert!(z2.session.on_text(&f.to_text()));
    }
    assert!(public_names(&s, &zone2).is_empty(), "revived: still hidden");
    for f in [
        arena_event(20, "duel", "requested", "lyra", None),
        privacy_event(21, "duel", "lyra", "hidden"),
        arena_event(22, "duel", "declined", "lyra", Some("No.")),
        arena_event(23, "duel", "requested", "lyra", None),
        arena_event(24, "duel", "approved", "lyra", None),
        arena_event(25, "duel", "created", "lyra", None),
    ] {
        assert!(z2.session.on_text(&f.to_text()));
    }
    assert_eq!(public_names(&s, &zone2), vec!["duel"]);
}

fn seen_by(s: &Site, viewer: i64) -> Vec<String> {
    let (list, _) = s
        .link
        .directory(&site_link::DirectoryQuery {
            limit: 50,
            viewer: Some(viewer),
            ..Default::default()
        })
        .expect("dir");
    list.into_iter().map(|e| e.arena).collect()
}

#[test]
fn a_signed_in_viewer_sees_its_own_hidden_and_invite_only_arenas_in_the_directory() {
    let (s, mut z1, _zone1, mut z2, _zone2) = directory_site("directory-own");
    // Nova (bound as "nova" in zone 1) owns duel-pit; ctf is vega's, with nova as co-moderator.
    let Value::Object(comod) = json!({
        "seq": 13, "at": T0 + 13, "arena": "ctf", "kind": "changed", "owner": "vega",
        "by": "vega", "reason": null, "change": {"what": "comods", "added": "nova"},
    }) else {
        unreachable!()
    };
    for f in [
        Frame::ArenaEvent {
            event: comod,
            record: None,
        },
        privacy_event(14, "duel-pit", "nova", "invite"),
        privacy_event(15, "ctf", "vega", "hidden"),
    ] {
        assert!(z1.session.on_text(&f.to_text()));
    }
    // maze is rhea's, in zone 2, where nova is bound too but neither owns nor helps with it.
    assert!(
        z2.session
            .on_text(&privacy_event(9, "maze", "rhea", "hidden").to_text())
    );
    let nova = s
        .accounts
        .account_id_for_login("Nova")
        .expect("lookup")
        .expect("nova");
    let lyra = s.member("Lyra", "lyra@example.org");
    assert!(
        directory(&s, None, None, None, 50).0.is_empty(),
        "everyone: none"
    );
    let mut own = seen_by(&s, nova);
    own.sort();
    assert_eq!(
        own,
        vec!["ctf", "duel-pit"],
        "its own, as owner and co-moderator; not maze, though bound in its zone"
    );
    assert!(seen_by(&s, lyra).is_empty(), "not another account's");
}

#[test]
fn an_event_caught_up_late_does_not_undo_a_newer_privacy() {
    let (s, mut z1, zone1, _z2, _zone2) = directory_site("directory-late");
    // ctf is hidden at 20; an older change (open, at 18) comes after.
    for f in [
        privacy_event(20, "ctf", "vega", "hidden"),
        privacy_event(18, "ctf", "vega", "open"),
    ] {
        assert!(z1.session.on_text(&f.to_text()));
    }
    assert!(
        public_names(&s, &zone1).iter().all(|n| n != "ctf"),
        "still hidden"
    );
    // duel-pit is requested anew at 31 (a new record, open); an older hidden at 30 comes after.
    for f in [
        arena_event(31, "duel-pit", "requested", "nova", None),
        arena_event(32, "duel-pit", "approved", "nova", None),
        privacy_event(30, "duel-pit", "nova", "hidden"),
    ] {
        assert!(z1.session.on_text(&f.to_text()));
    }
    assert!(
        public_names(&s, &zone1).iter().any(|n| n == "duel-pit"),
        "still open"
    );
}

#[test]
fn the_directory_finds_one_arena_by_its_exact_name() {
    let (s, _z1, zone1, _z2, zone2) = directory_site("directory-name");
    // maze's pitch holds "duel", and "pit" is part of duel-pit's name: neither is the name
    s.link.note_arena_records(
        &zone2,
        json!({"arena": {"name": "maze", "owner": "rhea", "state": "active",
        "template": "default", "pitch": "Not a duel-pit.", "reason": null}})
        .as_object()
        .expect("ok"),
    );
    let named = |zone: Option<&str>, name: &str, q: Option<&str>| {
        let (list, next) = s
            .link
            .directory(&site_link::DirectoryQuery {
                zone: zone.map(str::to_owned),
                q: q.map(str::to_owned),
                name: Some(name.to_owned()),
                limit: 50,
                ..Default::default()
            })
            .expect("dir");
        assert_eq!(next, None);
        list.into_iter()
            .map(|e| format!("{}/{}", e.zone.id, e.arena))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        named(None, "duel-pit", None),
        vec![format!("{zone1}/duel-pit")]
    );
    assert_eq!(
        named(None, "Duel-PIT", None),
        vec![format!("{zone1}/duel-pit")],
        "any case"
    );
    assert!(
        named(None, "pit", None).is_empty(),
        "part of a name is not the name"
    );
    assert!(
        named(None, "duel", None).is_empty(),
        "nor a word of another arena's pitch"
    );
    assert_eq!(
        named(Some(&zone1), "duel-pit", None),
        vec![format!("{zone1}/duel-pit")]
    );
    assert!(
        named(Some(&zone2), "duel-pit", None).is_empty(),
        "with zone: that zone's only"
    );
    assert_eq!(
        named(None, "maze", Some("labyrinth")),
        Vec::<String>::new(),
        "and with q, both must hold"
    );
    assert!(
        named(None, "flagwar", None).is_empty(),
        "suspended: never found"
    );
}

#[test]
fn the_directory_pages_by_cursor_with_no_entry_twice_or_missed() {
    let (s, _z1, zone1, _z2, zone2) = directory_site("directory-pages");
    let (p1, next) = directory(&s, None, None, None, 2);
    assert_eq!(p1, vec![format!("{zone1}/ctf"), format!("{zone2}/maze")]);
    let next = next.expect("more");
    assert_eq!(next, format!("{}:{zone2}:maze", T0 + 8));
    let (p2, end) = directory(&s, None, None, Some(&next), 2);
    assert_eq!(p2, vec![format!("{zone1}/duel-pit")]);
    assert_eq!(end, None);
    let (_, next) = directory(&s, None, None, None, 1);
    assert!(next.is_some());
    for bad in ["", "x:z:a", "12:z", "12:bad zone:a", "-1:z:a", "12:z:a:b c"] {
        assert!(site_link::DirectoryCursor::parse(bad).is_none(), "{bad}");
    }
}

#[test]
fn zone_names_and_player_counts_come_from_relayed_answers_and_go_stale() {
    let (s, _z1, zone1, _z2, _zone2) = directory_site("directory-cache");
    let info = json!({"name": "  Nova's Zone  ", "players": 9, "scopes": []});
    s.link
        .note_zone_answer(&zone1, "zone_info", info.as_object().expect("ok"));
    let arenas = json!({"arenas": [
        {"name": "duel-pit", "live": true, "players": 3, "may_edit": false, "map": null},
        {"name": "public", "live": true, "players": 20, "may_edit": false, "map": null},
        {"name": "ctf", "live": true, "players": "lots", "may_edit": false, "map": null}
    ]});
    s.link
        .note_zone_answer(&zone1, "list_arenas", arenas.as_object().expect("ok"));
    let get = |name: &str| {
        let (list, _) = s
            .link
            .directory(&site_link::DirectoryQuery {
                limit: 50,
                ..Default::default()
            })
            .expect("dir");
        list.into_iter().find(|e| e.arena == name).expect(name)
    };
    let duel = get("duel-pit");
    assert_eq!(duel.zone.name.as_deref(), Some("Nova's Zone"));
    assert_eq!(duel.players, Some(3));
    assert_eq!(get("ctf").players, None, "a malformed count is left out");
    s.clock.advance(site_link::PLAYERS_FRESH + 1);
    assert_eq!(get("duel-pit").players, None, "an old count is not shown");
    // A name that breaks the rules takes the old one away rather than show it.
    let bad = json!({"name": "x\u{7}y"});
    s.link
        .note_zone_answer(&zone1, "zone_info", bad.as_object().expect("ok"));
    assert_eq!(get("duel-pit").zone.name, None);
    // Other ops say nothing of the zone.
    s.link
        .note_zone_answer(&zone1, "get_settings", info.as_object().expect("ok"));
    assert_eq!(get("duel-pit").zone.name, None);
}

#[test]
fn an_arena_event_from_the_future_does_not_pin_its_arena_to_the_top() {
    let (s, mut z1, zone1, _z2, zone2) = directory_site("directory-future");
    let now = T0 + 100;
    // A zone whose events say they come a year from now.
    for f in [
        arena_event(20, "pinned", "requested", "orion", None),
        arena_event(21, "pinned", "created", "orion", None),
    ] {
        let Frame::ArenaEvent { mut event, record } = f else {
            unreachable!()
        };
        event.insert("at".into(), json!(T0 + 31_536_000));
        assert!(
            z1.session
                .on_text(&Frame::ArenaEvent { event, record }.to_text())
        );
    }
    s.clock.advance(5);
    // A later real change still comes first.
    let Frame::ArenaEvent { mut event, record } =
        arena_event(9, "maze", "transferred", "lyra", None)
    else {
        unreachable!()
    };
    event.insert("at".into(), json!(now + 5));
    let mut z2 = _z2;
    assert!(
        z2.session
            .on_text(&Frame::ArenaEvent { event, record }.to_text())
    );
    let (list, _) = s
        .link
        .directory(&site_link::DirectoryQuery {
            limit: 50,
            ..Default::default()
        })
        .expect("dir");
    let order: Vec<String> = list
        .iter()
        .map(|e| format!("{}/{}", e.zone.id, e.arena))
        .collect();
    assert_eq!(
        &order[..2],
        [format!("{zone2}/maze"), format!("{zone1}/pinned")]
    );
    let pinned = list.iter().find(|e| e.arena == "pinned").expect("pinned");
    assert_eq!(
        pinned.changed_at, now,
        "the site's time, not the zone's future"
    );
    // The public log keeps the zone's own times.
    let log = s
        .link
        .public_arena_log(&zone1, Some("pinned"), 0)
        .expect("log")
        .expect("linked");
    assert_eq!(log[0].at, (T0 + 31_536_000) as u64);
}

#[test]
fn invisible_and_bidi_characters_never_reach_the_public_name_or_pitch() {
    assert!(site_link::proto::is_shown("Vega Station ✈ ünïcode"));
    for c in [
        '\u{202E}',
        '\u{2066}',
        '\u{2069}',
        '\u{200B}',
        '\u{200D}',
        '\u{FEFF}',
        '\u{AD}',
        '\u{E0041}',
    ] {
        assert!(site_link::proto::is_format(c), "{:04X}", u32::from(c));
        assert!(
            !site_link::proto::is_shown(&format!("a{c}b")),
            "{:04X}",
            u32::from(c)
        );
    }
    assert!(!site_link::proto::is_shown("a\u{7}b"));

    let (s, mut z1, zone1, _z2, zone2) = directory_site("directory-format");
    let get = |name: &str| {
        let (list, _) = s
            .link
            .directory(&site_link::DirectoryQuery {
                limit: 50,
                ..Default::default()
            })
            .expect("dir");
        list.into_iter().find(|e| e.arena == name).expect(name)
    };
    // A zone name with a right-to-left override is not kept.
    let info = json!({"name": "Vega Station"});
    s.link
        .note_zone_answer(&zone1, "zone_info", info.as_object().expect("ok"));
    assert_eq!(get("duel-pit").zone.name.as_deref(), Some("Vega Station"));
    let info = json!({"name": "Vega \u{202E}noitatS"});
    s.link
        .note_zone_answer(&zone1, "zone_info", info.as_object().expect("ok"));
    assert_eq!(get("duel-pit").zone.name, None);

    // A relayed record's pitch with a zero-width space: the arena stays listed, the pitch is not.
    s.link.note_arena_records(
        &zone2,
        json!({"arena": {"name": "maze", "owner": "rhea", "state": "active",
        "template": "default", "pitch": "A\u{200B}maze.", "reason": null}})
        .as_object()
        .expect("ok"),
    );
    let maze = get("maze");
    assert_eq!(maze.pitch, None);

    // A record frame's pitch with an isolate: the same.
    let Frame::ArenaEvent { event, .. } = arena_event(30, "duel-pit", "revived", "nova", None)
    else {
        unreachable!()
    };
    let Value::Object(record) = json!({"name": "duel-pit", "owner": "nova", "state": "active",
        "template": "default", "pitch": "One \u{2066}on\u{2069} one.", "reason": null})
    else {
        unreachable!()
    };
    let (out, closed) = z1.say_raw(
        &Frame::ArenaEvent {
            event,
            record: Some(record),
        }
        .to_text(),
    );
    assert!(!closed && out.is_empty(), "{out:?}");
    assert_eq!(get("duel-pit").pitch, None);
}

#[test]
fn emoji_sequences_are_shown_but_a_misplaced_joiner_or_tag_is_not() {
    use site_link::proto::is_shown;
    let england = "\u{1F3F4}\u{E0067}\u{E0062}\u{E0065}\u{E006E}\u{E0067}\u{E007F}";
    for ok in [
        "Family night \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}",
        "\u{1F468}\u{1F3FD}\u{200D}\u{1F9B0} red hair, skin tone",
        "\u{2764}\u{FE0F}\u{200D}\u{1F525} hot",
        "\u{1F3F3}\u{FE0F}\u{200D}\u{1F308} pride",
        &format!("Come on {england}!"),
        &format!("{england}{england}"),
        "\u{1F3F4} a plain black flag",
        "\u{1F3F4}\u{200D}\u{2620}\u{FE0F} pirates",
    ] {
        assert!(is_shown(ok), "{ok:?}");
    }
    for bad in [
        "\u{200D}",
        "a\u{200D}b",
        "\u{1F468}\u{200D}",
        "\u{200D}\u{1F469}",
        "\u{1F468}\u{200D}a",
        "a\u{200D}\u{1F469}",
        "\u{1F468}\u{200D}\u{200D}\u{1F469}",
        // Tags: no cancel tag, nothing between, an upper-case tag letter, no black flag, the
        // language tag.
        "\u{1F3F4}\u{E0067}\u{E0062}",
        "\u{1F3F4}\u{E007F}",
        "\u{1F3F4}\u{E0047}\u{E0042}\u{E007F}",
        "x\u{E0067}\u{E0062}\u{E007F}",
        "\u{E0001}\u{E0065}\u{E006E}",
        // Other Cf stays refused, emoji or not.
        "\u{1F468}\u{202E}\u{1F469}",
        "\u{1F468}\u{200B}\u{1F469}",
    ] {
        assert!(!is_shown(bad), "{bad:?}");
    }
}

#[test]
fn a_reason_with_a_bidi_override_is_cleared_and_emoji_names_and_pitches_are_kept() {
    let (s, mut z1, zone1, _z2, zone2) = directory_site("public-text");
    // A reason with an override: the event is kept, the reason is not shown.
    for f in [
        arena_event(
            31,
            "racing",
            "declined",
            "orion",
            Some("Too close \u{202E}ot rehtona"),
        ),
        arena_event(32, "flagwar", "revived", "lyra", None),
        arena_event(
            33,
            "flagwar",
            "suspended",
            "lyra",
            Some("Off topic \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}"),
        ),
    ] {
        let (out, closed) = z1.say_raw(&f.to_text());
        assert!(!closed && out.is_empty(), "{out:?}");
    }
    let log = s
        .link
        .public_arena_log(&zone1, None, 30)
        .expect("log")
        .expect("linked");
    let reasons: Vec<_> = log
        .iter()
        .map(|e| (e.seq, e.kind.as_str(), e.reason.clone()))
        .collect();
    assert_eq!(
        reasons,
        vec![
            (31, "declined", None),
            (32, "revived", None),
            (
                33,
                "suspended",
                Some("Off topic \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}".to_owned())
            ),
        ]
    );

    // A family emoji pitch and a flag in the zone's name are kept.
    let family = "Family duels \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
    s.link.note_arena_records(
        &zone2,
        json!({"arena": {"name": "maze", "owner": "rhea", "state": "active",
        "template": "default", "pitch": family, "reason": null}})
        .as_object()
        .expect("ok"),
    );
    let name = "Lyra's \u{1F3F4}\u{E0067}\u{E0062}\u{E0073}\u{E0063}\u{E0074}\u{E007F} zone";
    s.link.note_zone_answer(
        &zone2,
        "zone_info",
        json!({"name": name}).as_object().expect("ok"),
    );
    let (list, _) = s
        .link
        .directory(&site_link::DirectoryQuery {
            limit: 50,
            ..Default::default()
        })
        .expect("dir");
    let maze = list.iter().find(|e| e.arena == "maze").expect("maze");
    assert_eq!(maze.pitch.as_deref(), Some(family));
    assert_eq!(maze.zone.name.as_deref(), Some(name));
    // A joiner between letters is not.
    s.link.note_zone_answer(
        &zone2,
        "zone_info",
        json!({"name": "Ly\u{200D}ra"}).as_object().expect("ok"),
    );
    let (list, _) = s
        .link
        .directory(&site_link::DirectoryQuery {
            limit: 50,
            ..Default::default()
        })
        .expect("dir");
    assert_eq!(
        list.iter()
            .find(|e| e.arena == "maze")
            .expect("maze")
            .zone
            .name,
        None
    );
}

/// The `my_rights` answer cases of zone-link 0.28.1 (`vectors/my_rights.json`) and 0.34.0
/// (`vectors/my_rights_staff.json`, with each entry's `staff`), as the zone's `res` frame for the
/// request it gets.
fn my_rights_answers() -> Vec<(String, Value)> {
    let files = [
        include_str!("vectors/my_rights.json"),
        include_str!("vectors/my_rights_staff.json"),
    ];
    files
        .iter()
        .flat_map(|text| {
            let v: Value = serde_json::from_str(text).expect("json");
            v["cases"].as_array().expect("cases").clone()
        })
        .filter(|c| c["op"] == "answer")
        .map(|c| {
            (
                c["id"].as_str().expect("id").to_owned(),
                c["expect"]["ok"].clone(),
            )
        })
        .collect()
}

#[tokio::test]
async fn my_rights_is_asked_of_the_zone_and_read_by_the_spec() {
    let s = site("rights");
    let nova = s.member("Nova", "nova@example.org");
    let vega = s.member("Vega", "vega@example.org");
    let (mut z, zone_id, _) = s.linked(nova, Some("Nova"));
    let mine = s.link.zones(nova).expect("zones")[0].bindings[0]
        .binding
        .clone();
    let answers = my_rights_answers();
    assert_eq!(answers.len(), 6);
    for (id, res) in answers {
        let link = s.link.clone();
        let zid = zone_id.clone();
        let task = tokio::spawn(async move { link.my_rights(nova, &zid, None).await });
        let req = loop {
            tokio::task::yield_now().await;
            if let (frames, _) = z.drain()
                && let Some(Frame::Req {
                    id,
                    binding,
                    op,
                    args,
                }) = frames.into_iter().next()
            {
                assert_eq!(op, "my_rights", "{id}");
                assert_eq!(binding, mine, "{id}");
                assert!(args.is_empty(), "{id}: no arguments");
                break id;
            }
        };
        let mut res = res;
        res["id"] = json!(req);
        assert!(z.session.on_text(&res.to_string()));
        let got = task.await.expect("task");
        match (&res["ok"], &res["error"]) {
            (Value::Object(ok), _) => {
                let got = got.unwrap_or_else(|e| panic!("{id}: {e:?}")).expect(&id);
                assert_eq!(
                    &serde_json::to_value(&got).expect("json"),
                    &Value::Object(ok.clone()),
                    "{id}"
                );
            }
            (_, e) => {
                let code = e["code"].as_str().expect("code");
                assert_eq!(got, Err(LinkError::Zone(ErrorObj::new(code, ""))), "{id}");
            }
        }
    }

    // only the account's own bindings, and a zone that is connected
    assert_eq!(
        s.link.my_rights(vega, &zone_id, None).await,
        Err(LinkError::NotFound)
    );
    assert_eq!(
        s.link.my_rights(nova, &zone_id, Some("b_other")).await,
        Err(LinkError::NoBinding)
    );
    drop(z);
    assert_eq!(
        s.link.my_rights(nova, &zone_id, None).await,
        Err(LinkError::Offline)
    );
}

#[tokio::test]
async fn my_rights_of_a_zone_that_does_not_offer_it_is_none_and_asks_nothing() {
    let s = site("rights-old");
    let nova = s.member("Nova", "nova@example.org");
    let (z, zone_id, secret) = s.linked(nova, Some("Nova"));
    drop(z);
    let older: Vec<&str> = site_link::READ_OPS
        .iter()
        .copied()
        .filter(|o| *o != "my_rights")
        .collect();
    let mut z = s.zone();
    let (out, closed) = z.prove_offering(&zone_id, &secret, &older);
    assert!(!closed, "{out:?}");
    assert_eq!(s.link.my_rights(nova, &zone_id, None).await, Ok(None));
    assert!(z.drain().0.is_empty(), "nothing sent to the zone");
}

#[tokio::test]
async fn an_answer_that_is_not_my_rights_is_a_bad_answer() {
    let s = site("rights-bad");
    let nova = s.member("Nova", "nova@example.org");
    let (mut z, zone_id, _) = s.linked(nova, Some("Nova"));
    let link = s.link.clone();
    let zid = zone_id.clone();
    let task = tokio::spawn(async move { link.my_rights(nova, &zid, None).await });
    let req = loop {
        tokio::task::yield_now().await;
        if let (frames, _) = z.drain()
            && let Some(Frame::Req { id, .. }) = frames.into_iter().next()
        {
            break id;
        }
    };
    let mut ok = Map::new();
    ok.insert("arenas".into(), json!([]));
    let res = Frame::Res {
        id: req,
        ok: Some(ok),
        error: None,
    };
    assert!(z.session.on_text(&res.to_text()));
    assert_eq!(task.await.expect("task"), Err(LinkError::BadAnswer));
}
