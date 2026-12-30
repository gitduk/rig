//! Release asset matching, glob filtering, and interactive tie-breaking.

use std::io::IsTerminal;

use anyhow::bail;

#[cfg(test)]
use super::exec::lock_prompt;
use crate::config::BpickSpec;
use crate::version::github::Asset;

/// Shared by every "picked 0 or N>1 out of a known set" error, so they all
/// render candidates as bullets instead of a raw `{:?}` dump.
pub(super) fn format_candidates<'a>(items: impl IntoIterator<Item = &'a str>) -> String {
    items
        .into_iter()
        .map(|item| format!("\n    - {item}"))
        .collect()
}

/// Kept as data, not a formatted message — only the caller (`repo.rs`) has
/// the release version and config path needed to suggest a real fix.
pub enum AssetPick<'a> {
    Found(&'a Asset),
    NoMatch {
        bpick_configured: bool,
        /// Assets whose name contains this host's arch and OS — a release
        /// lists every platform, and only these are relevant to suggest.
        relevant: Vec<&'a Asset>,
        all: &'a [Asset],
    },
    Ambiguous(Vec<&'a Asset>),
}

/// Every `require` glob must match and no `forbid` glob may — the one
/// predicate behind `bpick`, shared with the asset suggester.
pub fn bpick_selects(require: &[&str], forbid: &[&str], name: &str) -> bool {
    require.iter().all(|p| glob_match(p, name)) && !forbid.iter().any(|p| glob_match(p, name))
}

/// Explicit `bpick` wins; else a naive `<arch>-<os>` filter.
pub fn select_asset<'a>(assets: &'a [Asset], bpick: Option<&BpickSpec>) -> AssetPick<'a> {
    let arch = host_arch();
    let os = host_os();
    let is_host = |a: &&Asset| a.name.contains(arch) && a.name.contains(os);

    let (matches, bpick_configured) = match bpick {
        Some(spec) => {
            let (require, forbid) = spec.filters();
            let matches: Vec<&Asset> = assets
                .iter()
                .filter(|a| bpick_selects(&require, &forbid, &a.name))
                .collect();
            (matches, true)
        }
        None => (assets.iter().filter(is_host).collect(), false),
    };

    match matches.len() {
        1 => AssetPick::Found(matches[0]),
        0 => AssetPick::NoMatch {
            bpick_configured,
            relevant: if bpick_configured {
                assets.iter().filter(is_host).collect()
            } else {
                Vec::new()
            },
            all: assets,
        },
        _ => AssetPick::Ambiguous(matches),
    }
}

fn host_arch() -> &'static str {
    if cfg!(target_arch = "x86_64") {
        "x86_64"
    } else if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else {
        "unknown"
    }
}

fn host_os() -> &'static str {
    if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "unknown"
    }
}

/// `*`-only glob — the doc never uses `?` or character classes.
pub(super) fn glob_match(pattern: &str, name: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == name;
    }

    let last = parts.len() - 1;
    let mut rest = name;
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if i == 0 {
            match rest.strip_prefix(part) {
                Some(r) => rest = r,
                None => return false,
            }
        } else if i == last {
            return rest.ends_with(part);
        } else {
            match rest.find(part) {
                Some(pos) => rest = &rest[pos + part.len()..],
                None => return false,
            }
        }
    }
    true
}

/// Interactive tie-break for an ambiguous asset pick: list the candidates
/// and read the user's choice. Refuses when stdin isn't a TTY so batch
/// runs keep the hard error instead of hanging.
#[cfg(test)]
pub fn pick_ambiguous<'a>(
    tool: &str,
    candidates: &[&'a Asset],
    bpick_configured: bool,
) -> anyhow::Result<&'a Asset> {
    let _guard = lock_prompt();
    pick_ambiguous_unlocked(tool, candidates, bpick_configured)
}

/// Same as `pick_ambiguous`, for callers that already hold `exec::lock_prompt()`.
pub(super) fn pick_ambiguous_unlocked<'a>(
    tool: &str,
    candidates: &[&'a Asset],
    bpick_configured: bool,
) -> anyhow::Result<&'a Asset> {
    let headline = if bpick_configured {
        "bpick matches multiple assets"
    } else {
        "several release assets match your platform — bpick not set"
    };
    let options = list_candidates(candidates);

    if !std::io::stdin().is_terminal() {
        let remedy = if bpick_configured {
            "narrow it"
        } else {
            "set `bpick`"
        };
        bail!("{headline}, {remedy}:{options}");
    }

    pick_from_list(tool, candidates, headline, &options, |question| {
        crate::output::prompt(question)
    })
}

fn list_candidates(candidates: &[&Asset]) -> String {
    candidates
        .iter()
        .enumerate()
        .map(|(i, a)| format!("\n  {}) {}", i + 1, a.name))
        .collect()
}

/// Reads a choice until it lands on a candidate; `ask` is injected so the
/// retry and abort paths stay testable.
fn pick_from_list<'a>(
    tool: &str,
    candidates: &[&'a Asset],
    headline: &str,
    options: &str,
    mut ask: impl FnMut(&str) -> std::io::Result<String>,
) -> anyhow::Result<&'a Asset> {
    let mut question = format!("{tool}: {headline}, choose one:{options}\n  number> ");
    loop {
        let line = ask(&question)?;
        if let Some(index) = chosen_index(&line, candidates.len()) {
            return Ok(candidates[index]);
        }
        if line.trim().is_empty() {
            bail!("ambiguous asset pick — nothing chosen, nothing installed");
        }
        question = format!("  1-{}> ", candidates.len());
    }
}

/// The user's `1..=len` answer as a zero-based index; anything else is none.
fn chosen_index(line: &str, len: usize) -> Option<usize> {
    let choice = line.trim().parse::<usize>().ok()?;
    (1..=len).contains(&choice).then(|| choice - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset(name: &str) -> Asset {
        Asset {
            name: name.to_string(),
            url: format!("https://example.invalid/{name}"),
            size: 0,
            digest: None,
        }
    }

    #[test]
    fn glob_matches_prefix_suffix_and_middle() {
        assert!(glob_match("delta", "delta"));
        assert!(!glob_match("delta", "delta2"));
        assert!(glob_match("nvim-*.appimage", "nvim-0.10.0.appimage"));
        assert!(!glob_match("nvim-*.appimage", "nvim-0.10.0.tar.gz"));
        assert!(glob_match("*-musl", "pueue-x86_64-musl"));
        assert!(glob_match("*.tar.gz", "delta-0.18.2.tar.gz"));
    }

    #[test]
    fn select_asset_prefers_explicit_bpick() {
        let assets = vec![
            asset("delta-x86_64-unknown-linux-gnu.tar.gz"),
            asset("delta-x86_64-unknown-linux-musl.tar.gz"),
        ];
        let bpick = BpickSpec::Single("*-musl.tar.gz".to_string());
        let AssetPick::Found(picked) = select_asset(&assets, Some(&bpick)) else {
            panic!("bpick should match exactly one asset");
        };
        assert!(picked.name.contains("musl"));
    }

    #[test]
    fn bpick_list_narrows_by_every_glob() {
        let assets = vec![
            asset("Obsidian-1.15.1.AppImage"),
            asset("Obsidian-1.15.1-arm64.AppImage"),
            asset("obsidian-1.15.1-arm64.tar.gz"),
        ];
        let bpick = BpickSpec::list(&["Obsidian-*.AppImage", "*arm64*"]);
        let AssetPick::Found(picked) = select_asset(&assets, Some(&bpick)) else {
            panic!("both globs single out the arm64 AppImage");
        };
        assert_eq!(picked.name, "Obsidian-1.15.1-arm64.AppImage");
    }

    #[test]
    fn bpick_negation_drops_the_excluded_asset() {
        let assets = vec![
            asset("Obsidian-1.15.1.AppImage"),
            asset("Obsidian-1.15.1-arm64.AppImage"),
        ];
        let bpick = BpickSpec::list(&["Obsidian-*.AppImage", "!*arm64*"]);
        let AssetPick::Found(picked) = select_asset(&assets, Some(&bpick)) else {
            panic!("the exclusion should leave one asset");
        };
        assert_eq!(picked.name, "Obsidian-1.15.1.AppImage");
    }

    #[test]
    fn bpick_forbidding_every_required_match_reports_no_match() {
        let assets = vec![
            asset("Obsidian-1.15.1.AppImage"),
            asset("Obsidian-1.15.1-arm64.AppImage"),
        ];
        let bpick = BpickSpec::list(&["Obsidian-*.AppImage", "!*AppImage"]);
        let AssetPick::NoMatch {
            bpick_configured, ..
        } = select_asset(&assets, Some(&bpick))
        else {
            panic!("an exclusion covering every required match leaves nothing");
        };
        assert!(bpick_configured);
    }

    #[test]
    fn select_asset_reports_ambiguous_host_match() {
        let assets = vec![
            asset("delta-x86_64-unknown-linux-gnu.tar.gz"),
            asset("delta-x86_64-unknown-linux-musl.tar.gz"),
        ];
        let AssetPick::Ambiguous(matches) = select_asset(&assets, None) else {
            panic!("gnu and musl should both match x86_64-linux");
        };
        assert_eq!(matches.len(), 2);
    }

    #[test]
    fn select_asset_reports_no_match_with_relevant_empty() {
        let assets = vec![asset("delta-aarch64-apple-darwin.tar.gz")];
        let AssetPick::NoMatch {
            bpick_configured,
            relevant,
            all,
        } = select_asset(&assets, None)
        else {
            panic!("darwin build shouldn't match linux host");
        };
        assert!(!bpick_configured);
        assert!(relevant.is_empty());
        assert_eq!(all.len(), 1);
    }

    #[test]
    fn chosen_index_accepts_a_bounded_number_only() {
        assert_eq!(chosen_index("2\n", 2), Some(1));
        assert_eq!(chosen_index(" 1 ", 2), Some(0));
        assert_eq!(chosen_index("0", 2), None);
        assert_eq!(chosen_index("3", 2), None);
        assert_eq!(chosen_index("abc", 2), None);
        assert_eq!(chosen_index("", 2), None);
    }

    #[test]
    fn ambiguous_pick_lists_candidates_when_stdin_is_not_a_tty() {
        // A real terminal would block on the prompt; only the refusal path
        // is assertable under `cargo test` piping stdin.
        if std::io::stdin().is_terminal() {
            return;
        }
        let candidates = vec![
            asset("DBX_0.6.68-beta.20261107.4_amd64.deb"),
            asset("DBX_0.6.68_amd64.deb"),
        ];
        let refs: Vec<&Asset> = candidates.iter().collect();
        let err = pick_ambiguous("dbx", &refs, true).expect_err("piped stdin must refuse");
        let message = err.to_string();

        assert!(message.contains("narrow it"), "unexpected error: {message}");
        for candidate in &candidates {
            assert!(
                message.contains(&candidate.name),
                "{candidate:?} missing from {message}"
            );
        }
    }

    #[test]
    fn ambiguous_pick_without_bpick_asks_for_one_instead_of_narrowing() {
        if std::io::stdin().is_terminal() {
            return;
        }
        let candidates = [
            asset("delta-x86_64-unknown-linux-gnu.tar.gz"),
            asset("delta-x86_64-unknown-linux-musl.tar.gz"),
        ];
        let refs: Vec<&Asset> = candidates.iter().collect();
        let err = pick_ambiguous("delta", &refs, false).expect_err("piped stdin must refuse");
        let message = err.to_string();

        assert!(
            message.contains("bpick not set") && message.contains("set `bpick`"),
            "unexpected error: {message}"
        );
    }

    #[test]
    fn pick_from_list_reprompts_until_a_listed_number() {
        let candidates = [asset("a.deb"), asset("b.deb")];
        let refs: Vec<&Asset> = candidates.iter().collect();
        let mut answers = ["x", "7", "2"].into_iter();
        let mut asked: Vec<String> = Vec::new();

        let picked = pick_from_list("dbx", &refs, "headline", "\n  1) a.deb", |question| {
            asked.push(question.to_string());
            Ok(answers.next().expect("each prompt asks once").to_string())
        })
        .expect("a listed number should be accepted");

        assert_eq!(picked.name, "b.deb");
        assert_eq!(asked.len(), 3);
        assert!(asked[0].contains("a.deb"), "first ask lists candidates");
        assert!(
            !asked[1].contains("a.deb"),
            "retries must not repeat the list: {}",
            asked[1]
        );
    }

    #[test]
    fn pick_from_list_aborts_on_an_empty_line() {
        let candidates = [asset("a.deb"), asset("b.deb")];
        let refs: Vec<&Asset> = candidates.iter().collect();

        let err = pick_from_list("dbx", &refs, "headline", "", |_| Ok(String::new()))
            .expect_err("an empty line must abort");

        assert!(
            err.to_string().contains("nothing installed"),
            "unexpected error: {err}"
        );
    }
}
