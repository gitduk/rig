//! Handlers for `list`, `info`, `doctor`, `edit`, `cd`, and `which`.

use std::path::PathBuf;
use std::process::Command as ProcessCommand;

use anyhow::{Context as _, anyhow, bail};

use super::Ctx;
use super::report::label_width;
use crate::config::{self, Config, ResolvedEntry};
use crate::doctor;
use crate::lock::Lock;
use crate::paths::{self, Layout};
use crate::version::display_version;

pub(super) fn cmd_list() -> anyhow::Result<()> {
    let ctx = Ctx::load()?;
    let entries = config::all_entries(&ctx.config);
    let mut rows = Vec::new();
    for entry in &entries {
        let key = entry.key();
        let section = entry.section();
        let common = entry.common();
        let tool = ctx.lock.tool.get(&key);
        let marker = if tool.is_some() {
            "\u{25cf}"
        } else {
            "\u{25cb}"
        };
        let version = tool
            .map(|t| display_version(&t.version).to_string())
            .unwrap_or_else(|| "-".to_string());
        let mut statuses = Vec::new();
        if common.is_some_and(|c| c.lazy) {
            statuses.push("lazy");
        }
        if common.is_some_and(|c| c.eval.is_some())
            && let Some(t) = tool
        {
            statuses.push(if t.eval_is_cached() { "cached" } else { "live" });
        }
        let label = match statuses.as_slice() {
            [] => key,
            _ => format!("{key} | {}", statuses.join(", ")),
        };
        rows.push((marker, label, section, version, entry.description()));
    }
    let label_w = label_width(rows.iter().map(|(_, label, _, _, _)| label));
    let section_w = rows
        .iter()
        .map(|(_, _, section, _, _)| section.len())
        .max()
        .unwrap_or(0);
    let version_w = rows
        .iter()
        .map(|(_, _, _, version, _)| version.len())
        .max()
        .unwrap_or(0);
    for (marker, label, section, version, desc) in rows {
        match desc {
            Some(desc) => {
                println!(
                    "{marker} {label:<label_w$} {section:<section_w$} {version:<version_w$}  {desc}"
                )
            }
            None => println!("{marker} {label:<label_w$} {section:<section_w$} {version}"),
        }
    }
    Ok(())
}

fn resolve_configured<'a>(
    config: &'a Config,
    requested: &str,
) -> anyhow::Result<ResolvedEntry<'a>> {
    config::resolve_tool(config, requested)
        .ok_or_else(|| anyhow!("no configured tool matches `{requested}`"))
}

/// Prints configuration and lock details for one configured tool.
pub(super) fn cmd_info(requested: &str) -> anyhow::Result<()> {
    let ctx = Ctx::load()?;
    let entry = resolve_configured(&ctx.config, requested)?;
    let key = entry.key();
    println!("tool:     {key}");
    println!("source:   [[{}]] {}", entry.section(), entry.name());
    if let Some(desc) = entry.description() {
        println!("desc:     {desc}");
    }
    if let Some(common) = entry.common() {
        if common.lazy {
            match &common.bind {
                Some(bind) => println!("lazy:     yes (bind {bind})"),
                None => println!("lazy:     yes"),
            }
        }
        if let Some(eval) = &common.eval {
            let mode = match eval.cache_override() {
                Some(true) => "forced cache",
                Some(false) => "forced live",
                None => "auto",
            };
            println!("eval:     {} ({mode})", eval.command());
        }
    }
    let Some(tool) = ctx.lock.tool.get(&key) else {
        println!("status:   not installed");
        return Ok(());
    };
    println!("status:   installed");
    println!("version:  {}", display_version(&tool.version));
    if let Some(manager) = &tool.manager {
        println!("manager:  {manager}");
    }
    if let Some(apt_package) = tool
        .apt_package
        .as_deref()
        .or_else(|| tool.source.strip_prefix("apt:"))
    {
        println!("apt-pkg:  {apt_package}");
    }
    if let Some(pkg) = &tool.pkg {
        println!("pkg:      {pkg}");
    }
    if !tool.bins.is_empty() {
        println!("bins:     {}", tool.bins.join(", "));
    }
    if !tool.completions.is_empty() {
        println!("comps:    {}", tool.completions.join(", "));
    }
    if let Some(cacheable) = tool.eval_cacheable {
        let verdict = if tool.eval_is_cached() {
            "cacheable"
        } else if cacheable {
            "cacheable (no cached output, runs live)"
        } else {
            "live"
        };
        if tool.eval_evidence.is_empty() {
            println!("cache:    {verdict}");
        } else {
            println!("cache:    {verdict} ({})", tool.eval_evidence.join(", "));
        }
    }
    Ok(())
}

/// Open the config file in $EDITOR, splitting arguments on whitespace
/// instead of a shell (supports flags like `code --wait`). Empty falls back to vi.
pub(super) fn cmd_edit() -> anyhow::Result<std::process::ExitCode> {
    let home = paths::home_dir()?;
    let layout = Layout::new(&home, "~");
    let editor = std::env::var("EDITOR").unwrap_or_default();
    let parts: Vec<&str> = editor.split_whitespace().collect();
    let program = parts.first().copied().unwrap_or("vi");
    let mut cmd = ProcessCommand::new(program);
    cmd.args(parts.iter().skip(1));
    cmd.arg(&layout.config_path);
    let status = cmd
        .status()
        .with_context(|| format!("failed to run editor `{editor}`"))?;
    if !status.success() {
        bail!("editor exited with {status}");
    }
    // Sync right away (blocking behind any active rig process) so config edits
    // take effect without a manual second step.
    super::sync::cmd_sync(false, true)
}

pub(super) fn cmd_doctor() -> anyhow::Result<()> {
    let ctx = Ctx::load()?;
    let findings = doctor::run(&ctx.config, &ctx.lock, &ctx.layout);
    if findings.is_empty() {
        println!("no issues found");
        return Ok(());
    }
    for finding in &findings {
        let label = match finding.severity {
            doctor::Severity::Warning => "warning",
            doctor::Severity::Info => "info",
        };
        println!("[{label}] {}", finding.message);
    }
    Ok(())
}

/// Print the on-disk directory of a tool's clone (or extracted repo), so
/// `cd "$(rig cd <tool>)"` jumps there. No tool → rig's state dir.
pub(super) fn cmd_cd(tool: Option<String>) -> anyhow::Result<()> {
    let Some(tool) = tool else {
        let dir = Layout::state_dir(&paths::home_dir()?);
        if !dir.is_dir() {
            bail!("rig has no state yet — nothing at {}", dir.display());
        }
        println!("{}", dir.display());
        return Ok(());
    };
    let ctx = Ctx::load()?;
    let dir = resolve_cd_dir(&ctx.config, &ctx.lock, &ctx.layout, &tool)?;
    if !dir.is_dir() {
        bail!("`{tool}` is not installed — nothing at {}", dir.display());
    }
    println!("{}", dir.display());
    Ok(())
}

/// The sources `resolve_cd_dir` can map to a directory of their own.
pub(super) fn has_repo_dir(entry: &ResolvedEntry) -> bool {
    matches!(
        entry,
        ResolvedEntry::Repo(_) | ResolvedEntry::Git(_) | ResolvedEntry::Plugin(_)
    )
}

/// Map a configured tool to its on-disk repo directory: the extracted
/// release / git clone for `[[repo]]`/`[[git]]`, the clone dir for
/// `[[plugin]]`. The other sources install elsewhere and have none.
fn resolve_cd_dir(
    config: &Config,
    lock: &Lock,
    layout: &Layout,
    requested: &str,
) -> anyhow::Result<PathBuf> {
    let entry = resolve_configured(config, requested)?;
    let key = entry.key();
    match &entry {
        ResolvedEntry::Repo(_) | ResolvedEntry::Git(_) => match lock.tool.get(&key) {
            Some(tl) if matches!(entry, ResolvedEntry::Repo(_)) && tl.apt_package.is_some() => {
                bail!("`{requested}` is installed as a .deb package — no repo directory")
            }
            Some(tl) => tl.pkg.as_deref().map(PathBuf::from).ok_or_else(|| {
                anyhow!("`{requested}` is not installed; run `rig install {requested}` first")
            }),
            None => Err(anyhow!(
                "`{requested}` is not installed; run `rig install {requested}` first"
            )),
        },
        ResolvedEntry::Plugin(e) => Ok(layout.plugins_dir.join(config::tool_key(&e.name))),
        ResolvedEntry::Cargo(_) => {
            bail!("`{requested}` is a cargo install — no repo directory")
        }
        ResolvedEntry::Node(_) => {
            bail!("`{requested}` is a node package — no repo directory")
        }
        ResolvedEntry::Apt(_) => {
            bail!("`{requested}` is an apt package — no repo directory")
        }
        ResolvedEntry::Curl(_) => {
            bail!("`{requested}` is a curl install — no repo directory")
        }
    }
}

pub(super) fn cmd_which(command: String) -> anyhow::Result<()> {
    let ctx = Ctx::load()?;
    for entry in config::all_entries(&ctx.config) {
        // A plugin is sourced, never invoked by command name.
        let Some(common) = entry.common() else {
            continue;
        };
        let key = entry.key();
        let default = config::tool_key(entry.name());
        let names = config::BinSpec::declared_names(common.bin.as_ref(), default);
        if names.contains(&command) {
            println!("{key}");
            return Ok(());
        }
    }
    bail!("no configured tool provides `{command}`")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        AptEntry, BinSpec, CargoEntry, Common, CurlEntry, GitEntry, Host, NodeEntry, NodeManager,
        PluginEntry, RepoEntry,
    };
    use crate::lock::{ToolLock, test_tool_lock};
    use std::path::Path;

    fn layout() -> Layout {
        Layout::new(Path::new("/home/kaige"), "~/.local")
    }

    fn repo_entry(name: &str) -> RepoEntry {
        RepoEntry {
            name: name.to_string(),
            host: Host::Github,
            bpick: None,
            extract: None,
            common: Common {
                bin: Some(BinSpec::Single(
                    name.split('/').next_back().unwrap().to_string(),
                )),
                ..config::test_common()
            },
        }
    }

    fn sample_config() -> Config {
        let mut config = Config::default();
        config.repo.push(repo_entry("dandavison/delta"));
        config.git.push(GitEntry {
            name: "explosion-mental/wallust".to_string(),
            host: Host::Codeberg,
            common: Common {
                ..config::test_common()
            },
        });
        config.cargo.push(CargoEntry {
            name: "eza-community/eza".to_string(),
            common: Common {
                ..config::test_common()
            },
        });
        config.plugin.push(PluginEntry {
            name: "zsh-users/zsh-autosuggestions".to_string(),
            host: Host::Github,
            description: None,
            source: None,
            run: None,
        });
        config
    }

    #[test]
    fn resolves_repo_and_git_to_their_lock_pkg_dir() {
        let config = sample_config();
        let mut lock = Lock::default();
        lock.tool.insert(
            "delta".to_string(),
            ToolLock {
                pkg: Some("/home/kaige/.local/share/rig/pkg/delta/0.18.2".to_string()),
                ..test_tool_lock()
            },
        );
        lock.tool.insert(
            "wallust".to_string(),
            ToolLock {
                pkg: Some("/home/kaige/.local/share/rig/pkg/wallust/abc123".to_string()),
                ..test_tool_lock()
            },
        );

        assert_eq!(
            resolve_cd_dir(&config, &lock, &layout(), "delta").unwrap(),
            PathBuf::from("/home/kaige/.local/share/rig/pkg/delta/0.18.2")
        );
        assert_eq!(
            resolve_cd_dir(&config, &lock, &layout(), "wallust").unwrap(),
            PathBuf::from("/home/kaige/.local/share/rig/pkg/wallust/abc123")
        );
        assert_eq!(
            resolve_cd_dir(&config, &lock, &layout(), "explosion-mental/wallust").unwrap(),
            PathBuf::from("/home/kaige/.local/share/rig/pkg/wallust/abc123")
        );
    }

    #[test]
    fn resolves_plugin_to_its_clone_dir() {
        let config = sample_config();
        assert_eq!(
            resolve_cd_dir(&config, &Lock::default(), &layout(), "zsh-autosuggestions").unwrap(),
            PathBuf::from("/home/kaige/.local/share/rig/plugins/zsh-autosuggestions")
        );
    }

    #[test]
    fn rejects_installs_without_a_repo_dir() {
        let mut config = sample_config();
        config.node.push(NodeEntry {
            name: "@openai/codex".to_string(),
            manager: NodeManager::Bun,
            common: Common {
                ..config::test_common()
            },
        });
        config.apt.push(AptEntry {
            name: "ripgrep".to_string(),
            common: Common {
                ..config::test_common()
            },
        });
        config.curl.push(CurlEntry {
            name: "casey/just".to_string(),
            url: "https://just.systems/install.sh".to_string(),
            common: Common {
                ..config::test_common()
            },
        });
        let lock = Lock::default();
        for tool in ["eza", "eza-community/eza", "codex", "ripgrep", "just"] {
            let err = resolve_cd_dir(&config, &lock, &layout(), tool)
                .expect_err("this source type has no repo dir");
            assert!(err.to_string().contains("no repo directory"), "{err}");
        }
    }

    #[test]
    fn rejects_unknown_and_not_yet_installed_tools() {
        let config = sample_config();
        let lock = Lock::default();
        let err = resolve_cd_dir(&config, &lock, &layout(), "nope").expect_err("unknown tool");
        assert!(err.to_string().contains("no configured tool"), "{err}");

        let err = resolve_cd_dir(&config, &lock, &layout(), "delta")
            .expect_err("delta is configured but never installed");
        assert!(err.to_string().contains("not installed"), "{err}");

        let mut deb_lock = Lock::default();
        deb_lock.tool.insert(
            "delta".to_string(),
            ToolLock {
                apt_package: Some("git-delta".to_string()),
                ..crate::lock::test_tool_lock()
            },
        );
        let err = resolve_cd_dir(&config, &deb_lock, &layout(), "delta")
            .expect_err(".deb repo has no repo directory");
        assert!(err.to_string().contains(".deb package"), "{err}");
    }
}
