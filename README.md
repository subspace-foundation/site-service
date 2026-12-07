# site-service

The SubSpace Foundation site service: the JSON API behind the Hub's account pages, and later
"My zones", the zone link and the central biller. Rust, one program, one SQLite database. It runs
on loopback behind a reverse proxy that serves the static site on the same origin.

**State:** the first slice, Foundation accounts. See [`docs/api.md`](docs/api.md) for the API and
[`docs/design/`](docs/design) for how it is built and what comes next.

## Layout

| Path | What |
|---|---|
| `crates/site-accounts` | Accounts: the rules for pilot names, emails and passwords; Argon2id hashes; single-use links; sessions; SQLite storage. No HTTP. |
| `crates/site-service` | The program: settings, the HTTP API (axum), rate limits, mail delivery. |
| `docs/api.md` | The HTTP API. |
| `docs/design/accounts.md` | The account model and its security decisions. |
| `docs/design/central-biller.md` | How the central biller will use these accounts (designed, not built). |
| `docs/design/zone-link.md` | How the zone link will attach to them (designed, not built). |
| `deploy/RUNBOOK.md` | How to host your own copy. |

## Building and testing

The central biller's engine, `oss-biller`, comes from a sibling checkout of oss-server, which needs
oss-core beside it. Check out oss-server at the commit in `oss-server.rev`, and oss-core at the
commit in that oss-server's `oss-core.rev`, so the three folders sit side by side:

```bash
git clone https://github.com/subspace-foundation/oss-server ../oss-server
git -C ../oss-server checkout "$(head -n 1 oss-server.rev)"
git clone https://github.com/subspace-foundation/oss-core ../oss-core
git -C ../oss-core checkout "$(head -n 1 ../oss-server/oss-core.rev)"
```

Then:

```bash
cargo test --workspace
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo deny check
```

Run it locally (plain HTTP, emails written to a folder):

```bash
SITE_DATABASE=:memory: SITE_PUBLIC_ORIGIN=http://localhost:8480 SITE_COOKIE_SECURE=0 \
SITE_MAIL=outbox:./outbox SITE_MAIL_FROM=site@localhost cargo run
```

## Releases

Bump `[workspace.package] version` in `Cargo.toml` through a pull request, then tag that commit on
`main` `v<version>` and push the tag. `.github/workflows/release.yml` builds the Linux x86-64
binary and attaches it, with its `.sha256`, to the tag's release. A tag that is not the crate's
version is refused (`deploy/package-release.sh --check <tag>` says so before you push).
`deploy/RUNBOOK.md` says how to fetch and verify it.

## Licence

GPL-2.0-or-later, like the Open SubSpace server. See `LICENSE`.
