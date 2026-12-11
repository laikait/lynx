# LYNX

The Laika Rust framework: LPHP's module-first architecture in Rust.

**Early development, not ready for production.** It serves plain HTTP only and has had no independent security review. Design and current gaps: [docs/architecture.md](docs/architecture.md).

## Setup

Needs Rust 1.94 or newer. Cargo downloads, build output and temp files are kept under `E:\ClaudeTemp\lynx`. Load that in each new shell:

```powershell
. .\scripts\env.ps1      # Bash: source scripts/env.sh
```

On a machine without an `E:` drive, change the paths in `scripts/` or skip that step. A `.cargo/config.toml` of your own can set the same folders for an editor's Cargo; it is not part of the repository.

## Run it

From the project directory:

```powershell
cargo run -p app -- migrate
cargo run -p app -- db:seed --force
cargo run -p app -- notes:add "Hello"
cargo run -p app -- accounts:create you@example.com   # asks for a password
$env:APP_ENV = "development"              # Bash: export APP_ENV=development
cargo run -p app -- serve                 # http://127.0.0.1:8080/notes (log in at /login to add one)
cargo run -p app                          # list every command
```

`app.env` counts as production unless configured otherwise, or `APP_ENV` says so. In production, `db:seed` needs `--force`, and `serve` needs `APP_KEY`: set it to the output of `security:key` and keep it the same between restarts. `security:check` says what a deployment has switched on, and exits 1 if something is wrong.

The database is SQLite in `system/app.db`. For a server, set `url` in `config/database.toml`, or `LYNX_DATABASE_URL`, to `postgres://user:password@host/database` or `mysql://user:password@host/database` (MariaDB too); [what differs](docs/architecture.md#databases) is worth reading first.

To put an application on a server, see [docs/deployment.md](docs/deployment.md).

## Check it

```powershell
cargo test --workspace
cargo clippy --workspace --all-targets
cargo fmt --all --check
```

Set `LYNX_TEST_POSTGRES_URL` or `LYNX_TEST_MYSQL_URL` to run the database tests against a server too. They **delete and remake** schemas named `lynx_app_*` and `lynx_session_*` on PostgreSQL, and whole databases of those names on MySQL or MariaDB, where the user must be allowed to create them. Use a server kept for testing, and run one set of tests at a time.

## Layout

| Folder | Holds |
|---|---|
| `crates/` | The framework |
| `modules/` | One crate per module: code, `Database/`, `Templates/`, `assets/` |
| `app/` | The application and its list of modules |
| `templates/` | Site layout and overrides, and their `assets/` |
| `public/assets/` | The application's own static files (create it when needed) |
| `config/` | TOML settings; `config/database.toml` becomes `database.*` |
| `benchmarks/` | Benchmark servers, `run.py` and reports |

## Add a module

```powershell
cargo run -p app -- module:make BlogPosts
```

That writes `modules/BlogPosts` (`Cargo.toml`, `build.rs`, `src/lib.rs`, `Templates/index.html`) with a page at `/blog-posts`, adds the dependency to `app/Cargo.toml` and the `.module(..)` line to `app/src/lib.rs`. Run `cargo fmt` (a long name needs re-wrapping), build again and restart to see it. It refuses a name whose page or route name another module already has. `modules/Notes` shows what to add next: a model, a repository, migrations, a command and MCP tools.

A module installed with `.opt_in(..)` instead of `.module(..)` stays off until `config/<Name>.toml` says `enabled = true`. `module:disable Notes` and `module:enable Notes` switch an installed module from the next start, once its dependencies allow it; `module:list` shows what runs. See [Turning modules on and off](docs/architecture.md#turning-modules-on-and-off).

`modules/Workspaces` is such a module: workspaces with owners, editors and viewers, invitations to a verified address, and a `TenantScope` that limits queries and paths to one workspace. Turn it on with `config/Workspaces.toml` (`enabled = true`) and run `migrate`. See [Workspaces](docs/architecture.md#workspaces).

`modules/Transfers` builds on it: CSV imports and exports that run on the queue, checked again when the job runs and on download, with a history for whoever started them. Turn on Workspaces and Transfers, run `migrate`, and put `transfers:prune` on the schedule. See [Transfers](docs/architecture.md#transfers).

Notifications are part of the engine: a private inbox at `/notifications` with an unread count and mark-as-read, which any module sends to with `Notifications::send`. A finished transfer export notifies whoever asked for it. See [Notifications](docs/architecture.md#notifications).

Icons are part of the engine too: Tabler's interface icons and the flags of countries and territories, drawn inline with `{{ icon('search', size=20) }}` or `Icons::render`, and icons that modules register. Set `icons.demo` to browse them. See [Icons](docs/architecture.md#icons).

System administration is part of the engine as well: commands run with their arguments kept apart and never through a shell, background processes, the `schedule:run` crontab line (`system:cron:install`), systemd units for the queue workers and scheduler (`system:systemd:install`), service status and restarts that `config/system.toml` allows, and files and their permissions in the server directories it lists. Everything is deny by default and audited. See [System](docs/architecture.md#system).

The framework updates itself in place: `framework:update` fetches a release, replaces the framework files nobody edited here, adds new seed files, merges `Cargo.toml` keeping your changes, and backs up everything it touches for `framework:rollback`. Commit `framework.json`. See [Updating the framework](docs/architecture.md#updating-the-framework).

A release build is deployed the same careful way: `deploy:bundle` packs the program with `templates/` and `public/`, and on the server `deploy:install` checks the bundle, runs the new program once with the server's settings, backs up the old one, swaps them, migrates, restarts the services and asks a health URL, putting the old program back if any of that fails. `deploy:rollback` undoes it. See [Deploying a build](docs/architecture.md#deploying-a-build).

To remove a module, delete its folder and those two lines.

A route handler, command or slot data function names the services it needs as parameters, after the request, input or request context:

```rust
async fn show(request: Request, notes: Arc<Notes>) -> Result<Response>
```

The application refuses to start if one is not registered.

Link to a page by its route's name, so that changing a path breaks nothing. Templates write `{{ url("notes.show", id=note.id) }}`; a handler takes `urls: Arc<Urls>` and calls `urls.to("notes.index", &[])?`. Values the path does not declare become the query string, and `request.page_number()` reads `?page=`.

A row that breaks a unique column is `Error::Duplicate`: match it to say so in your own words, or leave it to be a 409. To check a value you already hold against a schema, call `SCHEMA.check(&value)?`.

Link to a stylesheet, script, image or font through a function, so that its URL changes when its contents do and browsers fetch it again:

| File | Served below | In a template |
|---|---|---|
| `public/assets/css/app.css` | `/assets/core/` | `{{ asset("css/app.css") }}` |
| `modules/Notes/assets/css/notes.css` | `/assets/module/Notes/` | `{{ asset("@Notes/css/notes.css") }}` |
| `templates/assets/css/site.css` | `/assets/template/` | `{{ template_asset("css/site.css") }}` |
| `templates/dark/assets/css/site.css` | `/assets/template/dark/` | `{{ template_asset("css/site.css", theme="dark") }}` |

A module's files are compiled into the application, so build again after changing one; the others are read from disk. Only listed types are served (stylesheets, scripts, images, fonts, documents, audio and video, never HTML), up to 16 MiB each, and nothing whose name starts with a dot. `asset:list` shows what is published. In a handler, take `assets: Arc<Assets>`. Anybody may fetch these files: put a file that needs a login behind a route.

To put a block on every page that uses the layout, use `m.slot_with("layout.sidebar", "@Notes/sidebar", 20, sidebar)`, where `sidebar` returns the partial's data. Templates print a slot with `{{ slot("layout.sidebar") }}`; they cannot filter or test what it returns.

For sessions, take `sessions: Arc<Sessions>` and call `let session = sessions.open(&request.ctx).await?`, then `get`, `set`, `flash` or `invalidate`. Run `migrate` first. Expired sessions are deleted by `session:gc`, which `Accounts` schedules nightly. A session ends after two hours without a request, and seven days after it began or was last logged in to; change these with `idle` and `absolute` (in seconds, 0 for no maximum age) in `config/session.toml`.

To check what arrives, declare a schema and read the body into a type of your own:

```rust
#[derive(Deserialize)]
struct NewNote { title: String }

static NEW_NOTE: LazyLock<Schema> =
    LazyLock::new(|| Schema::new().field(Field::string("title").trim().length(1..=200)));

let note: NewNote = request.read(&NEW_NOTE)?; // a form or JSON
```

Fields are `string`, `int`, `float`, `bool`, `object`, `list` and `collection`, required unless marked `optional()` or given a `default(..)`, and `nullable()` allows null. Constrain them with `length`, `range`, `size`, `pattern`, `one_of` and `check("an email address", |v| ..)`. Undeclared keys are dropped. Left to `?`, bad input is a 400 listing every problem by field; a handler showing a form again matches `Err(Error::Invalid(problems))` instead. In a form, a box left blank counts as absent. Outside a request, use `schema.deserialize(&json_value)`.

A repository is an ordinary service whose methods you name, like `Notes`; there is no base class. Queries read straight into your types with `get_as` and `first_as`, and paginate two ways:

```rust
// Numbered pages with a total.
Query::table("notes").order_by_desc("id").page(&mut db, page, 25).await?.read::<Note>()
// By cursor: no total, but as fast deep into a large table as at the start.
Query::table("notes").order_by_desc("id").cursor(&mut db, 25, cursor).await?.read::<Note>()
```

`request.query_value("page")` reads the query string. There are also `count`, `exists`, `column`, `value`, `filter_in`, `filter_null`, `filter_between`, `insert_id` and `insert_many`. `OR` is a bracketed group, `filter_any`; see [Ranges and `OR`](docs/architecture.md#ranges-and-or).

Reads can join and add up, with `join`, `left_join`, `right_join`, `group_by`, `having`, `having_any` and `Aggregate`; see [Joins, grouping and aggregates](docs/architecture.md#joins-grouping-and-aggregates). What the builder cannot say can be written by hand with `Raw` in `select_raw`, `filter_raw` and `having_raw`, and `set_raw` sets a column in an insert or update to it (`count - ?`); its values are still bound; see [SQL written by hand](docs/architecture.md#sql-written-by-hand).

A model is a struct whose changes are tracked, so that an update writes only what changed. It needs `serde`'s two derives, a table name and an integer `id`:

```rust
#[derive(Serialize, Deserialize)]
struct Customer { id: Option<i64>, name: String, owner_id: Option<i64>, active: bool }

impl Model for Customer {
    const TABLE: &'static str = "customers";
    // Optional: reads these by name instead of `*`, which is faster. Name every field.
    const COLUMNS: &'static [&'static str] = &["id", "name", "owner_id", "active"];
    fn id_mut(&mut self) -> &mut Option<i64> { &mut self.id }
}

// In a repository:
let mut customer = lynx::find::<Customer>(&mut db, 7).await?.ok_or_else(Error::not_found)?;
customer.active = false;
lynx::store(&mut db, &mut customer).await?; // UPDATE "customers" SET "active" = ? WHERE "id" = ?
lynx::store(&mut db, &mut Tracked::new(another)).await?; // INSERT, filling in the id
```

A model that names a `VERSION` column is saved only if nobody else saved it since it was loaded; the late writer gets `Error::Stale`, a 409. `lynx::delete` removes a loaded model, and `Tracked::loaded` tracks one you read with a query of your own. Nothing loads lazily: fetch related rows with `filter_in` and match them up with `index_by` or `group_by`.

To do several writes together, `db.transaction(options, |tx| Box::pin(async move { .. }))` commits them or rolls them all back. `TransactionOptions::default().isolation(Isolation::Serializable).retries(3)` sets the level and runs the closure again after a deadlock or a serialization failure (`Error::Conflict`), so keep mails and payments out of it. `tx.nested(|tx| ..)` undoes only its own part when it fails. `lynx::supports(&mut db, Capability::SkipLocked).await?` says whether the database can do something before you rely on it. See [Database](docs/architecture.md#35-database).

To keep a text field encrypted in the database, name its column in the model:

```rust
const ENCRYPTED: &'static [&'static str] = &["tax_number"];
```

`find`, `load` and `store` then encrypt and decrypt it; a `Query` of your own sees the stored token. A token belongs to its row: copied to another one, or left behind when the id changes, it no longer decrypts. The `Encrypter` service does the same for other values: `encrypter.encrypt(token, "billing.api-token")?`, and `decrypt` with the same purpose. Both need `APP_KEY`. A cookie the browser should neither read nor change is `Cookie::encrypted(encrypter.as_ref(), "cart", &value)?`, read back with `request.decrypted_cookie(encrypter.as_ref(), "cart")`, which is `None` when it was changed or is missing. Keep it safe: what it encrypted cannot be read without it.

To replace the key, set the new one as `APP_KEY` and the old one in `APP_PREVIOUS_KEYS` (comma separated), run `lynx::reseal` over every row with encrypted fields, encrypt again anything you stored yourself, and then remove the old key.

CSRF protection is on for every `POST`, `PUT`, `PATCH` and `DELETE`. Put `{{ csrf_field() }}` inside each form, and read fields with `request.input("title")`. Scripts send the value of the `__Host-XSRF-TOKEN` cookie in an `X-CSRF-TOKEN` header. A route called with a bearer token or a signed webhook opts out with `.without_csrf()`. Set the `APP_KEY` environment variable to the output of `security:key` so that tokens are signed.

The session and CSRF cookies are HTTPS-only and named `__Host-...`, so that a neighbouring subdomain cannot set them. Chrome and Edge also accept them on `http://localhost`; for other plain-HTTP setups, set `cookie.secure = false` in `config/session.toml`.
To require a login, add `.auth()` to a route; anybody else gets a 401, except that with `Accounts` a browser asking for a page is sent to `/login` and brought back afterwards. A handler takes `auth: Arc<Auth>` and calls `auth.identity(&request.ctx)`. Log in with `auth.attempt(&request.ctx, login, password)` and out with `auth.logout(&request.ctx)`. `modules/Accounts` keeps accounts in the database and has the pages at `/login` and `/account`, where a user can change their password. An account is known by its email address; `accounts:list` shows them all, and `accounts:password` sets a new password for one. A user who has forgotten theirs gets a link by mail from `/password/forgot`, once `APP_KEY` and the site's address (`url` in `config/app.toml`, or `APP_URL`) are set; with the default `log` transport the link appears in the log, outside production. With the same two settings, `/account` can also confirm a user's email address and change it, in both cases by a link sent to the address in question: nothing happens until whoever reads mail there presses the button behind it, and a change needs the current password. `accounts:create` sends the new account such a link, `accounts:list` says which addresses are confirmed, and `Accounts::email_verified(&identity.id)` tells your own code, since an unconfirmed address does not stop anybody logging in. With `APP_KEY` set, a user can also turn on two-factor login at `/account/two-factor`: after the password, a code from an authenticator app is asked for, and ten recovery codes, shown once, stand in for a lost phone. `accounts:two-factor:off <email>` turns it off for somebody who has lost both. API tokens do not ask for a code. To keep users somewhere else, implement `UserProvider` on a service, name it with `m.user_provider::<Service>()` and disable `Accounts`.

Programs use an API token instead of logging in. Make one for an account, then send it with each request:

```bash
cargo run -p app -- accounts:token:create you@example.com deploy   # printed once; 90 days
curl -H "Authorization: Bearer lynx_..." http://127.0.0.1:8080/account
```

`accounts:token:list` shows an account's tokens and `accounts:token:revoke you@example.com <number>` ends one; `--days` sets how long one lasts, and `--days 0` means it does not expire. A token may do everything its account may, unless it is limited with `--scopes orders.read,invoice.*`: it then does only what its scopes and its account both allow (a scope names a capability, `name.*` or `*`). Somebody can also make, see and end their own at `/account/tokens` (password asked again, 30, 90 or 365 days, scopes ticked from what they may do). It stops working when it expires, is revoked or the account is suspended, but not when the password changes. A route that changes something and is meant for programs declares `.without_csrf().auth()` (or `.can(..)`): there only a token says who the caller is, never the session cookie. To keep tokens yourself, implement `TokenProvider`, store `lynx::token_fingerprint` of each and name the service with `m.token_provider::<Service>()`.

To require more than a login, a module declares capabilities and roles, and a route asks for one:

```rust
m.capability("invoice.void", "Cancel an invoice.")
    .role("accountant", &["invoice.*"], &["clerk"]); // plus whatever "clerk" grants

r.post("/invoices/{id}/void", void).can("invoice.void");
```

A guest gets a 401 and an account without the capability a 403. A route asking for a capability nothing declares stops the application. Give accounts their roles with `accounts:grant you@example.com accountant` and take them back with `accounts:revoke`; `Accounts` declares one role, `admin`, which holds everything. `auth:access` lists capabilities and roles. Roles can also be made while the application runs, out of capabilities the modules declare:

```bash
cargo run -p app -- accounts:role:set support invoice.view,invoice.void   # run again to change it
cargo run -p app -- accounts:grant you@example.com support
cargo run -p app -- accounts:role:list
cargo run -p app -- accounts:role:delete support                          # taken from everybody
```

Such a role holds only declared capabilities, each named in full, and cannot take the name of a role a module declares. A change applies from the next request. Somebody with the capability `accounts.roles.manage` (`admin` has it) can do the same at `/account/roles`, asked for their password each time and never beyond what they hold themselves. `auth.guest_roles = ["viewer"]` in `config/auth.toml` gives declared roles to everybody who is not logged in, for checks in code; a route with `.can` still asks for a login first. For a decision about one record, call `authorizer.authorize_on(&ctx, &identity, "invoice.void", invoice)` and add an `AUTHORIZATION_DECISION` filter that may call `decision.refuse()`.

People can also sign in with Google, Microsoft, Apple, GitHub, Facebook or any OpenID Connect issuer. Name the site in `config/auth.toml` (`[auth.social.providers.google]` with `client_id` and `client_secret`, or `driver = "oidc"` and an `issuer`), register `app.url` plus `/auth/<name>/callback` with it, and the login page offers it. The `id_token` is verified, an existing account is linked only by an address both sides have proved, `register = true` makes accounts for people the site vouches for, and an account with two-factor login still asks for its code. Apple takes `team_id`, `key_id` and its `.p8` key instead of a secret. A logged-in account links and unlinks sites at `/account/sites`.

Password guessing is limited without any setup: 5 failures for one account from one address in 15 minutes, 30 failures from one address in 15 minutes, and 100 failures for one account in an hour, each answered past the limit with a 429. Change them with `throttle.per_login_ip`, `throttle.per_ip` and `throttle.per_login` in `config/auth.toml`. So that strangers cannot use up an account's hourly limit and shut its owner out, a browser that has logged in before is remembered for 90 days by a signed `known-device` cookie and gets its own limit instead (`throttle.per_device`, 5 in 15 minutes). This needs the application key; `throttle.known_devices = false` turns it off. To limit a route per client address, add `.rate_limit("60/1m")`. Counts are kept in memory.

Behind a reverse proxy, list it in `config/http.toml`, for example `trusted_proxies = ["10.0.0.0/8"]`. Without that every visitor appears to be the proxy and shares its limits.

Every response gets LPHP's security headers, and HTML pages a Content-Security-Policy under which only scripts from your own origin run: inline `<script>` and `onclick` do not. Change it with `csp` in `config/security.toml` under `[headers]`, add or remove headers under `[headers.extra]` (an empty value removes one), and set `hsts_days` once the site is on HTTPS behind a trusted proxy.

A request body may be 1 MiB, and all the bodies in progress 128 MiB together; past these the answer is a 413 or a 503. Change them with `max_body_bytes` and `max_buffered_bytes` in `config/http.toml`. A route that takes more (an upload) or less (a few fields) says so with `.max_body(20 * 1024 * 1024)`.

Files sent by a form with `enctype="multipart/form-data"` are read with `request.file(name)`, and checked and stored with `UploadPolicy`; a whole upload must fit `max_body_bytes`. See [File uploads](docs/architecture.md#file-uploads).

Mail is built with `Mail` and sent with the `Mailer` service. It is only logged until `config/mail.toml` says `transport = "smtp"`; give the password in `MAIL_PASSWORD` and check with `mail:test you@example.com`. See [Mail](docs/architecture.md#mail).

Work that should not make a visitor wait is a job: a type holding its data, run by a handler a module declares with `m.job(..)` and pushed with `queue.push(&request.ctx, &job)`. A `Mail` is a job too. By default it runs at once; with `store = "database"` in `config/queue.toml`, run `migrate` and keep `queue:work` running. `queue.push_in(&request.ctx, &mut tx, &job)` queues it inside a database transaction, so it exists only if the transaction commits. A failed job is tried again, then listed by `queue:failed`. See [Queue](docs/architecture.md#queue).

Values worth keeping for a while go in the `Cache` service, and `cache.lock(..)` makes work run on one instance at a time. `config/cache.toml` keeps them in memory, in the database for every instance, or nowhere; `rate_limits = "shared"` counts rate limits in the database too. See [Cache](docs/architecture.md#cache).

To call another service, take `Arc<Client>`: `client.bearer(&key)?.retry(2).post(url).json(&body).send().await?.error_for_status()?`. It retries what may be retried, follows redirects without leaking credentials, and `public_only()` refuses any address that is not on the public internet, for a URL a user supplied. It also sends forms with files (`.multipart(..)`), keeps cookies in a `CookieJar`, goes through an HTTP proxy (`client.proxy` in `config/client.toml`), shows a client certificate (`client.certificate` and `client.key`), and writes a download straight to a file with `.save_to(path)`. To receive webhooks, list the sender in `config/webhooks.toml`, put its secret in `WEBHOOK_<NAME>_SECRET`, and call `webhooks.receive("stripe", &request)`: it checks the signature (Stripe, GitHub, Shopify, Standard Webhooks, or any HMAC) and tells a repeated delivery from a new one. To send them, `sender.send(&ctx, &WebhookEndpoint::new(url, secret).keyed(id), "invoice.paid", &data)` queues a signed Standard Webhooks message that the worker delivers and tries again while the receiver fails, and `WebhookLog` keeps each attempt to show the subscriber; `webhook:attempts` lists them. See [HTTP client](docs/architecture.md#http-client) and [Webhooks](docs/architecture.md#webhooks).

To change something the web must not see half done, run `down --retry=120 --message="Back at 14:00" --allow=10.0.0.0/8` and later `up`: the web gets a 503 while the console, queue workers and the scheduler keep running, and `--secret` gives you a link to look at the site meanwhile. See [Maintenance mode](docs/architecture.md#maintenance-mode).

Files are kept on a named disk, so that code says where in a file and `config/storage.toml` says which folder: `storage.default_disk()?.put("reports/may.csv", bytes).await?`, or `UploadPolicy::images().store_on(&file, &disk, "avatars")` for an upload. `local` keeps them in a folder below `storage/` that no path can leave, `memory` is for tests, and `s3` is an S3 bucket (Amazon, MinIO, R2 and the like) with presigned `temporary_url`s. See [Storage disks](docs/architecture.md#storage-disks).

To serve the application under a prefix of a host it shares, set `app.base_path = "/shop"` (or `APP_BASE_PATH`): links, redirects and asset URLs carry it, and a request is routed with or without it, so a proxy may strip the prefix or leave it. See [Base path](docs/architecture.md#base-path).

Code logs with the `tracing` macros, and `config/logging.toml` says where it goes: standard error, a file a day, a `logs` table, or any of them. Fields named like a secret are never written. `log:status` shows whether the writers work and `log:prune` removes old files and rows. Every response carries an `X-Request-Id`, and every line logged while handling it carries the same id; the jobs a request queues log its `correlation_id`. See [Logging](docs/architecture.md#logging) and [Request and correlation ids](docs/architecture.md#request-and-correlation-ids).

To make a link that only this application can have made, such as an unsubscribe link or a download good for ten minutes, add `.signed()` to the route and make the link with `SignedUrls`: a changed link is a 403 and an expired one a 410. See [Signed URLs](docs/architecture.md#signed-urls).

Words that vary by language are messages in `lang/en.toml`, `lang/bn.toml` and so on (a module's are in its `Lang/` folder), written `{{ "home.title"|local }}` or `{{ "greeting"|local(name=user.name) }}` in a template. The files are the list of languages; a request gets the one in its `language` cookie, its country's, or its browser's, and `lang:check` shows what a language lacks. See [Translations](docs/architecture.md#translations).

Code can be switched on for some people before everyone: put `new-checkout = { roles = ["staff"], percent = 10 }` in `config/features.toml`, then ask with `{% if feature("new-checkout") %}` in a template, `features.active(&ctx, "new-checkout")` in Rust, or `.feature("new-checkout")` on a route, which is a 404 while it is off. See [Feature flags](docs/architecture.md#feature-flags).

A payment that the client sends twice after a timeout should run once: mark the route `.idempotent()` and a request with an `Idempotency-Key` header gets the first answer back the second time (`Idempotency-Replayed: true`), a different request with the same key is a 422, and one still running is a 409. See [Idempotency](docs/architecture.md#idempotency).

A change that spans steps can leave an audit trail in its own transaction (`audit.record(&mut tx, AuditChange::new(..))`), and a webhook can be handed to the queue exactly once with `inbox.accept(&ctx, &delivery, &job)`. See [Audit history and the webhook inbox](docs/architecture.md#audit-history-and-the-webhook-inbox).

Modules can offer MCP tools, resources and prompts to AI clients (`m.mcp_tool(McpTool::new(..).permission("invoice.read"))`), served over STDIO (`mcp:stdio --user=ada`, for a client such as Claude Desktop to start) and, if switched on, over HTTP with bearer tokens. A caller without the permission cannot tell a capability exists. See [MCP](docs/architecture.md#mcp).

A route that says `.document(Operation::new()...)` is described in an OpenAPI 3.1 file built from its schemas (`openapi:export`, or `openapi.route` behind a login). See [OpenAPI](docs/architecture.md#openapi).

A CSV file on a storage disk can be imported in the background: each row is checked against a schema and written in its own transaction, rejected rows go to a downloadable report, and a retry carries on after the last row done (`imports.start(&ctx, "people", "uploads", "people.csv")`). See [CSV imports](docs/architecture.md#csv-imports).

Work that runs at set times is declared with `m.schedules(..)`, as a command, a job or a function with a cron expression or `daily_at("03:00")` and the like. Have one cron line or timer call `schedule:run` every minute, and see `schedule:list` for what is due when. See [Scheduler](docs/architecture.md#scheduler).

A client slow to read a response is disconnected. It has `write_timeout` seconds (30) from when the server first has to wait, plus the time the response takes at `min_write_rate` bytes a second (8192).

A module may declare a route another module has, to replace it, but not with fewer protections: dropping its login, capability, CSRF check or rate limit stops the boot.

A migration is a file in `Database/Migrations/` named `YYYY_MM_DD_HHMMSS_what_it_does.rs` with a `migration()` function. A seeder in `Database/Seeders/` has a `pub async fn run(db: &mut Transaction) -> Result<()>`. Neither needs registering. A migration creates, alters, renames and drops tables, with foreign keys, and can change a column's type with `.change()`; see [Changing tables](docs/architecture.md#changing-tables). Add a new migration to change a table: one that has run is not run again.
