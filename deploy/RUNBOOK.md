# Runbook: hosting the site service

How to run your own copy. Every name below is a placeholder: `example.org` is your site,
`site-service` your service user, `/srv/site-service` your install folder. Nothing here is
specific to any real server.

## What you need

- a Linux host with systemd, a reverse proxy that terminates TLS (Caddy is shown), and SQLite's
  command-line tool for backups;
- a way to send mail through `sendmail`: a full MTA, or a relay such as msmtp configured with your
  mail provider's SMTP login (its credentials live in the relay's configuration, not here);
- the release binary: a release asset (below), or your own build (`cargo build --release -p site-service`).

## Fetch and verify a release

Each `v*` tag's GitHub release carries the Linux x86-64 binary, built by CI
(`.github/workflows/release.yml`) from that tag, and its SHA-256 checksum:

```bash
tag=v0.1.0
asset=site-service-$tag-x86_64-unknown-linux-gnu
gh release download "$tag" -R subspace-foundation/site-service -p "$asset" -p "$asset.sha256"
sha256sum -c "$asset.sha256"      # must print "$asset: OK"; install nothing otherwise
mv "$asset" site-service
```

Without `gh`, download both files from the release page. The tag is always the crate's version (the
workflow refuses any other). The binary links glibc dynamically, built on the oldest Ubuntu runner
GitHub offers; SQLite is built in. Other platforms: build from the tag.

## Install

```bash
useradd --system --home /srv/site-service --shell /usr/sbin/nologin site-service
install -d -o site-service -g site-service -m 750 /srv/site-service /srv/site-service/data
install -o root -g root -m 755 site-service /srv/site-service/site-service
```

`/etc/site-service.env` (owner root, group site-service, mode 640):

```bash
SITE_LISTEN=127.0.0.1:8480
SITE_DATABASE=/srv/site-service/data/site.db
SITE_PUBLIC_ORIGIN=https://example.org
SITE_MAIL=sendmail                 # or sendmail:/path/to/sendmail
SITE_MAIL_FROM=accounts@example.org
SITE_TRUST_PROXY=1                 # the proxy below is on the same host and sets X-Forwarded-For
```

| Setting | Default | Meaning |
|---|---|---|
| `SITE_LISTEN` | `127.0.0.1:8480` | Address to listen on. Keep it on loopback. |
| `SITE_DATABASE` | (required) | SQLite file, or `:memory:` for a throwaway run. |
| `SITE_PUBLIC_ORIGIN` | (required) | Scheme and host only. Used in email links and the `Origin` check. |
| `SITE_MAIL` | `log` | `sendmail[:<path>]`, `outbox:<dir>` (files, for development) or `log` (nothing is sent). |
| `SITE_MAIL_FROM` | (required to send) | Sender address of account emails. |
| `SITE_TRUST_PROXY` | `0` | Take the client address from the last `X-Forwarded-For` entry. Only behind a proxy on the same host. |
| `SITE_COOKIE_SECURE` | `1` | `0` only for plain-HTTP local development. |
| `SITE_LINK_KEY` | (off) | 64 hex digits (`openssl rand -hex 32`) sealing zone-link secrets in the database. Turns on `/link/v1` and the zone routes. Needs `SITE_DATABASE` to be a file. Keep it out of backups of the database; losing it unlinks every zone (each must be linked again). |
| `SITE_FEATURES` | (off) | Path to the Hub's built `features.json`, the feature catalogue. The only bundles the site relays feature installs and updates for, and what `/api/me/zones/{zone_id}/catalogue` lists. Read again when the file changes. |
| `SITE_ADMINS` | (off: no admins) | Path to the admin file: one entry per line, blank lines and `#` comments skipped. A line of digits only is an account id; any other line is a pilot name (any case), which is looked up when the file is read and stands for the account holding it then. Admin is by account id only, so a name later released or signed up by someone else makes no one else an admin; a name no account holds is a bad line. The file is read at start, where a file that can't be read or has a bad line stops the service, and on `systemctl kill -s HUP site-service`, where a bad file is logged and the old list kept. The only way to make or remove an admin: see "Changing the admins" below. |
| `SITE_ADMIN_PAGES` | (off) | Folder of admin pages, `<page>.html`, served by `/api/admin/pages/{page}` to admins only. Read on each request. Keep it outside the public site's folder: these pages are never part of the static build. |
| `SITE_UPLOADS` | (off) | Folder for owner uploads (maps, level files, cosmetic packs for owned arenas; made if missing). Needs `SITE_UPLOADS_URL`. Keep it outside the public site's folder and off any static server: only the service serves it, as downloads. |
| `SITE_UPLOADS_URL` | (off) | Public base the uploads are served under, on a host other than the site's, for example `https://files.example.org/u`. Route that host's `/u/` (and nothing else) to the service's `/u/`, passing the `Host` header on: `/u/` answers only that host. Zones list the host in `[Arenas] Sources` to fetch from it. |
| `SITE_UPLOADS_MAX` | `2G` | The most all uploads together may hold (`K`, `M`, `G`: powers of 1024). Past it, or with less than 1 GiB free on the folder's disk, uploads are refused until old ones expire. |
| `SITE_SHIPLAB_SHARE_BLOCKED` | (none) | Provider ids, separated by commas, whose output the Foundry does not share because their terms do not allow it (`409 provider_terms`). Such files still may be kept in the Armory. See "Credits" in `docs/api.md`. |
| `SITE_SHIPLAB_WORKER_URL` | (off) | The Ship Lab worker's private HTTP origin, in the form `http://host:port/` only: no https, no path or query, and an IPv6 address in brackets, for example `http://[::1]:8000/`. Unset means no Ship Lab: its routes answer 404. |
| `SITE_BILLER_LISTEN` | (off) | UDP `address:port` for the central biller, for example `0.0.0.0:1850`. Needs `SITE_DATABASE` to be a file. See "The central biller". |
| `RUST_LOG` | `info` | Log filter. |

`/etc/systemd/system/site-service.service`:

```ini
[Unit]
Description=Site service
After=network-online.target

[Service]
User=site-service
Group=site-service
EnvironmentFile=/etc/site-service.env
ExecStart=/srv/site-service/site-service
Restart=on-failure
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
ReadWritePaths=/srv/site-service/data

[Install]
WantedBy=multi-user.target
```

If the mail relay keeps a queue or log, add its folders to `ReadWritePaths`.

### Mail through an SMTP relay (msmtp)

The service hands each email to `sendmail -t -i` and never sees a mail password. The simplest
`sendmail` is msmtp relaying to your provider's SMTP server. With Resend, for example:

```bash
apt install msmtp msmtp-mta          # msmtp-mta provides /usr/sbin/sendmail
groupadd --system msmtp 2>/dev/null || true
usermod -aG msmtp site-service
```

`/etc/msmtprc` (owner root, group msmtp, mode 640):

```text
defaults
auth           on
tls            on
tls_trust_file /etc/ssl/certs/ca-certificates.crt
syslog         LOG_MAIL

account        provider
host           smtp.resend.com
port           587
from           accounts@example.org
user           resend
password       <YOUR_RESEND_API_KEY>

account default : provider
```

- The sender's domain (`example.org` here) must be verified with the provider, or it refuses the
  email. Set `SITE_MAIL_FROM` to the same address as `from`.
- Use a key that can only send. Type it into the file on the server; never commit it.
- Any other provider works the same way: change `host`, `port`, `user` and `password`.
- Test as the service user: `printf 'To: you@example.org\nSubject: test\n\nhello\n' | sudo -u site-service /usr/sbin/sendmail -t -i`,
  then `journalctl -t msmtp` for the result.

```bash
systemctl daemon-reload && systemctl enable --now site-service
curl -s http://127.0.0.1:8480/api/health
```

## The proxy

The API must be on the same origin as the site's pages (the cookie is host-only and there is no
CORS). In Caddy, inside the site's block:

```
example.org {
    handle /api/* {
        reverse_proxy 127.0.0.1:8480
    }
    # Zones dial in here (WebSocket); Caddy passes the upgrade through.
    handle /link/* {
        reverse_proxy 127.0.0.1:8480
    }
    # ... the static site
}
```

Caddy sets `X-Forwarded-For` itself and replaces what the client sent, which is what
`SITE_TRUST_PROXY=1` relies on. With another proxy, make sure it does the same.

## The central biller

With `SITE_BILLER_LISTEN` set, the service also runs a biller (the classic SSC billing protocol,
over UDP) that zones log players in through, with the site's pilot names and passwords
(`docs/design/central-biller.md`). Open that UDP port in the firewall only to the zones that use it.

Each zone gets its own password, made by the service and shown once:

```bash
SITE_DATABASE=/srv/site-service/data/site.db /srv/site-service/site-service biller-zone trust zone-a
```

Put the printed `Password = ...` line in that zone's `global.conf` under `[Billing]`, with `IP` and
`Port` pointing at the biller. Running `trust` again for the same zone gives it a new password; the
old one stops working at the zone's next connect. `biller-zone revoke zone-a` shuts the zone out,
and `biller-zone list` shows every zone. In this protocol a zone sees each player's password on its
way to the biller, so trust only zones whose operators you trust with them.

A zone that lets site accounts log in with a chat token through its webstatus bridge (its
`[Billing] TrustedLogins = 1`) also needs **token-login trust** here, which is off for every zone
until you set it:

```bash
SITE_DATABASE=/srv/site-service/data/site.db /srv/site-service/site-service biller-zone token-logins zone-a on
```

`off` takes it away. A new password keeps it, and `revoke` clears it. The running service reads
the zone table every two seconds and drops a connected zone whose password, revocation or
token-login trust changed, so `off`, `revoke` and a new password cut a connected zone off within a
few seconds, with no restart. The zone reconnects by itself after its `Billing:RetryInterval`
(180 s by default) and is checked again, so `on` reaches it then. A change undone between two reads (two seconds) is not seen: token logins set `on`, the zone
reconnecting by itself, and `off` again before the next read leaves it connected with the trust
until its next connect. The biller reads which zones may have it when the
service starts, so for a zone first trusted after the last start, restart the service before its token
logins work. A zone with token-login trust can log in as any player who has a chat token, with no
password, so give it only to a zone whose operators you trust with every account that plays there.

A zone on the biller gives staff rights by name (its `staff.conf`), so whoever holds a name on the
site holds those rights there. Before moving a zone onto the biller, make sure each of its staff
names is held by the right confirmed account. `names` says which are taken, never by whom:

```bash
SITE_DATABASE=/srv/site-service/data/site.db /srv/site-service/site-service names Alice Bob
```

It prints `taken <name>` or `free <name>` for each name. A name held by an account that has not
confirmed its address counts as free, because it cannot log in. It opens the database read-only
and never makes or upgrades it, so a wrong `SITE_DATABASE`, or a database the service has not
opened since its last upgrade, is an error rather than a site where every name is free. Control
characters in a name are shown escaped (`\u{1b}`).

## Backups

The database is one SQLite file in WAL mode. Copy it consistently while the service runs:

```bash
sqlite3 /srv/site-service/data/site.db ".backup '/var/backups/site-$(date -u +%Y%m%dT%H%M%SZ).db'"
```

Keep backups private: they hold email addresses and password hashes.

The biller keeps its rows (play time, banners, squads, scores, zone passwords) in the same file.

## Upgrades and rollback

1. Back up the database (above).
2. Keep the running binary: `cp /srv/site-service/site-service /srv/site-service/site-service.prev`.
3. Install the new binary, `systemctl restart site-service`, check `/api/health` and the log.
4. To roll back: put `site-service.prev` back and restart. If the new version migrated the database
   (its log says so, and an older binary refuses a newer schema), also stop the service and put the
   backup from step 1 back. Anything written since is lost.

## Changing the admins

Write the new list to a file beside the admin file, move it into place in one step, then tell
the service to read it:

```sh
sudo install -m 640 -o root -g site-service admins.new /etc/site-service.admins.new
sudo mv /etc/site-service.admins.new /etc/site-service.admins
sudo systemctl kill -s HUP site-service
journalctl -u site-service -n 5    # "admins loaded", with the account ids now admins
```

`mv` replaces the file whole, so the service never reads a half-written one. Use the paths your
`SITE_ADMINS` names. Check the log: each listed name is shown with the account id it stands for.
If the file has a bad line, or names a pilot nobody holds, the log says which line, and the old
list stays in force until a good file is read. Prefer account ids for anyone who changes names
often; a name is looked up again only when the file is next read.

## Logs

`journalctl -u site-service`. Logs never contain passwords, tokens or email bodies. The `admin`
target logs the admin list each time it is read and each admin page request by a signed-in
account; requests from signed-out visitors are logged only at `debug`. Page names from the URL
are logged quoted, with control characters escaped.
