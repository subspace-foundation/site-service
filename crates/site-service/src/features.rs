//! The Hub's feature catalogue (`features.json`): the official bundles the site relays, and
//! whether each can run in a zone, by the `feature-bundle` spec's resolving rules.
//!
//! The site never takes a bundle's address, hash or signature from a request: it looks the
//! bundle up here by id and version and fills them in (`docs/api.md`, "Feature operations").

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use serde::Deserialize;
use serde_json::{Map, Value, json};

/// One bundle of the official list, as the site needs it. Every member of the entry is also kept
/// as it was (`raw`), for the page.
#[derive(Debug, Clone)]
pub struct Entry {
    /// The feature id.
    pub id: String,
    /// Its version.
    pub version: String,
    /// Where zones fetch the bundle (`https://`).
    pub url: String,
    /// The bundle archive's SHA-256, in lower-case hex.
    pub sha256: String,
    /// The text of the bundle's signature file.
    pub signature: String,
    /// The bundle's module, if it has one.
    pub module: Option<ModuleRef>,
    /// Its `[requires]`.
    pub requires: Requires,
    /// Its `[uses] scope`: where it may run.
    pub scope: Vec<String>,
    /// The entry as the list has it.
    pub raw: Map<String, Value>,
}

/// The bundle's module: its id and the server API it is written for.
#[derive(Debug, Clone, Deserialize)]
pub struct ModuleRef {
    /// The module id.
    pub id: String,
    /// The server API version it is written for.
    pub api: String,
}

/// The bundle's `[requires]`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Requires {
    /// The server API range, as `>=0.4, <1`.
    #[serde(default)]
    pub server_api: Option<String>,
    /// Capabilities, as `ledger>=1`.
    #[serde(default)]
    pub server: Vec<String>,
    /// Other features, as `example.teams>=0.1`.
    #[serde(default)]
    pub features: Vec<String>,
}

#[derive(Deserialize)]
struct RawEntry {
    id: String,
    version: String,
    url: String,
    sha256: String,
    signature: String,
    #[serde(default)]
    module: Option<ModuleRef>,
    #[serde(default)]
    requires: Requires,
    #[serde(default)]
    uses: Option<RawUses>,
}

#[derive(Deserialize)]
struct RawUses {
    #[serde(default)]
    scope: Option<Vec<String>>,
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// What follows `http://` and a loopback host written exactly `localhost`, `127.0.0.1` or
/// `[::1]`, and an optional `:port`: the rule oss-server's `[Features] Sources` and
/// `[ZoneLink] Site` use for a loopback source. `None` for anything else.
fn after_loopback_host(s: &str) -> Option<&str> {
    let rest = s.strip_prefix("http://")?;
    let rest = ["localhost", "127.0.0.1", "[::1]"]
        .iter()
        .find_map(|h| rest.strip_prefix(h))?;
    match rest.strip_prefix(':') {
        None => Some(rest),
        Some(port) => {
            let digits = port.bytes().take_while(u8::is_ascii_digit).count();
            let ok = (1..=5).contains(&digits)
                && port[..digits]
                    .parse::<u32>()
                    .is_ok_and(|p| (1..=65535).contains(&p));
            ok.then(|| &port[digits..])
        }
    }
}

/// Whether `origin` (a scheme and host, like `SITE_PUBLIC_ORIGIN`) is an `http://` origin on
/// this machine: `http://localhost:8490`, `http://127.0.0.1` or `http://[::1]:80`. A site
/// served there is a test stack, whose Hub may serve bundles in plain HTTP on loopback.
pub fn is_loopback_origin(origin: &str) -> bool {
    after_loopback_host(origin.trim_end_matches('/')) == Some("")
}

/// Whether `url` is an `http://` URL on a loopback host, with a path.
fn is_loopback_url(url: &str) -> bool {
    after_loopback_host(url).is_some_and(|rest| rest.starts_with('/'))
}

/// Reads `features.json`: `{"format": 1, "features": [entry, ...]}`. An entry the site cannot
/// use (a member missing, a hash that is not one, a URL that is not `https://`) is left out and
/// logged, so one bad entry does not take the catalogue down. With `loopback_urls` (a site
/// served on loopback itself, see [`is_loopback_origin`]) a URL may also be `http://` on
/// `localhost`, `127.0.0.1` or `[::1]`, as a zone fetches from a loopback source.
pub fn parse(text: &str, loopback_urls: bool) -> Result<Vec<Entry>, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("not JSON: {e}"))?;
    if v.get("format").and_then(Value::as_u64) != Some(1) {
        return Err("format is not 1".into());
    }
    let list = v
        .get("features")
        .and_then(Value::as_array)
        .ok_or("features is not a list")?;
    let mut out: Vec<Entry> = Vec::new();
    for e in list {
        let Some(raw) = e.as_object().cloned() else {
            tracing::warn!(target: "features", "a catalogue entry is not an object; left out");
            continue;
        };
        let r: RawEntry = match serde_json::from_value(e.clone()) {
            Ok(r) => r,
            Err(err) => {
                tracing::warn!(target: "features", "a catalogue entry is left out: {err}");
                continue;
            }
        };
        if !is_hex64(&r.sha256)
            || !(r.url.starts_with("https://") || (loopback_urls && is_loopback_url(&r.url)))
            || r.signature.len() > 512
            || out.iter().any(|o| o.id == r.id && o.version == r.version)
        {
            tracing::warn!(target: "features", id = %r.id, version = %r.version, "a catalogue entry is left out: bad url, sha256 or signature, or listed twice");
            continue;
        }
        out.push(Entry {
            id: r.id,
            version: r.version,
            url: r.url,
            sha256: r.sha256,
            signature: r.signature,
            module: r.module,
            requires: r.requires,
            scope: r
                .uses
                .and_then(|u| u.scope)
                .unwrap_or_else(|| vec!["zone".into(), "arena".into()]),
            raw,
        });
    }
    Ok(out)
}

/// The catalogue, read from a file and read again when the file changes.
pub struct Catalogue {
    path: PathBuf,
    /// Whether an entry's URL may be loopback `http://` ([`parse`]).
    loopback_urls: bool,
    cache: Mutex<Option<(SystemTime, Arc<Vec<Entry>>)>>,
}

impl Catalogue {
    /// A catalogue read from `path` (the Hub's built `features/features.json`).
    /// Its entries' URLs must be `https://`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            loopback_urls: false,
            cache: Mutex::new(None),
        }
    }

    /// Takes loopback `http://` URLs too (`on`), for a site served on loopback itself: set it
    /// from [`is_loopback_origin`] of the site's own origin, never for a public site.
    pub fn loopback_urls(mut self, on: bool) -> Self {
        self.loopback_urls = on;
        self
    }

    /// The entries now. A file that cannot be read or parsed keeps the last good list (empty at
    /// first), and is logged.
    pub fn entries(&self) -> Arc<Vec<Entry>> {
        let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        let mtime = std::fs::metadata(&self.path)
            .and_then(|m| m.modified())
            .ok();
        if let (Some(m), Some((at, list))) = (mtime, cache.as_ref())
            && m == *at
        {
            return list.clone();
        }
        match read(&self.path, self.loopback_urls) {
            Ok(list) => {
                let list = Arc::new(list);
                if let Some(m) = mtime {
                    *cache = Some((m, list.clone()));
                }
                list
            }
            Err(e) => {
                tracing::warn!(target: "features", path = %self.path.display(), "the feature catalogue could not be read: {e}");
                cache
                    .as_ref()
                    .map_or_else(|| Arc::new(Vec::new()), |(_, l)| l.clone())
            }
        }
    }

    /// The official bundle `id` at `version`, if listed.
    pub fn find(&self, id: &str, version: &str) -> Option<Entry> {
        self.entries()
            .iter()
            .find(|e| e.id == id && e.version == version)
            .cloned()
    }
}

fn read(path: &Path, loopback_urls: bool) -> Result<Vec<Entry>, String> {
    parse(
        &std::fs::read_to_string(path).map_err(|e| e.to_string())?,
        loopback_urls,
    )
}

// ---- resolving (spec `feature-bundle`, "Resolving against a zone") ----------------------------

/// A version, each part at most 65535.
fn version(s: &str) -> Option<[u64; 3]> {
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let mut v = [0u64; 3];
    for (i, p) in parts.iter().enumerate() {
        v[i] = number(p)?;
    }
    Some(v)
}

/// A decimal part: no leading zeros, at most 65535.
fn number(p: &str) -> Option<u64> {
    if p.is_empty()
        || p.len() > 5
        || !p.bytes().all(|b| b.is_ascii_digit())
        || (p.len() > 1 && p.starts_with('0'))
    {
        return None;
    }
    p.parse().ok().filter(|n| *n <= 65535)
}

/// Whether `v` is in the version range `range` (`>=0.4, <1`); `None` when `range` is not one.
fn admits(range: &str, v: [u64; 3]) -> Option<bool> {
    let parts: Vec<&str> = range.split(',').map(str::trim).collect();
    if !(1..=4).contains(&parts.len()) {
        return None;
    }
    let mut all = true;
    for p in parts {
        let (op, rest) = [">=", "<=", ">", "<", "="]
            .iter()
            .find_map(|t| p.strip_prefix(t).map(|r| (*t, r.trim_start())))?;
        let nums: Vec<&str> = rest.split('.').collect();
        if nums.len() > 3 {
            return None;
        }
        let mut b = [0u64; 3];
        for (i, n) in nums.iter().enumerate() {
            b[i] = number(n)?;
        }
        all &= match op {
            ">=" => v >= b,
            "<=" => v <= b,
            ">" => v > b,
            "<" => v < b,
            _ => v == b,
        };
    }
    Some(all)
}

/// What a zone says it can run with, for [`resolve`].
#[derive(Debug, Clone, Default)]
pub struct ZoneFacts {
    /// The server API version it runs.
    pub server_api: String,
    /// Capability name → version.
    pub capabilities: BTreeMap<String, u64>,
    /// Installed feature id → version.
    pub features: BTreeMap<String, String>,
    /// Module id → the feature that installed it, or `None` for a module of the zone's own.
    pub modules: BTreeMap<String, Option<String>>,
}

/// Every reason `e` cannot be installed in the zone in `scope`, as the spec's `resolve` lists
/// them (`{kind, name, need, have}`); empty when it can.
pub fn resolve(e: &Entry, zone: &ZoneFacts, scope: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut unmet = |kind: &str, name: Option<&str>, need: &str, have: Option<String>| {
        out.push(json!({ "kind": kind, "name": name, "need": need, "have": have }));
    };
    let zv = version(&zone.server_api);
    if let Some(m) = &e.module {
        let range = e.requires.server_api.as_deref().unwrap_or_default();
        if !zv.and_then(|v| admits(range, v)).unwrap_or(false) {
            unmet("server_api", None, range, Some(zone.server_api.clone()));
        }
        let ok = version(&m.api)
            .zip(zv)
            .is_some_and(|(m, z)| m[0] == z[0] && m[1] <= z[1]);
        if !ok {
            unmet("module_api", None, &m.api, Some(zone.server_api.clone()));
        }
    }
    let mid = e.module.as_ref().map(|m| m.id.as_str());
    if let Some(id) = mid
        && let Some(owner) = zone.modules.get(id)
        && owner.as_deref() != Some(e.id.as_str())
    {
        unmet("module_taken", Some(id), &e.id, owner.clone());
    }
    if zone.features.contains_key(&e.id) {
        // BTreeMap order is byte order.
        for (m, owner) in &zone.modules {
            if owner.as_deref() == Some(e.id.as_str()) && Some(m.as_str()) != mid {
                unmet("module_changed", None, m, mid.map(str::to_string));
            }
        }
    }
    for req in &e.requires.server {
        let (name, n) = match req.split_once(">=") {
            Some((name, n)) => (name, number(n).unwrap_or(u64::MAX)),
            None => (req.as_str(), 0),
        };
        let have = zone.capabilities.get(name);
        if have.is_none_or(|h| *h < n) {
            unmet("capability", Some(name), req, have.map(u64::to_string));
        }
    }
    for req in &e.requires.features {
        let i = req.find(['<', '>', '=']).unwrap_or(req.len());
        let (fid, range) = req.split_at(i);
        let have = zone.features.get(fid);
        let ok = have.is_some_and(|h| {
            range.is_empty() || version(h).and_then(|v| admits(range, v)).unwrap_or(false)
        });
        if !ok {
            unmet("feature", Some(fid), req, have.cloned());
        }
    }
    if !e.scope.iter().any(|s| s == scope) {
        unmet("scope", None, scope, Some(e.scope.join(",")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "abababababababababababababababababababababababababababababababab";

    fn entry(extra: Value) -> Value {
        let mut e = json!({
            "id": "example.round-mode",
            "version": "0.2.0",
            "name": "Round mode",
            "url": "https://example.org/features/files/example.round-mode-0.2.0.feature.zip",
            "sha256": HASH,
            "signature": "feature-bundle-signature 1\n",
            "module": {"id": "round_mode", "api": "0.4.0"},
            "requires": {"server_api": ">=0.4, <1", "server": ["ledger>=1"], "features": ["example.teams>=0.1"]},
            "uses": {"scope": ["arena"]},
        });
        for (k, v) in extra.as_object().unwrap() {
            e[k] = v.clone();
        }
        e
    }

    fn list(entries: Vec<Value>) -> String {
        json!({"format": 1, "features": entries}).to_string()
    }

    #[test]
    fn bad_entries_are_left_out() {
        let text = list(vec![
            entry(json!({})),
            entry(json!({"version": "0.3.0", "sha256": "ABAB"})),
            entry(json!({"version": "0.4.0", "url": "http://example.org/x.zip"})),
            entry(json!({})), // listed twice
            json!({"id": "x"}),
        ]);
        let got = parse(&text, false).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].scope, ["arena"]);
        assert!(parse("{\"format\": 2, \"features\": []}", false).is_err());
    }

    /// site-service#56: a site served on loopback takes bundle URLs on loopback `http://`, as a
    /// zone does (oss-server#257); a public site takes `https://` only.
    #[test]
    fn loopback_urls_only_when_asked() {
        let good = [
            "http://localhost/features/files/x.zip",
            "http://localhost:8490/features/files/x.zip",
            "http://127.0.0.1:8490/x.zip",
            "http://[::1]:65535/x.zip",
        ];
        let bad = [
            "http://example.org/x.zip",
            "http://localhost.example.org/x.zip",
            "http://localhost@example.org/x.zip",
            "http://127.0.0.2/x.zip",
            "http://127.0.0.1.example.org/x.zip",
            "http://[::2]/x.zip",
            "http://LOCALHOST/x.zip",
            "http://localhost:0/x.zip",
            "http://localhost:65536/x.zip",
            "http://localhost:/x.zip",
            "http://localhost:84a/x.zip",
            "http://localhost",
            "http://localhost:8490",
            "http://localhostx/x.zip",
        ];
        let versions = |urls: &[&str]| -> Vec<Value> {
            urls.iter()
                .enumerate()
                .map(|(i, u)| entry(json!({"version": format!("0.{i}.0"), "url": u})))
                .collect()
        };
        let https = entry(json!({"version": "9.0.0"}));
        let mut all = versions(&good);
        all.push(https.clone());
        let text = list(all);
        assert_eq!(
            parse(&text, false).unwrap().len(),
            1,
            "a public site: https only"
        );
        assert_eq!(parse(&text, true).unwrap().len(), good.len() + 1);
        let mut all = versions(&bad);
        all.push(https);
        let text = list(all);
        let got = parse(&text, true).unwrap();
        assert_eq!(
            got.len(),
            1,
            "{:?}",
            got.iter().map(|e| &e.url).collect::<Vec<_>>()
        );
        assert!(got[0].url.starts_with("https://"));
    }

    #[test]
    fn a_loopback_origin_is_http_on_this_machine() {
        for o in [
            "http://localhost",
            "http://localhost:8490",
            "http://localhost:8490/",
            "http://127.0.0.1:80",
            "http://[::1]:8490",
        ] {
            assert!(is_loopback_origin(o), "{o}");
        }
        for o in [
            "https://localhost:8490",
            "https://example.org",
            "http://example.org",
            "http://localhost.example.org",
            "http://127.0.0.2:8490",
            "http://localhost:8490/path",
            "http://localhost:99999",
        ] {
            assert!(!is_loopback_origin(o), "{o}");
        }
    }

    #[test]
    fn a_catalogue_takes_loopback_urls_only_when_set() {
        let dir = std::env::temp_dir().join(format!("site-56-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("features.json");
        std::fs::write(
            &path,
            list(vec![entry(
                json!({"url": "http://localhost:8490/features/files/x.zip"}),
            )]),
        )
        .unwrap();
        assert!(Catalogue::new(&path).entries().is_empty());
        assert_eq!(Catalogue::new(&path).loopback_urls(true).entries().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolving_lists_every_reason() {
        let e = &parse(&list(vec![entry(json!({}))]), false).unwrap()[0];
        let mut zone = ZoneFacts {
            server_api: "0.5.0".into(),
            ..ZoneFacts::default()
        };
        zone.capabilities.insert("ledger".into(), 1);
        zone.features.insert("example.teams".into(), "0.1.0".into());
        assert!(resolve(e, &zone, "arena").is_empty());
        let kinds = |u: Vec<Value>| -> Vec<String> {
            u.iter()
                .map(|x| x["kind"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(kinds(resolve(e, &zone, "zone")), ["scope"]);
        zone.server_api = "1.0.0".into();
        zone.capabilities.clear();
        zone.features.clear();
        zone.modules.insert("round_mode".into(), None);
        assert_eq!(
            kinds(resolve(e, &zone, "arena")),
            [
                "server_api",
                "module_api",
                "module_taken",
                "capability",
                "feature"
            ]
        );
    }
}
