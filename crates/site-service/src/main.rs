//! `site-service`: runs the API. Settings come from the environment (`deploy/RUNBOOK.md`).
//!
//! `site-service biller-zone trust|revoke|token-logins|list [<zone-id>] [on|off]` manages the central biller's zone
//! passwords in `SITE_DATABASE` and exits. `site-service names <name>...` says which pilot names a
//! confirmed account holds (`taken <name>` or `free <name>` per line) and exits.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use site_accounts::{Accounts, Clock, Mailer, QueuedMailer, SystemClock};
use site_service::config::{Config, MailSetting};
use site_service::mailers::{LogMailer, OutboxMailer, SendmailMailer};
use site_service::ratelimit::RateLimiter;
use site_service::{AppState, router};

/// Emails waiting to go out before more are dropped. Rate limits keep real use far below this.
const MAIL_QUEUE: usize = 1024;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let done = match args.first().map(String::as_str) {
        None => serve().await,
        Some("biller-zone") => biller_zone(&args[1..]),
        Some("names") => names(&args[1..]),
        Some(other) => Err(format!(
            "unknown command {other:?}; run with no arguments to serve, \
             `biller-zone trust|revoke|token-logins|list [<zone-id>] [on|off]` or `names <name>...`"
        )),
    };
    if let Err(e) = done {
        tracing::error!("{e}");
        std::process::exit(1);
    }
}

async fn serve() -> Result<(), String> {
    let cfg = Config::from_lookup(|k| std::env::var(k).ok())?;
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let delivery: Arc<dyn Mailer> = match &cfg.mail {
        MailSetting::Sendmail(p) => Arc::new(SendmailMailer::new(p.clone(), cfg.mail_from.clone())),
        MailSetting::Outbox(d) => Arc::new(
            OutboxMailer::new(d.clone(), cfg.mail_from.clone())
                .map_err(|e| format!("SITE_MAIL outbox {}: {e}", d.display()))?,
        ),
        MailSetting::Log => {
            tracing::warn!(
                "SITE_MAIL=log: account emails are not sent, so nobody can confirm an address"
            );
            Arc::new(LogMailer)
        }
    };
    // Emails go out on their own thread, so no request waits on the mail program (and an address
    // with an account answers as fast as one without).
    let queue = Arc::new(
        QueuedMailer::new(delivery, MAIL_QUEUE)
            .map_err(|e| format!("starting the mail thread: {e}"))?,
    );
    let mailer: Arc<dyn Mailer> = queue.clone();
    let accounts = match &cfg.database {
        Some(p) => Accounts::open(p, &cfg.public_origin, clock.clone(), mailer),
        None => {
            tracing::warn!("SITE_DATABASE=:memory:: accounts are lost when the service stops");
            Accounts::in_memory(&cfg.public_origin, clock.clone(), mailer)
        }
    }
    .map_err(|e| format!("opening the database: {e}"))?;
    accounts.set_share_blocked(cfg.share_blocked.clone());
    // The central biller, on its own thread and UDP socket, over the same database file.
    let biller = match (cfg.biller_listen, &cfg.database) {
        (Some(addr), Some(path)) => {
            let b = site_biller::spawn(path, addr, clock.clone())
                .map_err(|e| format!("starting the biller on {addr}: {e}"))?;
            tracing::info!("central biller listening on {} (UDP)", b.addr());
            Some(b)
        }
        _ => None,
    };
    if !cfg.cookie_secure {
        tracing::warn!(
            "SITE_COOKIE_SECURE=0: the session cookie is not Secure; local development only"
        );
    }

    let mut state = AppState::new(
        accounts,
        RateLimiter::new(clock.clone()),
        clock.clone(),
        &cfg.public_origin,
        cfg.trust_proxy,
        cfg.cookie_secure,
    );
    // The zone link: zones dial in on /link/v1 (the proxy must pass WebSocket upgrades there).
    if let (Some(key), Some(path)) = (cfg.link_key.clone(), &cfg.database) {
        let link = site_link::Link::open(path, key, clock.clone())
            .map_err(|e| format!("opening the zone link: {e}"))?;
        state = state.with_link(Arc::new(link));
        tracing::info!("zone link on at /link/v1");
    }
    // The admin role: who is an admin comes from the admin file only, read now and on SIGHUP
    // (below, once the state is complete). Its names are resolved to account ids each time.
    let admins = Arc::new(match &cfg.admins {
        Some(p) => site_service::admin::Admins::load(p, state.accounts())?,
        None => site_service::admin::Admins::none(),
    });
    state = state.with_admins(admins.clone());
    if let Some(dir) = &cfg.admin_pages {
        state = state.with_admin_pages(dir.clone());
        tracing::info!("admin pages from {}", dir.display());
    }
    if let Some((dir, url)) = &cfg.uploads {
        let up = site_service::uploads::Uploads::new(dir.clone(), url, cfg.uploads_max)?;
        state = state.with_uploads(Arc::new(up));
        tracing::info!("owner uploads kept in {}, served at {url}", dir.display());
    }
    if let Some(path) = &cfg.features {
        // Bundles in plain HTTP only for a test stack: a site that is itself on loopback.
        let loopback = site_service::features::is_loopback_origin(&cfg.public_origin);
        state = state.with_catalogue(Arc::new(
            site_service::features::Catalogue::new(path).loopback_urls(loopback),
        ));
        if loopback {
            tracing::info!(
                "feature catalogue from {}; the site is on loopback, so bundle URLs may be loopback http:// too",
                path.display()
            );
        } else {
            tracing::info!("feature catalogue from {}", path.display());
        }
    }

    #[cfg(unix)]
    if cfg.admins.is_some() {
        let reload = state.clone();
        let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
            .map_err(|e| format!("listening for SIGHUP: {e}"))?;
        tokio::spawn(async move {
            while hup.recv().await.is_some() {
                let (a, st) = (admins.clone(), reload.clone());
                match tokio::task::spawn_blocking(move || a.reload(st.accounts())).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => {
                        tracing::error!(target: "admin", "{e}; the admin list is unchanged")
                    }
                    Err(e) => {
                        tracing::error!(target: "admin", "reloading the admins panicked: {e}")
                    }
                }
            }
        });
    }

    // Hourly housekeeping: unconfirmed accounts, held names, expired links and sessions.
    let tidy = state.clone();
    tokio::spawn(async move {
        let mut every = tokio::time::interval(Duration::from_secs(3600));
        loop {
            every.tick().await;
            let st = tidy.clone();
            match tokio::task::spawn_blocking(move || st.accounts().tidy()).await {
                Ok(Ok(n)) if n > 0 => tracing::info!("removed {n} unconfirmed accounts"),
                Ok(Ok(_)) => {}
                Ok(Err(e)) => tracing::warn!("housekeeping: {e}"),
                Err(e) => tracing::warn!("housekeeping panicked: {e}"),
            }
            if let Some(up) = tidy.uploads() {
                let st = tidy.clone();
                match tokio::task::spawn_blocking(move || up.tidy(st.accounts())).await {
                    Ok(Ok(n)) if n > 0 => tracing::info!("removed {n} old uploads"),
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => tracing::warn!("housekeeping (uploads): {e}"),
                    Err(e) => tracing::warn!("housekeeping panicked: {e}"),
                }
            }
            if let Some(link) = tidy.link() {
                match tokio::task::spawn_blocking(move || link.tidy()).await {
                    Ok(Ok(n)) if n > 0 => tracing::info!("removed {n} expired link codes"),
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => tracing::warn!("housekeeping (link codes): {e}"),
                    Err(e) => tracing::warn!("housekeeping panicked: {e}"),
                }
            }
        }
    });

    let listener = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .map_err(|e| format!("listening on {}: {e}", cfg.listen))?;
    tracing::info!(
        "site service {} listening on {}",
        env!("CARGO_PKG_VERSION"),
        cfg.listen
    );
    axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown())
    .await
    .map_err(|e| format!("serving: {e}"))?;
    if let Some(b) = biller {
        tokio::task::spawn_blocking(move || b.stop())
            .await
            .map_err(|e| format!("stopping the biller: {e}"))?;
    }
    // Send what is still queued before exiting.
    tokio::task::spawn_blocking(move || queue.close())
        .await
        .map_err(|e| format!("closing the mail queue: {e}"))
}

/// `biller-zone trust <id>` prints a new password for the zone (its old one stops working);
/// `revoke <id>` shuts the zone out; `token-logins <id> on|off` sets whether the biller honours
/// the zone's token logins; `list` shows every zone.
fn biller_zone(args: &[String]) -> Result<(), String> {
    let path = match std::env::var("SITE_DATABASE").as_deref() {
        Ok("") | Ok(":memory:") | Err(_) => {
            return Err("biller-zone needs SITE_DATABASE set to the database file".into());
        }
        Ok(p) => std::path::PathBuf::from(p),
    };
    // Brings the database to the current schema first.
    drop(
        site_accounts::store::Store::open(&path)
            .map_err(|e| format!("opening the database: {e}"))?,
    );
    let zones = site_biller::SiteZones::open(&path, Arc::new(SystemClock))
        .map_err(|e| format!("opening the database: {e}"))?;
    let usage = "usage: site-service biller-zone trust <zone-id> | revoke <zone-id> | \
                 token-logins <zone-id> on|off | list";
    match (args.first().map(String::as_str), args.get(1)) {
        (Some("trust"), Some(id)) if args.len() == 2 => {
            let pw = zones.trust(id).map_err(|e| e.to_string())?;
            println!(
                "Zone {id} is trusted. Put this in its global.conf, under [Billing]; it is not shown again:"
            );
            println!("Password = {pw}");
            Ok(())
        }
        (Some("revoke"), Some(id)) if args.len() == 2 => {
            if zones.revoke(id).map_err(|e| e.to_string())? {
                println!(
                    "Zone {id} is shut out: a running biller drops it within a few seconds, and it \
                     isn't let back in."
                );
                Ok(())
            } else {
                Err(format!("no trusted zone {id}"))
            }
        }
        (Some("token-logins"), Some(id)) if args.len() == 3 => {
            let on = match args[2].as_str() {
                "on" => true,
                "off" => false,
                _ => return Err(usage.into()),
            };
            if !zones.set_token_logins(id, on).map_err(|e| e.to_string())? {
                return Err(format!("no trusted zone {id}"));
            }
            if on {
                println!(
                    "The biller honours token logins from zone {id} once it reconnects: a running \
                     biller drops it within a few seconds, and the zone reconnects after its \
                     Billing:RetryInterval (180 s by default). The zone can then log in as any of \
                     its chat-token holders. If the zone was first trusted after the site service \
                     started, restart the service first."
                );
            } else {
                println!(
                    "The biller refuses token logins from zone {id} within a few seconds: a running \
                     biller drops the zone, which reconnects without the trust."
                );
            }
            Ok(())
        }
        (Some("list"), None) => {
            for z in zones.list().map_err(|e| e.to_string())? {
                match (z.revoked_at, z.token_logins) {
                    (None, false) => println!("{}\ttrusted since {}", z.zone_id, z.trusted_at),
                    (None, true) => println!(
                        "{}\ttrusted since {}, with token logins",
                        z.zone_id, z.trusted_at
                    ),
                    (Some(t), _) => println!("{}\trevoked at {t}", z.zone_id),
                }
            }
            Ok(())
        }
        _ => Err(usage.into()),
    }
}

/// `site-service names <name>...`.
fn names(args: &[String]) -> Result<(), String> {
    if args.is_empty() {
        return Err("usage: site-service names <name>...".into());
    }
    let path = match std::env::var("SITE_DATABASE").as_deref() {
        Ok("") | Ok(":memory:") | Err(_) => {
            return Err("names needs SITE_DATABASE set to the database file".into());
        }
        Ok(p) => std::path::PathBuf::from(p),
    };
    print!("{}", site_service::names::report(&path, args)?);
    Ok(())
}

async fn shutdown() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {},
        () = term => {},
    }
    tracing::info!("stopping");
}
