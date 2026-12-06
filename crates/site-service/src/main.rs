//! `site-service`: runs the API. Settings come from the environment (`deploy/RUNBOOK.md`).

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
    if let Err(e) = serve().await {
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
    if !cfg.cookie_secure {
        tracing::warn!(
            "SITE_COOKIE_SECURE=0: the session cookie is not Secure; local development only"
        );
    }

    let state = AppState::new(
        accounts,
        RateLimiter::new(clock.clone()),
        clock,
        &cfg.public_origin,
        cfg.trust_proxy,
        cfg.cookie_secure,
    );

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
    // Send what is still queued before exiting.
    tokio::task::spawn_blocking(move || queue.close())
        .await
        .map_err(|e| format!("closing the mail queue: {e}"))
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
