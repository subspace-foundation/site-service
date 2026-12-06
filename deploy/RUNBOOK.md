# Runbook: hosting the site service

How to run your own copy. Every name below is a placeholder: `example.org` is your site,
`site-service` your service user, `/srv/site-service` your install folder. Nothing here is
specific to any real server.

## What you need

- a Linux host with systemd, a reverse proxy that terminates TLS (Caddy is shown), and SQLite's
  command-line tool for backups;
- a way to send mail through `sendmail`: a full MTA, or a relay such as msmtp configured with your
  mail provider's SMTP login (its credentials live in the relay's configuration, not here);
- the release binary (`cargo build --release -p site-service`, or a release asset built by CI).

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
    # ... the static site
}
```

Caddy sets `X-Forwarded-For` itself and replaces what the client sent, which is what
`SITE_TRUST_PROXY=1` relies on. With another proxy, make sure it does the same.

## Backups

The database is one SQLite file in WAL mode. Copy it consistently while the service runs:

```bash
sqlite3 /srv/site-service/data/site.db ".backup '/var/backups/site-$(date -u +%Y%m%dT%H%M%SZ).db'"
```

Keep backups private: they hold email addresses and password hashes.

## Upgrades and rollback

1. Back up the database (above).
2. Keep the running binary: `cp /srv/site-service/site-service /srv/site-service/site-service.prev`.
3. Install the new binary, `systemctl restart site-service`, check `/api/health` and the log.
4. To roll back: put `site-service.prev` back and restart. If the new version migrated the database
   (its log says so, and an older binary refuses a newer schema), also stop the service and put the
   backup from step 1 back. Anything written since is lost.

## Logs

`journalctl -u site-service`. Logs never contain passwords, tokens or email bodies.
