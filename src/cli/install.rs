//! Handlers for `install`, `update`, `update --self`, and `remove`.

use std::collections::HashSet;
use std::process::ExitCode;

use anyhow::{anyhow, bail};

use super::report::{RunReporter, describe_outcome, label_width, print_error, print_result_line};
use super::{Ctx, acquire_state_lock};
use crate::config::{self, Config, ResolvedEntry};
use crate::lock::{self, Lock, ToolLock};
use crate::output;
use crate::paths::{CONFIG_PATH_HINT, Layout};
use crate::pool;
use crate::remove;
use crate::sources;
use crate::update;
use crate::version::{UNVERSIONED, display_version};

pub(super) fn cmd_install(tools: Vec<String>, verbose: bool) -> anyhow::Result<ExitCode> {
    if tools.is_empty() {
        bail!("specify at least one tool to install");
    }
    let _state_lock = acquire_state_lock()?;
    let Ctx {
        config,
        mut lock,
        layout,
    } = Ctx::load()?;
    let workers = config.settings.parallel as usize;

    // Normalize to lock keys and dedup: `rig install delta dandavison/delta`
    // is one tool. Two workers racing on the same key would both pass the
    // snapshot-based conflict check, then trip each other's "already exists
    // and isn't tracked" guard on the freshly-created symlink.
    let mut seen = HashSet::new();
    let (mut serial, mut parallel) = (Vec::new(), Vec::new());
    for t in tools {
        let resolved = config::resolve_tool(&config, &t);
        let needs_terminal = resolved.as_ref().is_some_and(ResolvedEntry::needs_terminal);
        let key = resolved.map(|r| r.key()).unwrap_or(t);
        if !seen.insert(key.clone()) {
            continue;
        }
        if needs_terminal {
            serial.push(key);
        } else {
            parallel.push(key);
        }
    }

    let width = label_width(serial.iter().chain(&parallel));

    // Workers only read shared state, so the conflict check runs against a
    // snapshot taken at batch start. The merge below keeps the first-recorded
    // lock entry — same outcome as the serial path, where the second install
    // of an already-tracked tool is a no-op.
    let lock_snapshot = lock.clone();

    // Save after every tool, not once at batch end — a killed process must
    // not lose lock state for tools that already finished installing.
    let mut failed = false;
    pool::run_batched(
        serial,
        parallel,
        workers,
        verbose,
        |name| install_one(&config, &lock_snapshot, &layout, name),
        |name, result| match result {
            Err(e) => {
                output::clear_line();
                failed = true;
                print_error(Some(&name), &e);
            }
            Ok((key, outcome)) => {
                output::clear_line();
                let message = describe_install_outcome(&outcome);
                let Some(entry) = outcome.into_lock() else {
                    print_result_line(&key, &message, false, width);
                    return;
                };
                lock.tool.insert(key.clone(), entry);
                if let Err(e) = lock::save_and_sync(&config, &lock, &layout) {
                    failed = true;
                    print_error(Some(&name), &e);
                } else {
                    sources::prune_superseded(&key, &lock.tool[&key], &layout);
                    print_result_line(&key, &message, true, width);
                }
            }
        },
    );

    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

/// The three ways installing one tool can resolve — distinct because
/// `rig install` folds in an update check for an already-installed tool.
enum InstallOutcome {
    /// Freshly installed, or repaired from a dangling/unhealthy state.
    Installed(ToolLock),
    /// Was already installed; a newer version replaced it.
    Updated { from: String, lock: ToolLock },
    /// Already installed and already the latest.
    AlreadyCurrent { version: String },
}

impl InstallOutcome {
    fn into_lock(self) -> Option<ToolLock> {
        match self {
            Self::Installed(lock) | Self::Updated { lock, .. } => Some(lock),
            Self::AlreadyCurrent { .. } => None,
        }
    }
}

/// Install-path counterpart to `describe_outcome`, worded identically so the
/// two commands can't drift into reporting the same result differently.
fn describe_install_outcome(outcome: &InstallOutcome) -> String {
    match outcome {
        InstallOutcome::Installed(lock) if lock.version == UNVERSIONED => "installed".to_string(),
        InstallOutcome::Installed(lock) => {
            format!("installed {}", display_version(&lock.version))
        }
        InstallOutcome::Updated { from, lock } => {
            sources::Phase::Update { from }.describe_done(&lock.version)
        }
        InstallOutcome::AlreadyCurrent { version } => {
            format!("up to date ({})", display_version(version))
        }
    }
}

/// Installs one tool. Pure: reads `config`/`lock`/`layout`, never mutates
/// them; the caller merges the returned lock (if any) and persists.
fn install_one(
    config: &Config,
    lock: &Lock,
    layout: &Layout,
    requested: &str,
) -> anyhow::Result<(String, InstallOutcome)> {
    let resolved = config::resolve_tool(config, requested)
        .ok_or_else(|| anyhow!("{requested} is not in {CONFIG_PATH_HINT}"))?;
    let key = resolved.key();

    // Skip only if genuinely healthy — a dangling bin must still fall
    // through, since `command_not_found_handler` relies on this to self-heal.
    if let Some(existing) = lock.tool.get(&key) {
        let healthy = match resolved {
            // A plugin has no bins — "healthy" means its clone still exists.
            ResolvedEntry::Plugin(_) => existing
                .pkg
                .as_deref()
                .is_some_and(|p| std::path::Path::new(p).exists()),
            _ => {
                !existing.bins.is_empty()
                    && existing
                        .bins
                        .iter()
                        .all(|b| std::path::Path::new(b).exists())
            }
        };
        if healthy {
            // Already installed — fold in an update check so `rig install`
            // also pulls a newer version when one exists (`rig update` flow).
            let from = existing.version.clone();
            let outcome = match update::check_and_update(config, lock, layout, requested)? {
                Some(new) => InstallOutcome::Updated { from, lock: new },
                None => InstallOutcome::AlreadyCurrent { version: from },
            };
            return Ok((key, outcome));
        }
    }

    let new_lock = match resolved {
        ResolvedEntry::Repo(e) => {
            let release = sources::repo::resolve(e)?;
            sources::repo::install(e, layout, lock, sources::Phase::Install, &release)?
        }
        ResolvedEntry::Git(e) => sources::git::install(e, layout, lock, sources::Phase::Install)?,
        ResolvedEntry::Cargo(e) => {
            sources::cargo::install(e, layout, lock, sources::Phase::Install)?
        }
        ResolvedEntry::Node(e) => sources::node::install(e, layout, lock, sources::Phase::Install)?,
        ResolvedEntry::Apt(e) => sources::apt::install(e, layout, sources::Phase::Install)?,
        ResolvedEntry::Curl(e) => sources::curl::install(e, layout, sources::Phase::Install)?,
        ResolvedEntry::Plugin(e) => sources::plugin::install(e, layout)?,
    };
    Ok((key, InstallOutcome::Installed(new_lock)))
}

/// Serial wrapper for callers that need the lock merged immediately
/// (`cmd_sync`'s plugin backfill) — same semantics as `install_one` + merge.
pub(super) fn install_entry(ctx: &mut Ctx, requested: &str) -> anyhow::Result<()> {
    let (key, outcome) = install_one(&ctx.config, &ctx.lock, &ctx.layout, requested)?;
    let message = describe_install_outcome(&outcome);
    let new_lock = outcome.into_lock();
    print_result_line(&key, &message, new_lock.is_some(), 0);
    if let Some(tool_lock) = new_lock {
        ctx.lock.tool.insert(key, tool_lock);
    }
    Ok(())
}

/// `rig update --self` — rig manages its own binary and bootstrap, no
/// config entry needed. Version comes from the build, not `rig.lock`.
pub(super) fn cmd_self_update(force: bool) -> anyhow::Result<ExitCode> {
    let _state_lock = acquire_state_lock()?;
    let mut ctx = Ctx::load()?;
    // A `[[repo]] gitduk/rig` entry left over from before self-management
    // still works (`rig update rig` runs the repo flow) but is redundant.
    if config::resolve_tool(&ctx.config, "rig").is_some() {
        eprintln!(
            "rig: warning: the `[[repo]] gitduk/rig` config entry is redundant — \
             rig updates itself via `rig update --self`; you can remove it"
        );
    }
    let outcome = crate::self_update::update_self(force, &ctx.layout, &mut ctx.lock)?;
    if matches!(outcome, update::Outcome::Updated { .. }) {
        // Persists the retired `rig.lock` entry; init.zsh rewrite is
        // skipped when nothing changed.
        ctx.save()?;
    }
    println!("rig: {}", describe_outcome(&outcome));
    Ok(ExitCode::SUCCESS)
}

pub(super) fn cmd_update(
    tools: Vec<String>,
    mode: update::Mode,
    verbose: bool,
) -> anyhow::Result<ExitCode> {
    let checking = matches!(mode, update::Mode::Check);
    // A check only reads, so it needn't queue behind a running install.
    let _state_lock = if checking {
        None
    } else {
        Some(acquire_state_lock()?)
    };
    let mut ctx = Ctx::load()?;
    let filter = (!tools.is_empty()).then_some(tools.as_slice());
    // Named tools always get an answer; a blanket run folds "up to date".
    let fold = filter.is_none();
    let width =
        match filter {
            Some(names) => label_width(names.iter().map(|n| {
                config::resolve_tool(&ctx.config, n).map_or_else(|| n.clone(), |e| e.key())
            })),
            None => label_width(ctx.lock.tool.keys()),
        };
    let mut reporter = RunReporter::new(fold, width);
    let reports = update::update_all(
        &ctx.config,
        &mut ctx.lock,
        &ctx.layout,
        mode,
        filter,
        verbose,
        |report| reporter.on_report(report),
    );

    let outdated = reports
        .iter()
        .any(|r| matches!(r.outcome, Ok(update::Outcome::Outdated { .. })));
    let failed = reporter.finish(&reports);
    // Release the state lock before the advisory HTTP request so slow/offline
    // networks can't block concurrent rig commands.
    drop(_state_lock);
    // Best-effort advisory on blanket runs so users notice new rig releases
    // without remembering to run `rig update --self` separately.
    if fold && let Ok(Some((from, to))) = crate::self_update::check_available(&ctx.layout) {
        println!(
            "rig: update available ({} -> {}) — run `rig update --self`",
            display_version(&from),
            display_version(&to)
        );
    }
    Ok(if failed {
        ExitCode::FAILURE
    } else if outdated {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    })
}

pub(super) fn cmd_remove(tools: Vec<String>) -> anyhow::Result<ExitCode> {
    if tools.is_empty() {
        bail!("specify at least one tool to remove");
    }
    let _state_lock = acquire_state_lock()?;
    let mut ctx = Ctx::load()?;

    let mut failed = false;
    for name in &tools {
        match remove_one(&mut ctx, name).and_then(|()| ctx.save()) {
            Ok(()) => {}
            Err(e) => {
                failed = true;
                print_error(Some(name), &e);
            }
        }
    }

    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn remove_one(ctx: &mut Ctx, requested: &str) -> anyhow::Result<()> {
    let resolved = config::resolve_tool(&ctx.config, requested);
    let is_plugin = matches!(resolved, Some(ResolvedEntry::Plugin(_)));
    let key = resolved
        .map(|r| r.key())
        .unwrap_or_else(|| requested.to_string());
    let tool_lock = ctx
        .lock
        .tool
        .get(&key)
        .ok_or_else(|| anyhow!("{key} is not installed"))?;
    remove::remove(&key, tool_lock, &ctx.layout)?;
    ctx.lock.tool.remove(&key);
    println!("{key}: removed");
    if is_plugin {
        eprintln!(
            "{key}: warning: still configured under [[plugin]] in {CONFIG_PATH_HINT} — \
             the next `rig sync` will re-clone it; remove it from the config to uninstall permanently"
        );
    }
    Ok(())
}
