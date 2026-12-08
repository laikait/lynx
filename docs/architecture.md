# LPHP to LYNX: architecture specification

**Status:** Reviewed 2026-12-02: the recommendations in section 9 were accepted. Section 10 records what has been built.
**Source audited:** https://github.com/laikait/lphp at commit `a3b1d86` (2026-11-30), `Application::VERSION` 3.2.3.

## 1. How far this audit goes

Nothing from LPHP was executed. Statements about its behaviour come from reading source and its own documentation.

| Depth | Areas |
|---|---|
| Source read | Application and execution context, HTTP kernel, module manager and discovery, router, dispatcher, hooks, filters, callback chain, migrator, seed runner, scheduler (cron expressions, declarations, runner, database lock) |
| Source read in part | Bootstrap (outline and request pipeline), handler resolver, mutable state in session, auth, localization, theme and model services |
| Documentation read | Modules, hooks and filters, database, templates, queue, performance, stability policy, non-goals; parts of console, data and sessions |
| File list only | Assets, cache, mail, storage, security internals, MCP, OpenAPI, system operations, update, workflow, schema, network, logging, observability |

Subsystems in the last row need a source read before they are ported.

LPHP's `engine/` is about 75,000 lines of PHP, comments included. The largest parts are CLI (7,600), database (6,300), system operations (6,200), auth (4,300) and HTTP (3,500).

## 2. Invariants to preserve

LPHP enforces these, mostly with `tests/Architecture/ArchitectureTest.php`.

1. A module is one folder that owns its code, migrations, seeders, templates, assets and translations. Deleting it removes the feature.
2. The engine never references a module.
3. Module declarations are recorded first and applied afterwards, by category, so ordering is deterministic.
4. A module declares every module whose code it uses.
5. HTTP and console share one engine; the console does not reach into HTTP.
6. The HTTP layer knows nothing about routing or storage; the template layer cannot see HTTP; the database layer knows nothing about migrations or modules.
7. Only the grammar layer builds SQL. Values are bound and identifiers are validated.
8. Domain models have no persistence methods. There is no active-record ORM.
9. Templates cannot reach the service container.
10. Deliberately absent: facades, service providers, middleware classes, gates and policies.

In Rust, crate boundaries can enforce 2, 5 and 6 at compile time.

## 3. How LPHP works

### 3.1 Module lifecycle

| Stage | Behaviour |
|---|---|
| Discover | Scan `modules.paths` for `module.php`, or read the discovery cache (never in debug). Records whether assets, templates, translations and an opt-in marker exist. |
| Disable | Apply `modules.disabled`, opt-in flags and the CLI switches in `system/Runtime/module-activation.json`. `Shared` cannot be disabled. |
| Load | Run each module closure. It only records declarations. |
| Resolve | Check missing, disabled, version and circular dependencies. Order: `Shared` first, then by name, moved only where a dependency forces it. |
| Register | Config defaults, assets, templates, translations, then services, routes, template helpers, commands, schedules, access, MCP, hooks, filters. Each category runs across all modules before the next. |
| Boot | `onBoot` callbacks in module order, with injected dependencies. |
| Ready | `app.booted`, then `app.ready`. |

Registration also fails on duplicate schedules, and on a route or MCP capability that asks for an undeclared permission.

### 3.2 HTTP execution

1. `public/index.php` loads `engine/bootstrap.php`, which builds the `Application`.
2. An asset request stops after module discovery. Any other request boots every module.
3. Filter `request.instance`, hook `request.received`, filter `router.path`.
4. Assets are served directly. Otherwise maintenance mode may intercept, or the MCP transport handles its path, or the router matches and filter `route.match` applies.
5. The dispatcher fires `route.matched`, filters the handler and parameters, fires `dispatch.before`, calls the handler, and filters the result and response.
6. Result conversion: string to HTML, array or serializable to JSON, null to 204, response as is.
7. Any error fires `request.failed` and passes through filter `error.response`.
8. Filter `response.instance` always runs last.

Security is attached to that pipeline as engine hooks with priorities. LYNX must keep this order.

| Point | Order (priority) |
|---|---|
| `request.received` | guard (1), session (2), auth (3) |
| `dispatch.before` | guard (5), drop session identity on CSRF-exempt routes (6), auth requirement (8) |
| `response.instance` | session (15), guard (20), security and engine headers (90), report (95) |

### 3.3 Routing semantics

- Static routes match before the parameter tree.
- Literal segments are tried before parameters, with backtracking.
- Parameters may carry a regular-expression constraint per segment; a final parameter may be optional.
- The last declaration for a method and path wins. This is how a module replaces `/` from `Shared`.
- Duplicate route names are an error.
- `HEAD` falls back to `GET`. A known path with the wrong method returns 405 with the allowed methods.
- Paths are Unicode NFC normalised and trailing slashes trimmed.

### 3.4 Console

Commands are declared in `module.php`, never discovered from a folder. Declared arguments and options bind by name; class-typed parameters come from the container. Exit codes are 0 success, 1 failure, 2 usage error, 127 unknown command. Abbreviated names and options are refused.

- Help: `app help` lists the commands, and `app help <name>` or `app <name> --help` (or `-h`) prints the usage, arguments, options and defaults. `.about(text)` after an `argument`, `option` or `flag` describes it. A command that declares `--help` or `-h` itself keeps them.
- An unknown command or option names up to three close ones ("Did you mean ...?"), by edit distance or a shared part of the name.

### 3.5 Database

- Dialects: MySQL/MariaDB, PostgreSQL, SQLite and **SQL Server**, over PDO.
- Named, lazily opened connections.
- Raw SQL with bound values; immutable query builder; `update` and `delete` refuse to run without a condition.
- Nested transactions use savepoints. Optional isolation level and retry on deadlock or serialization failure only.
  - **LYNX:** `Transaction::savepoint(name)`, `rollback_to(name)` and `release(name)`, called by hand: a transaction is not nested automatically, and a closure that undoes itself on error is not built. In PostgreSQL a failed statement ends the work until `rollback_to` a point from before it, which makes a savepoint the way to carry on after an expected failure. A name is letters, digits and `_`.
- Upsert: `Query::upsert(row, conflict, update)` and `insert_missing(row, conflict)`, one statement each (`ON CONFLICT` on SQLite and PostgreSQL, `ON DUPLICATE KEY UPDATE` on MySQL and MariaDB), so two at once cannot both insert. `conflict` must be a unique or primary key. MySQL and MariaDB react to any unique key of the table, and count a changed row as 2: test the result against 0 only.
- Row locks: `lock_for_update()` and `lock_shared()` on a query that reads rows (`get`, `first`, `column`, `value`) add `FOR UPDATE`, and `FOR SHARE` (`LOCK IN SHARE MODE` on MySQL and MariaDB). They are an error outside a transaction, where the lock would end at once, and on `count`, `exists` and totals. SQLite has one writer and locks nothing, so a lock is left out there. Not built: `SKIP LOCKED` and `NOWAIT`, and locks through `find` and the models.
- Errors report the SQL and the number of bound values, never the values.
- A schema builder with a per-dialect capability table.
- Above SQL: `Repository`, `Data\Query` (also works in memory), read models and explicit relations.

### 3.6 Migrations and seeders

- Files in `Database/Migrations/` and `Database/Seeders/`; the folder is enough.
- Name `YYYY_MM_DD_HHMMSS_description`, id `<Module>:<name>`.
- Framework migrations first, then modules in load order, then name order.
- Batches, rollback, `--pretend`, and a database advisory lock (none on SQLite).
- All pending files are loaded before any runs. Transactional where the database supports it.
- Seeders are not recorded: each must be safe to run again, and each runs in its own transaction.
- `db:seed --pretend` runs the seeders in order in one transaction that is then rolled back, so a later seeder sees what an earlier one wrote, and prints each statement with its values. It needs no `--force` in production, since nothing is kept. The statements do run: a sequence or auto-increment moves on, and DDL on MySQL commits by itself, which a seeder should not contain. A failing seeder stops it.

### 3.7 Templates

- Twig by default, PHP templates second.
- Lookup order: active theme, `templates/`, `templates/<Module>/`, `modules/<Module>/Templates/`.
- A module's templates are addressed as `@Module/name`.
- Themes are registered, never discovered, and selected per route or at runtime.
- Modules add template filters and functions; output is escaped unless declared safe.

**Gap against the LYNX plan:** the plan requires modules to contribute partials to the main application template. I found no such mechanism in LPHP's template engine, default layout or guides: a page includes a partial only by naming it. LYNX needs a new design, proposed in 5.5.

## 4. The main porting hazard: request state in shared objects

PHP serves one request per process, so LPHP safely keeps request data on long-lived services. A Rust server shares those services between concurrent requests. A direct translation would mix users' data.

| LPHP state | LYNX placement |
|---|---|
| Current `Request` bound into the container | Argument or request context |
| `Router` base path, set per request | Request context; router immutable |
| `SessionManager` request and session | Per-request session handle |
| `AuthManager` request, identity, session flags | Per-request auth context |
| `Localization` locale and request | Per-request locale |
| `ThemeRegistry` active theme | Per-request render context |
| `TenantContext` current scope | Explicit parameter, or task-local |
| `ModelManager` identity map | Per request or per unit of work |
| `Tracer` stack | `tracing` spans |
| `ErrorHandler` current request | Argument |
| Hook and filter recursion depth and counters | Depth in request context; counters atomic |
| `Connection` transaction depth | Owned `Transaction` value borrowed from the pool |

**Rule:** after boot, every shared service is immutable or explicitly synchronised. Anything that varies by request travels in a `RequestContext`. Concurrency tests must run requests for different users in parallel and assert that nothing crosses over.

## 5. Proposed LYNX design

These were written before any code. Section 10 records where the implementation stands and differs.

### 5.1 Workspace

```text
crates/
  lynx-core        config, services, hooks, filters, errors, lifecycle
  lynx-routing     route definitions and matching
  lynx-console     command definitions, parsing, output
  lynx-database    connections, grammar, query builder, schema, transactions
  lynx-migration   migrator and seed runner
  lynx-template    lookup, themes, slots, MiniJinja backend
  lynx-module      module contract, dependency resolution, registration
  lynx-http        server, request and response, dispatcher
  lynx             what an application depends on
modules/Shared/    one crate per module
templates/  lang/  config/  public/  system/
benchmarks/
```

`lynx-http` and `lynx-console` runners do not depend on each other. Both take a booted engine.

### 5.2 Modules

Rust has no equivalent of requiring a folder at runtime. Proposal: **each module is a crate, compiled into the application**.

```rust
pub fn module(m: &mut ModuleContext) {
    m.name("Billing").version("1.0.0").requires("Shared", "^1.0");
    m.services(|s| { s.singleton(InvoiceService::new); });
    m.routes(|r| { r.get("/invoices/{id}", show).name("invoices.show"); });
    m.commands(|c| { c.add("invoice:send", send); });
    m.hook(INVOICE_PAID, on_paid, 10);
}
```

- Keep LPHP's stages from Load to Ready, run once at startup.
- Discovery becomes a build step. The application lists its module crates.
- Runtime enable and disable still work, because a disabled module is compiled in but never registered.
- Cargo dependencies enforce invariant 4.
- Migrations are embedded in the binary at build time.

**Cost:** adding or removing a module needs a rebuild, and deleting a folder also means removing its line from the application.

### 5.3 Services, hooks and filters

- Replace reflection-based injection with a typed service registry resolved at startup. A missing service fails the boot.
- Handlers declare typed parameters that are extracted from the request context.
- Hooks and filters get typed keys that carry the public name, so a wrong payload type does not compile.
- Listeners are ordered by priority, then registration order, and the lists are frozen after boot.
- A point with no listeners must cost one lookup and no allocation. Support synchronous listeners to avoid boxing a future where no I/O is needed.
- LPHP lets code add or remove listeners at any time. LYNX would allow this only during boot.

### 5.4 Database

- A LYNX-owned connection trait with one adapter per driver. SQLx for PostgreSQL, MySQL/MariaDB and SQLite; avoid its `Any` driver for typed results.
- SQLx does not provide SQL Server. Parity needs a separate adapter, and the candidate library needs evaluation.
- Port the grammar and capability table, and port `DialectConformanceTest` as the acceptance test.
- Keep `DECIMAL` exact; never convert money to floating point.
- Dropping an unfinished transaction must roll it back, including when a request is cancelled or times out.
- Raw SQL stays first class. An ORM is not part of the first release.

### 5.5 Templates

- MiniJinja at runtime, so that overrides and themes work. Module templates are embedded as fallbacks.
- Keep the four-step lookup order and `@Module/name` addressing.
- A compiled template cache must be keyed by theme as well as name, or one theme's layout will be served to another.
- Existing Twig templates will need porting; the languages differ. PHP templates have no equivalent.

**New: layout slots.** The layout declares a named slot, and modules register partials for it at boot:

```rust
m.templates(|t| { t.slot("layout.sidebar", "@Billing/sidebar", 20); });
```

```jinja
{{ slot("layout.sidebar") }}
```

Entries are ordered by priority, then module order. A disabled module contributes nothing. Each partial receives only declared data. How a partial obtains its data without querying from inside a template (invariant 9) needs its own design.

**Filters and functions a module offers.** As in LPHP, a module declares them next to its routes, and every template can call them:

```rust
m.templates(|t| {
    t.filter("money", |call| Ok(json!(format!("{:.2}", call.arg(0)?.as_f64().unwrap_or(0.0)))));
    t.function_with("rate", |services| {
        let rates = services.get::<Rates>()?;
        Ok(move |call: HelperCall| rates.today(call.arg(0)?))
    });
    t.function("badge", |call| /* markup it escaped itself */).safe();
});
```

```jinja
{{ invoice.total|money }} {{ rate("EUR") }} {{ badge(user.name) }}
```

- A helper gets `HelperCall { args, named }` as JSON: a filter's value is `args[0]`, and `name=value` arguments are in `named`. It returns JSON, which the template sees as any other value.
- `filter` and `function` are pure. `filter_with` and `function_with` make the body once, when the services are ready, from whichever it needs; a template still cannot ask for a service.
- Output is escaped unless the helper is `safe()`, and then only when it returns text.
- Names are lower case letters, digits and underscores. The engine's own names (`url`, `asset`, `local`, `slot`, `icon` and the rest) and MiniJinja's built-ins cannot be taken, and two modules declaring the same name stops the boot, naming both. A filter and a function may share a name.
- An error inside a helper fails the page, as any template error does.
- `template:list` prints every helper with its module, and marks the safe ones.

### 5.6 Differences in the runtime

- LYNX needs its own HTTP server, limits, timeouts and graceful shutdown; LPHP relies on a web server.
- Blocking work, including password hashing, runs off the async workers.
- Rust's `regex` lacks look-around and backreferences, so some LPHP route constraints may not carry over.
- Long-lived connections (WebSockets, server-sent events) and in-process workers are new. LPHP deliberately has none.

## 6. Benchmark methodology

1. Publish CPU, memory, OS, Rust and database versions, build profile, concurrency and duration with every result.
2. Measure on Linux with the load generator on a separate machine. Windows development runs are indicative only.
3. Warm up, run at least three times, and report the median with the spread.
4. Report throughput, P50, P95, P99, maximum, errors, CPU and memory.
5. Measure latency at a fixed request rate as well as maximum throughput.
6. Express framework overhead against raw Hyper on the same machine. Proposed gate for plain text: at least 85% of raw Hyper's throughput. Confirm the figure once the baseline exists.
7. Keep the plan's absolute targets as goals, not release gates.
8. Compare with LPHP under PHP-FPM with opcache on and `cache:warm` run.
9. Build full-application tests on identical schema, data and responses.

LPHP's documentation reports 1.7 ms to bootstrap and boot every module, on its authors' Windows machine. LYNX pays that once at startup, not per request.

## 7. Scope the plan does not list

LPHP also has: model and repository layer, schema validation, webhooks, rate limiting, CSRF, two-factor and social login, outbound HTTP client, IP utilities, and self-update (Accounts, Workspaces and Transfers are built as modules; notifications, icons, system administration and self-update as part of the engine).

Full parity is far larger than the plan's ten phases suggest. Each item above needs a decision: first release, later, or never. Self-update carries over by updating the source: see [Updating the framework](#updating-the-framework). Putting the built program in place on a server is [Deploying a build](#deploying-a-build).

## 8. Recommended order of work

1. **Baseline:** workspace, plus raw Hyper and raw Axum benchmarks.
2. **Core:** configuration, services, hooks, filters, module lifecycle, request context.
3. **Thin slice:** one module with a route, a command, a migration, a query and a template. Run the concurrency isolation test and benchmarks.
4. **Review:** adjust the design from what the slice shows.
5. Then HTTP, CLI, database and templates in full, with security services before any release.

The slice tests the riskiest choices early, before four subsystems are built on them.

## 9. Decisions

Accepted 2026-12-02.

| # | Question | Decision |
|---|---|---|
| 1 | Must modules be installable without recompiling? | No. Compile them in. |
| 2 | Is SQL Server required in the first release? | Deferred; the adapter trait leaves room for it. |
| 3 | Must LYNX take over an existing LPHP database? | No. There are no live LPHP sites (confirmed 2026-12-03). |
| 4 | Which items in section 7 are in the first release? | Models and repositories, validation, security services. |
| 5 | Is rewriting Twig templates in MiniJinja acceptable? | Yes. |

## 10. Built so far

Steps 1 to 3 of section 8: the baseline, the core and the thin slice. Step 4, reviewing the design, is under way: service checking at boot and slot data are done; the maintainer's review of how a module is written is next.

### Differences from section 5

- A `lynx-build` crate was added. A module's `build.rs` calls it to embed migrations, seeders and templates, so adding or deleting a file is enough.
- Route handlers, commands and slot data functions name their services as parameters (`async fn show(request: Request, notes: Arc<Notes>)`, up to six). The engine fills them in at boot, so a service nobody registered stops the application. `Request` and `Input` have no run-time service lookup. `on_boot` callbacks still receive `Services`, which also fails at boot.
- Route parameters and the request body have no typed extractors yet: a handler reads them from `Request`.
- A slot partial can have its own data function (`m.slot_with`). `slot()` leaves a marker while the template renders; afterwards the data functions of only the printed slots run and the partials replace the markers. So rendering a page is `async` and takes the request context, a template can print a slot but not filter or test its output, and a failing data function fails the page.
- An asynchronous hook listener gets a clone of the payload.
- `RequestContext` holds per-request values behind a lock.
- A dropped transaction rolls back (tested with a cancelled future).

### Turning modules on and off

A module is installed by its line in `app/src/lib.rs`. `.module("Notes", ..)` runs unless turned off; `.opt_in("Workspaces", ..)` is off until `Workspaces.enabled = true` in `config/Workspaces.toml`. `modules.disabled = ["Notes"]` turns a module off and wins over that flag. A module that is off is installed but its code never runs: not its declarations, routes, commands, services or assets. `module:list` shows it as disabled, and whatever requires it refuses to boot, naming both.

`module:enable Workspaces` and `module:disable Workspaces` keep a switch in `system/runtime/module-activation.json`, which wins over both settings. Before saving, they check the modules that would then run resolve as the boot would: enable what a module requires first, and disable what requires a module first. `Shared` cannot be turned off. A running server, worker or scheduler sees a switch once restarted, each machine keeps its own, and enabling a module does not run its migrations. `modules.runtime = false` leaves the file unread and the commands refused, for a deployment that says everything in `config/`. A switch for a module that is no longer installed does nothing; a file that cannot be read stops the boot, and deleting it removes every switch.

To check a switch, the commands run the declarations of the modules that would run, in a scratch context: a declaration records what a module offers and must do nothing else.

### Workspaces

`modules/Workspaces` is an opt-in starter (`Workspaces.enabled = true`, or `module:enable Workspaces`, then `migrate`). Whoever creates a workspace owns it. Owners manage members, editors read, write and run transfers, and viewers read. The roles `workspace.owner`, `workspace.editor` and `workspace.viewer` count only inside their workspace: `Workspaces::within(ctx, identity, id, capability)` loads the caller's membership, gives them that role and no other (not `admin`, not a database role), checks the capability, and returns a `TenantScope`. A workspace the caller does not belong to is a 404, like one that does not exist; a role without the capability is a 403. Ids are 32 random hex digits.

- **The scope.** Only `within` and `for_job` make a `TenantScope`, so code that is handed one may trust it. `scope.table("invoices")` is a query limited to the workspace, and `scope.row(..)` puts `workspace_id` in an insert. Give each table of workspace data a `workspace_id` column and put it in its unique keys, group any `OR` with `filter_any`, and limit joins and SQL you write the same way. `scope.path(..)` is a storage path below `workspaces/<id>/` that cannot lead out of it; `scope.cache_prefix()` and `scope.audit_id(record)` keep cache keys and audit histories apart.
- **Later work.** A job carries the user and workspace ids, never a scope. `for_job` loads the account again (`Auth::by_id`) and checks the membership again, so a suspended account or a removed member is refused.
- **Invitations.** An owner invites an address as an editor or viewer and is given a token to hand over, valid for 24 hours and kept only as a fingerprint. It is accepted once, by a signed-in account whose verified address (`Identity::verified_email`, which Accounts sets once the address is proven) is the one invited. Someone who is a member already keeps their role. Owners cannot be changed or removed.
- **Records.** `PUT /workspaces/{id}/records/{record}` is an example of workspace data: saved in the caller's transaction with an audit entry beside it, and idempotent with `Idempotency-Key`. Its history is for owners.

The routes answer JSON with `Cache-Control: no-store` and need a login: `GET`/`POST /workspaces`, `GET /workspaces/{id}`, `POST /workspaces/{id}/switch` and `GET /workspaces/current` (the choice is kept in the session and checked again on use), `GET /workspaces/{id}/members`, `POST /workspaces/{id}/invitations`, `POST /workspaces/accept`, `PATCH`/`DELETE /workspaces/{id}/members/{user}`, and `GET`/`PUT /workspaces/{id}/records/{record}` with `/audit`. Unlike LPHP there is no ambient "current tenant": Rust code passes the scope it was given.

### Transfers

`modules/Transfers` is an opt-in starter for CSV imports and exports that run on the queue. It requires Workspaces, so turn both on (`Workspaces.enabled` and `Transfers.enabled`, or `module:enable`), then `migrate`. A transfer belongs to the account that started it: nobody else sees it, not even a workspace's owner. The workspace and the right to use it are checked three times: when the transfer is asked for, again when its job runs (the account is loaded again with `Auth::by_id`, the membership with `Workspaces::within`), and again when its file is fetched.

- **Types.** `workspace-records` is built in: an `id,value` CSV in and out of a workspace's records. Starting a workspace transfer needs a role with `workspace.transfers` (editors and owners), and an export needs `workspace.read` as well. A module adds its own types with a filter on `TRANSFER_TYPES`: `catalog.import(name, Scope::Account, "crm.contacts")` names an import declared with `Import::given`, whose rows get a `Transferring` (the actor and the workspace scope) through `Transferring::of(given)`. `catalog.export(name, scope, |job| Box::pin(..))` returns the rows, header first, from an `Exporting` with the same. `Scope::Account` types need `transfers.use` (the role `transfers.user`), or `Transfers.allow_authenticated = true`.
- **States.** A transfer is `uploading`, `queued`, `ready` or `blocked`, and `expired` once `expires_at` has passed. A queued transfer lasts `pending_ttl` seconds (a week) and a ready one `download_ttl` (a day). A job that finds the account gone or suspended, the membership gone or the type withdrawn marks it `blocked` for good. Any other failure is kept as `last_error` and left for the queue to retry. A file that cannot be imported at all is refused with a 422 when it is uploaded.
- **Files.** They are kept on the disk `Transfers.disk` (`local`): `workspaces/<id>/transfers/<transfer>/` for a workspace, `transfers/<transfer>/` otherwise. Each export attempt writes its own file, and a file nobody can download is deleted. Downloads come only through the authenticated route, as `text/csv` with `private, no-store`. A cell that starts like a formula is written with a leading `'`. Imports and exports are limited to 100 MiB, so raise `http.max_body_bytes` (1 MiB) for larger uploads.
- **Queue.** Under `queue.store = "database"`, the job is written in the same transaction as the transfer, which must be on the queue's connection. Under `sync` it runs before the request returns.
- **Cleanup.** `transfers:prune --limit 100` (put it on the schedule) deletes the files and import data of expired transfers; their summaries stay. A finished export sends its owner a [notification](#notifications), then `EXPORT_READY` is announced.

Routes, all JSON with `no-store` except the files, and all needing a login:
- `GET /transfers/catalog` and `GET /transfers` (with `?workspace=` and `offset`);
- `POST /transfers/imports/{type}`, a multipart `file` with an optional `workspace` field;
- `POST /transfers/exports/{type}` with an optional `workspace`, both answering 202 with the id;
- `GET /transfers/{id}`, with the import's progress;
- `GET /transfers/{id}/download` and `/rejections`.

### Notifications

`lynx-notifications` is part of the engine: private in-app notices with an unread count, for any module to send. The engine owns the `notifications` migration and the `Notifications` service, and serves the inbox under `notifications.path` (`/notifications`; `""` serves none, and the service still sends). In LPHP it is an optional module. A notice belongs to one account, stored under the SHA-256 of its id, and only that account lists, reads or marks it. Anybody else gets a 404.

- **Sending.** A handler or service takes `Arc<Notifications>`.
  - `send(Notice::new(user_id, title, message))` sends one, and `send_in(&mut tx, notice)` sends it as part of a transaction on the default connection.
  - `.link("route.name", &[("id", id)])` points it at a named route. The path is made when the notice is read, and only ever a path of this site: a route that is gone leaves it with no `url`. Link values are text.
  - `.once(key)` sends it at most once per recipient for that key, and gives the same id when sent again.
  - A title is 1 to 200 characters. An unknown route or a parameter its route rejects is an error when sending.
- **Transfers.** A finished export sends its owner "Your export is ready", linking to `transfers.download`, once per export. It is sent in the transaction that marks the export ready: when it cannot be sent, the export stays queued and the queue tries it again. `Transfers.notify = false` turns this off.
- **Settings** (`config/notifications.toml`): `path` and `page_size` (20, from 1 to 100).

Routes, all JSON with `private, no-store` whatever the request accepts, and all needing a login:
- `GET /notifications` (with `offset`): `notifications`, newest first, `next_offset` and `unread_count`;
- `GET /notifications/unread-count`;
- `GET /notifications/{id}`, where an id is 64 hex digits;
- `POST /notifications/{id}/read` and `POST /notifications/read-all`, which need the CSRF token.

Title and message are returned as sent; whatever shows them escapes them.

### Icons

`lynx-icons` is part of the engine: SVG icons drawn inline. In LPHP it is an optional module. Icons take the colour of the text around them; flags keep their own.

| Name | Pack | Variants |
|---|---|---|
| `search` or `ui:search` | Tabler interface icons (3.53.0) | `outline` (default), `filled` where there is one |
| `flag:bd` | Flags of countries and territories (Flag Icons 7.6.0) | `4x3` (default), `4x2` (wide), `1x1` |
| `billing:invoice-paid` | An icon a module registers | `outline` (default), `filled` if registered |

- **Drawing.** In a template, `{{ icon('search', size=20) }}` or `{{ icon('search', {'size': 20}) }}`. In Rust, a service takes `Arc<Icons>` and calls `icons.render("search", &IconOptions::new().size(20))`. `icons.has(name, variant)` checks a name that comes from data first. An unknown name or variant, or a bad option, is an error, and in a template it stops the page.
- **Options.**
  - `variant`, and `size`: the longest side, from 1 to 512, 24 by default.
  - `class`, and `color`: a named or hexadecimal colour.
  - `weight`: `thin`, `normal` or `bold`. `stroke_width`, from 0 to 8, is exact and wins over `weight`. Both change outlines only.
  - `badge`: `check`, `warning`, `lock` or `dot`, at `badge_position`, which is `bottom-right` unless set.
  - `flip = 'rtl'`, which needs `{{ icon_styles() }}` in the page head.
  - `sprite`: draw from a sprite of the same page.
  - `label`: the accessible name of an icon that stands alone. Without one the icon is hidden from assistive technology.
  - An unknown option is an error.
- **Sprites.** `{{ icon_sprite('orders', ['search', {'name': 'heart', 'variant': 'filled'}]) }}` once per page, then `icon('search', sprite='orders')`.
- **A module's icons.** When it boots, a module calls `services.get::<Icons>()?.register("billing:invoice-paid", svg, "outline")`, from `include_str!` say. The SVG needs the SVG namespace, a positive `viewBox` and static artwork only. Gradients, masks and clipping paths are kept, and their ids get a prefix of their own in each drawing. Scripts, event attributes, `style`, foreign content, a DOCTYPE and links outside the SVG are refused. `alias("action:save", "device-floppy")` gives an icon another name, and its target may come later. `defaults(|name, options| ..)` changes the options of every icon drawn; LPHP does this with the `icon.options` filter.
- **Catalog.** `icons.catalog()` lists what there is, by pack. The bundled artwork is about 8 MB. Each shard is read the first time a name in it is drawn. Building `lynx` without its default feature `icons-catalog` leaves the artwork out, and only registered icons are then there.
- **Demo page.** `icons.demo = "/icons-demo"` serves a page to search the icons and copy how to draw one. It is public, so it is off unless set.

Differences from LPHP: no logo pack, so the `brand` pack is empty and `color = 'brand'` is an error. The artwork is the same, and the classes are `lynx-icon`, `lynx-icon-mirror`, `lynx-icon-badge` and `lynx-icon-sprite`. The licences of the artwork are in `crates/lynx-icons/catalog/`.

### System

`lynx-system` is part of the engine: LPHP's `engine/System`, for changing the machine the application runs on. Linux first. Every part is deny by default and audited, and nothing runs a shell unless one was asked for by name. It is not an interface: nothing in it knows who is asking. A module that offers an operation to people authorizes them first, then calls these services:

```rust
let result = executor.run(&Command::new("rsync").args(["-a", "--", &from, &to]).timeout(Duration::from_secs(600))).await?;
services.restart("nginx").await?;                 // if system.services allows it
let mut encode = executor.start(&Command::new("ffmpeg").args([..])).await?;   // dropped while running: killed
```

- **Commands.** An `Executor` runs a `Command`: a program, which is a name found on `PATH` or an absolute path, and its arguments, which reach the operating system separately. A shell given as the program (`sh`, `bash`, `cmd`, `powershell`, ...) is refused, as are a relative path, and a `.bat` or `.cmd` file on Windows.
  - **Shell scripts.** `Command::bash(script)` runs a script file as `bash --noprofile --norc -- script args`, only when `system.shell.enabled` is on. There is no inline source.
  - **Limits.** Every command has a timeout and an output limit, its own or the defaults (60 s, 1 MiB per stream).
  - **Environment.** A command that sets none gets only `PATH`, `HOME`, `LANG`, `LC_ALL`, `TZ` and `TMPDIR`, never the application's secrets.
  - **Failures.** A command that ran and failed is a `CommandResult` with its exit code and output. A `SystemError` means nothing ran.
- **Policy.** `system.commands.allowed` and `.scripts` are allowlists of exact paths, compared after resolving links; either one, even empty, makes an allowlist. `CommandPolicy` in code adds argument patterns, folders and variable names. `system.execution.max_concurrent` (16) refuses commands past that many at once.
- **Processes.** `Executor::start` returns a `Process` to check on, `terminate` or `wait` for. Its timeout still applies, and dropping it while it runs kills it. It is not a supervisor: work that must outlive its caller belongs on the queue.
- **Cron.**
  - `system:cron:install` puts the one line the application needs, `schedule:run` every minute, into the crontab of the user it runs as. Install it on exactly one machine. `system:cron:list` and `system:cron:remove` (`--all` for every line) manage it.
  - The application's lines sit in a marked block named for `system.cron.owner`, which by default is derived from the application's folder. Every line outside that block is kept byte for byte.
  - Each job is written twice: as JSON in a comment, and as the line built from it, quoted for `sh` and for cron's `%`. A line edited by hand, or a block that is not exactly what LYNX writes, is refused rather than rewritten.
- **systemd.**
  - `system:systemd:generate` prints the units, or writes them with `--write=DIR`, and changes nothing. There are three: `<owner>-worker@.service`, a template whose instance is the queue, plus `<owner>-scheduler.service` and the `<owner>-scheduler.timer` that starts it every minute.
  - `system:systemd:install`, run as root, writes them, runs `daemon-reload` and `enable --now`. It is safe to repeat. It refuses while the cron line is installed, since both would run every task: `--replace-cron` swaps the line for the timer, and `--no-scheduler` installs the workers only.
  - `system:systemd:remove` stops, disables and deletes them.
  - The units run as the owner of the application's folder, or `--user`. Root must be named explicitly.
- **Services.**
  - `ServiceManager::status` reads a service's state with no permission needed. `system:service:status` exits 1 when the service is not active.
  - Starting, stopping, restarting, reloading, enabling or disabling a service needs `system.services` to list that action on that service. `system:service:restart` is the console's way to restart one.
  - Only `.service` units are accepted. Privilege is the operating system's: root, or a polkit rule.
- **The machine.** `SystemInfo` reads the operating system, kernel, processors, memory, load and uptime from the standard library and `/proc`, and runs nothing. `system:info` prints them. A value the machine does not publish is shown as unknown.
- **Who may ask.**
  - `SystemCapability` names the `system.*` capabilities a module declares and grants: `system.service.restart`, `system.cron.manage` and so on.
  - `lynx_system::authorize` checks one against a target and audits the decision with the principal. An `authorization.decision` listener sees a `SystemOperation` and can refuse by target.
  - Holding a capability does not get past the configured policies. Grant them one at a time.
  - The console asks for no identity, but the policies and the audit still apply.
- **Audit.** Every change and every refusal fires the `system.audit` hook and is written to the `audit` log channel: info when done, error when it failed, warning when refused. Records name the program, how many arguments and which variables. They never contain an argument's value, an environment value, output or input.
- **Settings.** `config/system.toml` holds `enabled`, `execution.*`, `shell.*`, `commands.*`, `services`, `cron.*` and `audit.enabled`. A wrong value stops the boot, naming its key.

Differences from LPHP:

- The program in a cron line or unit is the application's own binary (`--binary`, or the one running).
- There are no filesystem or permission managers (`SystemFilesystem`, `PermissionManager`), and no disk space in `system:info`.
- A timed-out command is killed at once, without SIGTERM first.
- The concurrency limit counts commands in one process, not across processes.
- There is no `system.command.timeout` or `.max_output` filter, and no shorter timeout for commands inside a web request.
- Arguments are strings, with no `Secret` type.

### Updating the framework

`lynx-update` is part of the engine: LPHP's `engine/Update` and its `framework:*` commands. A LYNX application is a copy of this repository, not a dependency from a registry: `crates/` sits in the same tree as `app/`, `modules/` and `config/`. So `cargo update` never brings new framework code. `framework:update` does.

```bash
cargo run -p app -- framework:update --check      # installed against latest; changes nothing
cargo run -p app -- framework:update --dry-run    # what would change; changes nothing
cargo run -p app -- framework:update              # update to the latest release
cargo run -p app -- framework:rollback            # undo it
```

Do it on a development copy, build, run the tests, commit, and deploy the result like any other change. Never on a server that is serving requests.

- **The manifest.** Every release ships `framework.json`: each file, its SHA-256, and whose it is. An update compares, for every file, what the installed release shipped, what the new one ships and what is on disk. **Commit `framework.json`**: it is how the next update knows which files were edited here.

  | The file is | Examples | What an update does |
  |---|---|---|
  | The framework's | `crates/`, `docs/`, `scripts/`, `.github/`, `benchmarks/` | Replaces it, adds new ones, deletes dropped ones, **if it was not edited here** |
  | Seeded, then the application's | `app/`, `modules/`, `templates/`, `lang/`, `config/`, `README.md` | Adds a file that is new in the release and **never replaces one**. When the release changed one, its copy is written beside it as `<file>.dist` |
  | Merged | the workspace `Cargo.toml` | Key by key, below |
  | In no manifest | anything the application added | Never read or written |

  `target/`, `system/`, `storage/`, `.git/`, `.env`, `Cargo.lock` and `.cargo/config.toml` are never written, whatever a manifest says.
- **An edited framework file** that the release also changes stops the update, and nothing is written. It prints a `diff -u` for each against the downloaded copy. The lasting fix is to move the change into a module, through a hook or filter, and put the file back. `--force` replaces them instead; the edited copies are in the backup.
- **Cargo.toml** is merged three ways: what the application has, what the installed release shipped and what the new one ships. A key left as the release had it takes the new value, so a bumped dependency arrives and a dropped one goes. A key only the application changed stays. When both changed it, the release wins in `workspace.dependencies` and for the workspace `rust-version` and `edition`, because the framework's code needs them; anywhere else the application's stays. Each such case is printed. The file is edited in place, so its comments and order stay. `Cargo.lock` is left to Cargo, which brings it up to date on the next build.
- **Backups.** Before writing anything the update copies every file it will replace or delete into `system/Backups/framework-<from>-to-<to>-<time>/`, with a `backup.json` of what it replaced, created and deleted. `framework:rollback` restores them and deletes what the update added. Rolling back twice undoes the update before. If a write fails partway, the update puts back what it wrote. The program running the update is already built, so `framework:rollback` still works when the new code does not compile.
- **Releases.** From github.com/laikait/lynx: `lynx-vX.Y.Z.tar.gz`, its `.sha256`, and its `framework.json`. An archive that does not match its checksum is refused before it is unpacked. `--from=lynx-vX.Y.Z.tar.gz` (or the folder it unpacks to) uses a release on this machine, checked against the `.sha256` beside it when there is one. The unpacker reads only files and folders: a link, or a name outside the folder, stops it.
- **Versions.** `--to=X.Y.Z` picks a release. Going back needs `--force`, and crossing a major version needs `--major`. After an update, the sections of the release's `UPGRADING.md` between the two versions are printed, then what to run: `cargo build`, `migrate`, the tests, and `git diff`. None of them is run.
- **Without framework.json.** An application made from a clone has none. The update fetches the manifest of the version this build reports, or uses `--baseline=<framework.json>`.
- **Releasing.** `.github/workflows/release.yml` runs on a `vX.Y.Z` tag. It checks the tag against the workspace version, unpacks `git archive` of the tag, runs `framework:manifest --from=<that folder> --release=X.Y.Z --write=<folder>/framework.json`, packs the folder and publishes the three files.

Differences from LPHP:

- Releases are `.tar.gz`, not `.zip`.
- The merged file is `Cargo.toml`, not `composer.json`, and `README.md` is seeded rather than the framework's.
- There is no recovery script in the backup, since the running program is unaffected by what the update writes.

### Deploying a build

`framework:update` changes the source. Putting what `cargo build --release` makes in place on a server is `deploy:*`, in `lynx-update` (`Deployer`) with the commands in `lynx`. LPHP has nothing like it: a PHP server runs the source.

```bash
# On the build machine
cargo build --release --locked -p app
cargo run -p app -- deploy:bundle --label=v1.4.0      # system/deploy/bundles/app-v1.4.0.tar.gz and .sha256

# On the server, from the application's folder, with the service's environment
./app deploy:install app-v1.4.0.tar.gz --restart=lynx,lynx-worker --health=http://127.0.0.1:8080/health
./app deploy:status
./app deploy:rollback --restart=lynx,lynx-worker
```

- **The bundle.** The program, the application's `templates/` and `public/`, and a `bundle.json` listing every file and its SHA-256; a `.sha256` of the archive is written beside it. Module templates, assets and migrations are compiled into the program. `config/` and `system/` belong to the server and never travel. A link in `templates/` or `public/` stops `deploy:bundle`: what it points at here is not what it would point at there. `--binary` names the program (by default `release/app` in the Cargo target folder) and `--out` the archive.
- **Install, in order, stopping at the first failure:**
  1. The archive is checked against its `.sha256`, which must be beside it, then unpacked under `system/deploy/` with the checks `framework:update` uses. Every file is checked against `bundle.json`: one changed, missing or not listed stops it, as does a list naming anything outside the program, `templates/` and `public/`.
  2. The new program runs `deploy:probe` once, in the application's folder, with this server's settings and environment. A build for another system, or one that refuses these settings, stops it here, before anything changes.
  3. The `--restart` services are stopped, in the order given.
  4. The running program and each folder the bundle carries move into `system/Backups/app-<time>/`, and the new ones into place. A folder the bundle does not carry is left alone. Moves are renames, so a running program can be replaced (on Windows too), and a failed move puts back the ones before it.
  5. The new program runs `migrate`, since it holds the new migrations. `--no-migrate` skips it.
  6. The services start, in order, and `--health` must answer with a 2xx within 30 seconds.

  If 5 or 6 fails, the new program's services are stopped, the previous files moved back, the backup deleted and the services started again. **Migrations that ran stay**: the database is not rolled back, so take a backup first. Then `system/deploy/current.json` records what is in place, and all but the newest `--keep` (3) backups are deleted.
- **Rollback.** `deploy:rollback` stops the services, puts the newest backup not yet rolled back in place, keeps what it took out in that backup's `undone/`, and starts them again. Rolling back twice goes back two deploys. Migrations stay here too: if the older program cannot work with them, run `migrate:rollback` with the newer program first.
- **Services** go through the `ServiceManager`, so `system.services` must allow both `stop` and `start` on each one named, which is checked before anything changes, and each change is audited. Without `--restart` nothing is stopped, and services keep running the old program until restarted.
- **Who runs what.** The commands replace files the service user cannot write and control services, so they run as root, with the service's environment (its `EnvironmentFile`). On Linux, when run as root, the new program runs as the owner of `system/`, so that what `migrate` writes there stays the application's. The probe and `migrate` are run directly rather than through the policy-checked `Executor`: the only program run is the one being installed.
- One install or rollback runs at a time; a second is refused.

### Sessions

`lynx-session` follows LPHP's session reference: lazy loading, hashed ids, flash data, change-log commits, idle and absolute limits, and a grace period after regeneration. A handler takes `sessions: Arc<Sessions>` and calls `sessions.open(&request.ctx)`; the engine saves on `response.instance`. `session:gc` removes expired rows, and the engine owns the `sessions` migration.

Differences from LPHP:

- Only the database store exists.
- The cookie is `__Host-session` when it is `Secure`, has path `/` and no domain, unless `session.cookie.host_prefix` is false.
- `session.absolute` is seven days by default; LPHP sets no maximum. `regenerate_for_privilege_change()` starts it again.
- Logging out also ends whatever the session was renamed to by a request that regenerated it meanwhile. A change of privilege running at the same time as a logout can still leave its new session.
- The cookie is `Secure` unless `session.cookie.secure` is false. LPHP follows the request's scheme, which LYNX learns only from a trusted proxy, and uses only for HSTS. Chrome and Edge accept it on `http://localhost` and `http://127.0.0.1` (checked); other browsers have not been checked.
- A response with a 5xx status saves nothing.
- A response that used the session gets `Cache-Control: no-store` unless it set its own.
- Login uses `regenerate_for_privilege_change()`; there is no `followable` argument.
- The table is always `sessions`.
- There is no `session.regenerated` hook. CSRF asks the session whether its id is changing, which covers its own need.

### CSRF

`lynx-security` follows LPHP: `POST`, `PUT`, `PATCH` and `DELETE` are refused unless the token in the CSRF cookie comes back in a `_token` field or an `X-CSRF-TOKEN` / `X-XSRF-TOKEN` header, and an `Origin` header, if sent, must name this host. The cookie is `__Host-XSRF-TOKEN`. The token is signed with `security.key` (`APP_KEY`) when there is one, kept while valid, and replaced when the session id changes. A route opts out with `.without_csrf()`; `route:list` marks it. Templates have `csrf_field()` and `csrf_token`. A refusal is a 403 that says which proof was missing.

Settings: `security.key`, `security.csrf.enabled`, `check_origin`, `lifetime` (7200), `host_prefix`, and `secure` (follows `session.cookie.secure`).

Differences from LPHP:

- The cookie is sent with HTML responses, after a change of session id, and when code asks for the token. LPHP sends it with every response that lacks one, which would put a cookie on every API response.
- `_token` is read from URL-encoded and multipart bodies. JSON requests use the header.
- Whether the cookie is `Secure` is a setting, not read from the request, for the same reason as the session cookie.
- On an exempt route the request context holds `CsrfExempt`, and `Auth` then takes no identity from the session. A handler there that reads the session itself must not trust it.
- There is no `security:check` command. Without a key, `serve` refuses in production and warns elsewhere.
- A response that holds the token or sets its cookie gets `Cache-Control: no-store` unless it set its own.

### Authentication

`lynx-auth` follows LPHP: the engine does not know what a user is, a module implements `UserProvider`, the session holds only the account id and its revision, and the account is read again on every request that asks. A suspended account, or a changed revision, ends access at once. A login gives the session a new id and the CSRF token changes with it; a logout ends the whole session. Every failed login gets the same answer, and a missing account still costs a password hash. A route requires a login with `.auth()`, answered with 401 and `WWW-Authenticate: Bearer`; `route:list` shows which do. A module that keeps API tokens implements `TokenProvider`, and `Authorization: Bearer` then identifies a request, before the session cookie does. Session keys beginning with `_` are reserved, so application code cannot write who is logged in.

`modules/Accounts` is an optional account store with an `accounts` table, `/login`, `/logout`, `/account`, and the commands `accounts:list`, `accounts:create`, `accounts:password`, `accounts:suspend` and `accounts:restore`. It keeps API tokens in `account_tokens`, as SHA-256 fingerprints, managed by `accounts:token:create`, `accounts:token:list` and `accounts:token:revoke`.

Differences from LPHP:

- Passwords are hashed with Argon2id on blocking threads, at most one per core at a time.
- A fresh hash for an old one goes to `UserProvider::rehash`, not to an `auth.rehash` hook: a hook listener cannot reach services yet.
- A second module declaring a user provider stops the boot.
- The password is a plain string; there is no `Secret` type.
- A browser asking for a page it must be logged in for (a GET accepting `text/html`, refused with 401) is sent to `/login?next=..`, and after logging in to that page; without one, to `/account`. `Accounts` does this with an `error.response` filter, reading the `PageRequest` the HTTP layer leaves in the context of a failed page request. `next` comes from outside, so only a path of this site is followed, and it is checked both when the form is shown and when it is sent. Everything else still gets the 401.
- Accounts passwords need 8 characters. There is no `auth:hash` command, since `accounts:create` stores the account itself.
- A password is changed on `/account`, by a form where LPHP has a JSON endpoint. As there, the current one is asked for, every session ends, this one included, and the change is refused if the account has changed since it was checked. The current password is counted under the login limits, and the route takes 10 requests a minute.

- A forgotten password is reset at `/password/forgot`, by a link to `/password/reset`. As in LPHP the answer is the same whether or not the address has an account, an address gets 3 links in 15 minutes and a client 10 requests, the link works once and for an hour (`Accounts.reset_minutes`), and nobody is logged in by using it.
- LPHP puts this in the engine, behind a `PasswordResettable` provider. Here it is the `PasswordReset` service of `Accounts`, so a provider of your own writes its own.
- The token is encrypted, where LPHP signs it, and is bound to the account's revision, which every new password changes. It needs `APP_KEY` and `app.url`; without them the pages answer 404 and the login page has no link to them.
- So that the time the answer takes says nothing, the request does not wait for the mail. With a [queue](#queue) it is a job, holding the address only: the worker looks up the account and makes the link. Under `sync` it is sent from a task of the web process: at most 32 at once and further ones are dropped and logged, and one still being sent when the application stops is lost.
- Resetting does not clear the login limits: after too many wrong passwords the owner still waits them out.
- An email address is confirmed as in LPHP: by a link that lasts a day (`Accounts.verification_minutes`) and holds only for the address it was sent to, confirmed by a button so that a mail scanner opening it confirms nothing. Confirming twice is harmless. It needs `APP_KEY` and `app.url`, and `accounts:create` sends the first link.
- An address is changed on `/account`, which LPHP's starter cannot do. The current password is asked for, the link goes to the new address, and until it is confirmed the old one stays. Confirming logs the account out everywhere, ends reset links sent to the old address and tells the old address. The link works once, and a new password or suspension ends it.
- Asking for a change does not say whether the address is taken; the link to a taken one does not work. An account may have 3 links in 15 minutes, resends and changes together.
- Nothing is refused to an unconfirmed account. Code that needs a confirmed address asks `Accounts::email_verified`. There is no `auth.email_verified` hook.
- Two-factor login follows LPHP's `TwoFactor`: TOTP (HMAC-SHA1, six digits, 30 seconds, a step either side of now), ten recovery codes, and a password that alone logs nobody in. The account waits in the session for 5 minutes and 5 tries; after the fifth wrong code the password is typed again. An account also takes only 10 codes in 15 minutes however many sessions it uses, and past that even a right code gets a 429. The count is kept in the process, like every limit here.
- It is turned on in two steps, so that a secret nobody scanned locks nobody out: the secret and its QR code are shown (an SVG made with the `qrcode` crate, where LPHP draws its own), and it is stored when a code from the app is typed. Turning it off, and new recovery codes, ask for the current password and a code.
- A code works once. The time step is stored in the database and claimed by an `UPDATE` that only a later step can win, so that two requests carrying one code cannot both log in, on any database; LPHP claims it in the rate-limit store. A recovery code is a SHA-256 hash deleted by the request that uses it: they are 50 random bits, which is why a fast hash will do where LPHP uses Argon2.
- The secret is encrypted with `APP_KEY`, bound to its account; without a key there is no two-factor and the pages answer 404. If the key changes the secrets cannot be read, and `accounts:two-factor:off` is the way back.
- API tokens do not ask for a code, as in LPHP. Logging in with a password is the only way in that asks for one, since there is no other first factor yet; when social login comes it has to ask too.
- Not built: events (`auth.two_factor_*`), and "remember this browser".
- As with a reset, LPHP puts verification in the engine, behind an `EmailVerifiable` provider; here it is the `EmailVerification` service of `Accounts`. The token is encrypted rather than signed. With a queue the mail is a job; under `sync` the request waits for it.
- API tokens follow LPHP: the token goes before the session, one that stands for nobody leaves the session to speak (except on a route without the CSRF check, where the session never does), and only a fingerprint is stored. A token has all its account's roles; there are no narrower scopes. A new password does not end it.
- `TokenProvider` is declared with `token_provider`, apart from the user provider, where LPHP's extends it. The token reaches `Auth` as `Bearer` in the request context.
- LPHP leaves storing tokens to the application. `Accounts` does it here, with commands only: there is no page or endpoint where users make their own. A token expires after 90 days unless told otherwise.

Not yet: social login. `accounts:password` also sets a password, for whoever has no mail.

### Capabilities and roles

LPHP's model: a module declares capabilities and roles, a role grants capabilities, `name.*` or `*` and may inherit other roles, and an identity carries role names. A route takes `.can("invoice.void")`, which implies a login; several all apply. A guest gets 401, an account without the capability 403. `Authorizer` answers the same question in code, about a particular record with `allows_on` and `authorize_on`. An `authorization.decision` filter may refuse what the roles allow; it is not asked about what they refuse, and the value it gets can only be turned into a refusal. A route or a check naming an undeclared capability, a name declared twice, an unknown inherited role and roles inheriting each other are errors; all but the check in code stop the boot. `auth:access` lists what is declared.

`Accounts` keeps the roles an account holds in `account_roles`, with `accounts:grant` and `accounts:revoke`, and declares `admin`, which grants `*`. A change applies from the next request.

`Accounts` also keeps roles of its own, so that who may do what can change without building again: `accounts:role:set`, `accounts:role:list` and `accounts:role:delete`, given and taken with `accounts:grant` and `accounts:revoke`. Definitions are in `account_role_definitions` and assignments in `account_database_roles`. They reach the engine as `Identity::stored_roles`, each name with its grants, which count beside those of the declared `roles`.

- A database role holds only declared capabilities, each named in full: no `*` or `invoice.*`, and it inherits nothing. Names no enabled module declares are dropped when an account is read, so a row written by hand grants no more.
- It cannot take the name of a declared role. Should a module declare that name later, the two stay apart: the database assignment gets only what the database role holds.
- Deleting a role takes it from every account.

Differences from LPHP:

- The declarations are `m.capability` and `m.role`, and the route method is `.can`.
- Roles have no description.
- Every authorization check is asynchronous.
- Database roles are set as a comma-separated list, where LPHP reads a JSON file of booleans. There `{}` empties a role; here an empty role is refused and `accounts:role:delete`, which LPHP does not have, removes it.
- `accounts:grant` and `accounts:revoke` serve both kinds, where LPHP has `accounts:role:grant` and `accounts:role:revoke`. Giving or taking a database role does not log the account out, as it does in LPHP.
- Assignments of database roles have a table of their own, where LPHP marks them with a column.
- Roles are managed on the command line only.
- Guests hold no roles; there is no setting to give them some.
- Templates have no `can` function: a handler or slot data function decides what to show.

### Validation

LPHP's schemas, in `lynx-schema`, which knows nothing about HTTP. A `Schema` is a set of typed fields; it converts a value only where there is one reading of it, drops undeclared keys, applies defaults and collects every problem by path. `validate` returns the cleaned value or the problems, `deserialize` the same into a type with `serde`, and `request.read` does that for a form or JSON body. The failure is `Error::Invalid`, which the pipeline answers with a 400: `fields` in the JSON document, one line in the plain one. Neither repeats what was sent. At most 100 problems are listed.

Differences from LPHP:

- A constraint that cannot apply to a type does not compile. A bad pattern, a repeated field or a default that breaks its own rules panics where the schema is declared; keep schemas in a `LazyLock`.
- Bounds are Rust ranges, a pattern must match the whole value and needs a description of what is expected.
- `trim()` is new, and is opt-in.
- In a form, a blank box counts as absent, and a list takes every value of its name or `name[]`. Forms have no nested objects.
- A list longer than its `size` allows is refused without checking its items.
- There is no `serialize` (a Rust type already fixes what goes out), no `describe` (so no `expected` block in the 400), and no schema name.
- Only bodies are read by `request.read`; the query string and route parameters are not.

### Databases

SQLite, PostgreSQL, and MySQL or MariaDB. The URL chooses: `sqlite:`, `postgres:`, `mysql:` or `mariadb:`. The query builder, models, migrations and sessions are the same on all of them, and statements are written with `?` and name things in "double quotes" on all of them. SQLite reads a double-quoted name that matches no column as a string, so a raw statement with a mistyped column can succeed there; the query builder quotes with backticks on SQLite, so its mistakes are errors. SQL Server is not supported.

`app/tests/databases.rs` and the session tests run on SQLite, and on the others as well when `LYNX_TEST_POSTGRES_URL` or `LYNX_TEST_MYSQL_URL` names a server. CI runs them on PostgreSQL 18, MySQL 8.4 and MariaDB 11.4; MariaDB 10.4 has been tried by hand.

Migration runs on a server that start together take turns, as in LPHP: a lock is held for the whole run, a second run waits up to ten seconds for it, and each migration is applied once.

On both kinds of server, unlike SQLite:

- Only booleans, integers, floats, decimals, text and binary columns can be read. Cast anything else in the query, such as a timestamp or JSON to text. A decimal is read exactly: a whole number that fits as an integer, any other as text.
- `like` minds the case of letters.
- A raw statement holds one statement, not several.

**On PostgreSQL:**

- Types are strict. A number compared with a text column, or a `bool` written to a number column, is an error. Use `t.boolean(..)` for a `bool`.
- A failed statement ends its transaction. Later statements in it fail, and `commit` returns an error. Catching `Error::Duplicate` and carrying on works only outside a transaction.
- Text sorts by the database's collation, and `NULL` sorts last, not first.
- Text cannot hold a zero byte; a value that has one is a 400.
- A table or column name may be 63 bytes. Statements are numbered for it: a `?` in a string, quoted name or comment is left alone, and `??` is one `?`.

**On MySQL and MariaDB:**

- `t.string(..)` is a `VARCHAR(255)`; a longer value is a 400. `t.text(..)` has no practical limit but cannot be indexed.
- Tables are made `InnoDB`, `utf8mb4`, with the `utf8mb4_bin` collation: case matters to what is equal and unique, but spaces at the end do not.
- **A failed migration is not undone.** Changes of structure are committed as they run, so those made before the failure stay, and the migration is not recorded.
- After a deadlock or a lock wait timeout the transaction refuses everything more, and `commit` returns an error.
- Each connection adds `ANSI_QUOTES`, `NO_BACKSLASH_ESCAPES` and `STRICT_ALL_TABLES` to the server's `sql_mode`, and uses `READ COMMITTED`. A server with its binary log in `STATEMENT` format refuses writes at that level: use `MIXED` or `ROW`.
- MySQL's default way of checking a password needs an encrypted connection.
- In your own `CREATE` or `ALTER` statements, MySQL 8 can refuse or change a quoted string inside an expression default if it has a quote, backslash or line break, because of `NO_BACKSLASH_ESCAPES`. `t.text(..).default_value(..)` writes it in hex to avoid this.
- A table or column name may be 64 bytes.

### Changing tables

As LPHP's: `tables.create`, `tables.alter` and `tables.drop`.

```rust
tables.create("notes", |t| {
    t.id();
    t.big_integer("account_id");
    t.foreign("account_id").references("accounts").on_delete(ForeignAction::Cascade);
    t.unique(&["account_id", "id"]);
});
tables.alter("notes", |t| {
    t.string("title").default_value("");
    t.rename_column("body", "text");
    t.drop_column("draft");
});
```

`alter` has `drop_column`, `rename_column`, `drop_index`, `drop_unique` and `drop_foreign`, and adds with the same methods as `create`. It drops foreign keys, indexes and columns first, then renames, then adds. A migration's statements are all written before the first runs, so what the builder knows a database cannot do is refused with nothing changed.

- A column added to a table must be nullable or have a default. An id cannot be added.
- Column types cannot be changed and tables cannot be renamed. Use a raw statement.
- A foreign key column is a `big_integer` where it points at an `id`. Left unsaid, a delete or key change is refused while rows point there. The database's refusal is an ordinary error, a 500: check first where a user can cause it.
- Names are made from the table and columns, as `notes_account_id_foreign`; one over 63 bytes is cut and given a hash. A rename keeps the old names.
- Drop a column's index and foreign key in the same change. Otherwise SQLite refuses to drop it, PostgreSQL drops a whole index over it, and MySQL takes it out of the index, which can make a unique one stricter.
- **SQLite** takes a foreign key only in `create`, or on a nullable column with no default added in the same `alter`. It cannot drop one. Dropping a table that others point at deletes its rows first, so their `on_delete` acts; PostgreSQL and MySQL refuse the drop.
- Renaming a column needs MySQL 8.0 or MariaDB 10.5.2. An older server is refused before the migration runs anything.

Queries go on working while another process changes a table. For that, a statement with a `*` in it, as a query builder read with no `select` has, is not kept prepared on SQLite or PostgreSQL. **Name the columns of reads that run often.** A one-row read with `*` took about 1.8 times as long as a named one on PostgreSQL 18 and 1.5 times on SQLite (324 against 178 and 122 against 81 microseconds, on one Windows machine with the server local); across a network, PostgreSQL's second round trip costs more. Models say theirs in `Model::COLUMNS`, and sessions, accounts, `count` and `exists` use no `*`. On SQLite the schema is read first in the same call; a change that lands in the moment between the two can still fail that one request.

### Joins, grouping and aggregates

As LPHP's query builder has them:

```rust
let revenue = Query::table("customers AS c")
    .select(&["c.region"])
    .aggregate(Aggregate::count(), "orders")
    .aggregate(Aggregate::sum("o.total"), "revenue")
    .join("orders AS o", "o.customer_id", "=", "c.id")
    .left_join_with("refunds AS r", |j| j.on("r.order_id", "=", "o.id").filter("r.status", "=", "settled"))
    .filter_null("r.id")
    .group_by(&["c.region"])
    .having(Aggregate::sum("o.total"), ">", 10000)
    .order_by_desc("revenue");

let total = Query::table("orders").filter("status", "=", "paid").sum(&mut db, "total").await?;
```

- `join` and `left_join` compare two columns; `join_with` and `left_join_with` take more, and values. A join with no condition is refused. `filter_column` compares two columns anywhere else.
- `select` takes `table.column`, `table.*` and `name AS other`. With a join, name what you want: `*` returns both tables' `id`, which `Row::read` refuses.
- `count`, `exists` and `page` of a grouped query count its groups. `sum`, `avg`, `min` and `max` are refused on one; select those with `aggregate`. They give `None` where nothing matches.
- `having` takes an aggregate, not a selected name. Select only grouped columns and aggregates: PostgreSQL refuses others, and SQLite and MariaDB take any row's.
- `update`, `delete` and `insert` refuse joins and groups, and so does `cursor`, which could not be sure of a unique key. Do not order a cursor by a decimal column either.
- **What a total comes back as differs.** `SUM` of integers is an integer. `AVG` is a float on SQLite and a decimal, so text, on the servers; an `f64` field reads either. For money, read the text.

Differences from LPHP:

- No `right_join`: swap the tables of a left join.
- No raw expression yet: use a raw statement. Upserts and row locks are built (section 3.5).

### Ranges and `OR`

```rust
let found = Query::table("notes")
    .filter("owner_id", "=", me)
    .filter_between("created", from, to)
    .filter_any(|any| {
        any.filter("title", "like", term.as_str())
            .filter_all(|all| all.filter_null("title").filter("body", "like", term.as_str()))
    });
```

- Filters on a query all have to hold. `OR` is written only as a group, `filter_any`, and a group is always bracketed. `filter_all` inside one gives `a OR (b AND c)`.
- LPHP also has a flat `orWhere`. LYNX does not: `owner AND a OR b` reads as `(owner AND a) OR b`, which returns other people's rows.
- A group with nothing in it says what it means: `filter_any` of nothing matches no row, where LPHP leaves an empty group out. Add the group only when there is something to look for.
- `filter_between` includes both ends. Neither it nor `filter_not_between` matches `NULL`.
- `update` and `delete` refuse a query whose conditions every row meets, however they are nested.
- `like` is SQL's own: `%` and `_` in what a user typed are wildcards, and whether case matters depends on the database.
- `having` conditions are joined with `AND` only, and `join_with` has no `OR`.

### Repositories and pagination

A repository is a service with methods named after what the module does, as in LPHP, which publishes no `find` or `save` on its base class. Here there is no base class at all: `Query` is the plumbing. Rows are read into a type with `serde` by column name (`Row::read`, `get_as`, `first_as`); a 0 or 1 may be read as a `bool`.

`page` is LPHP's numbered page: an offset and a count on every request. `cursor` is its keyset walk: the query's order with the key last, forwards and back, with the first order column bounded separately so that an index is used. A cursor carries the order it was made for; a malformed one, one for another order, or on a server one holding a value that does not suit its column, is `Error::Invalid` and so a 400. It is not signed: it only moves a read position within the query's own conditions. Order columns must not hold NULL, and want an index.

Differences from LPHP:

- A bad cursor is a 400 without the handler catching anything.
- Page 0 is page 1.
- A read model is any struct read with `get_as`; the columns are not taken from it, so select them yourself.
- There is no `chunk` (loop over `cursor`) or `stream`, and no in-memory data source for testing a repository; use `sqlite::memory:`.
- `filter_not_in` with an empty list excludes nothing, and on its own does not count as the condition an update or delete requires.

### Models

As in LPHP, a model is not an active record: it has no `save` or `delete` of its own and loads nothing by itself. `Model` names a table and the `id` field; `serde` supplies the columns, so no code generator is needed. `Tracked<M>` holds a model with the columns it was loaded with and derefs to it. `find`, `store` and `delete` are what a repository calls: `store` inserts a new model and fills in its id, or updates only the columns that differ. A row that has gone is a 404. A field may be a number, `bool`, text, `Vec<u8>`, an enum without data, or an `Option` of one of these; anything else is refused when stored.

**Optimistic locking.** Two people open the same record and both save: the second would silently undo the first. A model with `const VERSION: Option<&str> = Some("version")` (and `version_mut` giving the field) has an integer column that counts writes. A new row starts at 1. `store` and `delete` change the row only if it still has the version the model was loaded with, and `store` raises it by one, in the model as well as in the row. If somebody got there first the answer is `Error::Stale`, which a request turns into a **409** ("Somebody else changed this. Reload it and try again."); a row that has gone is still a 404. Nothing changed means nothing written and no new version. The version is not edited by hand: a changed one is an error. One database round trip more is spent only when the write found no row, to tell the two cases apart. It covers models, not rows written with `Query`. Hidden form fields can carry the version to the next request: load the row, set the fields the form sent, and give the version it was shown by comparing it before `store`.

Differences from LPHP:

- **No identity map.** Each load is its own copy. Two copies that change one column overwrite each other, and there is no version check.
- **No relation declarations or `related()`.** A repository loads related rows with `filter_in`, matches them with `index_by` or `group_by`, and returns a type that holds both, so a relation nobody loaded does not compile.
- **Models can be serialised**, because that is how their columns are read. What goes into a response is the handler's choice, not something the type prevents.
- Ids are integers, and the column is `id`.
- A row fills the fields directly, past any constructor; LPHP builds a model through its constructor.
- `skip_serializing_if` on a field that then disappears is an error, not a silent lost change.
- Encrypted fields are listed in `Model::ENCRYPTED`, not marked with an attribute.
- Columns may be listed in `Model::COLUMNS`, which `find` and `load` then read instead of `*`. A field it leaves out is an error when a row is loaded.

### Encryption

`Encrypter` is LPHP's: XChaCha20-Poly1305 with a random nonce, the purpose authenticated with the value, and a key derived from `APP_KEY` by HKDF so that it is not the one that signs. `APP_PREVIOUS_KEYS` only decrypt. Without a key, `encrypt` fails and `decrypt` returns `None`.

A model's `ENCRYPTED` columns are encrypted by `store` and decrypted by `find` and `load`, for the purpose `<table>.<column>:<id>`. The key reaches them with the database connection, which the engine sets up; a `Database` opened by hand needs `with_cipher`. Nothing is stored as plain text when something is wrong: no key, a name matching no field, or a field that is not text all fail. A column that does not decrypt is an error, never a quiet `NULL`. `reseal` writes the encrypted columns again under the current key.

Differences from LPHP:

- Tokens are LYNX's own and not readable by LPHP, nor the reverse.
- The purpose names the table, column and row id, not the class and property: renaming the column or table, or changing the id, leaves old values unreadable. LPHP does not bind the row, so there a token copied to another row still decrypts. When the database chooses the id, `store` writes the row and then encrypts again for that id, in one transaction. Putting back an earlier token of the same row and column is not detected.
- `Query` writes and reads what is stored. LPHP's `insertMany()` and `updateWhere()` encrypt.
- No encrypted cookies yet, and no `security:check` to warn about a previous key left in place.

### Rate limits

Password guessing is limited inside `Auth::verify`, with LPHP's three limits and defaults: `auth.throttle.per_login_ip` (`5/15m`), `per_ip` (`30/15m`) and `per_login` (`100/1h`). Only failures count, a success clears the first, and past a limit the answer is a 429 with `Retry-After` before the password is looked at. `auth.throttle.enabled = false` turns it off, an unreadable limit stops the boot, and `auth.throttled` fires on a refusal. A route takes `.rate_limit("60/1m")`, counted per route and client address before the CSRF check, and a refusal adds the `RateLimit-*` headers. Code of its own can use the `RateLimiter` service.

LPHP's `per_login` limit lets anybody shut an owner out: about 20 addresses fill it. LYNX adds known devices. A successful password check gives the browser a `known-device` cookie (`__Host-` prefixed with secure cookies, 90 days, renewed at each login, kept across logout): a random id, an expiry and an HMAC over both and the login, under `security.key`. A login attempt that presents a valid one for that login is counted under `auth.throttle.per_device` (`5/15m`) instead of `per_login`; `per_login_ip` and `per_ip` apply as before. `auth.throttle.known_devices = false` turns it off, and without a key there is none.

- It does not help an owner on a browser that has never logged in, or whose cookies were cleared.
- A browser remembers one account: logging in to a second replaces the first.
- Nothing is stored on the server, so one device cannot be withdrawn, and a password change does not forget it. A stolen cookie logs nobody in; it allows `per_device` guesses until it expires. Changing the application key forgets every device.

A limiter holds at most 100,000 counters. When full it forgets the expired ones, then a tenth of the rest: those that have used least of their limit first, then those closest to expiring. The login throttle has a limiter of its own, so route limits and module code cannot push its counters out, and the `RateLimiter` service cannot reach them. This raises the price of a flood rather than ending it: roughly 13,000 client networks making failed logins can still fill the login limiter with used-up counters.

The client address is `ctx.client_ip()`. `X-Forwarded-For` is believed only from `http.trusted_proxies` (addresses or CIDR blocks), read from the right as LPHP reads it.

Differences from LPHP:

- Counts are held in memory unless `cache.rate_limits = "shared"` (see [Cache](docs/architecture.md#cache)). In memory they start again on restart and each instance counts on its own, and at most 100,000 keys are held; past that the ones closest to expiring are dropped. There is no file or Redis store.
- With shared counts, a route's limit is counted after the CSRF check, not before it, because the store has to be waited for. A counter that cannot be reached makes the request an error: nothing is let through unchecked. Every refused request costs two statements, one to count it and one to take it back. The count is approximate under a flood, as a refused attempt is counted for a moment.
- A login attempt is counted before the password is checked and given back if it is not a failure, so guesses sent all at once cannot all be checked. As a result, more simultaneous correct logins than a limit allows can be refused.
- An IPv6 client is counted as its /64 network.
- An unreadable `trusted_proxies` entry, or a /0 block, stops the boot. LPHP ignores it and reports it in `security:check`.
- The limit is a method on the route, not route metadata.

### Cache

Values kept for a while, and locks, in the `lynx-cache` crate. `config/cache.toml` (or `CACHE_STORE`) says where: `memory` (the default, this process only), `database` (the `cache` table, seen by every instance; run `migrate`), or `null` (nothing is kept). `cache.ttl` is how long a value lasts when stored with no time of its own, `cache.capacity` the most entries of `memory`.

The `Cache` service is handed to handlers like any other. `get::<T>(key)` returns `None` for a miss, and `Some(None)` for a stored `null` if asked for an `Option`; `set`, `set_for(key, value, seconds)`, `has`, `delete`, `clear`, `remember(key, || async { .. })` and `remember_for`. Values are anything `serde` can write, kept as JSON. `namespace("users")` is a part of the cache that `clear` empties alone. A key is up to 128 of letters, digits and `. : _ -`.

`cache.lock(name, seconds)` gives a `Lock`: `acquire()` takes it if free, `block(wait)` waits, `release()` frees it only if it is still this lock's, and `run(wait, work)` takes it, runs the work and frees it, whatever the work returns. A lock frees itself after its seconds, so work that dies does not hold it for ever; work that outlasts it may run twice at once. It is not released when dropped. On the `database` store, taking is one insert, so of many at once one gets it; on `null` nobody does.

`cache:status`, `cache:clear` and `cache:prune` (delete expired rows: schedule it with `s.command("cache:prune", &[])`) are commands. `database` values are encrypted whenever there is a key, bound to their row, so a value copied to another row does not open. Without a key they are plain text: do not cache secrets then. If the key changes, old values read as misses.

Shared rate limits: `cache.rate_limits = "shared"` counts every limit (routes, login throttle, two-factor, verification and reset mails) in the `cache` table, so that two instances count together. It needs the `database` store. The counter is a row locked in a transaction, so concurrent counts are exact; a limit costs a few statements, where in memory it costs none.

Differences from LPHP:

- Stores are `memory`, `database` and `null`. There is no `file` store and no Redis. `memory` also holds a fixed number of entries.
- Values are JSON, not PHP serialisation, so a value is a type that `serde` can write: no closures or resources to refuse.
- `clear` on a namespace leaves namespaces inside it. A store's failure is an error, where LPHP's database store answers a miss or `false`.
- A key's namespace is what comes before its first `:`, so a key with a `:` and no namespace sits in the namespace before it.
- Not built: tags, `increment` and `decrement` as values, a stampede guard in `remember`, and a cache of rendered pages or routes.

### HTTP client

Calling other services, in the `lynx-client` crate. A handler takes `Arc<Client>`; every setting returns a new client, so one caller's token never reaches another's request:

```rust
let charge = client
    .bearer(&key)?
    .timeout(Duration::from_secs(10))
    .retry(2)
    .post("https://api.example.com/charges")
    .json(&json!({ "amount": 500 }))
    .send()
    .await?
    .error_for_status()?   // a 4xx or 5xx becomes an error
    .json_at("data.id");   // or .json::<T>(), .text(), .status(), .header("..")
```

`get`, `head`, `post`, `put`, `patch` and `delete` start a request; `.query(&[..])`, `.header(..)`, `.json(&v)`, `.form(&[..])` and `.body(bytes, content_type)` fill it in. `base_url`, `header`, `bearer`, `timeout`, `retry`, `retry_delay`, `retry_always`, `public_only`, `no_redirects` and `max_body` are set on the client. `config/client.toml` gives the defaults: `timeout` (30 seconds), `max_body` (10 MiB) and `user_agent`.

- **Retries** are for failures that may pass: no connection, a timeout, a 429 or a 5xx. Only GET, HEAD, PUT, DELETE and OPTIONS are retried, unless `retry_always()` says repeating is harmless: a POST that timed out may have charged the card. The wait doubles from `retry_delay` (100 ms); a `Retry-After` in seconds is obeyed, up to a minute.
- **Redirects** are followed here, up to five. A 301, 302 or 303 turns the request into a GET without its body; a 307 or 308 keeps both. A redirect to another origin takes only `Accept`, `Accept-Encoding`, `Accept-Language` and `User-Agent` along, so credentials stay behind, and is refused if there is a body to send. A `Location` that is not http or https is refused.
- **`public_only()`** is for a URL somebody else supplied: a webhook address, an avatar to fetch. The host is resolved, the request is refused if any address is this machine, a private network, link-local (cloud metadata), carrier-grade NAT or otherwise reserved, including an IPv4 address wrapped in IPv6, NAT64 or 6to4, and the connection goes to the very address that was checked, so a second lookup cannot answer differently. Every redirect is checked again. A URL with a user in it (`http://good@evil/`) is refused always: put credentials in a header.
- **TLS** uses rustls with the operating system's certificate authorities. On Linux that is the `ca-certificates` package; a fresh Windows machine can lack a rarely used root until Windows fetches it.
- **Errors** say the method, the host and why, and never the path, the query or the body, which hold keys. Each try is announced on the `HTTP_SENT` hook with the method, host, status, milliseconds and attempt, and nothing else.
- **`Fake`** answers from a list instead of the network, for tests: `client.faked(&Fake::new().reply("POST https://api.example.com/charges", Reply::new(201).json(&..)))`, then `fake.requests()`. A request no route matches fails.

Differences from LPHP:

- One connection per request: no pooling and no HTTP/2. The cost is a handshake; the gain is that the address checked is the address used.
- The answer is read whole, up to `max_body`; no streaming to a file. Compressed answers are not asked for.
- No `http.client.request` filter; the request is built by the code that sends it.
- A `Retry-After` as a date is ignored; only seconds are read.
- Not built: cookies kept between requests, proxies, client certificates, multipart bodies, a body read as a stream.

### Webhooks

Receiving webhooks, in the `lynx-webhook` crate: is this really from Stripe, and have we seen it before? Declare each sender in `config/webhooks.toml`; its secret is in `WEBHOOK_<NAME>_SECRET` (`WEBHOOK_STRIPE_SECRET`), several separated by commas while one is replaced. A source with no secret, or a cache that is `null`, stops the boot.

```rust
r.post("/webhooks/stripe", stripe).without_csrf();

async fn stripe(request: Request, webhooks: Arc<Webhooks>, queue: Arc<Queue>) -> Result<Response> {
    let delivery = webhooks.receive("stripe", &request).await?;   // 400 unless Stripe signed it
    if !delivery.duplicate {
        queue.push(&request.ctx, &HandleStripeEvent { payload: delivery.payload }).await?;
    }
    Ok(Response::text(""))   // at once; the work is queued
}
```

The formats are `stripe`, `github`, `shopify`, `standard` (what Svix, Resend, Clerk and others send, per the Standard Webhooks specification) and `hmac`: a header holding the HMAC of the body, with `header`, `algorithm` (sha256 or sha512), `encoding` (hex or base64), `prefix`, `id_header` and `kind_header` set to match the sender. A source named for one of the first four needs no `format`.

- The signature is over the raw body and is compared in constant time. Any of a source's secrets will do.
- Stripe and Standard Webhooks sign a timestamp: one more than `tolerance` (300 seconds) from now is a 400.
- `receive` remembers each delivery for `remember` seconds (a day) with the cache's atomic `add`, so the second is a `duplicate`. If queuing the work then fails, `release(&delivery)` forgets it so the sender's retry is processed. `verify` only checks the signature, for a caller that records deliveries itself, in the transaction that does the work.
- Where the id is part of what was signed (stripe, standard) it is the delivery's identity. Where it is not (github, shopify, hmac), whoever captured a body could send it again under a new id, so the body is the identity.
- With the `memory` store a restart forgets what was seen, and with two instances each has its own memory: use the `database` store for more than one.

Differences from LPHP:

- A source's secret is read from the environment, not `security.webhooks` in a file; mistakes are found at boot, not at the first delivery.
- A delivery of a format that signs no id is told apart by its body; LPHP used the id header, which nobody signed.
- `standard_signature` signs a delivery, for tests of a receiver or webhooks of your own. Sending webhooks with retries and a log of attempts is not built.

### Debug output

What may hold a secret leaves its values out of `{:?}`: `Config` lists its keys, a `Row` its columns, a `Tracked` model its table and id, and a `Cookie` everything but its value. Formatting the model itself (`&*model`), a single `Value`, or a type of your own still prints what it holds.

### Security headers

Every response, error documents included, gets LPHP's five: `X-Content-Type-Options`, `X-Frame-Options`, `Referrer-Policy`, `Cross-Origin-Opener-Policy` and `Permissions-Policy`. HTML responses also get LPHP's default Content-Security-Policy. A header a response already has is kept. Settings are `security.headers.csp` (replaces the policy on every response; `""` sends none), `extra` (adds or replaces; an empty value removes), `hsts_days` and `hsts_subdomains`. HSTS is off by default and sent only when a trusted proxy says `X-Forwarded-Proto: https`.

Differences from LPHP:

- The default policy is always sent. LPHP withholds it in debug mode for its debug page, which LYNX does not have.
- A setting of the wrong type or an unusable header stops the boot. LPHP ignores it.
- The headers are added by the HTTP layer after the `response.instance` filters, not by a filter. A module changes one by setting it on its response, or through configuration.

### Maintenance mode

`down` answers every web request with a 503 until `up`; the console, queue workers and the scheduler keep running. The state is one file, `system/runtime/maintenance.json` (not committed), which a running server looks at at most once a second, so `down` and `up` take effect within that on every process of the machine. A server on another machine needs its own `down`: the file is per machine, as the scheduler's locks are.

```text
down --retry=120 --message="Back at 14:00" --allow=10.0.0.0/8,203.0.113.7 --secret=<16 or more characters>
up
```

- The 503 carries `Retry-After` (`--retry`, 60 seconds by default; 0 sends none), the message, and the security headers. A client that asked for JSON gets JSON. Files under `/assets` are still served, so the page keeps its stylesheet; nothing else is, not even a path that does not exist.
- **`--allow`** lists addresses and CIDR blocks that are served as usual. The address is the client's as `http.trusted_proxies` works it out, so a client cannot claim one. `0.0.0.0/0` and entries that are not addresses are refused.
- **`--secret`** makes `/?lynx_bypass=<secret>` a way in: the browser is redirected to the same URL without the secret, with a `lynx_maintenance` cookie. The cookie is a hash of the start of this window and of the secret's hash, so it reveals nothing and stops working after `up` and a later `down`. The secret is a password anybody can try against the 503 page, so it has to be 16 or more characters (`security:key` prints one), and an address gets ten wrong guesses per 15 minutes, after which even the right secret is refused. The file holds the secret's SHA-256, not the secret.
- A file that cannot be read means down, not up: someone ran `down`, and failing open would put a half-migrated site in front of visitors. An entry in it that cannot be read is left out of the allow list, not trusted.
- `serve` says on start that maintenance mode is on.

Differences from LPHP:

- The cookie is `Secure` unless `session.cookie.secure` is false, as the session's is; LPHP follows the request's scheme.
- A running server looks at the file every second, where LPHP checks it on every request. A `down` is seen by other processes within a second.
- The bypass redirect is a 303, and the 503 page is the framework's plain document, not a template.
- The counts of wrong guesses are kept in the process, not in the shared rate-limit store.

### Storage disks

`lynx-storage` keeps files by name on a disk that `config/storage.toml` describes, so that code says `disk.put("avatars/ab12.png", bytes)` and settings say where that is. Take `Arc<Storage>`, then `storage.disk("local")?` or `storage.default_disk()?`; a `Disk` is a cheap handle.

| Driver | Where files are |
|---|---|
| `local` | A folder. A relative `root` is below the application's `storage/` folder (ignored by git), an absolute one is used as it is. Made when a file is first written. |
| `memory` | This process, up to `capacity` bytes in all. For tests. |
| `s3` | Not built: naming it stops the boot. The `Driver` trait is what an S3 driver would implement, and nothing else changes. |

A `Disk` has `put`, `get`, `get_text`, `exists`, `size`, `delete`, `list(prefix)`, `copy` and `url`. Paths are checked before any driver sees them: relative, `/` between plain names, no `.` or `..`, no name beginning with a dot, no `\ : < > " | ? *` or control character, no name Windows keeps for a device (`con`, `nul`, ...), at most 1024 bytes and 255 to a name. Anything else is an error, not a different file. So a path made from what a user sent cannot leave the disk, though it is still better to make names yourself, as `store_on` does.

On a `local` disk:

- A file is written beside its place and moved there in one step, so a reader never finds it half written, and a write over an old file replaces it whole.
- No link on the way is followed by a write, and a read that a link leads out of the folder is refused. `list` and `delete` do not follow links either.
- `list` returns the files below a folder, sorted, and at most 10,000: more is an error, so ask for a longer prefix. Partial files and dotfiles are not listed.
- `get` reads a whole file into memory, and refuses one over `max_bytes` (256 MiB unless set).
- Nothing is kept in a database: removing a file and saving its row are two steps, as with uploads.

A disk with `url` set can say where a browser fetches a file from (`disk.url(path)`). **This application does not serve a disk.** Without a `url`, files are private and only code reads them; serve them through a route that decides who may have which, or let a web server or CDN serve a folder.

### Base path

`app.base_path` (or `APP_BASE_PATH`) says where under its host the application is served, for one that shares a host: `base_path = "/shop"` for `https://example.com/shop/`. It is a path of letters, digits and `. _ ~ -` between slashes, and anything else stops the boot.

- **Coming in:** a path that begins with the base, as a whole name, is routed without it (`/shop/notes` is `/notes`; `/shopping` is not under it). A path that does not begin with it is routed as it is, so a proxy may strip the prefix or pass it. If a route of your own is called `/shop/...` and the proxy strips the prefix, that path is ambiguous: change one of them.
- **Going out:** `Urls::to` and `Urls::full`, so `url("name")` in templates, put the base in front. So do asset URLs, unless `assets.url` names another origin (a CDN), and the login redirect of a protected page, whose `next` is the address the browser used, base included. Code that writes a path of its own by hand uses `urls.path("/login")`, or `BasePath` from the request context in a filter. `Response::redirect` is not changed: it can lead anywhere.
- **Cookies** stay on `Path=/`, which the `__Host-` prefix of the session and CSRF cookies demands. Two applications under different prefixes of one host therefore see each other's cookies: give them different `session.cookie.name`s. The CSRF cookie's name is fixed, so two applications that sign tokens with different keys would overwrite each other's token on the same host: for those, use different hosts.
- **Not supported:** `X-Forwarded-Prefix`. A proxy cannot change the base from one request to the next, so it is a setting, not a header.

### Logging

`lynx-log` is where what the application says about itself goes. Code uses the `tracing` macros (`tracing::warn!(user = id, "refused")`, re-exported as `lynx::tracing`); `config/logging.toml` decides where it is written, how much, and what is hidden.

| Writer | Where records go |
|---|---|
| `stderr` | Standard error, as text or one JSON object a line (`format`). What a terminal, a container or a service manager takes. |
| `file` | One file a day, `<prefix>-YYYY-MM-DD.log` by UTC, in `logging.file.path` (below `storage/` unless absolute; `storage/logs` by default), appended to. Files older than `retention_days` are deleted when a new day's is opened and by `log:prune`. |
| `database` | The `logs` table, which the engine migrates itself. A task of its own writes in batches, so that no request waits for it; the queue is bounded, and a record that does not fit is dropped and counted. Old rows are deleted after `retention_days`. |

- **Level.** `debug` while `app.env` is not `production`, otherwise `info`; `logging.level` or `LOG_LEVEL` says otherwise. A writer's own `level` can only ask for less.
- **Channel.** An event's `target:` when that is a plain name (`tracing::info!(target: "audit", ...)`), and `app` otherwise. Events from `hyper`, `h2`, `rustls`, `tokio` and the like are written from `warn` up; `sqlx` is not written at all, so that the database writer cannot log about itself.
- **Secrets.** A field whose name contains `password`, `secret`, `token`, `api_key`, `authorization`, `credential`, `private_key`, `card_number`, `cvv`, `cookie`, `session_id` or `signature`, or is `auth`, is written as `[redacted]`; `logging.redact` adds names. This is by name: **a secret inside a message, or under another name, is written.** Values are cut at 2048 characters, a record keeps 50 fields to a depth of 4, and in text a line break or control character is escaped, so that nothing logged can pass for a line of its own.
- **Failure.** Logging does not fail a request. A writer that fails five times in a row is stopped; `log:status` says which, and why, and exits with an error then, so a health check can use it. `log:status --write` also writes a record. A write made by a writer while writing is dropped, not recursed into.
- **Commands.** `log:status [--write]` and `log:prune`.
- **Not built:** `syslog` (naming it stops the boot), `logrotate`-style size limits, shipping to another service, per-channel levels.

Fields of the `tracing` spans an event is inside are written with it, outermost first; a field the event names itself is the event's. Span fields are hidden by the same rules.

Query timing and profiling are not part of this.

### Request ids

Every request has an id, `RequestId` in its context (`request.ctx.get::<RequestId>()`). It is sent back in the `X-Request-Id` header of every response, errors, timeouts and refused bodies included. Every log line written while the request is handled carries it as `request_id`, because the pipeline runs the request inside a `request` span. A user can quote it to support, and it finds the lines that belong to that request.

- **Made here:** 24 hex characters. The first 8 are the time in seconds, so ids sort roughly by when they were made, and the rest are random. LPHP makes them the same way.
- **From a proxy:** with `http.trust_request_ids = true`, an `X-Request-Id` sent by a proxy in `http.trusted_proxies` is used instead, so a load balancer's log and this one agree. From anybody else, or when the setting is off (the default), the header is ignored, because a client should not choose the id its own requests are logged under. An id from outside must be 8 to 128 letters, digits and `. _ : -`, beginning with a letter or digit, and must come alone; otherwise a new one is made. Turning the setting on with no trusted proxies stops the boot.
- **Where it does not reach:** work a handler starts with `tokio::spawn`, unless it is `.in_current_span()`, and queued jobs and commands, which run apart from any request.
- **Differences from LPHP:** LPHP believes an incoming id from any client when `observability.trust_incoming_ids` is on; LYNX only from a trusted proxy. There is no `X-Correlation-Id`, and queued jobs do not carry the id of the request that queued them.

### Signed URLs

A link that carries proof it was made here: an unsubscribe link, a download that works for ten minutes. A route asks for it with `.signed()`; `SignedUrls` (take `Arc<SignedUrls>`) makes the links.

```rust
r.get("/unsubscribe/{id}", unsubscribe).name("unsubscribe").signed();

let link = signed.to(&urls, "unsubscribe", &[("id", "7")], Some(Duration::from_secs(7 * 86400)))?;
// /unsubscribe/7?expires=1760000000&signature=...
let in_mail = signed.full(&urls, "unsubscribe", &[("id", "7")], None)?;   // needs app.url
```

`sign(url, expires_at)` and `sign_for(url, lifetime)` do the same for a path of your own.

- **What is signed:** the path and every query parameter, sorted and in one spelling, under a purpose of their own (so a CSRF token is never valid as a link). A changed value, an added or removed parameter or a stretched `expires` is a 403, as is a missing, malformed or doubled `signature`. The scheme, the host and the base path are not signed, so a link survives a proxy or CDN in front, and a proxy that strips or keeps the prefix does not matter.
- **Expiry:** `expires` is Unix seconds, signed with the rest. Past it the link is a 410. Without a lifetime a link works for ever.
- **Key:** `security.key`, with `security.previous_keys` still accepted for checking, so a key can be replaced without breaking mailed links. Without a key `sign` fails, and a `.signed()` route stops the boot.
- **Order:** the check comes before CSRF, after a route's rate limit. A signed route that changes something still wants its CSRF token; a signature proves where a link came from, not that the person who followed it meant to.
- **A link is a bearer credential:** anybody who has it can use it until it expires, and it is in browser history, logs and `Referer`. Keep lifetimes short, and let the handler check anything that matters (that the account still exists, that the download is still allowed). `route:list` marks a signed route.
- **Not built:** a link that works once (that needs a place to remember it), and a template function: make the link in Rust and pass it to the template.

### Translations

`lynx-i18n` follows LPHP's localization, with TOML files in place of PHP arrays. The application's messages are `lang/<tag>.toml`, and a module's are `Lang/<tag>.toml` in its folder, embedded like its templates. **The files are the list of languages**: `lang/de.toml` is what makes `de` available, and there is no list to keep in step. A file is named by its canonical tag (`en`, `pt-BR`, `zh-Hant`, `es-419`); `pt_BR.toml` or `EN.toml` stops the boot rather than being skipped. Files are read once, when the application starts, so an edit shows after a restart (LPHP read them on each request).

```toml
updated = "Updated"
greeting = "Hello, :name"

[cart]                         # a table whose keys are all plural forms is one message
"=0" = "Your cart is empty"
one = ":count item in your cart"
other = ":count items in your cart"

[billing]                      # any other table is a group: billing.paid
paid = "Paid"
```

- **In a template:** `{{ "updated"|local }}`, `{{ "greeting"|local(name=user.name) }}` or the function `local("cart", count=cart.size)`. The result is text and is escaped like any other value, so a parameter holding `<script>` prints as `&lt;script&gt;`, and so does HTML written into a message: there is no way to mark a message as trusted HTML. The page's language is the variable `locale` (`<html lang="{{ locale }}">`); a handler that passes its own `locale` replaces it, and then `local` reads that.
- **In Rust:** take `Arc<Translator>`: `translator.get_for(&request.ctx, "greeting", &[("name", name)])`, or `get(locale, key, params)` for a language you chose, as for a mail in the recipient's. `has`, `available`, `default_locale`. A command or a job has no request and gets the default language.
- **Placeholders** are `:name`, replaced in one pass: a value holding `:other` is not read again, a `:name` without a parameter stays as written, and `12:30` is not a placeholder.
- **Plurals:** a `count` parameter chooses the form by the language's own CLDR rules (`zero`, `one`, `two`, `few`, `many`, `other`; Russian has `few` and `many`, Bengali counts 0 as `one`). `"=0"`, `"=1"` match exactly and are tried first. `other` is required, and is used when there is no count or it is not a whole number. A language the rules do not know reads as English does. A message found in the fallback language is pluralised by *that* language's rules.
- **Modules:** a module's key is prefixed with its name, `Notes.title`, so no two modules collide and a removed one takes its keys with it. The application's `lang/en.toml` may change one by writing `[Notes]` and the key: it is read after the modules'.
- **A missing key** is looked up in the language, then each less specific form of it (`bn-BD`, `bn`), then the default language, and if all miss the key is shown, so that it is visible on the page. It is logged at `debug` on the channel `i18n`.

**Which language a request has**, the first that names one there is a file for: the `language` cookie (the visitor chose), then the visitor's country, then `Accept-Language` in its order of preference (at most 1 KiB and 20 entries are read), then `localization.locale`, then `en`, then the first file. Each is tried from the most to the least specific form, and a value that is not a language tag at all (`../../config`) is skipped. With one language nothing is chosen and nothing is done. The country is the value of the header `localization.country_header` names (`CF-IPCountry`), **read only when the request came from a proxy in `http.trusted_proxies`** (anybody else could write their own), mapped to a language by `[countries]` in `config/localization.toml`, the application's policy for visitors from each country: a visitor in Bangladesh whose browser is in English sees Bengali until they choose otherwise. `Translator::remember("bn")` makes the cookie, and a 400 for a language there is not a file for, so a form's value can be passed to it as it is:

```rust
r.post("/language", |request: Request, translator: Arc<Translator>| async move {
    let cookie = translator.remember(&request.input("locale").unwrap_or_default())?;
    Response::redirect("/")?.with_cookie(&cookie)
});
```

The framework renders no language picker.

**Caches:** a response whose page was made with the visitor's language says `Vary: cookie, accept-language` (and the country header, when one is set), so that a CDN keeps one copy of it for each. Every page rendered by a template counts, since each is given `locale`; a response that rendered no template does not. A country that is found some other way, such as from an address, has no header to name, so do not put a shared page cache in front of pages localized that way.

`lang:list` shows the languages and how many messages each has; `lang:check` lists what each language lacks that the default has, what it has that the default does not, and placeholders that differ (a `:name` dropped or invented), and exits with an error if there is any.

Not built: a MaxMind database as a country source (the header is the only one), a `CountryResolver` to replace it, a language subdirectory such as `lang/admin/`, `setLocale` that is not per call (pass the language to `get`), numbers and dates in a locale's format, translations kept in the database, and right-to-left handling.

### Audit history and the webhook inbox

Two more tools for changes that take several steps, as in LPHP.

**Audit history.** `audit.record(&mut tx, AuditChange::new(actor, action, entity, entity_id).before(json).after(json))` writes who changed what as a row of the caller's transaction, so the entry exists if the change commits and not if it rolls back. It takes a `Transaction`, so it cannot be called outside one. `before` and `after` are JSON and default to `null`: leave out `before` when the change created the record and `after` when it deleted it. Fields whose names look like secrets (`password`, `token`, `card_number`, and `logging.redact` names more) are stored as `[redacted]`, long text is cut and nesting is limited, by the same rules as the log. `audit.history(db, entity, id, limit)` returns the latest entries, newest first, at most 1000. If record ids are per tenant, put the tenant in `entity`.

**Webhook inbox.** `Webhooks::receive` remembers deliveries in the cache, which can lose them. `inbox.accept(&ctx, &delivery, &job)` takes a delivery from `Webhooks::verify` and, in one transaction, claims its key in `webhook_inbox` and writes the job to the queue (`push_in`). It returns `true` for a new delivery and `false` for a duplicate, which should be answered 200. A crash leaves neither a claim without a job nor a job without a claim. Under the `sync` queue the claim is committed, the job runs, and if it fails the claim is let go so the sender's retry is a new delivery. Old rows can be deleted by age (`received_at`) once the sender has stopped retrying.

`Transaction::insert_unique(table, row)` is the building block: it inserts behind a savepoint and returns `false` for a duplicate key, leaving the transaction usable (PostgreSQL otherwise refuses every statement after a failed one).

### MCP

The Model Context Protocol is how an AI client (a desktop assistant, an editor, an agent) asks the application to do something. A module offers tools to call, resources to read and prompts to fill in, as it declares routes:

```rust
m.capability("invoice.read", "See invoices.");
let number = Schema::new().field(Field::string("number").pattern("INV-[0-9]{1,6}", "an invoice number"));
m.mcp_tool(
    McpTool::new("invoice.find", "Find an invoice by its number.", number, |call: ToolCall, invoices: Arc<Invoices>| async move {
        match invoices.find(call.arguments["number"].as_str().unwrap_or_default(), &call.identity).await? {
            Some(i) => Ok(ToolReply::structured(json!({ "number": i.number, "total": i.total }), "Found it.")),
            None => Ok(ToolReply::error("No invoice has that number.")),
        }
    })
    .permission("invoice.read"),
);
m.mcp_resource(McpResource::new("invoice://{number}", "One invoice.", read_invoice).permission("invoice.read"));
m.mcp_prompt(McpPrompt::new("invoice.chase", "Draft a reminder.", vec![PromptArgument::new("number", "The invoice number.", true)], chase));
```

MCP holds no business logic and offers nothing a module did not name: no generic query, no files, no shell. A handler takes its call, then services as `Arc<Service>`, like a route.

- **Names.** A tool or prompt is `a-z`, digits, `.`, `_`, `-`, starting with a letter, at most 128 characters. A resource is an absolute URI (`status://app`), or a template whose placeholders are whole segments (`invoice://{number}`). A placeholder is percent-decoded and refused if it holds a `/` or a control character, but it is still the client's text: look it up, never use it as a path. A name declared twice, a bad name, or a permission no module declares stops the boot and names the module.
- **Permissions.** A capability may name an auth capability, granted through roles. A caller without it cannot tell the capability exists: it is not listed, and using it answers exactly as an unknown name would. The refusal is logged as a warning on the `mcp` target. Guests get nothing unless `mcp.allow_guests`, and then only what names no permission. The permission is the first check, not the only one: pass `call.identity` to your service to check the record itself.
- **Tool input** is checked with the tool's `Schema` (listed as its `inputSchema`, with `additionalProperties: false`). A key the schema does not name is refused, and so is anything over 256 KiB. Problems come back as invalid params with up to ten `{path, message}` entries, never echoing a value. An `Error::Invalid` from the handler is reported the same way; any other error is logged and the client is told only "The tool failed."
- **Answers.** `ToolReply::text`, `::structured(data, summary)` (build the value you mean to send) and `::error(text)` for a failure the model may work around. `McpContent::text`, `::json` and `::blob` for a resource; `Error::not_found()` is "Resource not found." `PromptReply::new(vec![PromptMessage::user(..)])` for a prompt, whose arguments are text: an unknown one or a missing required one is refused before the handler runs.
- **Logging.** Calls, reads and prompts are logged at info on the `mcp` target with the transport, caller id, capability, module and time. Arguments, results and contents never are.

**STDIO.** `mcp:stdio --user=ada` (a login, then an id; without it, a guest) serves one client over the pipe: one message per line in, one answer per line out, until stdin closes. The session is that user for its whole life, chosen by whoever may run the console. A line over 1 MiB is skipped whole and answered as an invalid request. Keep stdout for protocol messages only: a handler that prints to it breaks the client. `mcp.stdio = false` turns it off.

**HTTP.** With `mcp.http = true`, `POST mcp.path` (`/mcp`) takes one JSON-RPC message per request and answers it (200), or accepts a notification (202). It is stateless: no session id, no event stream. It is a route without the CSRF check, so the session cookie identifies nobody: only a bearer token from the application's token provider does. No token, or a refused one, is a 401 with `WWW-Authenticate: Bearer realm="mcp"` (a refused token is never taken for a guest). An `Origin` that is not `app.url`'s (or, without `app.url`, the `Host`) is a 403, which stops another site and DNS rebinding. A body that is not `application/json` is a 415, an `Accept` without JSON a 406, an `MCP-Protocol-Version` this server does not speak a 400. Supported versions are 2025-06-18, 2025-03-26 and 2024-11-05.

**Settings.** `mcp.enabled` (true) switches all of it; `mcp.name` and `mcp.version` are what `initialize` reports; `mcp.stdio` (true), `mcp.http` (false), `mcp.path` (`/mcp`) and `mcp.allow_guests` (false). `mcp:list` shows every capability, its module and what a caller needs. `modules/Notes` has an example of each kind: `notes.latest` for anyone signed in, `notes.add` behind `notes.write`, and the `note://{id}` resource. Not built: hooks and filters around calls, batches, paging of lists, and subscriptions.

### OpenAPI

The API is described as an OpenAPI 3.1 document, built once at boot from what the routes declare. A route is listed only if it says so with `.document(Operation)`, so a page or a login form never appears by accident:

```rust
r.get("/customers/{id}", show)
    .name("customers.show")
    .auth()
    .document(
        Operation::new()
            .summary("One customer")
            .path(Schema::new().field(Field::int("id").described("The customer id.")))
            .respond(200, ApiResponse::new("The customer").item(customer()))
            .respond(404, ApiResponse::new("No such customer")),
    );
```

An operation can set `summary`, `description`, `tag` (default: the module), `operation_id` (default: the route name with `_` for `.`), `path`, `query`, `headers`, `body`, `body_type`, `respond(status, ..)`, `respond_otherwise`, `secured` and `deprecated`. A response's body is `.json(schema)`, `.list(schema)`, `.item(schema)` (`{"data": ..}`) or `.collection(schema)` (`{"data": [..], "meta": {..}}`). A path parameter nobody described is a string with the route's `constrain` pattern.

The framework adds what its guards answer before a handler runs, in the error document's shape (`status`, `title`, `message`, `fields`): a 401 and bearer security for a route with `auth` or `can`, a 403 for `can`, a 429 for `rate_limit`. A response you declare yourself wins. `/reports/{year?}` is listed as two paths, because OpenAPI has no optional segment.

Schemas become JSON Schema: types, lengths, ranges, `enum`, `default`, nullable, nesting and `described` words. A `check` closure cannot be handed on, so its expectation is added to the field's description ("Must be kind."). A `pattern` is passed on, anchored, only when a JavaScript-style validator would read it the same way; one that uses flags (`(?i)`), POSIX classes, `\p{..}`, `\A`, `\z`, possessive quantifiers and the like becomes words instead, because a client that checks different input than the server is worse than none.

Handlers are not run, so responses are never guessed: a route without `respond` lists only what the framework adds. Nothing is checked against the document either: `body` describes the request, and the handler still validates it.

A mistake (a described path parameter the path does not have, an operation id used twice, two documented routes at one method and path, a header OpenAPI describes itself) stops the boot with a message naming the route. The same routes give the same bytes, so the file can be committed and diffed. `servers` is `app.url` plus the base path, never read from a request.

`openapi:export` prints the document, or `--file=openapi.json` writes it. Setting `openapi.route = "/openapi.json"` serves it too, with an `ETag` and a 304. It is an ordinary route, so `openapi.auth = true` or `openapi.can = "capability"` guards it, and **in production the boot refuses `openapi.route` with neither**, since the document maps the whole API. `openapi.title` (default `app.name`, else `API`), `openapi.version` (`1.0.0`) and `openapi.description` fill `info`. Not built: the Swagger UI page, the console switches, and `components.schemas` for named schemas, which are written inline.

### CSV imports

A module declares a kind of import, and any code can start one on a file that sits on a storage disk:

```rust
m.import(Import::new("people", schema, |row, tx| Box::pin(async move {
    Query::table("people").insert(tx, vec![("name", row["name"].as_str().unwrap_or_default().into())]).await.map(drop)
})));

let id = imports.start(&ctx, "people", "uploads", "people.csv").await?;
imports.status(id).await?;   // state, total, processed, accepted, rejected
imports.report(id).await?;   // the rejected rows, as a CSV
```

`start` reads the file once and refuses what no row could fix, with a 422 safe to show: not UTF-8, quoting that never closes, an empty header name, a header name twice, a required column of the schema missing, or a file over `imports.max_mb` (100). It then records the import with a fingerprint of the file and pushes the job `workflow.import`. A queue of `sync` runs it before `start` returns.

The job reads each row from the first one not yet done, builds a form from the header and the cells (a blank cell is absent, columns the schema does not name are ignored), and checks it with the schema. A row that fails the schema, or that the handler refuses with `Error::Invalid` or a duplicate (a unique key), is written to `csv_import_rejections` with its line and the reason, and the import goes on. Anything else the handler returns stops the import with an error, which the queue retries.

Each row is committed in its own transaction together with the progress counters, and what the handler wrote for a refused row is rolled back to a savepoint. A retry therefore continues after the last committed row and never imports one twice. It first checks the file's fingerprint: if the file was replaced, the import is marked `failed` ("The file changed after the import started") and not retried, because the rows done could no longer be told. The handler's transaction and the progress tables use `imports.connection` (the default connection if unset).

An import whose rows need to know who they are for is declared with `Import::given(name, schema, |row, given, tx| ..)`. The code that knows calls `prepare` (the checks and the record, without the job), queues work of its own, and calls `run_with(id, Some(Arc::new(..)))`; each row is handed that value. Transfers works this way. `forget(id)` deletes one import with its rejections.

The report has the columns `line`, `problem`, then the file's own header, so the sender can fix the rows and send them again. A cell that starts with `=`, `+`, `-` or `@` and is not a number is written with a leading `'`, because a spreadsheet would run it as a formula. The same goes for such a cell after leading spaces or control characters, and for one starting with a tab or carriage return. `write_csv_record` writes a line the same way. The `error` of a failed import says only that it stopped on an error; the cause is in the log. The file stays on its disk until you delete it.

`workflow:prune` (put it on the schedule) deletes what has outlived its retention: `workflow.inbox_days` for webhook inbox records (default 30; keep it longer than the sender retries, or a late repeat is handled again), `workflow.audit_days` for audit entries (default 0, which keeps them for ever; they are pruned on `audit.connection`, the default connection if unset, so set it if the changes are written elsewhere) and `workflow.imports_days` for finished or failed imports with their rejections (default 0, keep). A setting of 0 deletes nothing.

### Idempotency

A client that times out and sends the same request again must not pay twice. A route marked `.idempotent()` runs once for each `Idempotency-Key` header; without the header it runs as always.

- The first request runs and its answer is kept for `idempotency.ttl_hours` (24).
- The same key again, from the same caller, gets that answer back with `Idempotency-Replayed: true`, and the handler does not run.
- The same key while the first request is still running is a **409**. If that request died, its lock lapses after `idempotency.lock_seconds` (60) and a retry takes the key over.
- The same key for a different request (another route, query or body) is a **422**.
- A request that failed (an error, or a 5xx) lets its key go, so retrying runs it again. A 2xx, 3xx or 4xx answer is kept, up to `idempotency.max_body_kb` (1024); a larger one is not kept and the key is released.
- A key is 1 to 255 printable characters, once. Anything else is a 400.

A key belongs to the logged-in user, or to the client address for a guest, so a key somebody else guessed returns nothing. The key is stored hashed, and the answer is encrypted when there is a `security.key`. `Set-Cookie` is never replayed. `idempotency:prune` deletes what has expired, so run it now and then (a scheduled task does it); `route:list` marks the routes. The table comes with `migrate`.


### Feature flags

`lynx-feature` follows LPHP: code switched on for some people before everyone, without a deployment in between. Flags are `config/features.toml`:

```toml
dark-mode = true
old-search = false
new-checkout = { roles = ["staff"], percent = 10 }
```

A flag is `true`, `false`, or a table of rules, **any one of which** switches it on:

| Rule | On for |
|---|---|
| `accounts` | these identity ids |
| `roles` | identities holding any of these roles, declared by a module or kept by the provider |
| `percent` | that share of signed-in identities, 0 to 100 |

**A percentage is stable.** Who is in is decided by a hash of the flag's name and the identity's id (SHA-256, the first four bytes, modulo 100: the number LPHP computes, so nobody changes sides in a move from it). The same person is in or out on every request and on every machine, raising the number only adds people, and two flags at 10% reach different tenths. A guest has no id to hash or to list, so a percentage and `accounts` never include guests; a role can (`Identity::guest()` has none, as guest roles are not built).

**A flag nobody wrote is off.** Rules that do not parse (an unknown key, a `percent` of 120 or 10.5, a role given as a string, a name with a space) stop the boot, naming the flag and not what it held, so that a typo cannot quietly switch a feature off. So does a route behind a flag that is not in `features.toml`: add it as `false` to leave it off, or have the module that owns the route give it that default with `m.config`.

- **On a route:** `r.get("/checkout/v2", handler).feature("new-checkout")` answers 404 while the flag is off for the caller. It is checked after the route's rate limit and before the login, so that a page that is switched off looks like no page at all, also to a guest. **The CSRF check comes first**, so an unsafe request without a token is a 403 even for a page that does not exist for it.
- **In a template:** `{% if feature("new-checkout") %}…{% endif %}`. A template cannot wait for the lookup of who the request is, so when there are flags at all, every render first works them all out for the request (the identity is looked up once and kept) and gives the page a `features` table; `feature("x")` reads it, and a flag that is not there is off. Without flags nothing is looked up.
- **In Rust:** take `Arc<Features>`: `features.active(&request.ctx, "new-checkout").await?` for the caller, `active_for(&ctx, name, &identity)` for somebody else, `all(&ctx)` for every flag. `feature:list` shows the flags and their rules.
- **The last word** belongs to the filter `FEATURE_ACTIVE` (`feature.active`), which receives a `Feature { name, identity, active }` with what the rules said and returns it, changed or not: an override kept in a database, a switch for staff. It sees every answer, including that of a flag nobody wrote.

Not built: flags that change while the application runs (they are read at boot, so a change is a restart, or a filter that reads a table), flags per tenant or per request, a flag's history, and guest roles to which a rule could apply.

### Request limits and route replacement

The server reads a request body before it routes the request, so bodies are bounded there: `http.max_body_bytes` (1 MiB) each, past it a 413, and `http.max_buffered_bytes` (128 MiB) for all requests in progress, past it a 503. Slow clients can use up the second for as long as `http.request_timeout` allows; it bounds memory, not who gets it.

A client slow to read its response is given up on. Once a write has had to wait, what is being sent must be gone within `http.write_timeout` (30 s) plus its size at `http.min_write_rate` (8 KiB a second), so taking a few bytes now and then earns no time, and a large response to a slow but steady reader is not cut off. The size counts what the system has buffered but the client may not have read, which makes the bound loose where it buffers much: with 4 MiB buffered, a client reading nothing keeps its connection for about nine minutes. The server offers the system at most 64 KiB at a time, because Windows otherwise accepts a whole response of any size at once and there is never a wait. A response small enough to be buffered whole never waits, and the connection is closed by the header timeout (10 s) if no further request comes. The response stays in memory until then; nothing bounds the memory of all responses together.

As in LPHP, the last declaration of a method and path wins. Unlike it, one that drops the login requirement, a capability, the CSRF check or the rate limit of the route it replaces stops the boot.

### File uploads

LPHP's `UploadedFile` and `UploadPolicy`:

```rust
async fn avatar(request: Request) -> Result<Response> {
    let Some(file) = request.file("avatar")? else {
        return Ok(Response::text("Choose a file."));
    };
    let disk = storage.default_disk()?;
    let name = UploadPolicy::images().max_bytes(512 * 1024).store_on(&file, &disk, "avatars").await?;
    // Keep `name` (a path on the disk), and file.display_name(120) if wanted, in a column.
    Response::redirect("/profile")
}
```

The form needs `enctype="multipart/form-data"`; `csrf_field()` works in it, and `input`, `read` and `data` see its other fields. `request.files(name)` gives every file of a `multiple` input.

**A whole request must fit `http.max_body_bytes`, 1 MiB unless changed.** That is less than a policy's own 4 MiB, so raise it in `config/http.toml` to take larger files. The limit is for every route, and past it the answer is a 413 before any handler runs. The body is held in memory, counted in `http.max_buffered_bytes`, and must arrive within `http.request_timeout` (30 s).

What a policy checks:

- The extension is on its list, and no part of the name after a dot is that of a program (`avatar.php.jpg`).
- The size, and for an image the pixels, read from its header.
- For `jpg`, `jpeg`, `png`, `gif`, `webp`, `pdf`, `txt` and `csv`, that the contents begin as that kind of file does. This is not proof the whole file is sound or harmless: it is not decoded or scanned. Other extensions are taken at their word.

`store_on` (onto a [storage disk](#storage-disks)) and `store` (into a folder) check again, write under a random name, and are not part of any database transaction: remove the file if saving its row fails. A disk or permission failure is a 500.

**Keep uploads outside `public/` and `templates/`**, whose assets are served to anyone. Serve them through a route that decides who may have which, setting the `content-type` from the extension you allowed.

Differences from LPHP:

- The contents are checked by their first bytes, without libmagic, and for every kind listed above whether or not the policy was made by `images` or `documents`.
- The stored name is always generated.
- A file is memory, not a temporary file: there is no `move_to`.

### Mail

LPHP's mailer, over the `lettre` library:

```rust
async fn receipt(request: Request, mailer: Arc<Mailer>) -> Result<Response> {
    let mail = Mail::new()
        .to("ana@example.com")
        .subject("Your receipt")
        .view("@Shop/emails/receipt", serde_json::json!({ "total": "12.50" }))
        .attach("receipt.pdf", "application/pdf", pdf);
    mailer.send(&request.ctx, mail).await?;
    Response::redirect("/thanks")
}
```

A command passes `&RequestContext::new()`.

**Nothing is sent until a transport is chosen** with `transport` in `config/mail.toml`. `log`, the default, writes each mail to the log instead, with its text outside production and only recipients and subject in production, where its links would let a reader of the log in. `memory` keeps mail for tests to read with `mailer.kept()`. `smtp` takes `[smtp]` `host`, `port`, `encryption`, `username` and `timeout`, and the password from `MAIL_PASSWORD`. `encryption` is `tls` (STARTTLS, and a server without it is refused), `ssl` (TLS from the first byte) or `none`, which does not take a password for another machine. Certificates are verified. `mail:test <address>` sends a short mail to check all this.

**`send` waits for the mail server**, up to `timeout` (30 s). To send later, push the mail to the [queue](#queue) instead: `queue.push(&request.ctx, &mail)`. The view is then rendered by the worker, and a failed send is tried again. A page that mails only some visitors while they wait would tell by its timing which ones it mailed.

`view` renders the template as HTML, and the one of the same name ending `.txt` as the plain text, if there is one: `Templates/emails/receipt.html` and `receipt.txt` in a module, or under `templates/`. A `.txt` template is not escaped. A view is rendered with no theme and nothing of the current request. `url()` gives a path, which is no use in a mail: make the link with `urls.full("route.name", &[..])` and pass it in the data. It starts with `app.url` (or `APP_URL`), such as `https://example.com`, and never with what a request says its host is.

Addresses, names, the subject and headers with a line break or other control character are refused when sending, and `to` takes one bare address (`to_named` adds the name). Blind copies are not named in the message. A `mail.message` filter sees every mail and may change it or return `None` to stop it; `mail.sent` fires after the transport accepts one.

Differences from LPHP:

- A mail is queued like any job; there is no `mailer.queue`. There is no `sendmail` transport.
- One filter, `mail.message`, does the work of LPHP's `mail.message` and `mail.allowed`.
- A message is checked when it is sent, not as each part is set.
- An attachment is given as bytes, not as a path.
- There is no `security:check` to warn that production is still on `log`; each unsent mail is logged as a warning.
- Modules cannot supply a transport of their own.

### Queue

LPHP's queue. A job is a type holding data, and its module says what runs it:

```rust
#[derive(Serialize, Deserialize)]
struct Welcome { customer: i64 }

impl Job for Welcome {
    const NAME: &'static str = "shop.welcome";
    // const QUEUE: &'static str = "billing";  // "default" unless said
}

// In the module. The job comes first, then any services.
m.job(|job: Welcome, customers: Arc<Customers>| async move { customers.welcome(job.customer).await });

// Wherever there is an Arc<Queue>.
queue.push(&request.ctx, &Welcome { customer: 7 }).await?;
queue.later(&request.ctx, Duration::from_secs(3600), &Welcome { customer: 7 }).await?;
```

Pass an id and read the row when the job runs: it may have changed. Pushing a job no module declares is an error.

**Where a job waits** is `store` in `config/queue.toml`, or `QUEUE_STORE`, and no code changes with it:

- `sync`, the default: the job runs inside `push`, and its error is the caller's. Nothing else is needed. A delay is ignored.
- `database`: it waits in the `jobs` table, which `migrate` makes, until a worker takes it. `connection` names another database connection for the table.

**Outbox.** `queue.push_in(&mut tx, &job)` (and `later_in` with a delay) writes the job as a row of the caller's transaction: it is queued if the transaction commits and never existed if it rolls back or is dropped. An order and its confirmation mail are saved together or not at all. The transaction must be on the queue's connection. Under `sync` nothing can wait for a commit, so it is refused; it needs `store = "database"`. `job.queued` is not announced, because the job is not queued until the commit.

**Workers.** `queue:work` takes one job at a time from one queue (`--queue`, `default` unless said) until it is interrupted or sent `SIGTERM`, finishing the job in hand first. Run more processes to do more at once. `--max-jobs`, `--max-time` (seconds) and `--until-empty` bound a run, and it exits 1 if it gave up on a job. `--memory` (MB) stops it between jobs once its resident memory passes the limit, for systemd to start it again; it reads `VmRSS` in `/proc/self/status`, so on a system without it a limit is refused rather than ignored. Any number of workers, on any number of machines, may share the table: a job is claimed by one `UPDATE` that only succeeds if it is still as it was read.

**Failure.** A job that returns an error or panics is tried again after 5 s, then 10 s, doubling up to ten minutes. Each wait is a random point between half of that and all of it, so jobs that failed together, when a service they call went down, do not all return at once. After `tries` attempts (3) it is kept as failed: `queue:failed` lists these, `--retry <id>` or `--retry-all` queues them again with their attempts reset, and `--forget <id>` deletes one. With the default 3 attempts, an outage of more than a few seconds puts jobs on that list, to be retried by hand. `queue:status` counts each queue.

**A job may run twice**, so make that harmless: a worker may die, or lose the database, after the work and before saying so. The job of a worker that died is free again once its claim lapses, 30 s after `timeout`, and one that was started `tries` times without ever ending is given up on rather than run again.

**Time.** A job taking longer than `timeout` seconds (60) is stopped at its next `.await` and counted as a failure. Code that blocks its thread without awaiting cannot be stopped.

**What is stored.** With `APP_KEY` set, a job's data is encrypted and bound to its name, and a worker runs nothing that was not written with the key (or one in `APP_PREVIOUS_KEYS`). So give web and worker processes the same key, and empty the queue before setting a first one. Without a key the data is in the table as JSON. The error of a failed job is kept as text.

`job.queued`, `job.started`, `job.finished` and `job.failed` fire under both stores. They carry the job's name, queue and attempt, not its data, and a listener that fails changes nothing about the job.

Differences from LPHP:

- A job is declared with `m.job(..)`, where LPHP finds the class by its name.
- There are two stores, not four: no `file` or `memory`.
- `timeout` stops the job, where LPHP's only limits the claim.
- The data is encrypted, where LPHP signs it.
- The queue is a property of the job's type, not an argument of `push`.
- The `jobs` table is made whichever store is set.
- `system:systemd:install` writes and starts the worker units (see [System](#system)); a worker exits after 1000 jobs, an hour or 256 MB, and systemd starts it again.

### Scheduler

LPHP's scheduler. A module declares work that runs at set times, and one cron line or timer calls `schedule:run` every minute, which runs what is due and exits:

```rust
m.schedules(|s| {
    s.command("session:gc", &[]).daily_at("03:00");
    s.job(Recalculate).monthly_on(1, "03:00");
    s.call("shop.tidy", |ctx: RequestContext, shop: Arc<Shop>| async move { shop.tidy(&ctx).await })
        .cron("*/10 9-17 * * 1-5");
});
```

A **command** runs as this program again, in a process of its own with the same folder and environment, as if typed; what it prints, both streams, is kept with the run (its last 64 KiB), written to the log with the outcome, and shown under the task by `schedule:run`. A **job** is pushed to its [queue](#queue), so it runs at once under `sync`. A **function** takes the context and any services. `Accounts` schedules `session:gc` this way.

**Times** are cron expressions (`cron(..)`, or `every_minute`, `every_minutes`, `hourly`, `hourly_at`, `daily`, `daily_at`, `weekly_on`, `monthly_on`; daily at midnight if none is said), with cron's rule that two restricted day fields are ORed. They are read on the clock of `timezone` in `config/scheduler.toml` (`app.timezone`, else UTC), or the task's own `.timezone(..)`. Where clocks change for summer time, a task in the skipped hour does not run that day and one in the repeated hour runs twice. A minute in which nothing calls `schedule:run` is missed, not made up. Tasks due together run one after another, so make long work a job.

**Conditions.** `.when(|ctx, primary: Arc<Primary>| async move { Ok(primary.is_me()) })` takes the context and any services, and is asked each time the task is due, before its lock and with `--force` too. Only `Ok(true)` runs the task; `Ok(false)` skips it, and an error or panic is a failure.

**Not twice.** A task is locked while it runs and skipped if it is still locked, unless `.allow_overlapping()`. The lock lapses after an hour (`.lock_for(..)`) in case whoever held it died; `schedule:unlock --id <id>` removes it at once. Each scheduled minute is also taken by one runner only, so several machines may call `schedule:run`. Locks are in the `schedule_locks` table, which `migrate` makes.

**Commands.** `schedule:list` shows each task and when it is next due. `schedule:run` exits 1 if a task failed; the others still run, after a panic too. `--id <id>` runs only that one, if due, and `--force` with it runs it whatever the time, still not beside itself. `--dry-run` says what would run and runs nothing; it does not ask conditions, which may do work, and marks the tasks that have one. `schedule:list` marks them `(when)`.

**Checked at boot:** a wrong expression, time or zone, two tasks with one id (a command's id is its name, a job's its job name; set another with `.id(..)`), a job no module declares, and a command that does not exist or does not understand its arguments. The last is checked where commands exist, in `lynx::run`.

`schedule.started`, `schedule.finished` and `schedule.failed` fire with the task's id, module, outcome, message and output.

Differences from LPHP:

- The only lock store is the database.
- A command runs in a process of its own, not in the scheduler's.
- A scheduled job is a value, so it may carry data, and its queue is its type's (no `onQueue`).
- `schedule:list` shows the cron expression, not a sentence.

### Static files

`lynx-asset` publishes four namespaces under `/assets/`, as LPHP does: `core` (`public/assets/`), `template` (`templates/assets/`), `template/<theme>` for each theme in `templates.themes`, and `module/<Module>`. `Shared` publishes nothing, and neither does a disabled module. A name is served only if every part of it starts with a letter, digit or `_` and holds only those, `.` and `-`; its extension is in LPHP's list of types; and, on disk, its canonical path is inside the folder. Every refusal is the same 404.

An asset request is answered before routing: no session, CSRF check, rate limit, hook or filter, so no module takes part. It still gets the security headers, and an SVG a policy that stops it running script. A route below `/assets/` stops the boot.

A URL carries `?v=` and a hash of the contents, and is then cached as immutable for a year; without it the browser revalidates by ETag. A bundler's `manifest.json` in a published folder wins over `?v=`. Outside production, a template naming a file that is not there fails to render. Settings are `assets.url` (a prefix such as a CDN's origin; a CDN also has to be allowed by the Content-Security-Policy), `versioning` (`content` or `none`), `manifests`, `max_age` and `max_bytes`.

Differences from LPHP:

- A module's `assets/` are compiled into the binary, like its templates.
- A file is read whole and kept in memory until its size or modification time changes, instead of being streamed. So there is a size limit, `max_bytes` (16 MiB), and memory use can reach the total size of the published files. As in LPHP, a change that keeps both is missed (here, until a restart).
- The ETag is the hash of the contents, and there is no `Last-Modified`.
- There is no `modified` versioning, no debug text in a 404 and no `asset.response` filter.

On Windows a name reaches its file in any case of letters, as the filesystem does.

### Not built

| Area | Missing |
|---|---|
| Security | Guest roles, pages to manage roles, API token scopes and self-service, social login, encrypted cookies, request size rules per route, `security:check`. **Not reviewed; not ready for production.** |
| Database | SQL Server; isolation levels, retries, a closure that runs in a savepoint; `OR` in `having` and join conditions, raw expressions, right joins, `SKIP LOCKED`; changing column types and renaming tables in the schema builder; capability table |
| HTTP | TLS, `X-Forwarded-Host`, `X-Forwarded-Prefix` (the base path is a setting), bodies streamed to or from disk, byte ranges |
| Templates | Themes selected by route. Slot data for the same partial is loaded again on every page; nothing caches it |
| Modules | Optional dependencies, config schemas, `>=` and `\|\|` constraints |
| Mail | `sendmail`, transports for provider APIs, inline images |
| HTTP client | Pooling, HTTP/2, streamed bodies, cookies, proxies, client certificates, multipart; sending webhooks with retries |
| Queue | `file` and `memory` stores; a memory limit on systems other than Linux |
| Scheduler | `file` and `redis` lock stores |
| Storage | An S3 driver, streaming a file in or out, signed temporary URLs (a disk's own; routes have `SignedUrls`), `storage:*` commands, serving a disk |
| Translations | MaxMind or another country source, language subdirectories, locale-formatted numbers and dates, translations in a database, right-to-left |
| Observability | Correlation ids across queued jobs, profiling, query diagnostics; shipping logs to another service, `syslog` |
| Models | Non-integer ids, version checks, batch store |
| Validation | Describing a schema, query strings, files |
| System | Filesystem and permission managers, disk space, SIGTERM before a kill, the web-request timeout cap, limit filters |
| Updates | Signed releases and bundles (only a checksum from the same place); deploying without stopping the services; undoing migrations with a deploy |

### Links and duplicates

As in LPHP, `url()` builds a path from a route name and sends what the path does not declare to the query string. The same builder is the `Urls` service. It refuses a value that the route's constraint would, so a template cannot print a link the router rejects; such a page fails to render.

A unique or primary key violation is `Error::Duplicate`, which becomes a 409 with a fixed message and is logged. Relying on the constraint, rather than looking first, is what stays right when two requests arrive together.

### Making a module

`module:make <Name>` writes a crate with one named route and its template, and adds the dependency and the `.module(..)` line to `app`. It edits those two files as text: the dependency goes at the end of `[dependencies]`, the registration after the last line beginning `.module(`. If either place cannot be found, nothing is written. It refuses a name another module has, in any case of letters, and one whose path or route name is taken, since the later module's route would replace the earlier. It writes no model, migration or command.

### Benchmarks

See `benchmarks/reports/`. On the development laptop LYNX ran at 90% to 110% of raw Hyper's throughput. Hyper's own rounds varied from 38,600 to 52,200 req/s on one endpoint, and the load generator shared the CPU, so this **does not settle the 85% gate** in section 6. It needs a Linux server and a separate load generator.
