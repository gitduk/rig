//! Shared installer mechanics split by responsibility: asset selection,
//! HTTP download, archive extraction, artifact linking, and subprocess hooks.
//! Per-source-type modules (`repo.rs`, ...) orchestrate these into the full
//! install flow for their config shape.

pub mod apt;
pub mod cargo;
pub mod curl;
pub mod git;
pub mod node;
pub mod plugin;
pub mod repo;

mod artifacts;
mod asset;
mod download;
mod exec;
mod extract;

pub use crate::config::tool_key;

pub use artifacts::{
    check_conflict, collect_artifacts, collect_completions, resolve_declared_bins,
    smoke_test_version,
};
pub use asset::{AssetPick, bpick_selects, select_asset};
pub use download::download;
pub(crate) use exec::run_child;
use exec::run_child_in;
pub use exec::{
    Phase, apply_env, git_head_commit, mentions_sudo, resolve_eval_cache, resolve_on_path,
    run_setup, run_version_smoke,
};
pub use extract::{extract, finalize_partial, prune_superseded, remove_stale_dir};
