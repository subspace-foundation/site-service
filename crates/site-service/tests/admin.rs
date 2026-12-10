//! The admin role, set in the admin file only, and the admin pages: a signed-in admin gets a
//! page; anyone else (signed out, a normal account, an admin since removed) gets the same 404 as
//! a path that does not exist. Admin is by account id: a listed pilot name counts for the
//! account that held it when the file was read, and for no one else.

#[path = "admin/site.rs"]
mod site;

use std::sync::Arc;

use axum::http::{Method, StatusCode, header};
use serde_json::{Value, json};
use site::*;
use site_accounts::{Accounts, ManualClock, MemoryMailer};
use site_service::admin::Admins;
use site_service::ratelimit::RateLimiter;
use site_service::{AppState, router};

#[tokio::test]
async fn only_a_configured_admin_gets_the_page_everyone_else_a_plain_404() {
    let s = Site::new();
    let (admin, _) = s.member("Vega", "vega@example.org").await;
    let (normal, _) = s.member("Nova", "nova@example.org").await;
    s.set("# the site's admins\nVega\n");

    let (status, body, headers) = s.page(Some(&admin)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, Value::String(GUIDE.into()));
    assert!(
        headers[header::CONTENT_TYPE]
            .to_str()
            .expect("type")
            .starts_with("text/html")
    );
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");

    for (who, session) in [
        ("signed out", None),
        ("a normal account", Some(normal.as_str())),
        ("a session that is no longer good", Some("not-a-session")),
    ] {
        let (status, body, _) = s.page(session).await;
        assert_eq!(
            (status, body),
            s.missing(session).await,
            "{who}: the same answer as a path that does not exist"
        );
    }
    assert_eq!(s.is_admin(&admin).await, true);
    assert_eq!(s.is_admin(&normal).await, false);
}

#[tokio::test]
async fn an_admin_may_be_listed_by_account_id_and_names_match_without_case() {
    let s = Site::new();
    let (by_id, id) = s.member("Orion", "orion@example.org").await;
    let (by_name, _) = s.member("Lyra Star", "lyra@example.org").await;
    // an all-digit line is an account id; any other is a pilot name, in any case
    s.set(&format!("{id}\nlyra star\n"));
    assert_eq!(s.page(Some(&by_id)).await.0, StatusCode::OK);
    assert_eq!(s.page(Some(&by_name)).await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_reload_picks_up_admins_added_and_removed() {
    let s = Site::new();
    let (vega, _) = s.member("Vega", "vega@example.org").await;
    let (nova, _) = s.member("Nova", "nova@example.org").await;
    s.set("Vega\n");
    assert_eq!(s.page(Some(&nova)).await.0, StatusCode::NOT_FOUND);
    // until the reload, the file's new text changes nothing
    s.set_admins("Nova\n");
    assert_eq!(s.page(Some(&vega)).await.0, StatusCode::OK);
    assert_eq!(s.reload(), Ok(1));
    assert_eq!(s.page(Some(&nova)).await.0, StatusCode::OK);
    // the removed admin, still signed in, gets the plain 404
    let (status, body, _) = s.page(Some(&vega)).await;
    assert_eq!((status, body), s.missing(Some(&vega)).await);
    assert_eq!(s.is_admin(&vega).await, false);
    assert_eq!(s.is_admin(&nova).await, true);
}

#[tokio::test]
async fn a_bad_admin_file_is_refused_and_a_reload_keeps_the_last_good_list() {
    let s = Site::new();
    let (vega, _) = s.member("Vega", "vega@example.org").await;
    s.set("Vega\n");
    s.set_admins("Vega\nnot/a name\n");
    let e = s.reload().expect_err("refused");
    assert!(e.contains("line 2"), "{e}");
    assert_eq!(s.page(Some(&vega)).await.0, StatusCode::OK, "unchanged");
    std::fs::remove_file(s.dir.0.join("admins")).expect("rm");
    assert!(s.reload().is_err());
    assert_eq!(s.page(Some(&vega)).await.0, StatusCode::OK, "unchanged");
    // and at start a bad file stops the service
    let bad = s.dir.0.join("bad");
    std::fs::write(&bad, "\u{1}\n").expect("bad");
    assert!(Admins::load(&bad, s.state.accounts()).is_err());
}

#[tokio::test]
async fn an_admin_gets_404_for_a_page_that_is_not_there() {
    let s = Site::new();
    let (vega, _) = s.member("Vega", "vega@example.org").await;
    s.set("Vega\n");
    for path in [
        "/api/admin/pages/no-such-page",
        "/api/admin/pages/..%2Fadmins",
        "/api/admin/pages/Running-The-Site",
        "/api/admin/pages/running-the-site.html",
    ] {
        let (status, ..) = s.send(Method::GET, path, None, Some(&vega)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn a_site_without_an_admin_file_has_no_admins() {
    let clock = Arc::new(ManualClock::at(1_800_000_000));
    let mail = Arc::new(MemoryMailer::new());
    let accounts = Accounts::in_memory(ORIGIN, clock.clone(), mail.clone()).expect("accounts");
    let state = AppState::new(
        accounts,
        RateLimiter::new(clock.clone()),
        clock.clone(),
        ORIGIN,
        true,
        true,
    );
    let s = Site {
        app: router(state.clone()),
        state,
        clock,
        mail,
        admins: Arc::new(Admins::none()),
        dir: Dir(std::env::temp_dir().join("site-admin-none-unused")),
    };
    let (session, _) = s.member("Vega", "vega@example.org").await;
    assert_eq!(s.is_admin(&session).await, false);
    assert_eq!(s.page(Some(&session)).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_listed_name_nobody_holds_is_refused_and_signing_it_up_makes_no_admin() {
    let s = Site::new();
    let (vega, _) = s.member("Vega", "vega@example.org").await;
    s.set("Vega\n");
    s.set_admins("Vega\nGhost\n");
    let e = s.reload().expect_err("an unheld name is refused");
    assert!(e.contains("line 2") && e.contains("Ghost"), "{e}");
    // whoever signs the name up afterwards is not an admin: the list was kept as it was
    let (ghost, _) = s.member("Ghost", "ghost@example.org").await;
    assert_eq!(s.page(Some(&ghost)).await.0, StatusCode::NOT_FOUND);
    assert_eq!(s.is_admin(&ghost).await, false);
    assert_eq!(s.page(Some(&vega)).await.0, StatusCode::OK);
    // and at start such a file stops the service
    let bad = s.dir.0.join("unheld");
    std::fs::write(&bad, "Nobody Here\n").expect("file");
    let e = Admins::load(&bad, s.state.accounts()).expect_err("refused");
    assert!(e.contains("no account holds"), "{e}");
}

#[tokio::test]
async fn a_name_released_and_taken_by_another_account_makes_no_one_else_admin() {
    let s = Site::new();
    let (vega, vega_id) = s.member("Vega", "vega@example.org").await;
    s.set("Vega\n");
    // Vega takes a new name and lets "Vega" go
    let (st, b, ..) = s
        .send(
            Method::POST,
            "/api/me/names",
            Some(json!({"name": "Altair"})),
            Some(&vega),
        )
        .await;
    assert!(st.is_success(), "{b}");
    let (st, b, ..) = s
        .send(Method::DELETE, "/api/me/names/Vega", None, Some(&vega))
        .await;
    assert!(st.is_success(), "{b}");
    // past the 30-day hold, another account takes the name
    s.clock.advance(31 * 24 * 3600);
    // (signing in again, in case the old session ran out over the 31 days)
    let (st, b, _, cookie) = s
        .send(
            Method::POST,
            "/api/sessions",
            Some(json!({"login": "Altair", "password": PW})),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let vega = cookie.expect("session");
    let (thief, thief_id) = s.member("Vega", "thief@example.org").await;
    assert_ne!(thief_id, vega_id);
    // the account the name resolved to stays the admin; the new holder is not one
    assert_eq!(s.page(Some(&vega)).await.0, StatusCode::OK);
    assert_eq!(s.is_admin(&vega).await, true);
    let (status, body, _) = s.page(Some(&thief)).await;
    assert_eq!((status, body), s.missing(Some(&thief)).await);
    assert_eq!(s.is_admin(&thief).await, false);
}
