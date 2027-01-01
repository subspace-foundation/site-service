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

/// Every `rights` case's result and every `my_rights` answer of a vector file, read by
/// [`site_link::rights::parse`], comes back as the zone sent it, and the refusals are `res`
/// frames with the spec's error: the count of each.
fn my_rights_cases(text: &str, version: &str) -> (usize, usize) {
    let v: Value = serde_json::from_str(text).expect("json");
    assert_eq!(v["spec"], "zone-link");
    assert_eq!(v["spec_version"], version);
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
    (results, refusals)
}

/// `my_rights` results (zone-link 0.28.1), from zones before `staff`: no entry gains one.
#[test]
fn my_rights_vectors() {
    let got = my_rights_cases(include_str!("vectors/my_rights.json"), "0.28.1");
    assert_eq!(got, (28, 2));
}

/// `my_rights` results with each entry's staff line (zone-link 0.34.0), `null` ones included.
#[test]
fn my_rights_staff_vectors() {
    let got = my_rights_cases(include_str!("vectors/my_rights_staff.json"), "0.34.0");
    assert_eq!(got, (7, 0));
}

/// An entry's `staff`: a line is read as the other members are, `null` stays `null`, and
/// anything else reads as not given, never as `null`, since `null` says what holds in a copy.
#[test]
fn my_rights_reads_an_entrys_staff_line() {
    let entry = |staff: Value| {
        let ok = json!({"zone": {"group": "default", "capabilities": []}, "arenas": [
            {"arena": "duel", "group": "arenaowner", "level": "smod", "from": "owner",
             "record": "active", "staff": staff, "capabilities": ["arena_settings"]}]});
        let got = rights::parse(ok.as_object().expect("obj")).expect("rights");
        serde_json::to_value(&got.arenas[0]).expect("json")["staff"].clone()
    };
    // a line: unknown words read as unknown, unknown and zone-wide-only capabilities dropped
    assert_eq!(
        entry(
            json!({"group": "helper", "level": "god", "extra": 1, "capabilities":
            ["zonelink_zone", "zonelink_arenas", "zonelink_features", "zonelink_link",
             "seeprivfreq", "arena_settings", "arena_bots", "arena_bots", "zonelink_arena", 7]})
        ),
        json!({"group": "helper", "level": null,
               "capabilities": ["arena_bots", "arena_settings", "zonelink_arena"]})
    );
    assert_eq!(entry(Value::Null), Value::Null);
    let ok = json!({"zone": {"group": "default", "capabilities": []}, "arenas": [
        {"arena": "duel", "group": "mod", "capabilities": []},
        {"arena": "meadow", "group": "mod", "staff": null, "capabilities": []}]});
    let got = rights::parse(ok.as_object().expect("obj")).expect("rights");
    assert_eq!(got.arenas[0].staff, None, "not given: a zone before 0.34.0");
    assert_eq!(got.arenas[1].staff, Some(None), "null: no staff line");
    let written = serde_json::to_value(&got).expect("json");
    assert!(written["arenas"][0].get("staff").is_none(), "{written}");
    assert!(written["arenas"][1]["staff"].is_null(), "{written}");
    // not a line: left out, and the entry stands
    for bad in [
        json!("mod"),
        json!(false),
        json!([]),
        json!({}),
        json!({"group": "mod", "level": "mod"}),
        json!({"level": "mod", "capabilities": []}),
        json!({"group": "", "capabilities": []}),
        json!({"group": "mod", "capabilities": "arena_bots"}),
    ] {
        let ok = json!({"zone": {"group": "default", "capabilities": []}, "arenas": [
            {"arena": "duel", "group": "mod", "staff": bad, "capabilities": []}]});
        let got = rights::parse(ok.as_object().expect("obj")).expect("rights");
        assert_eq!(got.arenas.len(), 1, "{bad}");
        assert_eq!(got.arenas[0].staff, None, "{bad}");
    }
}

/// A long answer is read in `O(n log n)` and a list past [`rights::MAX_ARENAS`] is refused, so an
/// untrusted zone's 4 MiB answer costs the site little.
#[test]
fn my_rights_reads_a_long_answer_quickly_and_refuses_a_longer_one() {
    let entry = |i: usize| {
        json!({"arena": format!("a{i}"), "group": "mod", "level": "mod", "from": "staff",
               "record": null, "capabilities": ["arena_settings"]})
    };
    // every entry for one arena: the first stands
    let mut same: Vec<Value> = (0..rights::MAX_ARENAS).map(|_| entry(1)).collect();
    same[0]["group"] = json!("first");
    let ok = json!({"zone": {"group": "default", "capabilities": []}, "arenas": same});
    let got = rights::parse(ok.as_object().expect("obj")).expect("rights");
    assert_eq!(got.arenas.len(), 1);
    assert_eq!(got.arenas[0].group, "first");

    // as many distinct arenas as allowed, out of order
    let list: Vec<Value> = (0..rights::MAX_ARENAS).rev().map(entry).collect();
    let ok = json!({"zone": {"group": "default", "capabilities": []}, "arenas": list});
    let start = std::time::Instant::now();
    let got = rights::parse(ok.as_object().expect("obj")).expect("rights");
    let took = start.elapsed();
    assert_eq!(got.arenas.len(), rights::MAX_ARENAS);
    assert!(got.arenas.windows(2).all(|w| w[0].arena < w[1].arena));
    assert!(took < std::time::Duration::from_secs(1), "{took:?}");

    // one more is not a my_rights result
    let list: Vec<Value> = (0..=rights::MAX_ARENAS).map(entry).collect();
    let ok = json!({"zone": {"group": "default", "capabilities": []}, "arenas": list});
    assert!(rights::parse(ok.as_object().expect("obj")).is_none());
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
