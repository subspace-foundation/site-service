//! Settings, read from the environment. See `deploy/RUNBOOK.md` for each one.

use std::net::SocketAddr;
use std::path::PathBuf;

/// Where account emails go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailSetting {
    /// Through the host's `sendmail` program at this path.
    Sendmail(PathBuf),
    /// Into files in this folder.
    Outbox(PathBuf),
    /// Logged and dropped.
    Log,
}

/// The service's settings.
#[derive(Debug, Clone)]
pub struct Config {
    /// Address to listen on (`SITE_LISTEN`, default `127.0.0.1:8480`).
    pub listen: SocketAddr,
    /// SQLite database file (`SITE_DATABASE`), or `None` for an in-memory one (`:memory:`).
    pub database: Option<PathBuf>,
    /// The site's public origin, for links in emails and the `Origin` check
    /// (`SITE_PUBLIC_ORIGIN`, for example `https://example.org`).
    pub public_origin: String,
    /// Where emails go (`SITE_MAIL`: `sendmail[:<path>]`, `outbox:<dir>` or `log`).
    pub mail: MailSetting,
    /// Sender address (`SITE_MAIL_FROM`); required unless `SITE_MAIL=log`.
    pub mail_from: String,
    /// Take the client's address from the last `X-Forwarded-For` entry (`SITE_TRUST_PROXY=1`).
    /// Only when a reverse proxy on the same host sets that header.
    pub trust_proxy: bool,
    /// Mark the session cookie `Secure` and give it the `__Host-` prefix
    /// (`SITE_COOKIE_SECURE`, default `1`). Turn off only for plain-HTTP local development.
    pub cookie_secure: bool,
    /// UDP address the central biller listens on (`SITE_BILLER_LISTEN`), or `None` (the default)
    /// to run no biller. Needs a database file.
    pub biller_listen: Option<SocketAddr>,
    /// The key zone secrets are sealed with (`SITE_LINK_KEY`, 64 hex digits), or `None` (the
    /// default) to run no zone link. Needs a database file.
    pub link_key: Option<site_link::LinkKey>,
    /// The Hub's feature catalogue, `features.json` (`SITE_FEATURES`), or `None` (the default):
    /// the only bundles the site relays feature ops for, and what `/catalogue` lists.
    pub features: Option<PathBuf>,
    /// The admin file (`SITE_ADMINS`): account ids or pilot names, one per line, read at start
    /// and on `SIGHUP`. `None` (the default): no admins.
    pub admins: Option<PathBuf>,
    /// The folder of admin pages (`SITE_ADMIN_PAGES`), `<page>.html`, served to admins only.
    pub admin_pages: Option<PathBuf>,
    /// Owner uploads: the folder they are kept in (`SITE_UPLOADS`) and the public base they are
    /// served under (`SITE_UPLOADS_URL`, on a host other than the site's, which reaches this
    /// service's `/u/`). `None` (the default): the site takes no uploads.
    pub uploads: Option<(PathBuf, String)>,
    /// The most all uploads together may hold, in bytes (`SITE_UPLOADS_MAX`: a number with an
    /// optional `K`, `M` or `G`, powers of 1024; default 2G).
    pub uploads_max: i64,
    /// Ship Lab: the providers whose output the Foundry does not share, because their terms do
    /// not allow it (`SITE_SHIPLAB_SHARE_BLOCKED`, provider ids separated by commas; default
    /// none). Their files still may be kept in the Armory.
    pub share_blocked: Vec<String>,
}

impl Config {
    /// Reads the settings from `get` (the environment, or a map in tests).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let flag = |key: &str, default: bool| -> Result<bool, String> {
            match get(key).as_deref() {
                None | Some("") => Ok(default),
                Some("1" | "true" | "yes") => Ok(true),
                Some("0" | "false" | "no") => Ok(false),
                Some(v) => Err(format!("{key} must be 1 or 0, not {v:?}")),
            }
        };
        let listen = get("SITE_LISTEN")
            .unwrap_or_else(|| "127.0.0.1:8480".into())
            .parse()
            .map_err(|e| format!("SITE_LISTEN: {e}"))?;
        let database = match get("SITE_DATABASE").as_deref() {
            None | Some("") => {
                return Err("SITE_DATABASE is required (a file path, or :memory:)".into());
            }
            Some(":memory:") => None,
            Some(p) => Some(PathBuf::from(p)),
        };
        let public_origin = get("SITE_PUBLIC_ORIGIN")
            .ok_or("SITE_PUBLIC_ORIGIN is required, for example https://example.org")?
            .trim_end_matches('/')
            .to_owned();
        let scheme_ok =
            public_origin.starts_with("https://") || public_origin.starts_with("http://");
        let rest = public_origin.split_once("://").map_or("", |(_, r)| r);
        if !scheme_ok || rest.is_empty() || rest.contains('/') {
            return Err(format!(
                "SITE_PUBLIC_ORIGIN must be a scheme and host only, like https://example.org, not {public_origin:?}"
            ));
        }
        let mail = match get("SITE_MAIL").as_deref() {
            None | Some("") | Some("log") => MailSetting::Log,
            Some("sendmail") => MailSetting::Sendmail("/usr/sbin/sendmail".into()),
            Some(v) if v.starts_with("sendmail:") => {
                MailSetting::Sendmail(v["sendmail:".len()..].into())
            }
            Some(v) if v.starts_with("outbox:") => MailSetting::Outbox(v["outbox:".len()..].into()),
            Some(v) => {
                return Err(format!(
                    "SITE_MAIL must be sendmail[:<path>], outbox:<dir> or log, not {v:?}"
                ));
            }
        };
        let biller_listen = match get("SITE_BILLER_LISTEN").as_deref() {
            None | Some("") => None,
            Some(v) => Some(
                v.parse()
                    .map_err(|e| format!("SITE_BILLER_LISTEN must be an address:port: {e}"))?,
            ),
        };
        if biller_listen.is_some() && database.is_none() {
            return Err(
                "SITE_BILLER_LISTEN needs SITE_DATABASE to be a file: the biller opens it too"
                    .into(),
            );
        }
        let link_key = match get("SITE_LINK_KEY").as_deref() {
            None | Some("") => None,
            Some(v) => {
                Some(site_link::LinkKey::from_hex(v).map_err(|e| format!("SITE_LINK_KEY: {e}"))?)
            }
        };
        if link_key.is_some() && database.is_none() {
            return Err(
                "SITE_LINK_KEY needs SITE_DATABASE to be a file: the link opens it too".into(),
            );
        }
        let uploads = match (
            get("SITE_UPLOADS").filter(|v| !v.is_empty()),
            get("SITE_UPLOADS_URL").filter(|v| !v.is_empty()),
        ) {
            (None, None) => None,
            (Some(dir), Some(url)) => {
                Some((PathBuf::from(dir), uploads_url(&url, &public_origin)?))
            }
            _ => {
                return Err(
                    "SITE_UPLOADS and SITE_UPLOADS_URL go together: the folder and where it is served"
                        .into(),
                );
            }
        };
        let uploads_max = match get("SITE_UPLOADS_MAX").filter(|v| !v.is_empty()) {
            None => 2 << 30,
            Some(v) => bytes(&v).ok_or_else(|| {
                format!("SITE_UPLOADS_MAX must be a size like 2G, 500M or 1048576, not {v:?}")
            })?,
        };
        let mail_from = get("SITE_MAIL_FROM").unwrap_or_default();
        if mail != MailSetting::Log && site_accounts::rules::email(&mail_from).is_err() {
            return Err("SITE_MAIL_FROM must be an email address when mail is sent".into());
        }
        Ok(Self {
            listen,
            database,
            public_origin,
            mail,
            mail_from,
            trust_proxy: flag("SITE_TRUST_PROXY", false)?,
            cookie_secure: flag("SITE_COOKIE_SECURE", true)?,
            biller_listen,
            link_key,
            features: get("SITE_FEATURES")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            admins: get("SITE_ADMINS")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            admin_pages: get("SITE_ADMIN_PAGES")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            uploads,
            uploads_max,
            share_blocked: share_blocked(get("SITE_SHIPLAB_SHARE_BLOCKED").as_deref())?,
        })
    }
}

/// `SITE_SHIPLAB_SHARE_BLOCKED`: provider ids, by a credit's provider rule, separated by commas.
fn share_blocked(v: Option<&str>) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for p in v
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        let ok = p.len() <= 32
            && p.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-_".contains(&b));
        if !ok {
            return Err(format!(
                "SITE_SHIPLAB_SHARE_BLOCKED holds provider ids (a-z, 0-9, dot, dash, underscore) \
                 separated by commas, not {p:?}"
            ));
        }
        out.push(p.to_owned());
    }
    Ok(out)
}

/// A size: digits, then optionally `K`, `M` or `G` (powers of 1024). At least 1, at most 1 TiB.
fn bytes(v: &str) -> Option<i64> {
    let v = v.trim();
    let (digits, shift) = match v.as_bytes().last()? {
        b'K' | b'k' => (&v[..v.len() - 1], 10),
        b'M' | b'm' => (&v[..v.len() - 1], 20),
        b'G' | b'g' => (&v[..v.len() - 1], 30),
        _ => (v, 0),
    };
    if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let n: i64 = digits.parse().ok()?;
    n.checked_mul(1 << shift)
        .filter(|b| (1..=1 << 40).contains(b))
}

/// Checks `SITE_UPLOADS_URL`: an http(s) base with no query or fragment, on another host than
/// the site, so nothing an owner uploads is ever served from the site's own origin.
fn uploads_url(url: &str, site: &str) -> Result<String, String> {
    let url = url.trim_end_matches('/');
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err(format!(
            "SITE_UPLOADS_URL must be a URL, like https://files.example.org/u, not {url:?}"
        ));
    };
    let host = rest.split('/').next().unwrap_or("");
    if !matches!(scheme, "https" | "http") || host.is_empty() || url.contains(['?', '#', '@', ' '])
    {
        return Err(format!(
            "SITE_UPLOADS_URL must be an http(s) URL with no query, like https://files.example.org/u, not {url:?}"
        ));
    }
    let site_host = site.split_once("://").map_or(site, |(_, h)| h);
    if host.eq_ignore_ascii_case(site_host) {
        return Err(
            "SITE_UPLOADS_URL must be on another host than SITE_PUBLIC_ORIGIN: uploads are never served from the site's own origin"
                .into(),
        );
    }
    Ok(url.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cfg(pairs: &[(&str, &str)]) -> Result<Config, String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::from_lookup(|k| m.get(k).cloned())
    }

    #[test]
    fn share_blocked_providers_are_a_comma_list_of_ids() {
        let base = [
            ("SITE_DATABASE", ":memory:"),
            ("SITE_PUBLIC_ORIGIN", "https://example.org"),
        ];
        assert!(cfg(&base).expect("none").share_blocked.is_empty());
        let with = |v| {
            let mut p = base.to_vec();
            p.push(("SITE_SHIPLAB_SHARE_BLOCKED", v));
            cfg(&p)
        };
        assert_eq!(
            with(" acme , other-ai,").expect("list").share_blocked,
            ["acme", "other-ai"]
        );
        assert!(with("Acme").is_err());
        assert!(with("a b").is_err());
    }

    #[test]
    fn the_minimum_is_a_database_and_an_origin() {
        let c = cfg(&[
            ("SITE_DATABASE", ":memory:"),
            ("SITE_PUBLIC_ORIGIN", "https://example.org/"),
        ])
        .expect("ok");
        assert_eq!(c.public_origin, "https://example.org");
        assert_eq!(c.listen, "127.0.0.1:8480".parse().expect("addr"));
        assert_eq!(c.mail, MailSetting::Log);
        assert!(c.cookie_secure && !c.trust_proxy && c.database.is_none());
        assert_eq!(c.biller_listen, None, "no biller unless asked for");
        assert!(c.link_key.is_none(), "no zone link unless asked for");
        assert!(
            c.features.is_none(),
            "no feature catalogue unless asked for"
        );
        assert!(
            c.admins.is_none() && c.admin_pages.is_none(),
            "no admins unless asked for"
        );
        assert!(c.uploads.is_none(), "no uploads unless asked for");
        assert_eq!(c.uploads_max, 2 << 30);
        let c = cfg(&[
            ("SITE_DATABASE", ":memory:"),
            ("SITE_PUBLIC_ORIGIN", "https://example.org"),
            ("SITE_FEATURES", "/srv/hub/features/features.json"),
        ])
        .expect("ok");
        assert_eq!(
            c.features.as_deref(),
            Some(std::path::Path::new("/srv/hub/features/features.json"))
        );
    }

    #[test]
    fn uploads_need_a_folder_and_a_url_on_another_host() {
        let base = [
            ("SITE_DATABASE", ":memory:"),
            ("SITE_PUBLIC_ORIGIN", "https://example.org"),
        ];
        let with = |extra: &[(&'static str, &'static str)]| {
            let mut v = base.to_vec();
            v.extend_from_slice(extra);
            cfg(&v)
        };
        let c = with(&[
            ("SITE_UPLOADS", "/srv/site/uploads"),
            ("SITE_UPLOADS_URL", "https://files.example.org/u/"),
        ])
        .expect("ok");
        assert_eq!(
            c.uploads,
            Some((
                PathBuf::from("/srv/site/uploads"),
                "https://files.example.org/u".to_owned()
            ))
        );
        assert!(with(&[("SITE_UPLOADS", "/srv/site/uploads")]).is_err());
        for (v, n) in [
            ("500M", 500 << 20),
            ("1g", 1 << 30),
            ("4096", 4096),
            ("8K", 8192),
        ] {
            let mut pairs = base.to_vec();
            pairs.push(("SITE_UPLOADS_MAX", v));
            assert_eq!(cfg(&pairs).expect(v).uploads_max, n, "{v}");
        }
        for v in ["0", "-1", "2T", "G", "1.5G", "lots", "2000G"] {
            let mut pairs = base.to_vec();
            pairs.push(("SITE_UPLOADS_MAX", v));
            assert!(cfg(&pairs).is_err(), "{v}");
        }
        assert!(with(&[("SITE_UPLOADS_URL", "https://files.example.org/u")]).is_err());
        for bad in [
            "https://example.org/u",
            "https://EXAMPLE.org/u",
            "ftp://files.example.org/u",
            "files.example.org/u",
            "https://files.example.org/u?x=1",
            "https://user@files.example.org/u",
            "https:///u",
        ] {
            let r = cfg(&[
                base[0],
                base[1],
                ("SITE_UPLOADS", "/srv/site/uploads"),
                ("SITE_UPLOADS_URL", bad),
            ]);
            assert!(r.is_err(), "{bad}");
        }
    }

    #[test]
    fn the_link_needs_a_key_and_a_database_file() {
        let origin = ("SITE_PUBLIC_ORIGIN", "https://example.org");
        let key = "0f".repeat(32);
        let file = ("SITE_DATABASE", "/var/lib/site/site.db");
        assert!(
            cfg(&[file, origin, ("SITE_LINK_KEY", &key)])
                .expect("ok")
                .link_key
                .is_some()
        );
        assert!(
            cfg(&[
                ("SITE_DATABASE", ":memory:"),
                origin,
                ("SITE_LINK_KEY", &key)
            ])
            .is_err()
        );
        let err = cfg(&[file, origin, ("SITE_LINK_KEY", "short")]).expect_err("bad key");
        assert!(
            err.contains("SITE_LINK_KEY") && !err.contains("short"),
            "{err}"
        );
    }

    #[test]
    fn the_biller_needs_an_address_and_a_database_file() {
        let origin = ("SITE_PUBLIC_ORIGIN", "https://example.org");
        let c = cfg(&[
            ("SITE_DATABASE", "/var/lib/site/site.db"),
            origin,
            ("SITE_BILLER_LISTEN", "0.0.0.0:1850"),
        ])
        .expect("ok");
        assert_eq!(c.biller_listen, Some("0.0.0.0:1850".parse().expect("addr")));
        assert!(
            cfg(&[
                ("SITE_DATABASE", ":memory:"),
                origin,
                ("SITE_BILLER_LISTEN", "0.0.0.0:1850")
            ])
            .is_err()
        );
        assert!(
            cfg(&[
                ("SITE_DATABASE", "/var/lib/site/site.db"),
                origin,
                ("SITE_BILLER_LISTEN", "1850")
            ])
            .is_err()
        );
    }

    #[test]
    fn bad_settings_are_refused_with_a_reason() {
        assert!(cfg(&[("SITE_PUBLIC_ORIGIN", "https://example.org")]).is_err());
        for origin in [
            "example.org",
            "https://example.org/path",
            "ftp://example.org",
        ] {
            assert!(
                cfg(&[
                    ("SITE_DATABASE", ":memory:"),
                    ("SITE_PUBLIC_ORIGIN", origin)
                ])
                .is_err(),
                "{origin}"
            );
        }
        let base = [
            ("SITE_DATABASE", ":memory:"),
            ("SITE_PUBLIC_ORIGIN", "https://example.org"),
        ];
        assert!(
            cfg(&[base[0], base[1], ("SITE_MAIL", "sendmail")]).is_err(),
            "needs a sender"
        );
        assert!(cfg(&[base[0], base[1], ("SITE_MAIL", "carrier-pigeon")]).is_err());
        assert!(cfg(&[base[0], base[1], ("SITE_TRUST_PROXY", "maybe")]).is_err());
        let c = cfg(&[
            base[0],
            base[1],
            ("SITE_MAIL", "sendmail"),
            ("SITE_MAIL_FROM", "site@example.org"),
        ])
        .expect("ok");
        assert_eq!(c.mail, MailSetting::Sendmail("/usr/sbin/sendmail".into()));
    }
}
