# Deploying a LYNX application

LYNX serves plain HTTP only. In production it listens on loopback, and a reverse proxy in front of it handles HTTPS.

This guide assumes one Linux server with systemd. The configuration examples have not been run on a real server: treat them as a starting point.

## 1. Build

On a Linux machine with Rust and a C compiler (SQLite is built from source):

```bash
cargo build --release --locked -p app
```

## 2. Lay out the server

```text
/opt/lynx/
  app          target/release/app
  config/      your settings
  templates/   the application's templates and their assets/
  public/      the application's own static files, if it has any
  system/      the SQLite database; the only folder the application writes to
```

Module templates, assets and migrations are compiled into the binary. `config/`, `templates/` and `public/` are read from disk.

```bash
sudo useradd --system --home /opt/lynx --shell /usr/sbin/nologin lynx
sudo install -d /opt/lynx /etc/lynx
sudo install -m 755 target/release/app /opt/lynx/app
sudo cp -r config templates /opt/lynx/
[ -d public ] && sudo cp -r public /opt/lynx/
sudo install -d -o lynx -g lynx -m 700 /opt/lynx/system
```

The default database URL, `sqlite://system/app.db`, is relative to the **working directory**, so always run `app` from `/opt/lynx`.

## 3. The application key

The key signs CSRF tokens and encrypts values. `serve` refuses to start in production without it.

```bash
cd /opt/lynx
sudo install -m 600 /dev/null /etc/lynx/env
echo "APP_KEY=$(/opt/lynx/app security:key)" | sudo tee /etc/lynx/env > /dev/null
```

Do this once. Keep a copy of the key somewhere other than this server: without it, encrypted values cannot be read. To replace a key, put the old one in `APP_PREVIOUS_KEYS` (see the README).

Do not set `APP_ENV=development` on a server.

To send mail, which users also need to reset a forgotten password, set `url = "https://yourdomain.example"` in `config/app.toml`, set `transport = "smtp"`, `[from]` and `[smtp]` in `config/mail.toml`. Add a line `MAIL_PASSWORD=...` to the file the key is in, with `sudoedit /etc/lynx/env` so that it stays out of your shell history. Then check it, with the same settings the service will have:

```bash
sudo systemd-run --pty -p User=lynx -p WorkingDirectory=/opt/lynx -p EnvironmentFile=/etc/lynx/env /opt/lynx/app mail:test you@yourdomain.example
```

## 4. Settings

Each file in `config/` fills the section of its name.

`config/http.toml`:

```toml
# The proxy, as LYNX sees it. Without this every visitor appears to be the proxy,
# so all of them share one login limit.
trusted_proxies = ["127.0.0.1"]
```

List only your proxies. Anyone listed can claim to be any client address.

Every response carries an `X-Request-Id`, and every log line written for that request has the same id as `request_id`. If the proxy stamps its own request ids (`X-Request-Id`, `X-Correlation-Id`), add `trust_request_ids = true` to `config/http.toml` so that its log and LYNX's use the same ids. LYNX takes these headers only from the proxies listed above.

`config/security.toml`, once HTTPS works:

```toml
[headers]
# Tells browsers to use HTTPS only. They remember it, so start small.
hsts_days = 1
```

`config/modules.toml`, to leave out the sample module:

```toml
disabled = ["Notes"]
```

Leave `session.cookie.secure` at its default. It requires HTTPS, which the proxy provides.

## 5. The database and first account

SQLite needs nothing. To use PostgreSQL, MySQL or MariaDB instead, create a database and a user that owns it, and set the URL in `/opt/lynx/config/database.toml`:

```toml
default = "default"

[connections.default]
url = "postgres://lynx:PASSWORD@db.example.internal/lynx?sslmode=verify-full"
```

The file now holds a password, so let only the application read it:

```bash
sudo chown root:lynx /opt/lynx/config/database.toml
sudo chmod 640 /opt/lynx/config/database.toml
```

For MySQL or MariaDB the URL is `mysql://lynx:PASSWORD@db.example.internal/lynx?ssl-mode=verify_identity`; make the database with `CHARACTER SET utf8mb4`.

Keep that last setting for a server on another machine: without it the connection is encrypted only if the server offers, and the server's certificate is not checked. For a private certificate authority add `&sslrootcert=/etc/lynx/ca.crt` (PostgreSQL) or `&ssl-ca=/etc/lynx/ca.crt` (MySQL). Characters such as `@`, `:` or `/` in the password must be percent-encoded.

Then, whichever database it is:

```bash
cd /opt/lynx
sudo -u lynx ./app migrate
sudo -u lynx ./app accounts:create you@yourdomain.example
```

If a program has to call the application, give it a token of its own account, with only the roles it needs. The token is printed once. It travels in the `Authorization` header, so only over HTTPS; the proxy of step 7 passes the header on.

```bash
sudo -u lynx ./app accounts:create deploy@yourdomain.example
sudo -u lynx ./app accounts:token:create deploy@yourdomain.example deploy --days 90
```

Then ask the application what it thinks of its settings. It exits 1 on a real problem, and says what to change:

```bash
sudo -u lynx ./app security:check
```

## 6. Run it

`/etc/systemd/system/lynx.service`:

```ini
[Unit]
Description=LYNX application
After=network.target

[Service]
User=lynx
WorkingDirectory=/opt/lynx
EnvironmentFile=/etc/lynx/env
ExecStart=/opt/lynx/app serve --address 127.0.0.1:8080
Restart=on-failure

NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ReadWritePaths=/opt/lynx/system

[Install]
WantedBy=multi-user.target
```

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now lynx
curl http://127.0.0.1:8080/health
```

On `systemctl stop` or `restart`, open requests get up to 10 seconds to finish.

### A worker for queued jobs (optional)

By default a job runs inside the request that pushes it. To have mail and other jobs wait in the database, be tried again when they fail and not delay anybody, set `/opt/lynx/config/queue.toml`:

```toml
store = "database"
```

`migrate` (step 5) makes the table. The worker needs the same settings and key as the web service. `/etc/systemd/system/lynx-worker.service`:

```ini
[Unit]
Description=LYNX queue worker
After=network.target

[Service]
User=lynx
WorkingDirectory=/opt/lynx
EnvironmentFile=/etc/lynx/env
ExecStart=/opt/lynx/app queue:work --max-jobs=1000 --max-time=3600 --memory=256
Restart=always
RestartSec=5

NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ReadWritePaths=/opt/lynx/system

[Install]
WantedBy=multi-user.target
```

The worker exits after 1000 jobs, an hour, or once it holds more than 256 MB, and `Restart=always` starts a fresh one. `system:systemd:install` writes an equivalent unit for each queue.

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now lynx-worker
```

On `stop` it finishes the job in hand first. `sudo -u lynx ./app queue:status` counts what is waiting, so a number that only grows means no worker is taking it. If any job names a queue of its own, run a worker with `--queue` for it too.

### Scheduled tasks

Modules declare work that runs at set times; `sudo -u lynx ./app schedule:list` shows it. Nothing runs it until something calls `schedule:run` every minute. A systemd timer does that with the same settings and key as the web service, which a crontab line would not read. `/etc/systemd/system/lynx-schedule.service`:

```ini
[Unit]
Description=LYNX scheduled tasks

[Service]
Type=oneshot
User=lynx
WorkingDirectory=/opt/lynx
EnvironmentFile=/etc/lynx/env
ExecStart=/opt/lynx/app schedule:run

NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ReadWritePaths=/opt/lynx/system
```

`/etc/systemd/system/lynx-schedule.timer`:

```ini
[Unit]
Description=LYNX scheduled tasks, every minute

[Timer]
OnCalendar=*:0/1
AccuracySec=1s

[Install]
WantedBy=timers.target
```

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now lynx-schedule.timer
```

`migrate` (step 5) makes the table for the locks. Times are read in UTC unless `config/scheduler.toml` says otherwise. Run the timer on one machine or several: a task's scheduled minute is run once. While a run is still going, systemd starts no other, so tasks due meanwhile are missed.

Logs go to the journal (`journalctl -u lynx`). LYNX writes no access log; keep that at the proxy.

## 7. The proxy

Whichever you use, it must:

- **pass the original `Host`**, or every form submission is refused with a 403. If it cannot, and the proxy is in `http.trusted_proxies`, setting `X-Forwarded-Host` to the original does the same;
- **add the client's address to `X-Forwarded-For`**, for the login and route limits;
- **set `X-Forwarded-Proto`**, without which the HSTS header is not sent.

Caddy does all three by default and obtains a certificate itself:

```caddyfile
yourdomain.example {
    reverse_proxy 127.0.0.1:8080
}
```

nginx needs to be told:

```nginx
server {
    listen 443 ssl;
    server_name yourdomain.example;
    ssl_certificate     /path/to/fullchain.pem;
    ssl_certificate_key /path/to/privkey.pem;

    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_set_header Host              $host;
        proxy_set_header X-Forwarded-For   $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
    }
}

server {
    listen 80;
    server_name yourdomain.example;
    return 301 https://$host$request_uri;
}
```

Limit connections per client at the proxy: LYNX only limits their total. LYNX serves static files under `/assets/` itself; the proxy needs no rule for them.

Do not open port 8080 to the network.

## 8. Upkeep

**After a change of settings**, run `security:check` again.

**Failed jobs** stay until somebody looks: `queue:failed` lists them and `queue:failed --retry-all` queues them again.

**Scheduled tasks** that fail are in `journalctl -u lynx-schedule`. Expired sessions are removed by one of them, `session:gc`, nightly: without the timer of step 6, run that command yourself now and then.

**Backups.** With PostgreSQL use `pg_dump`, and with MySQL or MariaDB `mysqldump --single-transaction`. With SQLite, copy the database with its own backup, which is safe while the application runs, and store it elsewhere:

```bash
sudo -u lynx sqlite3 /opt/lynx/system/app.db ".backup /opt/lynx/system/backup.db"
```

**Upgrades.** On the build machine, after `cargo build --release --locked -p app`:

```bash
cargo run -p app -- deploy:bundle --label=v1.4.0
# copy system/deploy/bundles/app-v1.4.0.tar.gz and its .sha256 to the server
```

Allow the services to be stopped and started, once, in `/opt/lynx/config/system.toml`:

```toml
[services]
lynx = ["stop", "start"]
lynx-worker = ["stop", "start"]
```

Back up the database, then on the server:

```bash
cd /opt/lynx
sudo systemd-run --pty -p WorkingDirectory=/opt/lynx -p EnvironmentFile=/etc/lynx/env \
  /opt/lynx/app deploy:install /tmp/app-v1.4.0.tar.gz \
  --restart=lynx,lynx-worker --health=http://127.0.0.1:8080/health
```

It checks the bundle, runs the new program once with this server's settings, stops the services, keeps the old program, `templates/` and `public/` in `system/Backups/`, puts the new ones in place, runs `migrate` as the owner of `system/`, starts the services and asks `/health`. If migrating, starting or `/health` fails, the old program goes back and the services start again; migrations that ran stay. `deploy:rollback --restart=lynx,lynx-worker`, run the same way, puts the previous program back. Settings in `config/` are yours: change them by hand. The scheduler timer starts the program afresh each minute and needs no restart.

## Limits to plan around

- Run **one instance**. Login and route limits are counted in memory, so they are per process and reset on restart, and a SQLite database is a local file. A database server does not change this.
- Users can reset a forgotten password only once mail is set up (step 3). Until then, use `accounts:password`.
