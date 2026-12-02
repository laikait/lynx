use std::process::ExitCode;

/// Run from the project directory, or set `LYNX_BASE` to it.
fn main() -> ExitCode {
    let base = std::env::var("LYNX_BASE").unwrap_or_else(|_| ".".to_owned());
    lynx::run(base, app::install)
}
