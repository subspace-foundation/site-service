//! `site-service names`: a name is taken only when a confirmed account holds it.

use std::sync::Arc;

use site_accounts::{Accounts, ManualClock, MemoryMailer, mail};

#[test]
fn names_held_by_confirmed_accounts_are_taken() {
    let dir = std::env::temp_dir().join(format!("site-service-names-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("site.db");
    let mail = Arc::new(MemoryMailer::new());
    let accounts = Accounts::open(
        &path,
        "https://example.org",
        Arc::new(ManualClock::at(1_800_000_000)),
        mail.clone(),
    )
    .expect("open");
    accounts
        .sign_up("Nova", "nova@example.org", "correct horse")
        .expect("sign up");
    let t = mail
        .last_token("nova@example.org", mail::CONFIRM_PATH)
        .expect("link");
    accounts.verify_email(&t).expect("verify");
    accounts
        .sign_up("Drift", "drift@example.org", "battery staple")
        .expect("sign up, not confirmed");

    let names: Vec<String> = ["Nova", "nova ", "Drift", "Nobody"]
        .map(String::from)
        .to_vec();
    let report = site_service::names::report(&path, &names).expect("report");
    assert_eq!(
        report, "taken Nova\ntaken nova \nfree Drift\nfree Nobody\n",
        "names match as the site matches them; an unconfirmed account's name cannot log in"
    );
    assert!(site_service::names::report(&dir.join("missing/site.db"), &names).is_err());

    // A wrong path in an existing folder is an error, and no file is made there.
    let wrong = dir.join("wrong.db");
    let e = site_service::names::report(&wrong, &names).expect_err("a missing file");
    assert!(e.contains("read-only"), "{e}");
    assert!(!wrong.exists(), "the file was not created");

    // A database at another schema (an empty one, here) is refused, not read as an empty site.
    std::fs::write(&wrong, b"").expect("empty file");
    let e = site_service::names::report(&wrong, &names).expect_err("schema 0");
    assert!(e.contains("schema 0"), "{e}");
    assert_eq!(
        std::fs::metadata(&wrong).expect("meta").len(),
        0,
        "nothing was written"
    );

    // Control characters are shown escaped, one line per name.
    let odd = vec!["No\nva\u{1b}[2J".to_string()];
    assert_eq!(
        site_service::names::report(&path, &odd).expect("report"),
        "free No\\u{a}va\\u{1b}[2J\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
