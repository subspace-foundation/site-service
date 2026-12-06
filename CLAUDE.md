# site-service: agent conventions

Rust service behind the SubSpace Foundation Hub. Licence **GPL-2.0-or-later**.

- This repository is part of the public organisation's work. Nothing private goes in: no personal
  names, server addresses, hostnames other than `example.org`, secrets, or names of private
  repositories, notes or tools. Deploy specifics belong to whoever hosts it; the generic runbook
  uses placeholders only.
- `site-accounts` stays free of HTTP; `site-service` is the only crate that knows about axum.
- Every behaviour change comes with a test. The full gate is in `README.md` ("Building and
  testing") and is what CI runs.
- Messages to people follow the site's voice: plain adult sentences, no exclamation marks, say
  what happened and what to do. Never say whether an email address has an account.
- Password hashes stay Argon2id PHC strings with the parameters in `secret.rs`, the same format
  oss-server's biller uses: the central biller design depends on it.
