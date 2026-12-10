//! Admin refusals are logged safely: a page name cannot forge a log line, and signed-out tries
//! log at debug.
//!
//! This is its own test binary, with this one test, on purpose. The log is caught with a
//! subscriber set for this thread only, and tracing caches whether each log call is wanted
//! across all threads: a test on another thread with no subscriber that reaches the same log
//! calls at the moment this one sets its subscriber can leave them cached as unwanted, and
//! the line is then never written. Alone in its binary, nothing else reaches them.

#[path = "admin/site.rs"]
#[allow(dead_code)]
mod site;

use std::io::Write;
use std::sync::{Arc, Mutex};

use axum::http::Method;
use site::Site;

/// Log lines written while `f` runs, at debug and up.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log").extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_page_name_cannot_forge_a_log_line_and_signed_out_tries_log_at_debug() {
    let s = Site::new();
    let (nova, _) = s.member("Nova", "nova@example.org").await;
    let log = Captured::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let path =
        "/api/admin/pages/x%0A2030-01-01T00:00:00Z%20INFO%20admin:%20admin%20page%20served=true";
    {
        let _g = tracing::subscriber::set_default(subscriber);
        s.send(Method::GET, path, None, Some(&nova)).await;
        s.send(Method::GET, path, None, None).await;
    }
    let text = String::from_utf8(log.0.lock().expect("log").clone()).expect("utf-8");
    let lines: Vec<&str> = text.lines().filter(|l| l.contains("admin")).collect();
    assert_eq!(lines.len(), 2, "one line per request, none forged:\n{text}");
    for l in &lines {
        assert!(l.contains(r"x\n2030"), "the newline is escaped: {l}");
    }
    assert!(
        lines[0].contains(" INFO ") && lines[0].contains("not an admin"),
        "{}",
        lines[0]
    );
    assert!(
        lines[1].contains(" DEBUG ") && lines[1].contains("not signed in"),
        "{}",
        lines[1]
    );
}
