# LYNX

The Laika Rust framework: LPHP's module-first architecture in Rust.

**Early development. There is no authentication, session or CSRF protection yet, so do not expose it to a network you do not trust.** Design and current gaps: [docs/architecture.md](docs/architecture.md).

## Setup

Needs Rust 1.94 or newer. Cargo downloads, build output and temp files are kept under `E:\ClaudeTemp\lynx`. Load that in each new shell:

```powershell
. .\scripts\env.ps1      # Bash: source scripts/env.sh
```

On a machine without an `E:` drive, change the paths in `scripts/` and `.cargo/config.toml`.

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

A migration is a file in `Database/Migrations/` named `YYYY_MM_DD_HHMMSS_what_it_does.rs` with a `migration()` function. A seeder in `Database/Seeders/` has a `run` function. Neither needs registering.
