# LYNX

The Laika Rust framework: LPHP's module-first architecture in Rust.

**Early development. There is no authentication or rate limiting yet, so do not expose it to a network you do not trust.** Design and current gaps: [docs/architecture.md](docs/architecture.md).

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
cargo run -p app -- serve                 # http://127.0.0.1:8080/notes
cargo run -p app                          # list every command
```

`--force` is needed because `app.env` counts as production unless configured otherwise.

## Check it

```powershell
cargo test --workspace
cargo clippy --workspace --all-targets
cargo fmt --all --check
```

## Layout

| Folder | Holds |
|---|---|
| `crates/` | The framework |
| `modules/` | One crate per module: code, `Database/`, `Templates/` |
| `app/` | The application and its list of modules |
| `templates/` | Site layout and overrides |
| `config/` | TOML settings; `config/database.toml` becomes `database.*` |
| `benchmarks/` | Benchmark servers, `run.py` and reports |

## Add a module

1. Copy the shape of `modules/Notes`: `Cargo.toml`, `build.rs`, `src/lib.rs` with a `module` function.
2. Add it as a dependency in `app/Cargo.toml`.
3. Add one `.module("Name", module_name::module)` line in `app/src/lib.rs`.

A route handler, command or slot data function names the services it needs as parameters, after the request, input or request context:

```rust
async fn show(request: Request, notes: Arc<Notes>) -> Result<Response>
```

The application refuses to start if one is not registered. To put a block on every page that uses the layout, use `m.slot_with("layout.sidebar", "@Notes/sidebar", 20, sidebar)`, where `sidebar` returns the partial's data. Templates print a slot with `{{ slot("layout.sidebar") }}`; they cannot filter or test what it returns.

For sessions, take `sessions: Arc<Sessions>` and call `let session = sessions.open(&request.ctx).await?`, then `get`, `set`, `flash` or `invalidate`. Run `migrate` first. Run `session:gc` periodically to delete expired sessions.

CSRF protection is on for every `POST`, `PUT`, `PATCH` and `DELETE`. Put `{{ csrf_field() }}` inside each form, and read fields with `request.input("title")`. Scripts send the value of the `__Host-XSRF-TOKEN` cookie in an `X-CSRF-TOKEN` header. A route called with a bearer token or a signed webhook opts out with `.without_csrf()`. Set the `APP_KEY` environment variable to the output of `security:key` so that tokens are signed.

The session and CSRF cookies are HTTPS-only. Chrome and Edge also accept them on `http://localhost`; for other plain-HTTP setups, set `cookie.secure = false` in `config/session.toml`.
A migration is a file in `Database/Migrations/` named `YYYY_MM_DD_HHMMSS_what_it_does.rs` with a `migration()` function. A seeder in `Database/Seeders/` has a `run` function. Neither needs registering.
