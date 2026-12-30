mod cli;
mod config;
mod doctor;
mod evalcache;
mod initzsh;
mod lock;
mod output;
mod paths;
mod pool;
mod remove;
mod self_update;
mod sources;
mod update;
mod version;

/// Shared HTTP client identity across version checks, downloads, and self-update.
pub const USER_AGENT: &str = concat!("rig/", env!("CARGO_PKG_VERSION"));

fn main() -> std::process::ExitCode {
    cli::run()
}
