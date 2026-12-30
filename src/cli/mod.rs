//! Subcommand definitions, dispatch, and shared runtime context.
//! `main.rs` is a one-line wrapper around `run`.

mod inspect;
mod install;
mod report;
mod sync;

use std::process::ExitCode;

use anyhow::Context as _;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};

use crate::config::{self, Config};
use crate::lock::{self, Lock};
use crate::paths::{self, Layout};
use crate::update;

#[derive(Parser)]
#[command(name = "rig", version, about = "Tool installer + zsh loader")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Install one or more configured tools
    #[command(visible_alias = "i")]
    Install {
        tools: Vec<String>,
        /// Print every step and child output live, even for parallel runs
        #[arg(short, long)]
        verbose: bool,
    },
    /// Update tools (omit to update everything in ~/.rig.toml)
    #[command(visible_alias = "u")]
    Update {
        tools: Vec<String>,
        #[arg(short, long)]
        force: bool,
        /// Only report which tools have a newer version; exits 2 if any do
        #[arg(short, long, conflicts_with_all = ["force", "self_update"])]
        check: bool,
        /// Print every step and child output live, even for parallel runs
        #[arg(short, long, conflicts_with = "self_update")]
        verbose: bool,
        /// Update rig itself (binary + bootstrap) instead of configured tools
        #[arg(long = "self", conflicts_with = "tools")]
        self_update: bool,
    },
    /// Remove an installed tool's rig-owned files
    #[command(visible_alias = "rm")]
    Remove { tools: Vec<String> },
    /// List configured tools and whether they're installed
    #[command(visible_alias = "ls")]
    List,
    /// Show config and lock details for one tool
    Info { tool: String },
    /// Regenerate init.zsh from the current config
    #[command(visible_alias = "s")]
    Sync {
        /// Re-probe every tool's `eval` cacheability in place
        #[arg(long)]
        force: bool,
    },
    /// Run diagnostic checks
    #[command(visible_alias = "d")]
    Doctor,
    /// Open the config file in $EDITOR (falls back to vi)
    #[command(visible_alias = "e")]
    Edit,
    /// Resolve a command name to the tool that provides it
    #[command(visible_alias = "w")]
    Which { command: String },
    /// Print a tool's clone directory, or rig's state dir if omitted
    Cd { tool: Option<String> },
    /// Print a shell completion script for `rig` itself
    #[command(visible_alias = "c")]
    Completions { shell: clap_complete::Shell },
}

pub fn run() -> ExitCode {
    let matches = build_command().get_matches();
    let cli = match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        // Matches came from our own command, so this can't realistically
        // fail — but let clap render/exit rather than unwrap.
        Err(e) => e.exit(),
    };
    match dispatch(cli.command) {
        Ok(code) => code,
        Err(e) => {
            report::print_error(None, &e);
            ExitCode::FAILURE
        }
    }
}

/// clap 4.6 renders aliases only as trailing `[alias: i]`; hand-render the
/// Commands block for cargo-style `install, i` (name/aliases stay intact).
fn build_command() -> clap::Command {
    let cmd = Cli::command();
    let template = format!(
        "{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n\
         Commands:\n{}\n\nOptions:\n{{options}}",
        render_commands(&cmd)
    );
    cmd.help_template(template)
}

/// One `name, alias  About` row per subcommand, name column padded. Appends the
/// auto-generated `help` row, which isn't in the derived command until built.
fn render_commands(cmd: &clap::Command) -> String {
    let mut rows: Vec<(String, String)> = cmd
        .get_subcommands()
        .map(|sub| {
            let mut name = sub.get_name().to_string();
            for alias in sub.get_all_aliases() {
                name.push_str(", ");
                name.push_str(alias);
            }
            let about = sub.get_about().map(|a| a.to_string()).unwrap_or_default();
            (name, about)
        })
        .collect();
    if !rows.iter().any(|(n, _)| n == "help") {
        rows.push((
            "help".to_string(),
            "Print this message or the help of the given subcommand(s)".to_string(),
        ));
    }

    let width = rows.iter().map(|(n, _)| n.len()).max().unwrap_or(0);
    rows.iter()
        .map(|(name, about)| format!("  {name:<width$}  {about}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn dispatch(command: Command) -> anyhow::Result<ExitCode> {
    match command {
        Command::Install { tools, verbose } => install::cmd_install(tools, verbose),
        Command::Update {
            self_update: true,
            force,
            ..
        } => install::cmd_self_update(force),
        Command::Update {
            tools,
            force,
            check,
            verbose,
            self_update: false,
        } => {
            let mode = if check {
                update::Mode::Check
            } else {
                update::Mode::Update { force }
            };
            install::cmd_update(tools, mode, verbose)
        }
        Command::Remove { tools } => install::cmd_remove(tools),
        Command::List => inspect::cmd_list().map(|()| ExitCode::SUCCESS),
        Command::Info { tool } => inspect::cmd_info(&tool).map(|()| ExitCode::SUCCESS),
        Command::Sync { force } => sync::cmd_sync(force, false),
        Command::Cd { tool } => inspect::cmd_cd(tool).map(|()| ExitCode::SUCCESS),
        Command::Doctor => inspect::cmd_doctor().map(|()| ExitCode::SUCCESS),
        Command::Edit => inspect::cmd_edit(),
        Command::Which { command } => inspect::cmd_which(command).map(|()| ExitCode::SUCCESS),
        Command::Completions { shell } => {
            sync::cmd_completions(shell);
            Ok(ExitCode::SUCCESS)
        }
    }
}

struct Ctx {
    config: Config,
    lock: Lock,
    layout: Layout,
}

impl Ctx {
    fn load() -> anyhow::Result<Self> {
        let home = paths::home_dir()?;
        let config_path = home.join(".rig.toml");
        let config = config::load(&config_path)
            .with_context(|| format!("failed to load {}", config_path.display()))?;
        let layout = Layout::new(&home, &config.settings.prefix);
        let lock = lock::load_or_default(&layout.lock_path)?;
        Ok(Self {
            config,
            lock,
            layout,
        })
    }

    fn save(&self) -> anyhow::Result<()> {
        lock::save_and_sync(&self.config, &self.lock, &self.layout)
    }
}

/// Commands that rewrite state serialize on a whole-command advisory lock;
/// acquired before `Ctx::load` so the read-modify-write cycle is atomic
/// against other rig processes. state_dir is prefix-independent, so no
/// config is needed to find the lock file.
fn state_lock_path() -> anyhow::Result<std::path::PathBuf> {
    let home = paths::home_dir()?;
    Ok(Layout::new(&home, "~").lock_file)
}

fn acquire_state_lock() -> anyhow::Result<lock::StateLock> {
    lock::StateLock::acquire(&state_lock_path()?)
}
