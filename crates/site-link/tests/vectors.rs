//! The zone-link spec's conformance vectors for the site's side (`parse_frame`,
//! `normalize_code`, `auth_proof`, `zone_facts`, `join_link`), copied in `vectors/` (see its README).

use serde_json::{Value, json};
use site_link::{proto, rights};

fn load(name: &str) -> Vec<Value> {
    let text = match name {
        "frames" => include_str!("vectors/frames.json"),
        "codes" => include_str!("vectors/codes.json"),
        "zone_facts" => include_str!("vectors/zone_facts.json"),
        "arena_frames" => include_str!("vectors/arena_frames.json"),
        "join" => include_str!("vectors/join.json"),
        _ => include_str!("vectors/proof.json"),
    };
    let v: Value = serde_json::from_str(text).expect("json");
    assert_eq!(v["spec"], "zone-link");
    v["cases"].as_array().expect("cases").clone()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

fn check(c: &Value, got: Result<Value, &str>) {
    let id = c["id"].as_str().unwrap_or("?");
    match (&c["expect"]["ok"], &c["expect"]["error"]) {
        (Value::Null, Value::String(e)) => {
            assert_eq!(got.err(), Some(e.as_str()), "zone-link case {id}");
        }
        (ok, _) => assert_eq!(got.as_ref().ok(), Some(ok), "zone-link case {id}"),
    }
}

#[test]
fn parse_frame_vectors() {
    let cases = load("frames");
    assert_eq!(cases.len(), 45);
    for c in &cases {
        let i = &c["input"];
        let max = i["max_bytes"]
            .as_u64()
            .map_or(proto::MAX_FRAME, |n| n as usize);
        let got = proto::parse_frame(i["text"].as_str().expect("text"), max)
            .map(|f| serde_json::to_value(f).expect("value"))
            .map_err(proto::FrameError::code);
        check(c, got);
    }
}

#[test]
fn arena_event_frame_vectors() {
    // zone-link 0.6.0 arena_event and ready frames (the parse_frame cases of arenas.json and
    // bots.json), and 0.10.0's records with comods (those of comods.json).
    let cases = load("arena_frames");
    assert_eq!(cases.len(), 70);
    for c in &cases {
        let i = &c["input"];
        let max = i["max_bytes"]
            .as_u64()
            .map_or(proto::MAX_FRAME, |n| n as usize);
        let got = proto::parse_frame(i["text"].as_str().expect("text"), max)
            .map(|f| serde_json::to_value(f).expect("value"))
            .map_err(proto::FrameError::code);
        check(c, got);
    }
}

#[test]
fn normalize_code_vectors() {
    let cases = load("codes");
    assert_eq!(cases.len(), 10);
    for c in &cases {
        let got = proto::normalize_code(c["input"]["code"].as_str().expect("code"))
            .map(|code| json!({ "code": code }))
            .ok_or("malformed");
        check(c, got);
    }
}

#[test]
fn auth_proof_vectors() {
    let cases = load("proof");
    assert_eq!(cases.len(), 3);
    for c in &cases {
        let i = &c["input"];
        let proof = proto::auth_proof(
            &unhex(i["secret"].as_str().expect("secret")),
            i["zone_id"].as_str().expect("zone_id"),
            i["nonce"].as_str().expect("nonce"),
        );
        check(c, Ok(json!({ "proof": proof })));
    }
}

#[test]
fn zone_facts_vectors() {
    let cases = load("zone_facts");
    assert_eq!(cases.len(), 21);
    for c in &cases {
        let info = c["input"]["info"].as_object().expect("info");
        let got = proto::zone_facts(info)
            .map(|f| match f {
                Some(f) => {
                    let mut v = serde_json::to_value(f).expect("value");
                    v["reported"] = json!(true);
                    v
                }
                None => json!({ "reported": false }),
            })
            .map_err(proto::FrameError::code);
        check(c, got);
    }
}

#[test]
fn join_link_vectors() {
    // zone-link 0.7.0: the link into an arena from zone_info's play_url, or none.
    let cases = load("join");
    assert_eq!(cases.len(), 25);
    for c in &cases {
        let i = &c["input"];
        let arena = i["arena"].as_str().expect("arena");
        let url = i["info"]
            .get("play_url")
            .and_then(Value::as_str)
            .filter(|u| proto::is_play_url(u))
            .map(|u| proto::join_link(u, arena));
        check(c, Ok(json!({ "url": url })));
    }
}

/// `my_rights` results (zone-link 0.28.0): every `rights` case's result and every `my_rights`
/// answer, read by [`site_link::rights::parse`], comes back as the zone sent it, and the refusals
/// are `res` frames with the spec's error.
#[test]
fn my_rights_vectors() {
    let v: Value = serde_json::from_str(include_str!("vectors/my_rights.json")).expect("json");
    assert_eq!(v["spec"], "zone-link");
    assert_eq!(v["spec_version"], "0.28.0");
    let (mut results, mut refusals) = (0, 0);
    for c in v["cases"].as_array().expect("cases") {
        let id = c["id"].as_str().expect("id");
        let ok = match c["op"].as_str() {
            Some("rights") => c["expect"]["ok"].clone(),
            Some("answer") => {
                let frame = c["expect"]["ok"].to_string();
                let f = proto::parse_frame(&frame, proto::MAX_FRAME).expect(id);
                let proto::Frame::Res { ok, error, .. } = f else {
                    panic!("{id}: not a res");
                };
                if let Some(e) = error {
                    assert!(
                        ["unknown_binding", "scope_denied"].contains(&e.code.as_str()),
                        "{id}"
                    );
                    refusals += 1;
                    continue;
                }
                Value::Object(ok.expect(id))
            }
            other => panic!("{id}: {other:?}"),
        };
        let got = rights::parse(ok.as_object().expect(id)).expect(id);
        assert_eq!(serde_json::to_value(&got).expect("json"), ok, "{id}");
        results += 1;
    }
    assert_eq!((results, refusals), (27, 2));
}

/// What [`site_link::rights::parse`] does with what the spec does not say: unknown words read as
/// unknown, unknown capabilities are dropped, and entries that are not one are left out.
#[test]
fn my_rights_trusts_nothing_beyond_the_answer() {
    let ok = json!({
        "zone": {"group": "referee", "level": "god", "capabilities":
            ["zonelink_zone", "seeprivfreq", "arena_bots", "arena_bots", 7]},
        "arenas": [
            {"arena": "Skyhall", "group": "arenaowner", "level": "smod", "from": "record",
             "record": "pending", "capabilities": ["arena_upload", "arena_settings"], "extra": 1},
            {"arena": "skyhall", "group": "mod", "level": "mod", "from": "staff",
             "record": null, "capabilities": []},
            {"arena": "duel", "group": "mod", "level": "mod", "from": "staff", "record": null},
            {"arena": "../etc", "group": "mod", "level": "mod", "from": "staff",
             "record": null, "capabilities": []},
            {"arena": "base", "group": "", "capabilities": []},
            "meadow",
            {"arena": "abyss", "group": "arenacomod", "level": "mod", "from": "comod",
             "record": "active", "capabilities": ["arena_controls"]}
        ],
        "later": true
    });
    let got = rights::parse(ok.as_object().expect("obj")).expect("rights");
    assert_eq!(
        serde_json::to_value(&got).expect("json"),
        json!({
            "zone": {"group": "referee", "level": null,
                "capabilities": ["arena_bots", "zonelink_zone"]},
            "arenas": [
                {"arena": "abyss", "group": "arenacomod", "level": "mod", "from": "comod",
                 "record": "active", "capabilities": ["arena_controls"]},
                {"arena": "skyhall", "group": "arenaowner", "level": "smod", "from": null,
                 "record": null, "capabilities": ["arena_settings", "arena_upload"]}
            ]
        })
    );
    assert_eq!(
        got.arena("SKYHALL").map(|a| a.group.as_str()),
        Some("arenaowner")
    );
    assert!(got.arena("duel").is_none());

    for bad in [
        json!({}),
        json!({"arenas": []}),
        json!({"zone": {"group": "mod", "level": "mod", "capabilities": []}}),
        json!({"zone": {"group": "mod", "level": "mod"}, "arenas": []}),
        json!({"zone": {"level": "mod", "capabilities": []}, "arenas": []}),
        json!({"zone": "mod", "arenas": []}),
        json!({"zone": {"group": "mod", "capabilities": []}, "arenas": {}}),
    ] {
        assert_eq!(rights::parse(bad.as_object().expect("obj")), None, "{bad}");
    }
}
