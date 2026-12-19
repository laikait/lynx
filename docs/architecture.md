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
  - **LYNX: transactions around a closure.** `db.transaction(options, |tx| Box::pin(async move { .. }))` commits what the closure did, or rolls it back when it returns an error, and returns the closure's value or error.
  - **Isolation.** `TransactionOptions::default().isolation(Isolation::Serializable)`, or `db.begin_with(level)`, gives the transaction that level. PostgreSQL takes it in `BEGIN`; MySQL and MariaDB take `SET TRANSACTION ISOLATION LEVEL` just before it, for that transaction only. SQLite has only `Serializable`, and any other level is refused rather than replaced.
  - **Retries.** `.retries(n)` runs the whole closure again, from a new transaction, when it fails with `Error::Conflict`: a deadlock or a serialization failure (SQLSTATE `40001`, PostgreSQL's `40P01`, MySQL's error `1213`), at a statement or at `COMMIT`. Nothing else is run again. Each wait is 10 ms, doubling up to 200 ms, plus up to 5 ms at random, and each retry is a warning on the `database` channel. **The closure can run more than once**: what it does outside this database (a mail, a payment, a job pushed to another connection) happens on every attempt.
  - **Nesting.** `tx.nested(|tx| ..)` runs a closure behind a savepoint of its own: kept when it succeeds, undone when it fails, with the rest of the transaction left open and the error returned. A caller that drops that error commits without the nested work. Nested calls can go any depth.
  - **By hand.** `Transaction::savepoint(name)`, `rollback_to(name)` and `release(name)` are there too. In PostgreSQL a failed statement ends the work until `rollback_to` a point from before it, which makes a savepoint the way to carry on after an expected failure. A name is letters, digits and `_`.
  - **Differences.** Isolation and retries go to `Database::transaction`, and `nested` has neither, so the rule that only the outermost transaction takes them cannot be broken. There are no `transaction.retrying`, `.committed` or `.rolled_back` hooks. The closure returns a boxed future (`Box::pin(async move { .. })`), which Rust needs to lend it the transaction.
- Upsert: `Query::upsert(row, conflict, update)` and `insert_missing(row, conflict)`, one statement each (`ON CONFLICT` on SQLite and PostgreSQL, `ON DUPLICATE KEY UPDATE` on MySQL and MariaDB), so two at once cannot both insert. `conflict` must be a unique or primary key. MySQL and MariaDB react to any unique key of the table, and count a changed row as 2: test the result against 0 only.
- Row locks: `lock_for_update()` and `lock_shared()` on a query that reads rows (`get`, `first`, `column`, `value`) add `FOR UPDATE`, and `FOR SHARE` (`LOCK IN SHARE MODE` on MySQL and MariaDB). They are an error outside a transaction, where the lock would end at once, and on `count`, `exists` and totals. SQLite has one writer and locks nothing, so a lock is left out there. Not built: locks through `find` and the models.
  - **Not waiting.** After a lock, `skip_locked()` leaves out the rows somebody else has locked (`SKIP LOCKED`), for workers that take jobs from one table; `no_wait()` fails at once with `Error::Conflict` (`NOWAIT`), so `.retries(n)` on the transaction tries again. Either is an error without a lock. They need PostgreSQL, MySQL 8, or MariaDB 10.3 for `NOWAIT` and 10.6 for `SKIP LOCKED`. With `lock_shared()` they are written `FOR SHARE NOWAIT` and `FOR SHARE SKIP LOCKED`, which MariaDB does not have. LPHP has neither.
  - **A lock not got** is an `Error::Conflict` like a deadlock: PostgreSQL's `55P03`, MySQL's `3572`, and `1205`, the lock wait that ran out, which is also how MariaDB answers `NOWAIT`.
- Errors report the SQL and the number of bound values, never the values.
- A schema builder with a per-dialect capability table.
  - **LYNX: what a database can do.** `Capability` names it: `Savepoints`, `Returning`, `Upsert`, `RightJoin`, `TransactionalDdl`, `RowLocks`, `NoWait`, `SkipLocked`, `RenameColumn`, and `Isolation(level)`. `dialect.supports(capability)` answers for every server of the dialect, and `lynx::supports(&mut db, capability).await?` for the one connected. They differ only on MySQL and MariaDB, where `NoWait`, `SkipLocked` and `RenameColumn` need a version, so the dialect says no and the server is asked for its `VERSION()`.
  - **The answers** are what LYNX writes. SQLite lacks row locks, `NoWait` and `SkipLocked` (one writer at a time, so a lock is left out), and every level but `Serializable`; the bundled SQLite has `RIGHT JOIN` and `RETURNING`. MySQL and MariaDB lack `Returning` (the id comes from `LAST_INSERT_ID()`) and `TransactionalDdl`. `NoWait` needs MySQL 8.0.1 or MariaDB 10.3, `SkipLocked` MySQL 8.0.1 or MariaDB 10.6, and `RenameColumn` MySQL 8.0 or MariaDB 10.5.2. PostgreSQL has them all.
  - **Differences.** LPHP's `Capability` has five cases and says SQLite has no `RIGHT JOIN`, as distributions may ship an older build; LYNX bundles its SQLite. Asking does not change what a query does: a missing feature is still refused, or left out, when it is used.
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
- **Stopping.** A command past its timeout, and a `Process` told to `terminate`, is asked to stop with SIGTERM, given `system.execution.grace` (1 s), then killed; its output so far is kept. Only the process itself is stopped, not what it started. Windows has no SIGTERM, so there it is killed at once.
- **Inside a web request** no command runs longer than `system.execution.http_timeout` (10 s), whatever timeout it asks for: a visitor is waiting, and work that takes longer belongs on the queue. `0` is no cap. The HTTP pipeline marks the task that handles a request (`lynx_core::in_web_request()`); a task it spawns is not marked.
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
- **Files.** `SystemFilesystem` reads and changes the server's own directories (backups, logs, a web server's configuration), not the application's storage. It works only inside `system.filesystem.read` and `.write`, and nothing is allowed unless listed.
  - **Paths.** A path must be absolute, and a `..` segment is refused even when it would land inside a root. The longest part that exists is resolved with its links followed, and the result must be inside a root. A link out of a root, or a dangling one, is refused. A filesystem root (`/`, `C:/`) cannot be allowed.
  - **Operations.** `exists`, `inspect` (kind, size, modification time, and the mode and owner on Unix), `list`, `create_directory`, `write`, `copy`, `rename` and `delete`.
  - **Nothing is replaced unless asked.** An existing file is replaced only with `overwrite`, and a directory never. `write` goes to a new file beside the target and is renamed into place.
  - **Deleting.** A recursive delete removes links as links. An allowed root cannot be deleted or moved.
- **Permissions.** `PermissionManager` runs `chmod`, `chown` and `chgrp` on paths the policy allows writing.
  - A mode is 0 to 0777, with no setuid, setgid or sticky bits, and never world-writable.
  - Owners and groups must be listed in `system.permissions.owners` and `.groups`, and are looked up in `/etc/passwd` and `/etc/group`.
  - Privilege is the operating system's: nothing escalates. On Windows every change is refused.
- **Audit of files.** Every change and refusal of either manager is audited as `system.filesystem.*` or `system.permission.*`: changed, refused or failed. A write records its size, never its contents. Reading is not audited. `system.enabled = false` refuses both, reading included.
- **The machine.** `SystemInfo` reads the operating system, kernel, processors, memory, load and uptime from the standard library and `/proc`, and runs nothing. `system:info` prints them, along with the disk holding the application, which `disk_space` reads by running `df -P -k` through the executor. A value the machine does not publish is shown as unknown.
- **Who may ask.**
  - `SystemCapability` names the `system.*` capabilities a module declares and grants: `system.service.restart`, `system.cron.manage` and so on.
  - `lynx_system::authorize` checks one against a target and audits the decision with the principal. An `authorization.decision` listener sees a `SystemOperation` and can refuse by target.
  - Holding a capability does not get past the configured policies. Grant them one at a time.
  - The console asks for no identity, but the policies and the audit still apply.
- **Audit.** Every change and every refusal fires the `system.audit` hook and is written to the `audit` log channel: info when done, error when it failed, warning when refused. Records name the program, how many arguments and which variables. They never contain an argument's value, an environment value, output or input.
- **Settings.** `config/system.toml` holds `enabled`, `execution.*`, `shell.*`, `commands.*`, `services`, `filesystem.*`, `permissions.*`, `cron.*` and `audit.enabled`. A wrong value stops the boot, naming its key.

Differences from LPHP:

- The program in a cron line or unit is the application's own binary (`--binary`, or the one running).
- Disk space comes from running `df` through the executor, so the command allowlist and the audit apply to it, and Windows shows it as unknown. LPHP asks PHP directly.
- Users and groups are found in `/etc/passwd` and `/etc/group` only, not through LDAP or another directory the system may consult.
- `SystemFilesystem` and `PermissionManager` refuse their operations when `system.enabled` is false, instead of not being available at all. Moving a file is `rename`, since `move` is a Rust keyword.
- SIGTERM is sent by running `/bin/kill` (or `/usr/bin/kill`), since LYNX has no unsafe code to call the system itself; without one the process is killed at once. Dropping a running `Process` kills it at once, as there is no waiting in a drop.
- The concurrency limit counts commands in one process, not across processes.
- There is no `system.command.timeout` or `.max_output` filter. The web-request cap is a setting, `system.execution.http_timeout`; it covers the task that handles the request, not one it spawns.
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
- Without a key, `serve` refuses in production and warns elsewhere; `security:check` reports it too.
- A response that holds the token or sets its cookie gets `Cache-Control: no-store` unless it set its own.

### Authentication

`lynx-auth` follows LPHP: the engine does not know what a user is, a module implements `UserProvider`, the session holds only the account id and its revision, and the account is read again on every request that asks. A suspended account, or a changed revision, ends access at once. A login gives the session a new id and the CSRF token changes with it; a logout ends the whole session. Every failed login gets the same answer, and a missing account still costs a password hash. A route requires a login with `.auth()`, answered with 401 and `WWW-Authenticate: Bearer`; `route:list` shows which do. A module that keeps API tokens implements `TokenProvider`, and `Authorization: Bearer` then identifies a request, before the session cookie does. Session keys beginning with `_` are reserved, so application code cannot write who is logged in.

`modules/Accounts` is an optional account store with an `accounts` table, `/login`, `/logout`, `/account`, and the commands `accounts:list`, `accounts:create`, `accounts:password`, `accounts:suspend` and `accounts:restore`. It keeps API tokens in `account_tokens`, as SHA-256 fingerprints, managed by `accounts:token:create`, `accounts:token:list` and `accounts:token:revoke`.

**Scopes.** `accounts:token:create ada@example.com ci --scopes orders.read,invoice.*` (or `create_scoped_token`) makes a token that may do only what its scopes cover. A scope is a capability name, `name.*` for a family or `*`, as a role grants them, and it must cover something a module declares, so that a misspelt one is refused rather than giving a token that can do nothing. A token holds what its account's roles and its scopes **both** cover, asked on every request: taking a role from the account takes it from its tokens, and a scope can never give what the account lacks. `Identity::scopes` is `Some` for such a request and `None` for a session or a token without a limit; `Authorizer` applies it, so `.can(..)`, `allows` and `authorize` all see it. `accounts:token:list` shows them. A token made without scopes keeps all its account's access, as before.

- A route that only asks for a login (`.auth()`) takes any token of the account, scoped or not; a scope limits capabilities, so name one with `.can(..)` where a token should be limited.
- Scopes are fixed when the token is made: to change them, make another and revoke the first.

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
- API tokens do not ask for a code, as in LPHP. Logging in with a password is the only way in that asks for one, except for signing in with another site, which is a first factor and asks for one too (below).
- **Events**, as in LPHP, each told the account's `Identity`: `auth.two_factor_enabled` (a code from the app switched it on), `auth.two_factor_disabled` (by the account or by `accounts:two-factor:off`; not fired for an account that had it off), `auth.two_factor_failed` (a code that was not right: one tried against the account, in a login or in a page that asks for a code), `auth.two_factor_throttled` (more than 10 codes in 15 minutes, so that the code was not looked at) and `auth.recovery_code_used`, told a `RecoveryCodeUsed` with the identity and how many codes are left. They are `AUTH_TWO_FACTOR_ENABLED` and the like in `module_accounts`. The account is read only when something listens. A listener that fails turns the answer into its error, as with any hook; a code is never taken because of it. `confirm`, `challenge` and `disable` of `TwoFactor` take the request's context for it.
- Not built: "remember this browser". LPHP has none either: its two-factor login asks for a code at every login. It would also let a stolen cookie skip the second factor.
- As with a reset, LPHP puts verification in the engine, behind an `EmailVerifiable` provider; here it is the `EmailVerification` service of `Accounts`. The token is encrypted rather than signed. With a queue the mail is a job; under `sync` the request waits for it.
- API tokens follow LPHP: the token goes before the session, one that stands for nobody leaves the session to speak (except on a route without the CSRF check, where the session never does), and only a fingerprint is stored. A token has all its account's roles unless it is made with scopes (below). A new password does not end it.
- `TokenProvider` is declared with `token_provider`, apart from the user provider, where LPHP's extends it. The token reaches `Auth` as `Bearer` in the request context.
- LPHP leaves storing tokens to the application. `Accounts` does it here: on the command line, and at `/account/tokens`, where somebody makes, sees and ends their own. A token made on the command line expires after 90 days unless told otherwise.
- **Self-service.** Making a token asks for the password again, as changing how an account is protected does, so that a browser left logged in, or a token, cannot make another. The maker names it, picks 30, 90 or 365 days (a token that does not expire is for an administrator, on the command line), and either ticks what it may do or chooses everything they may do. Only capabilities the maker holds are offered, and each is checked again, so a token never holds more than its maker does. An account holds at most 25 tokens, expired ones included; making one is limited to 5 a minute. The token is shown once, on the page that answers, with `Cache-Control: no-store`; the list shows names, dates and scopes, never the token. A token limited to some scopes is refused these pages with a 403.

`accounts:password` also sets a password, for whoever has no mail.

### Social login

LPHP's `engine/Auth/Social`, as the `lynx-social` crate (the flow and the providers, which know nothing of accounts) and the `Accounts` module (who somebody is, and the pages). Configure each site under `auth.social.providers` in `config/auth.toml`, named for it:

```toml
[auth.social]
register = false        # true: a first sign-in makes an account

[auth.social.providers.google]
client_id = "..."
client_secret = "..."

[auth.social.providers.staff]
driver = "oidc"         # any OpenID Connect issuer: Okta, Auth0, Keycloak, GitLab, your own
issuer = "https://sso.example.com/realms/staff"
client_id = "..."
client_secret = "..."
```

`google`, `microsoft` (with `tenant`, default `common`), `apple`, `github` and `facebook` need only their name; `oidc` takes `issuer`. Every provider also takes `scopes` and `parameters` (added to the authorization address, such as `prompt = "select_account"`), and `facebook` takes `trust_email`. A mistake, such as an unknown driver, an empty `client_id` or an issuer that is not an address, stops the boot. The callback address to register with each site is `app.url` and `/auth/<name>/callback`; `app.url` is needed, since the address a request says it was sent to is not trusted. `GET /auth/<name>` starts it (`?return=/path` says where to land: a path on this site, anything else is dropped), the login page lists the sites, and an unconfigured one is a 404.

- **The flow** is the authorization-code flow with PKCE, a `state` and an OpenID `nonce`, all made for each sign-in and kept in a ten-minute cookie encrypted with `security.key` (see Encryption). A callback that does not carry this browser's state is a 400: that is what stops somebody being signed in to an attacker's account. The cookie is `SameSite=Lax`, which a redirect back with a GET brings.
- **The `id_token` is verified.** Its signature against the issuer's published keys (RS256, RS384, RS512, ES256, ES384; `none`, HMAC and ES512 are refused), then the issuer, the audience, the expiry and the nonce. Endpoints and keys come from the discovery document, cached for a day and an hour; a key that is not published is fetched once more, for an issuer that has just rotated them. The calls to the site are made with the HTTP client, without redirects and only to public addresses. GitHub and Facebook are not OpenID: their answers come straight from their APIs over TLS.
- **Who somebody is** is decided by `Accounts`, cautiously, in this order: the account already linked to the site's id for them (`account_social_links`, unique on provider and id); else the account with the same address, linked from now on, **only when the site says the address is theirs and it has been proved here too** (`verified_at`), and the account has no other link to that site; else a new account when `auth.social.register` is on and the site vouches for the address, which has no password; else nobody, a 403 that does not say which. Google says an address is verified; Microsoft never does; GitHub only for the primary address it lists as verified; Facebook only with `trust_email`.
- **Apple** is OpenID Connect at `https://appleid.apple.com`, so its `id_token` is checked as above. It has no fixed secret: give the Services ID as `client_id`, and `team_id`, `key_id` and the `.p8` key from Apple's developer site, as `private_key` (the PEM text) or `private_key_file` (a path, read at boot). Each exchange of a code sends a client secret made for it: a token signed with that key (ES256), from the team, for the Services ID, lasting five minutes. A key that is not a P-256 key stops the boot. The scopes are `name email`, and so Apple sends its answer with a `POST` from its own site (`response_mode=form_post`), which brings neither this site's `Lax` flow cookie nor its session. `POST /auth/<name>/callback` takes that without a CSRF token and sends the browser on to the same address with a `GET`, which brings both; the state is checked there, as for any site. The name Apple posts the first time somebody signs in (never in the token) goes along and names a new account; the address it posts does not, since the token's is signed.
- **Linking while logged in.** `/account/sites` lists the configured sites, linked or not. Linking one asks for the password again when the account has one, sends the visitor to the site, and on the way back links who they are there to the account that began it, if whoever is logged in then is that account; anybody else gets a 403, and nothing signs in. A site account linked to another account here is not taken from it, and an account links one account per site: unlink first. Unlinking asks for the password too, and the last site of an account without a password stays, since it is the only way in: set one through the page for a forgotten password. A scoped token gets a 403; each change is limited to 10 a minute.
- **Two-factor still applies**: an account that has it is left waiting for its code, as after a password. A suspended account is refused.
- **The `auth.social_user` hook** (`AUTH_SOCIAL_USER`, with the `SocialUser`) fires once the site has said who somebody is there and before anything here is decided, for a sign-in and for linking alike: the provider, its id for them, the address and whether the site vouches for it, the name and the avatar. It fires whether or not anybody here turns out to be theirs; a listener that fails stops the sign-in, with its error.
- **The `social.account` filter** (`SOCIAL_ACCOUNT`, with `SocialDecision`) runs once the rule has chosen, with `is_new()` saying whether an account would be made, and can `refuse()`: a company address only, say.

Differences from LPHP:

- Apple's posted callback is sent on as a `GET` instead of being handled as a `POST`, so the flow and session cookies stay `SameSite=Lax`. Sign in with Apple is checked against a fake of Apple's site, not against Apple's.
- The `social.account` filter can only refuse; in LPHP it can give another account, or one where there was none.
- `SocialAccounts` is not an interface to implement: the user store is `Accounts`. An application with its own would use `lynx::Social` and decide for itself.
- Linking by address also needs the address proved here; LPHP's engine does not, its `Accounts` does.
- The `social.account` filter is not asked about linking a site from `/account/sites`.
- `auth.social_user` fires in `Accounts`, where the request is, not in the flow: `lynx::Social` used on its own fires nothing.

### Capabilities and roles

LPHP's model: a module declares capabilities and roles, a role grants capabilities, `name.*` or `*` and may inherit other roles, and an identity carries role names. A route takes `.can("invoice.void")`, which implies a login; several all apply. A guest gets 401, an account without the capability 403. `Authorizer` answers the same question in code, about a particular record with `allows_on` and `authorize_on`. An `authorization.decision` filter may refuse what the roles allow; it is not asked about what they refuse, and the value it gets can only be turned into a refusal. A route or a check naming an undeclared capability, a name declared twice, an unknown inherited role and roles inheriting each other are errors; all but the check in code stop the boot. `auth:access` lists what is declared.

`Accounts` keeps the roles an account holds in `account_roles`, with `accounts:grant` and `accounts:revoke`, and declares `admin`, which grants `*`. A change applies from the next request.

`Accounts` also keeps roles of its own, so that who may do what can change without building again: `accounts:role:set`, `accounts:role:list` and `accounts:role:delete`, given and taken with `accounts:grant` and `accounts:revoke`. Definitions are in `account_role_definitions` and assignments in `account_database_roles`. They reach the engine as `Identity::stored_roles`, each name with its grants, which count beside those of the declared `roles`.

- A database role holds only declared capabilities, each named in full: no `*` or `invoice.*`, and it inherits nothing. Names no enabled module declares are dropped when an account is read, so a row written by hand grants no more.
- It cannot take the name of a declared role. Should a module declare that name later, the two stay apart: the database assignment gets only what the database role holds.
- Deleting a role takes it from every account.

**Guests.** `auth.guest_roles = ["viewer"]` gives those declared roles to everybody who is not logged in, so a check in code, such as a handler that calls `authorizer.authorize`, MCP with `mcp.allow_guests`, or a feature flag for a role, sees them. A guest still has no id and is still `is_guest()`: a refusal is a 401, a route with `.auth()` or `.can(..)` still wants a login first, and a role the database keeps is never given to a guest. `Auth::guest()` is the identity a guest gets.

**Pages.** `Accounts` declares the capability `accounts.roles.manage` (the `admin` role holds it). Whoever holds it has `/account/roles`: every role with what it holds and who has it; a form to make a database role or replace one; and for each role, forms to give it to an account by email, take it away, and delete it if it is kept in the database. A module's roles are shown and given and taken, never changed. The same limits as for API tokens: each change asks for the password again, a token limited to some scopes gets a 403, and nobody gives, takes away, changes or deletes a role that holds anything they do not hold themselves, so managing roles is not a way to become an administrator. Only the capabilities the manager holds are offered, and each is checked again. Nobody changes their own roles on this page. Each change is limited to 20 a minute.

Differences from LPHP:

- The declarations are `m.capability` and `m.role`, and the route method is `.can`.
- Roles have no description.
- Every authorization check is asynchronous.
- Database roles are set as a comma-separated list, where LPHP reads a JSON file of booleans. There `{}` empties a role; here an empty role is refused and `accounts:role:delete`, which LPHP does not have, removes it.
- `accounts:grant` and `accounts:revoke` serve both kinds, where LPHP has `accounts:role:grant` and `accounts:role:revoke`. Giving or taking a database role does not log the account out, as it does in LPHP.
- Assignments of database roles have a table of their own, where LPHP marks them with a column.
- Roles are managed on the command line and at `/account/roles` (below), which LPHP has no page for.
- `auth.guest_roles` is as in LPHP, with two differences: it takes declared roles only (a role nothing declares stops the boot, where LPHP drops it), and a route still asks a guest to log in before it looks at `.can`, as LPHP's guard does. Guest roles count in checks in code (`authorizer.authorize` in a handler, MCP, feature flags).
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
- After a deadlock or a lock wait timeout the transaction refuses everything more, and `commit` returns an error. A deadlock is `Error::Conflict`, which `db.transaction` with retries runs again.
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

`alter` has `drop_column`, `rename_column`, `drop_index`, `drop_unique` and `drop_foreign`, and adds with the same methods as `create`. It drops foreign keys, indexes and columns first, then renames, then adds. On SQLite a rebuild (below) comes first of all, while every column has its old name. A migration's statements are all written before the first runs, so what the builder knows a database cannot do is refused with nothing changed.

- A column added to a table must be nullable or have a default. An id cannot be added.
- **Changing a column.** In `alter`, `t.big_integer("score").nullable().change()` makes a column that is there into what is described: its type, whether it is nullable, and its default, all together. What is not said is not kept, so a nullable column with a default becomes `NOT NULL` with none. Values are converted by the database's own rules, and on PostgreSQL and MySQL one that does not convert fails the migration. SQLite keeps such a value as it was: `'abc'` stays text in a whole-number column. An `id` cannot be changed, and neither can a column that the same change drops or renames. LPHP cannot change a column.
  - **PostgreSQL** drops the default, then changes the type `USING "column"::TYPE` (through text for a boolean, since a whole number has no cast to one), then sets `NOT NULL` and the default.
  - **MySQL and MariaDB** take `MODIFY COLUMN` with the whole definition.
  - **SQLite** cannot change a column, so the migration rebuilds the table. It reads the table from the catalog when the step runs, keeps the rows aside in a temporary table, then drops the table and makes it again under its own name with the changed columns. It puts the rows back and makes its indexes and triggers again, all in the migration's transaction. Ids are kept, and so is the highest one `AUTOINCREMENT` gave. `pretend` shows the step as a comment, since its statements depend on the table.
  - **Foreign keys off.** A migration with a rebuild runs on a connection with foreign keys turned off (`Database::begin_without_foreign_keys`; SQLite cannot turn them off inside a transaction). Dropping the table then deletes nothing that points at it, whatever its `on_delete`. Before the commit, the rebuilt table and every table pointing at it are checked with `pragma_foreign_key_check`, and a row that points at nothing fails the migration. Afterwards the connection checks again: a file database's is closed, and the one connection of `:memory:` turns them back on when it goes back to the pool.
  - **What SQLite refuses to rebuild:** a table with a `CHECK`, a collation, a generated column or no rowid, or a type it cannot write again, all of which the catalog does not give back whole. Also a column renamed in the same change that is changed, or given or loses a foreign key: rename it in an earlier one. Its own foreign keys come back under the names the builder gives them. `Rebuild::statements` run by hand in a transaction that checks foreign keys refuses a table pointed at with an `on_delete`.
- **Renaming a table.** `tables.rename("accounts", "customers")` is `ALTER TABLE .. RENAME TO` on all three. Rows, indexes and foreign keys go with it, and foreign keys of other tables follow. Indexes and foreign keys keep the names made from the old name, as after `rename_column`, so drop one that a later change will drop before renaming. A table in a schema stays in it, and renaming into another schema is refused. LPHP cannot rename a table.
- A foreign key column is a `big_integer` where it points at an `id`. Left unsaid, a delete or key change is refused while rows point there. The database's refusal is an ordinary error, a 500: check first where a user can cause it.
- Names are made from the table and columns, as `notes_account_id_foreign`; one over 63 bytes is cut and given a hash. A rename keeps the old names.
- Drop a column's index and foreign key in the same change. Otherwise SQLite refuses to drop it, PostgreSQL drops a whole index over it, and MySQL takes it out of the index, which can make a unique one stricter.
- **SQLite** adds a foreign key to a column that is there, or drops one, by rebuilding the table, and the rows already there must point at something. A new column added with a key in the same `alter` must be nullable with no default; add the column, then the key in a later change. Dropping a table that others point at deletes its rows first, so their `on_delete` acts; PostgreSQL and MySQL refuse the drop.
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

- `join`, `left_join` and `right_join` compare two columns; `join_with`, `left_join_with` and `right_join_with` take more, and values. A join with no condition is refused. `filter_column` compares two columns anywhere else.
- **`OR` in a join** is a bracketed group, as in a filter: `join_with("tickets AS t", |j| j.on_any(|any| any.on("t.owner_id", "=", "a.id").on("t.helper_id", "=", "a.id")))`. `on_all` inside one gives `a OR (b AND c)`.
- **`OR` in `having`** is `having_any(|any| any.having(Aggregate::count(), ">", 10).having(Aggregate::sum("total"), ">", 1000))`. The group takes filters on grouped columns too. An aggregate in a `filter` is refused.
- **A right join** keeps every row of the joined table. The bundled SQLite (3.39 or later) has it, unlike the system SQLite LPHP counts on. A left join with the tables swapped is the same query and usually reads better.
- `select` takes `table.column`, `table.*` and `name AS other`. With a join, name what you want: `*` returns both tables' `id`, which `Row::read` refuses.
- `count`, `exists` and `page` of a grouped query count its groups. `sum`, `avg`, `min` and `max` are refused on one; select those with `aggregate`. They give `None` where nothing matches.
- `having` takes an aggregate, not a selected name. Select only grouped columns and aggregates: PostgreSQL refuses others, and SQLite and MariaDB take any row's.
- `update`, `delete` and `insert` refuse joins and groups, and so does `cursor`, which could not be sure of a unique key. Do not order a cursor by a decimal column either.
- **What a total comes back as differs.** `SUM` of integers is an integer. `AVG` is a float on SQLite and a decimal, so text, on the servers; an `f64` field reads either. For money, read the text.

### SQL written by hand

```rust
let found = Query::table("users")
    .select(&["id"])
    .select_raw(Raw::new("COALESCE(nickname, name) AS shown"))
    .filter_raw(Raw::new("LOWER(email) = LOWER(?)").bind(email.as_str()))
    .get(&mut db)
    .await?;
```

- `select_raw`, `filter_raw` (also in a `filter_any` group), `having_raw` and a join's `on_raw` write the SQL as it is, the conditions in brackets so an `OR` inside stays inside. Values go in with `.bind(..)`, one for each `?` in order, and are bound like any other.
- The SQL is a `&'static str`: a literal in the code, so that text from a request cannot be passed as SQL by mistake. LPHP's `RawExpression` takes any string. Names in it are not quoted or checked, so write them as the database reads them (on SQLite a mistyped name in double quotes is text, not an error).
- A raw condition counts as a condition for `update` and `delete`, so `filter_raw(Raw::new("1 = 1"))` lets one touch every row. A raw column is refused there.
- A raw column comes after the named columns and before the aggregates. A raw `order_by` is not built: use a raw statement.
- **Values worked out by the database.** `set_raw(column, raw)` has the next `insert`, `insert_id`, `insert_many`, `upsert`, `insert_missing` or `update` set that column to the SQL, in brackets, after the values it is given: `.set_raw("count", Raw::new("count - ?").bind(2)).update(&mut tx, vec![])` takes 2 off in the same statement, so two at once cannot lose one. In an insert it is written once per row, its values bound again each time. An `upsert` may name the column in what it updates.
  - **Refused:** a column given a value and set by hand, or set by hand twice; an update with nothing to set; and `set_raw` on a read or a `delete`.
  - **Differences.** LPHP takes a `RawExpression` in place of a value in the row. In LYNX a row holds only `Value`s, so the hand-written SQL goes on the query. Models do not take it.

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
- `having` and joins have `OR` groups of their own: `having_any`, and `on_any` in `join_with`.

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

**Ids.** `type Id` is `i64`, which the database chooses for a new row, or `String`, which the model brings: a UUID the application makes, a slug. A model with a text id must have it before `store`, which is the insert (the model is new until it is stored, whatever its id), and an id that is already taken is the database's unique violation. `find(db, "rust".to_owned())` takes the type. An id never changes once stored. The column is `id`, or what `const KEY` says, which is also the field's name. Encrypted fields of a text-id model are sealed for `<table>.<column>:<id>`, as an integer's are, and in one insert, since the id is known. Other types (`u64`, `Uuid`) are not ids: write the text.

**Many at once.** `insert_many(db, models)` inserts new models in as few statements as fit (a multi-row `INSERT`, split by the parameters a statement takes), in a transaction of its own unless `db` is one, and says how many rows were written. It is for imports: nothing comes back, so there are no ids (the database does not give those of a multi-row insert on every server) and no tracked models. All of the models bring an id or none does; a model with encrypted fields must bring it, as the token is made for it; a model with a version starts it at 1. LPHP's `insertMany` takes rows, not models, and encrypts them the same way.

Differences from LPHP:

- **No identity map.** Each load is its own copy. Two copies that change one column overwrite each other, and there is no version check.
- **No relation declarations or `related()`.** A repository loads related rows with `filter_in`, matches them with `index_by` or `group_by`, and returns a type that holds both, so a relation nobody loaded does not compile.
- **Models can be serialised**, because that is how their columns are read. What goes into a response is the handler's choice, not something the type prevents.
- A model's id is an integer or text, as LPHP's `int|string`, but its type is the model's own, not whatever the database returns. `KEY` names the column, as LPHP's `key()` does; a composite key cannot be expressed, in LPHP either.
- A row fills the fields directly, past any constructor; LPHP builds a model through its constructor.
- `skip_serializing_if` on a field that then disappears is an error, not a silent lost change.
- Encrypted fields are listed in `Model::ENCRYPTED`, not marked with an attribute.
- Columns may be listed in `Model::COLUMNS`, which `find` and `load` then read instead of `*`. A field it leaves out is an error when a row is loaded.

### Encryption

`Encrypter` is LPHP's: XChaCha20-Poly1305 with a random nonce, the purpose authenticated with the value, and a key derived from `APP_KEY` by HKDF so that it is not the one that signs. `APP_PREVIOUS_KEYS` only decrypt. Without a key, `encrypt` fails and `decrypt` returns `None`.

A model's `ENCRYPTED` columns are encrypted by `store` and decrypted by `find` and `load`, for the purpose `<table>.<column>:<id>`. The key reaches them with the database connection, which the engine sets up; a `Database` opened by hand needs `with_cipher`. Nothing is stored as plain text when something is wrong: no key, a name matching no field, or a field that is not text all fail. A column that does not decrypt is an error, never a quiet `NULL`. `reseal` writes the encrypted columns again under the current key.

A cookie whose value the browser can neither read nor change is made with `Cookie::encrypted(encrypter.as_ref(), "cart", &value)?` and read back with `request.decrypted_cookie(encrypter.as_ref(), "cart")`, as in LPHP. The purpose is `cookie.<name>`, so a value moved to another cookie does not decrypt; a changed or plain value, or one made with a key no longer listed, reads as `None`. The value is protected, not the cookie: a browser can delete it, or send back an older value it kept until that expires, so an expiry inside the value is the caller's to add when that matters. Without a key, `encrypted` fails rather than send the value as it is. The token is `v1.` and URL-safe base64, which a cookie holds without escaping.

Differences from LPHP:

- Tokens are LYNX's own and not readable by LPHP, nor the reverse.
- The purpose names the table, column and row id, not the class and property: renaming the column or table, or changing the id, leaves old values unreadable. LPHP does not bind the row, so there a token copied to another row still decrypts. When the database chooses the id, `store` writes the row and then encrypts again for that id, in one transaction. Putting back an earlier token of the same row and column is not detected.
- `Query` writes and reads what is stored. LPHP's `insertMany()` and `updateWhere()` encrypt.
- Encrypted cookies take the encrypter as an argument, as in LPHP; nothing encrypts or decrypts cookies for every request. `security:check` warns while a previous key is still listed.

### Rate limits

Password guessing is limited inside `Auth::verify`, with LPHP's three limits and defaults: `auth.throttle.per_login_ip` (`5/15m`), `per_ip` (`30/15m`) and `per_login` (`100/1h`). Only failures count, a success clears the first, and past a limit the answer is a 429 with `Retry-After` before the password is looked at. `auth.throttle.enabled = false` turns it off, an unreadable limit stops the boot, and `auth.throttled` fires on a refusal. A route takes `.rate_limit("60/1m")`, counted per route and client address before the CSRF check, and a refusal adds the `RateLimit-*` headers. Code of its own can use the `RateLimiter` service.

LPHP's `per_login` limit lets anybody shut an owner out: about 20 addresses fill it. LYNX adds known devices. A successful password check gives the browser a `known-device` cookie (`__Host-` prefixed with secure cookies, 90 days, renewed at each login, kept across logout): a random id, an expiry and an HMAC over both and the login, under `security.key`. A login attempt that presents a valid one for that login is counted under `auth.throttle.per_device` (`5/15m`) instead of `per_login`; `per_login_ip` and `per_ip` apply as before. `auth.throttle.known_devices = false` turns it off, and without a key there is none.

- It does not help an owner on a browser that has never logged in, or whose cookies were cleared.
- A browser remembers one account: logging in to a second replaces the first.
- Nothing is stored on the server, so one device cannot be withdrawn, and a password change does not forget it. A stolen cookie logs nobody in; it allows `per_device` guesses until it expires. Changing the application key forgets every device.

A limiter holds at most 100,000 counters. When full it forgets the expired ones, then a tenth of the rest: those that have used least of their limit first, then those closest to expiring. The login throttle has a limiter of its own, so route limits and module code cannot push its counters out, and the `RateLimiter` service cannot reach them. This raises the price of a flood rather than ending it: roughly 13,000 client networks making failed logins can still fill the login limiter with used-up counters.

The client address is `ctx.client_ip()`. `X-Forwarded-For` is believed only from `http.trusted_proxies` (addresses or CIDR blocks), read from the right as LPHP reads it. `X-Forwarded-Host` is believed from the same proxies, the last entry (the nearest proxy's) of a value that is a host name with an optional port, and only the CSRF `Origin` check uses it: when it is there, `Origin` must name that host and not the `Host` the proxy used to reach this server. Addresses written into pages and mail come from `app.url` and never from a host a request names. A proxy that passes the visitor's `Host` through (`proxy_set_header Host $host`) needs no such header.

Differences from LPHP:

- Counts are held in memory unless `cache.rate_limits = "shared"` (see [Cache](docs/architecture.md#cache)). In memory they start again on restart and each instance counts on its own, and at most 100,000 keys are held; past that the ones closest to expiring are dropped. There is no file or Redis store.
- With shared counts, a route's limit is counted after the CSRF check, not before it, because the store has to be waited for. A counter that cannot be reached makes the request an error: nothing is let through unchecked. Every refused request costs two statements, one to count it and one to take it back. The count is approximate under a flood, as a refused attempt is counted for a moment.
- A login attempt is counted before the password is checked and given back if it is not a failure, so guesses sent all at once cannot all be checked. As a result, more simultaneous correct logins than a limit allows can be refused.
- An IPv6 client is counted as its /64 network.
- An unreadable `trusted_proxies` entry, or a /0 block, stops the boot. LPHP ignores it and reports it in `security:check`, which in LYNX never sees one.
- The limit is a method on the route, not route metadata.

### Request size

A request body may be `http.max_body_bytes` (1 MiB), and the bodies of all requests in progress together `http.max_buffered_bytes` (128 MiB); past the first the answer is a 413, past the second a 503. Bytes are counted as they arrive, so a body that is only claimed in `Content-Length` takes nothing.

A route takes its own limit with `.max_body(20 * 1024 * 1024)`: more for an upload, less for a route that takes a few fields. The route is found before the body is read, as the pipeline will find it, so a body over the route's limit is refused before it is held. A route that raises the limit also raises what is held for bodies in progress, to the largest limit of any route if that is more than `max_buffered_bytes`. `route:list` shows `(body up to …)`, and `security:check` warns about a route that raises the limit and requires nobody. A module that replaces another's route may not raise or remove its limit, as it may not drop a login requirement.

### Streamed bodies

For a body too large for memory, the request and the response can both go piece by piece.

**A request** is read that way on a route made with `.stream_body(max_bytes)`: the handler calls `request.take_stream()` and reads `RequestStream::next()` until `None`, or hands it to `store_stream(&disk, path, stream)`, which writes it to a disk as it arrives and returns the byte count (see Storage, Streaming).

- `max_bytes` is the route's limit and is counted as the pieces arrive; a body that says it is longer in `Content-Length` is a 413 before any of it is read, and one that outgrows it is a 413 when it does. Nothing is counted against `http.max_buffered_bytes`, and a streamed route does not raise what is held for other bodies.
- `request.body` is empty, so no form, JSON or upload is read from it (`request.input`, `request.data`, `request.files` find nothing) and **a CSRF token must come in a header**, or the route is `without_csrf` and `auth`. The checks that look at headers, the login and the rate limit run before the handler as for any route.
- Two time limits, since `http.request_timeout` (30 s) is for a body held whole: `http.stream_timeout` (3600 s) for the whole request, and `http.stream_idle_timeout` (30 s) for how long the body may go without a piece, after which it is a 408. The handler is dropped at the first, which ends a write and leaves no file.
- A handler that answers without reading the body leaves hyper to read and drop what remains, or close the connection if that is a lot.
- A streamed route may not be `idempotent`: the body would have to be kept to be compared, and the boot stops.

**A response** is streamed with `Response::streamed(status, length, stream)`, where `stream` is a `BodyStream` giving the pieces. `Content-Length` is `length`, and a stream that ends short or runs long breaks the connection, so a client never takes a wrong body for a whole one; an error from the stream does the same. `HEAD` gets the length and no body, and the security headers, request ids and response filters apply as to any response. A filter or hook that reads `response.body` finds it empty. There is no compression. `Reader::range(start, end)` limits a read to part of a file (a seek on a local disk, a ranged request on S3), which is what a route needs to answer a `Range` request with a 206.

The `storage.file` route (signed addresses for a local disk) sends its file this way, so a file of any size is served without being read into memory; its type is worked out from the first piece.

Differences from LPHP:

- LPHP has one limit, `security.max_request_bytes` (8 MiB); LYNX's is `http.max_body_bytes` (1 MiB), and routes may differ.
- A request with no route, or for a method the route does not take, gets the general limit.

### Cache

Values kept for a while, and locks, in the `lynx-cache` crate. `config/cache.toml` (or `CACHE_STORE`) says where: `memory` (the default, this process only), `database` (the `cache` table, seen by every instance; run `migrate`), or `null` (nothing is kept). `cache.ttl` is how long a value lasts when stored with no time of its own, `cache.capacity` the most entries of `memory`.

The `Cache` service is handed to handlers like any other. `get::<T>(key)` returns `None` for a miss, and `Some(None)` for a stored `null` if asked for an `Option`; `set`, `set_for(key, value, seconds)`, `has`, `delete`, `clear`, `remember(key, || async { .. })` and `remember_for`, which do not all compute when many miss together (below). Values are anything `serde` can write, kept as JSON. `namespace("users")` is a part of the cache that `clear` empties alone. A key is up to 128 of letters, digits and `. : _ -`.

`cache.lock(name, seconds)` gives a `Lock`: `acquire()` takes it if free, `block(wait)` waits, `release()` frees it only if it is still this lock's, and `run(wait, work)` takes it, runs the work and frees it, whatever the work returns. A lock frees itself after its seconds, so work that dies does not hold it for ever; work that outlasts it may run twice at once. It is not released when dropped. On the `database` store, taking is one insert, so of many at once one gets it; on `null` nobody does.

**One makes the value.** Callers of `remember` that miss together do not all compute: the first takes a lock on the key (`remember.` and a hash of it, in the store, so another instance sharing a `database` store waits too), and the rest poll for what it makes. They wait up to 30 seconds, which is also how long the lock lasts, then compute it themselves, so work that dies or runs long delays the others without stopping them. If the work fails it is the failing caller's error alone, and the lock is freed for the next. It costs a miss one insert and one delete in the `database` store; the `null` store keeps nothing, so nothing waits.

**Tags.** `cache.tags(&["posts", "blog"])` is a view whose `get`, `set`, `set_for`, `has`, `delete`, `remember` and `remember_for` work as the cache's, and `cache.flush_tag("blog")` (or `flush_tags`, or `flush()` on the view) takes away everything kept with that tag, whatever its other tags. A tag is 1 to 64 of letters, digits and `. _ -`; a view takes 1 to 8, and a key through one at most 100.
- A value is found under the tags it was kept with and no others: kept with `posts` and `blog`, it is not seen through `posts` alone. Order does not matter.
- Flushing gives the tag a new version, which names where values are kept, so what carried it is not found again; it is not deleted. A tagged value therefore always has a time: the cache's `ttl`, else a day, or the one a call gives, and that time takes it away (`cache:prune` on the `database` store; the `memory` store drops the oldest at its capacity).
- A tag belongs to the namespace it was asked in, and `clear` on that namespace takes its tags too.

`cache:status`, `cache:clear` and `cache:prune` (delete expired rows: schedule it with `s.command("cache:prune", &[])`) are commands. `database` values are encrypted whenever there is a key, bound to their row, so a value copied to another row does not open. Without a key they are plain text: do not cache secrets then. If the key changes, old values read as misses.

Shared rate limits: `cache.rate_limits = "shared"` counts every limit (routes, login throttle, two-factor, verification and reset mails) in the `cache` table, so that two instances count together. It needs the `database` store. The counter is a row locked in a transaction, so concurrent counts are exact; a limit costs a few statements, where in memory it costs none.

Differences from LPHP:

- Stores are `memory`, `database` and `null`. There is no `file` store and no Redis. `memory` also holds a fixed number of entries.
- Values are JSON, not PHP serialisation, so a value is a type that `serde` can write: no closures or resources to refuse.
- `clear` on a namespace leaves namespaces inside it. A store's failure is an error, where LPHP's database store answers a miss or `false`.
- A key's namespace is what comes before its first `:`, so a key with a `:` and no namespace sits in the namespace before it.
- LPHP has neither tags nor a guard in `remember`: its closure runs for every caller that misses. Both are LYNX's own.
- Not built: `increment` and `decrement` as values (a store has no atomic step for a value, only for rate counters, and one that read and wrote would lose counts), and a cache of rendered pages or routes.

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

`get`, `head`, `post`, `put`, `patch` and `delete` start a request; `.query(&[..])`, `.header(..)`, `.json(&v)`, `.form(&[..])`, `.multipart(form)` and `.body(bytes, content_type)` fill it in, and `.send()` or `.save_to(path)` sends it. `base_url`, `header`, `bearer`, `timeout`, `retry`, `retry_delay`, `retry_always`, `public_only`, `no_redirects`, `max_body`, `with_cookies`, `proxy`, `no_proxy` and `identity` are set on the client. `config/client.toml` gives the defaults: `timeout` (30 seconds), `max_body` (10 MiB), `user_agent`, `proxy`, `no_proxy`, and `certificate` and `key`.

- **Retries** are for failures that may pass: no connection, a timeout, a 429 or a 5xx. Only GET, HEAD, PUT, DELETE and OPTIONS are retried, unless `retry_always()` says repeating is harmless: a POST that timed out may have charged the card. The wait doubles from `retry_delay` (100 ms); a `Retry-After` in seconds is obeyed, up to a minute.
- **Redirects** are followed here, up to five. A 301, 302 or 303 turns the request into a GET without its body; a 307 or 308 keeps both. A redirect to another origin takes only `Accept`, `Accept-Encoding`, `Accept-Language` and `User-Agent` along, so credentials stay behind, and is refused if there is a body to send. A `Location` that is not http or https is refused.
- **`public_only()`** is for a URL somebody else supplied: a webhook address, an avatar to fetch. The host is resolved, the request is refused if any address is this machine, a private network, link-local (cloud metadata), carrier-grade NAT or otherwise reserved, including an IPv4 address wrapped in IPv6, NAT64 or 6to4, and the connection goes to the very address that was checked, so a second lookup cannot answer differently. Every redirect is checked again. A URL with a user in it (`http://good@evil/`) is refused always: put credentials in a header.
- **TLS** uses rustls with the operating system's certificate authorities. On Linux that is the `ca-certificates` package; a fresh Windows machine can lack a rarely used root until Windows fetches it.
- **Errors** say the method, the host and why, and never the path, the query or the body, which hold keys. Each try is announced on the `HTTP_SENT` hook with the method, host, status, milliseconds and attempt, and nothing else.
- **Multipart.** `Multipart::new().text("title", "Report").file("upload", "report.pdf", "application/pdf", bytes)` is a form with files, as a browser sends one. The boundary is random and checked against the content; a quote or a line break in a name or file name is escaped as browsers do, and a line break in a media type is an error.
- **Cookies.** `client.with_cookies(&jar)` keeps what sites set in a `CookieJar`, as a browser does, and sends it back: per host, or per domain with `Domain=`, which must be the host or above it and have a dot in it (there is no list of public suffixes, so `Domain=co.uk` is still taken); per path; `Secure` ones only over HTTPS, and never set from plain HTTP; until `Max-Age` or `Expires` (the one date form sites are told to send), and dropped when a site sets one that is over. Cookies set by a redirect go with the request that follows it, and a redirect to another host gets that host's. A `Cookie` header the caller sets is sent first, and is left behind on a redirect to another origin. At most 300 cookies of 4 KiB each. Every client given the same jar shares it; the jar is in memory.
- **Proxies.** `client.proxy("http://user:password@proxy:3128")` (percent-encoded) sends requests through an HTTP proxy: plain HTTP is sent to it whole, with `Proxy-Authorization`; HTTPS goes through a `CONNECT` tunnel, which the proxy cannot read, and the path never leaves it. `no_proxy(&["localhost", ".internal.example"])` lists hosts reached directly (`*` for all). With `public_only()` the host is still resolved and checked here and the proxy is sent to that very address, so a proxy cannot be used to reach a private network; otherwise the proxy finds the host. An HTTPS proxy, SOCKS and proxies from the environment (`HTTPS_PROXY`) are not built.
- **Client certificates.** `client.identity(chain_pem, key_pem)` shows a certificate to every HTTPS site, for a service that knows its callers by one (mutual TLS); `certificate` and `key` in `config/client.toml` name PEM files, read at boot. The site is still checked against the system's authorities.
- **Downloads.** `.save_to(path)` writes a successful answer's body to `path` as it arrives, instead of keeping it in memory. It is written beside it as `<name>.part` and put in place only when whole, so an answer cut short, or one over `max_body` (raise it for a large file), leaves what was there. An answer that is not a success keeps its body and the file is not touched. With retries, each try starts the file again.
- **`Fake`** answers from a list instead of the network, for tests: `client.faked(&Fake::new().reply("POST https://api.example.com/charges", Reply::new(201).json(&..)))`, then `fake.requests()`. A request no route matches fails.

Differences from LPHP:

- One connection per request: no pooling and no HTTP/2. The cost is a handshake; the gain is that the address checked is the address used. This is a choice, not a gap.
- An answer is read whole, up to `max_body`, or written to a file; there is no body to read piece by piece in code. Compressed answers are not asked for.
- No `http.client.request` filter; the request is built by the code that sends it.
- A `Retry-After` as a date is ignored; only seconds are read.
- LPHP has none of cookies kept between requests, proxies, client certificates, multipart bodies or downloads to a file.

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
- `standard_signature` signs a delivery, for tests of a receiver.

**Sending webhooks.** `WebhookSender` (take `Arc<WebhookSender>`) sends them through the queue, in the Standard Webhooks format, which `standard` above checks:

```rust
let endpoint = WebhookEndpoint::new(hook.url, hook.secret).keyed(hook.id.to_string());   // stored per subscriber
let id = sender.send(&request.ctx, &endpoint, "invoice.paid", &json!({ "invoice": 7 })).await?;
```

- **The message** is `{"type", "timestamp", "data"}` as JSON, with `webhook-id` (`msg_...`, returned by `send`), `webhook-timestamp` and `webhook-signature` (`v1,` and an HMAC-SHA256 of id, timestamp and body under the secret, which is `whsec_` and base64 or any text). The id is the same on every attempt, so a receiver can tell a retry from a new message; the timestamp and signature are made at each attempt, so a late retry is not refused as stale.
- **Checked where it is given:** an address that is not `https` (plain `http` is allowed outside production, or with `webhooks.outgoing.allow_http`), has a user in it, or has no host; an empty secret; a body over `webhooks.outgoing.max_body` (256 KiB).
- **Sent by the worker** as an engine job (`lynx.webhook`), with the client's `public_only()`: an address on this machine or a private network is refused, so whoever registers an address cannot reach inside. `webhooks.outgoing.allow_private` lifts that for development and stops the boot in production. No redirect is followed, and an attempt has `webhooks.outgoing.timeout` (10 s).
- **Tried again** after no answer, a 5xx, a 408 or a 429, with the queue's waits (5 seconds, then doubling, up to ten minutes) and a number of tries of its own: `webhooks.outgoing.tries`, 8 by default, which is about ten minutes of a receiver being down, in place of `queue.tries`, which still counts for every other job. Any other answer of 400 or more is final: it is logged, `webhook.refused` fires with the id, address and status (a listener might switch the endpoint off after a 410), and the job ends.
- **The secret** travels in the job's data, which is sealed in the `jobs` table when the application has a key. Under the `sync` queue the webhook is sent inside `send`, once, and a failure is the caller's.
- **Logs** name the message id, the host and the status, never the path or query of the address.
- **A log of attempts.** Each attempt is a row in `webhook_attempts`: the message id, the endpoint's `key` (whose endpoint it is: a subscription's id, say), the event type, the host, which attempt it was, when, the status, how it ended (`delivered`, `failed` for no answer, a 5xx, 408 or 429, which the queue tries again while it has tries, or `refused`), why there was no answer, and the milliseconds. Never the path, query, body or secret. Take `Arc<WebhookLog>`: `log.for_endpoint(key, 50)` is what to show a subscriber, newest first; `log.for_message(id)` is one message's attempts, oldest first. `log.recent(outcome, 50)` is the latest to any endpoint, optionally only those `failed` or `refused`. `webhook:attempts` prints them: the latest, `--endpoint=<key>`, or `--message=<id>`, narrowed with `--outcome` and `--limit` (50). Rows older than `webhooks.outgoing.log_days` (30; 0 keeps them) are deleted at most once an hour as new ones are written, and `webhooks.outgoing.log = false` writes none. A row that cannot be written is a warning in the log, and the webhook goes on as it would have.
- **Fan-out.** `send_each(ctx, &endpoints, kind, &data)` queues one event for each endpoint in the slice, such as every subscription to it, and answers with a `Result` for each, in order. Every endpoint gets a message of its own: its own id, tries and place in the log, so one receiver being down holds up none of the others. An endpoint that is refused (a bad address, no secret) is an `Err` in its place and the rest are still queued; an event that is wrong itself (no type, data that is not JSON, over `max_body`) is an `Err` for the whole call.
- **Sending again by hand.** `send_again(ctx, &endpoint, id, kind, &data)` queues a message under the id it had, so a receiver that keeps the ids it has seen can tell it is the same one. Nothing keeps a message's body (it may hold private data, and the log holds none), so the caller gives the event again, from its own records; the new attempts follow the old ones in the log, numbered on from them. An id that does not look like one `send` returns is refused.
- **Not built:** pages that show a subscriber their attempts (the data is there and `webhook:attempts` shows it to an operator; LPHP has no such pages, and they belong to a module that keeps subscriptions, which LYNX does not have), looking up the endpoints subscribed to an event (the application keeps them), and a command to resend by id.
- LPHP sends no webhooks, so all of this is LYNX's own.

### Debug output

What may hold a secret leaves its values out of `{:?}`: `Config` lists its keys, a `Row` its columns, a `Tracked` model its table and id, and a `Cookie` everything but its value. Formatting the model itself (`&*model`), a single `Value`, or a type of your own still prints what it holds.

### Security headers

Every response, error documents included, gets LPHP's five: `X-Content-Type-Options`, `X-Frame-Options`, `Referrer-Policy`, `Cross-Origin-Opener-Policy` and `Permissions-Policy`. HTML responses also get LPHP's default Content-Security-Policy. A header a response already has is kept. Settings are `security.headers.csp` (replaces the policy on every response; `""` sends none), `extra` (adds or replaces; an empty value removes), `hsts_days` and `hsts_subdomains`. HSTS is off by default and sent only when a trusted proxy says `X-Forwarded-Proto: https`.

Differences from LPHP:

- The default policy is always sent. LPHP withholds it in debug mode for its debug page, which LYNX does not have.
- A setting of the wrong type or an unusable header stops the boot. LPHP ignores it.
- The headers are added by the HTTP layer after the `response.instance` filters, not by a filter. A module changes one by setting it on its response, or through configuration.

### Security check

`security:check` puts what this deployment has switched on on one screen, from the settings the application resolved, and exits 1 if anything fails, so a deployment can run it as a step. It prints failures and warnings; `--verbose` (`-v`) also lists what was checked and is fine. As in LPHP:

- **fail** is wrong now, in this environment: no application key in production, CSRF switched off, a session cookie that is not `Secure` in production, a file in `public/assets` that looks private (`.env`, a key, a database, a dump, a log).
- **warn** is a weakness somebody may have chosen: the application down for maintenance, retired keys still listed, no route with a rate limit, the login throttle off, the Origin check off, a session cookie that is `SameSite=None`, sessions without an absolute lifetime, routes that change something and require nobody (listed; a signed route counts as protected), no Content-Security-Policy, no HSTS in production, a mail transport that sends nothing in production, operating-system commands without an allowlist or with shell scripts in production, an HTTP MCP endpoint without `app.url` or open to guests, webhook deliveries remembered only in memory.
- **ok** is everything else: the routes that opt out of CSRF, how rate limits are counted, the body cap, the trusted proxies, the session lifetimes.

Differences from LPHP: much of what LPHP checks here stops LYNX's boot instead (an unreadable trusted proxy, `openapi.route` in production without a login, webhooks with a `null` cache, `SameSite=None` without `Secure`), so the command never sees it. There is no debug mode or trusted-hosts list to check, and no web-server check beyond the published folder: LYNX serves `public/assets` itself, and nothing in it runs. It cannot see the proxy in front, so whether HTTPS is really used is for a request to tell.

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
| `s3` | An S3 bucket: Amazon's, or any service that speaks its API (MinIO, Cloudflare R2, Backblaze B2, Spaces, Wasabi). Seen by every instance. |

A `Disk` has `put`, `get`, `get_text`, `exists`, `size`, `delete`, `list(prefix)`, `copy`, `reader`, `writer`, `url` and `temporary_url`. Paths are checked before any driver sees them: relative, `/` between plain names, no `.` or `..`, no name beginning with a dot, no `\ : < > " | ? *` or control character, no name Windows keeps for a device (`con`, `nul`, ...), at most 1024 bytes and 255 to a name. Anything else is an error, not a different file. So a path made from what a user sent cannot leave the disk, though it is still better to make names yourself, as `store_on` does.

On a `local` disk:

- A file is written beside its place and moved there in one step, so a reader never finds it half written, and a write over an old file replaces it whole.
- No link on the way is followed by a write, and a read that a link leads out of the folder is refused. `list` and `delete` do not follow links either.
- `list` returns the files below a folder, sorted, and at most 10,000: more is an error, so ask for a longer prefix. Partial files and dotfiles are not listed.
- `get` reads a whole file into memory, and refuses one over `max_bytes` (256 MiB unless set).
- Nothing is kept in a database: removing a file and saving its row are two steps, as with uploads.

On an `s3` disk:

```toml
[disks.files]
driver = "s3"
bucket = "my-files"
region = "eu-west-1"        # "auto" for R2; us-east-1 if left out
key = "..."
secret = "..."
# endpoint = "https://<account>.r2.cloudflarestorage.com"   for anything but Amazon
# path_style = true         the bucket in the path; the default when there is an endpoint
# root = "app"              a folder in the bucket that the disk keeps to
# token = "..."             for temporary credentials
# timeout = 300             seconds one request may take
```

- Requests are signed with AWS Signature Version 4 (checked against Amazon's own examples) and sent with the HTTP client, so `client.proxy` applies. Redirects are not followed: a bucket in another region is an error that says so, not a second request.
- A mistake in the settings (no bucket, no key, an endpoint that is not `http://` or `https://` and a host) stops the boot; nothing is sent until a file is asked for.
- `delete` asks first whether the file is there, since S3 answers a delete the same either way: two requests, so the answer can be stale if another instance writes or deletes the file between them.
- `list` pages through the bucket 1,000 keys at a time, up to the same 10,000. A key that is not a path a disk takes (a `folder/` made in a console) is left out.
- `put` sends the whole file in one request, so 5 GiB at most, the S3 limit; `max_bytes` (256 MiB unless set) is the real one. `writer` has no such limit (see Streaming).
- **Content types are worked out from what a file holds**, not from its name, as LPHP does: PNG, JPEG, GIF, WebP, PDF, MP3, MP4 and plain text keep theirs, and everything else is stored as `application/octet-stream`, which browsers download. The bucket serves an object under the type it was stored with, to whoever has its address, on the bucket's own origin, so an upload of HTML or SVG must not be a page there, whatever it is called. Plain text means UTF-8 with no control characters but tab and line breaks, and not beginning with `<`. LPHP asks `finfo`, which knows many more types; LYNX looks at the first bytes only, so a type it does not know downloads. There is no way to choose a type per file.
- `disk.temporary_url(path, Duration::from_secs(300))` is a presigned address that fetches a private file without credentials until the time is up (at most 7 days). Anyone who has it can use it. On `memory` it is `None`; on `local` see below.

**Commands.** `storage:disks` lists the disks, the default marked, and whether other instances see them. `storage:list [--disk <name>] [--prefix <folder>]` lists a disk's files, at most 10,000. `storage:check [--disk <name>]` writes a small file to `lynx-check/`, reads it back, looks at its size, finds it in a list and deletes it, saying each step first, and exits 1 at the first that fails: the way to prove an S3 bucket's name, region and credentials before relying on them. On a local disk it leaves the empty folder `lynx-check/`. LPHP has no storage commands.

**Signed addresses for a `local` disk.** Set `storage.temporary_path = "/files"` (needs `security.key`; off when empty) and the engine serves `GET /files/{disk}?path=<file>`, a route named `storage.file` that requires a valid signature, like any `.signed()` route: a changed or missing signature is a 403 and an expired one a 410. `disk.temporary_url(path, lifetime)` on a local disk then returns such an address, under `app.base_path`, for one second to 7 days. The route serves only files of the disk named in the address, only with the signature, and answers 404 alike for a missing disk, a missing file and a path no disk takes. The type is worked out from the file's bytes as on S3, so only images, PDF, audio, video and plain text are shown and everything else is sent as an attachment, always with `nosniff` and a CSP that allows nothing, and `private, no-store`. The file is sent as a streamed response, never held whole, and `Accept-Ranges: bytes` is sent with it. A single `Range` (`a-b`, `a-`, `-n`) is answered with a 206 and `Content-Range`, one that starts past the end with a 416 and `Content-Range: bytes */size`; another unit, several ranges, a malformed one, or a request with `If-Range` (the file has no validator) gets the whole file, as RFC 9110 allows. Memory disks have no such address. LPHP has no equivalent.

**Streaming.** `get` and `put` hold a whole file in memory and stop at `max_bytes`. For anything larger:

```rust
let mut writer = disk.writer("backups/2026.tar").await?;
while let Some(piece) = source.next_piece().await? {
    writer.write(piece).await?;
}
writer.finish().await?;                      // only now is there a file at the path

let mut reader = disk.reader("backups/2026.tar").await?.unwrap();
while let Some(piece) = reader.next().await? { /* at most 1 MiB, 8 MiB from S3 */ }
```

- **`max_bytes` does not apply**, the disk's room does. `copy` streams too, so a file of any size copies without being held in memory.
- **A writer leaves nothing until `finish`**, then replaces what was at the path in one step. Aborted (`abort()`) or dropped, it leaves the disk as it was: a folder removes its partial file; S3 cancels the upload (on drop, in the background, so a failure there is not reported; `abort()` reports it).
- **A reader keeps the file it opened.** On a folder that is the same file to the end even if a new one is moved over the name. On S3 each range asks for the version first seen (`If-Match` its ETag), and a file replaced or deleted meanwhile is an error, never a mixture. A file that got shorter is an error too.
- **S3 writes** gather 8 MiB, then send a multipart upload; a file that fits in one part is one ordinary `put`. Parts grow by 8 MiB every 1,000, so the 10,000 S3 allows hold about 430 GiB; a larger file is refused. The type is worked out from the first part, as for `put`. The end of an upload that S3 answers with 200 and an error in the body is an error. Parts of an upload that was never ended (the process died) stay in the bucket until a lifecycle rule for incomplete uploads removes them; set one.
- **A `memory` disk does not stream**: a writer gathers the pieces in memory, up to `max_bytes`, and a reader reads from the file held there.
- The HTTP layer streams on request: see Streamed bodies. `storage.file` sends its file that way.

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

**Slow statements.** `database.slow_query_ms` (or `SLOW_QUERY_MS`), 0 and off by default, logs a warning on the `database` channel for every statement that takes at least that long, through any connection, in a transaction or not: `connection`, `ms` and `sql`. **The bound values are never logged**, as in LPHP, but SQL written by hand with a value inside it is logged as written. Inside a request or a job the line carries its ids like any other. The log's own database writes are not timed, so that a slow database does not fill the log about the log. The time is the statement's from where it is sent, waiting for a pooled connection included.

Profiling (counts and times per request) is not part of this.

### Request and correlation ids

Every request has an id, `RequestId` in its context (`request.ctx.get::<RequestId>()`). It is sent back in the `X-Request-Id` header of every response, errors, timeouts and refused bodies included. Every log line written while the request is handled carries it as `request_id`, because the pipeline runs the request inside a `request` span. A user can quote it to support, and it finds the lines that belong to that request.

A request also has a `CorrelationId`, which the work it causes shares: the jobs it queues, and the jobs those queue. Its log lines carry it as `correlation_id`, as do the lines of every job in the chain, so one value finds "what did that request lead to", even an hour later on another machine. A request's correlation id is its own request id unless a trusted proxy sent one.

- **Made here:** 24 hex characters. The first 8 are the time in seconds, so ids sort roughly by when they were made, and the rest are random. LPHP makes them the same way.
- **From a proxy:** with `http.trust_request_ids = true`, an `X-Request-Id` and an `X-Correlation-Id` sent by a proxy in `http.trusted_proxies` are used instead, so a gateway's log and this one agree. From anybody else, or when the setting is off (the default), the headers are ignored, because a client should not choose the ids its own requests are logged under. An id from outside must be 8 to 128 letters, digits and `. _ : -`, beginning with a letter or digit, and must come alone; otherwise a new one is made. Turning the setting on with no trusted proxies stops the boot.
- **On the response:** `X-Request-Id` always; `X-Correlation-Id` only when it differs from the request id, that is when a trusted proxy sent it.
- **Jobs:** a job is stored with the correlation id of the work that queued it (`jobs.correlation_id`), `push_in` included. A worker runs it inside a `job` span with `job` (its name), `job_id` and `correlation_id`, so its lines carry them. A job that queues another passes its correlation on, though its handler is given no context: the worker holds it for the job's task. A job queued by nothing traced, such as a command, is stored without one and starts a chain of its own when it runs. `queue:failed` shows a failed job's correlation id, and a retry keeps it. Under `sync` a job runs inside the request, in its span.
- **Where it does not reach:** work a handler starts with `tokio::spawn`, unless it is `.in_current_span()`; commands and scheduled tasks, which have no ids.
- **Differences from LPHP:** LPHP believes incoming ids from any client when `observability.trust_incoming_ids` is on; LYNX only from a trusted proxy. A job's lines carry `job_id` rather than a `request_id` of its own, and there is no `trace` field (the span says which kind of work it is).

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
- `file`: it waits in one file, `jobs.json` in `queue.file.path` (`queue` by default, below `storage/` unless absolute), for workers on this machine. A change takes a lock file beside it, writes the new contents next to it and moves them over, so a reader sees the jobs before or after a change, never half; a lock whose holder died is taken over after 30 s. Every change rewrites the whole file, so it is for hundreds of jobs and not millions, and two machines must not share it over a network disk. Retries, backoff, failed jobs and the commands work as with `database`, and `migrate` still makes the table, which nothing then uses.
- `memory`: it waits in this process and is gone when it ends. It is for tests, and for work a command pushes and then drains itself with `queue.work(..)`; a web request that pushes here loses the job. `queue:work` in another process would find nothing, so it refuses, and `queue:status` there says where jobs wait.

**Outbox.** `queue.push_in(&ctx, &mut tx, &job)` (and `later_in` with a delay) writes the job as a row of the caller's transaction: it is queued if the transaction commits and never existed if it rolls back or is dropped. An order and its confirmation mail are saved together or not at all. The transaction must be on the queue's connection. Under `sync` nothing can wait for a commit, and a file or memory has no transaction, so it is refused; it needs `store = "database"` (`queue.transactional()` says whether that is so). `job.queued` is not announced, because the job is not queued until the commit.

**Workers.** `queue:work` takes one job at a time from one queue (`--queue`, `default` unless said) until it is interrupted or sent `SIGTERM`, finishing the job in hand first. Run more processes to do more at once. `--max-jobs`, `--max-time` (seconds) and `--until-empty` bound a run, and it exits 1 if it gave up on a job. `--memory` (MB) stops it between jobs once its resident memory passes the limit, for systemd to start it again; it reads `VmRSS` in `/proc/self/status`, so on a system without it a limit is refused rather than ignored. Any number of workers, on any number of machines, may share the table: a job is claimed by one `UPDATE` that only succeeds if it is still as it was read.

**Failure.** A job that returns an error or panics is tried again after 5 s, then 10 s, doubling up to ten minutes. Each wait is a random point between half of that and all of it, so jobs that failed together, when a service they call went down, do not all return at once. After `tries` attempts (3) it is kept as failed: `queue:failed` lists these, `--retry <id>` or `--retry-all` queues them again with their attempts reset, and `--forget <id>` deletes one; each failure's correlation id is shown, to find its lines in the log (see [Request and correlation ids](docs/architecture.md#request-and-correlation-ids)). With the default 3 attempts, an outage of more than a few seconds puts jobs on that list, to be retried by hand. `queue:status` counts each queue.

**A job may run twice**, so make that harmless: a worker may die, or lose the database, after the work and before saying so. The job of a worker that died is free again once its claim lapses, 30 s after `timeout`, and one that was started `tries` times without ever ending is given up on rather than run again.

**Time.** A job taking longer than `timeout` seconds (60) is stopped at its next `.await` and counted as a failure. Code that blocks its thread without awaiting cannot be stopped.

**What is stored.** With `APP_KEY` set, a job's data is encrypted and bound to its name, and a worker runs nothing that was not written with the key (or one in `APP_PREVIOUS_KEYS`). So give web and worker processes the same key, and empty the queue before setting a first one. Without a key the data is in the table as JSON. The error of a failed job is kept as text.

`job.queued`, `job.started`, `job.finished` and `job.failed` fire under both stores. They carry the job's name, queue and attempt, not its data, and a listener that fails changes nothing about the job.

Differences from LPHP:

- A job is declared with `m.job(..)`, where LPHP finds the class by its name.
- There are the same four stores. LPHP's `file` store is a directory with a file for each job, listed in the order they are due; LYNX's is one file that is read and written whole, which is simpler to make safe and slower with many jobs. Like LPHP's, it is for one machine.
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

**Not twice.** A task is locked while it runs and skipped if it is still locked, unless `.allow_overlapping()`. The lock lapses after an hour (`.lock_for(..)`) in case whoever held it died; `schedule:unlock --id <id>` removes it at once. Each scheduled minute is also taken by one runner only, so several machines may call `schedule:run`. Locks are in the `schedule_locks` table, which `migrate` makes, or, with `scheduler.store = "file"`, in `locks.json` in `scheduler.file.path` (`scheduler`, below `storage/`), for runners on one machine: it is a file that every change takes a lock on and rewrites, as the queue's `file` store is, and the table is then not used.

**Commands.** `schedule:list` shows each task and when it is next due. `schedule:run` exits 1 if a task failed; the others still run, after a panic too. `--id <id>` runs only that one, if due, and `--force` with it runs it whatever the time, still not beside itself. `--dry-run` says what would run and runs nothing; it does not ask conditions, which may do work, and marks the tasks that have one. `schedule:list` marks them `(when)`.

**Checked at boot:** a wrong expression, time or zone, two tasks with one id (a command's id is its name, a job's its job name; set another with `.id(..)`), a job no module declares, and a command that does not exist or does not understand its arguments. The last is checked where commands exist, in `lynx::run`.

`schedule.started`, `schedule.finished` and `schedule.failed` fire with the task's id, module, outcome, message and output.

Differences from LPHP:

- The lock stores are the database and a file, not Redis. A file is for one machine; several machines need the database.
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
| Security | **Not reviewed; not ready for production.** |
| Database | SQL Server |
| HTTP | TLS, `X-Forwarded-Prefix` (the base path is a setting, deliberately), byte ranges on routes other than `storage.file`, several ranges in one request, compression, a streamed body in a form or JSON (only whole bodies are parsed) |
| Templates | Themes selected by route. Slot data for the same partial is loaded again on every page; nothing caches it |
| Modules | Optional dependencies, config schemas, `>=` and `\|\|` constraints |
| Mail | `sendmail`, transports for provider APIs, inline images |
| HTTP client | Pooling and HTTP/2 (left out on purpose), a body read piece by piece in code, HTTPS and SOCKS proxies; pages that show a subscriber a webhook's attempts |
| Queue | A memory limit on systems other than Linux |
| Scheduler | A `redis` lock store |
| Storage | Serving a whole disk (only signed addresses are served); parts of an abandoned S3 upload are left to a lifecycle rule |
| Translations | MaxMind or another country source, language subdirectories, locale-formatted numbers and dates, translations in a database, right-to-left |
| Observability | Profiling (statements, hooks and time per request); shipping logs to another service, `syslog` |
| Validation | Describing a schema, query strings, files |
| System | Limit filters; disk space on Windows |
| Updates | Signed releases and bundles (only a checksum from the same place); deploying without stopping the services; undoing migrations with a deploy |

### Links and duplicates

As in LPHP, `url()` builds a path from a route name and sends what the path does not declare to the query string. The same builder is the `Urls` service. It refuses a value that the route's constraint would, so a template cannot print a link the router rejects; such a page fails to render.

A unique or primary key violation is `Error::Duplicate`, which becomes a 409 with a fixed message and is logged. Relying on the constraint, rather than looking first, is what stays right when two requests arrive together.

### Making a module

`module:make <Name>` writes a crate with one named route and its template, and adds the dependency and the `.module(..)` line to `app`. It edits those two files as text: the dependency goes at the end of `[dependencies]`, the registration after the last line beginning `.module(`. If either place cannot be found, nothing is written. It refuses a name another module has, in any case of letters, and one whose path or route name is taken, since the later module's route would replace the earlier. It writes no model, migration or command.

### Benchmarks

See `benchmarks/reports/`. On the development laptop LYNX ran at 90% to 110% of raw Hyper's throughput. Hyper's own rounds varied from 38,600 to 52,200 req/s on one endpoint, and the load generator shared the CPU, so this **does not settle the 85% gate** in section 6. It needs a Linux server and a separate load generator.
