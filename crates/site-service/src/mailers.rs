//! Where account emails go.
//!
//! - **sendmail**: hands each email to the host's `sendmail` program (`-t -i`), so any mail
//!   transfer agent works: a full MTA, or a relay such as msmtp configured with a provider's SMTP
//!   login. The provider's credentials then live in the relay's own configuration, never in this
//!   service. This is the production choice.
//! - **outbox**: writes each email as a file in a folder, for local development or for a separate
//!   delivery program to pick up.
//! - **log**: logs that an email would have been sent, without its body (which holds a
//!   single-use link). For trying the API out only: nobody can confirm an address with it.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use site_accounts::{Error, Mail, Mailer};

/// Formats an email as an RFC 5322 message. Header values come from checked addresses and fixed
/// subjects, but line breaks are refused anyway, so no header can be injected.
fn message(from: &str, mail: &Mail) -> Result<String, Error> {
    for v in [from, &mail.to, &mail.subject] {
        if v.contains(['\r', '\n']) {
            tracing::error!(target: "mail", "refused an email with a line break in a header");
            return Err(Error::Internal);
        }
    }
    let body = mail.body.replace("\r\n", "\n").replace('\n', "\r\n");
    Ok(format!(
        "From: {from}\r\nTo: {to}\r\nSubject: {subject}\r\nMIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: 8bit\r\n\r\n{body}",
        to = mail.to,
        subject = mail.subject,
    ))
}

/// Sends through the host's `sendmail`.
pub struct SendmailMailer {
    program: PathBuf,
    from: String,
}

impl SendmailMailer {
    /// A mailer that runs `program` and sends from `from`.
    pub fn new(program: PathBuf, from: String) -> Self {
        Self { program, from }
    }
}

impl Mailer for SendmailMailer {
    fn send(&self, mail: Mail) -> Result<(), Error> {
        let msg = message(&self.from, &mail)?;
        let fail = |what: &str, e: &dyn std::fmt::Display| {
            tracing::error!(target: "mail", "sendmail {what}: {e}");
            Error::Internal
        };
        let mut child = Command::new(&self.program)
            .args(["-t", "-i"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| fail("could not start", &e))?;
        child
            .stdin
            .take()
            .ok_or(Error::Internal)?
            .write_all(msg.as_bytes())
            .map_err(|e| fail("write", &e))?;
        let out = child.wait_with_output().map_err(|e| fail("wait", &e))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(fail("failed", &format!("{}: {}", out.status, err.trim())));
        }
        Ok(())
    }
}

/// Writes each email to a file in a folder.
pub struct OutboxMailer {
    dir: PathBuf,
    from: String,
    seq: AtomicU64,
}

impl OutboxMailer {
    /// A mailer writing into `dir` (created if missing).
    pub fn new(dir: PathBuf, from: String) -> std::io::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            from,
            seq: AtomicU64::new(0),
        })
    }
}

impl Mailer for OutboxMailer {
    fn send(&self, mail: Mail) -> Result<(), Error> {
        let msg = message(&self.from, &mail)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let n = self.seq.fetch_add(1, Ordering::SeqCst);
        let path = self.dir.join(format!("{now}-{n}.eml"));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600); // the body holds single-use links
        }
        opts.open(&path)
            .and_then(|mut f| f.write_all(msg.as_bytes()))
            .map_err(|e| {
                tracing::error!(target: "mail", "writing to the outbox: {e}");
                Error::Internal
            })
    }
}

/// Logs that an email would go out, and drops it.
pub struct LogMailer;

impl Mailer for LogMailer {
    fn send(&self, mail: Mail) -> Result<(), Error> {
        tracing::info!(target: "mail", subject = %mail.subject, "email not sent (SITE_MAIL=log)");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mail() -> Mail {
        Mail {
            to: "pilot@example.org".into(),
            subject: "Confirm your email address".into(),
            body: "line one\nline two\n".into(),
        }
    }

    #[test]
    fn messages_have_crlf_headers_and_body() {
        let m = message("site@example.org", &mail()).expect("message");
        assert!(m.starts_with("From: site@example.org\r\nTo: pilot@example.org\r\n"));
        assert!(m.ends_with("\r\n\r\nline one\r\nline two\r\n"));
    }

    #[test]
    fn a_line_break_in_a_header_is_refused() {
        let mut m = mail();
        m.to = "pilot@example.org\r\nBcc: someone@example.org".into();
        assert_eq!(message("site@example.org", &m), Err(Error::Internal));
    }

    #[test]
    fn the_outbox_writes_one_private_file_per_email() {
        let dir = std::env::temp_dir().join(format!("site-outbox-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ob = OutboxMailer::new(dir.clone(), "site@example.org".into()).expect("outbox");
        ob.send(mail()).expect("one");
        ob.send(mail()).expect("two");
        let files: Vec<_> = std::fs::read_dir(&dir).expect("dir").collect();
        assert_eq!(files.len(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let f = files[0].as_ref().expect("entry").path();
            assert_eq!(
                std::fs::metadata(f).expect("meta").permissions().mode() & 0o777,
                0o600
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn sendmail_gets_the_message_on_stdin() {
        let dir = std::env::temp_dir().join(format!("site-sendmail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let got = dir.join("got.eml");
        let fake = dir.join("sendmail");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\n[ \"$1 $2\" = \"-t -i\" ] || exit 9\ncat > '{}'\n",
                got.display()
            ),
        )
        .expect("fake");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        SendmailMailer::new(fake.clone(), "site@example.org".into())
            .send(mail())
            .expect("send");
        assert!(
            std::fs::read_to_string(&got)
                .expect("read")
                .contains("To: pilot@example.org\r\n")
        );

        std::fs::write(
            &fake,
            "#!/bin/sh\ncat >/dev/null\necho refused >&2\nexit 75\n",
        )
        .expect("fake");
        assert_eq!(
            SendmailMailer::new(fake, "site@example.org".into()).send(mail()),
            Err(Error::Internal)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
