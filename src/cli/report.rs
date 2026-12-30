//! Terminal result, progress, tally, and error rendering for CLI commands.

use std::collections::{BTreeMap, HashSet};
use std::io::IsTerminal;
use std::time::{Duration, Instant};

use crate::output;
use crate::sources;
use crate::update;
use crate::version::display_version;

fn color_enabled(stream: &impl IsTerminal) -> bool {
    stream.is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

/// Replaces anyhow's `{:?}` "Caused by:" chain — every `bail!` here is
/// already a self-contained sentence, so print it as plain paragraphs.
/// Color lives only here, never in the message text itself (which also
/// flows through `.to_string()` in tests and could end up in a log file).
pub(super) fn print_error(prefix: Option<&str>, err: &anyhow::Error) {
    let color = color_enabled(&std::io::stderr());
    let (bold_red, bold_green, dim, reset) = if color {
        ("\x1b[1;31m", "\x1b[1;32m", "\x1b[2m", "\x1b[0m")
    } else {
        ("", "", "", "")
    };

    let mut chain = err.chain();
    let head = chain.next().expect("anyhow::Error always has a message");
    match prefix {
        Some(p) => eprintln!("{bold_red}{p}:{reset} {head}"),
        None => eprintln!("{bold_red}error:{reset} {head}"),
    }
    for cause in chain {
        for line in cause.to_string().lines() {
            // `- `/`+ `/`| ` come from config.rs::render_bpick_diff — old
            // value, suggested value, reproduced context; else stays dim.
            if let Some(rest) = line.strip_prefix("- ") {
                eprintln!("{bold_red}  - {rest}{reset}");
            } else if let Some(rest) = line.strip_prefix("+ ") {
                eprintln!("{bold_green}  + {rest}{reset}");
            } else if let Some(rest) = line.strip_prefix("| ") {
                eprintln!("    {rest}");
            } else {
                eprintln!("{dim}  {line}{reset}");
            }
        }
    }
}

/// Whether an ok outcome earns its own line rather than just a tally count.
fn shows_line(outcome: &update::Outcome, fold_up_to_date: bool) -> bool {
    match outcome {
        update::Outcome::NotInstalled => false,
        update::Outcome::UpToDate { .. }
        | update::Outcome::Unknown
        | update::Outcome::SkippedCurl => !fold_up_to_date,
        _ => true,
    }
}

/// Column width that aligns every `tool:` label of one run.
pub(super) fn label_width(keys: impl IntoIterator<Item = impl AsRef<str>>) -> usize {
    keys.into_iter()
        .map(|k| k.as_ref().len() + 1)
        .max()
        .unwrap_or(0)
}

/// One `tool: result` line, shared by install and update; `changed`
/// (something was actually installed) is highlighted.
pub(super) fn print_result_line(tool: &str, text: &str, changed: bool, width: usize) {
    let (green, reset) = if changed && color_enabled(&std::io::stdout()) {
        ("\x1b[32m", "\x1b[0m")
    } else {
        ("", "")
    };
    let label = format!("{tool}:");
    println!("{label:<width$} {green}{text}{reset}");
}

fn print_outcome_line(tool: &str, outcome: &update::Outcome, width: usize) {
    let changed = matches!(
        outcome,
        update::Outcome::Updated { .. } | update::Outcome::Outdated { .. }
    );
    print_result_line(tool, &describe_outcome(outcome), changed, width);
}

/// Tracks which results already printed live so the closing summary skips
/// them, and keeps `fold`/`width` identical across both phases.
pub(super) struct RunReporter {
    fold: bool,
    width: usize,
    started: Instant,
    live: HashSet<String>,
}

impl RunReporter {
    pub(super) fn new(fold: bool, width: usize) -> Self {
        Self {
            fold,
            width,
            started: Instant::now(),
            live: HashSet::new(),
        }
    }

    pub(super) fn on_report(&mut self, report: &update::Report) {
        if print_live_report(report, self.fold, self.width) {
            self.live.insert(report.tool.clone());
        }
    }

    pub(super) fn finish(self, reports: &[update::Report]) -> bool {
        print_reports(
            reports,
            self.fold,
            &self.live,
            self.width,
            self.started.elapsed(),
        )
    }
}

/// Batch mode shows only a counter while tools run; this prints each result
/// above it as it lands, like `rig install`. Returns whether a line printed.
fn print_live_report(report: &update::Report, fold_up_to_date: bool, width: usize) -> bool {
    if output::streaming() {
        return false;
    }
    match &report.outcome {
        Ok(outcome) if shows_line(outcome, fold_up_to_date) => {
            output::clear_line();
            print_outcome_line(&report.tool, outcome, width);
            true
        }
        Ok(_) => false,
        Err(_) => {
            let (red, reset) = if color_enabled(&std::io::stderr()) {
                ("\x1b[1;31m", "\x1b[0m")
            } else {
                ("", "")
            };
            output::clear_line();
            let label = format!("{}:", report.tool);
            eprintln!("{red}{label:<width$}{reset} failed, details below");
            false
        }
    }
}

/// Shared by `cmd_update` and `cmd_sync --force`. Failures go last, nearest
/// the prompt; `fold_up_to_date` reduces those lines to the tally, and tools
/// in `live` already printed theirs. Returns whether any report failed.
fn print_reports(
    reports: &[update::Report],
    fold_up_to_date: bool,
    live: &HashSet<String>,
    width: usize,
    elapsed: Duration,
) -> bool {
    // `update_all` returns completion order, i.e. network-latency order —
    // sorted so two runs of the same command produce comparable output.
    let mut reports: Vec<&update::Report> = reports.iter().collect();
    reports.sort_by(|a, b| a.tool.cmp(&b.tool));

    // A lone report has no tally line to carry the fold, so it always shows.
    let fold = fold_up_to_date && reports.len() > 1;
    for report in &reports {
        if let Ok(outcome) = &report.outcome
            && shows_line(outcome, fold)
            && !live.contains(report.tool.as_str())
        {
            print_outcome_line(&report.tool, outcome, width);
        }
    }
    let mut has_failed = false;
    for report in &reports {
        if let Err(e) = &report.outcome {
            has_failed = true;
            print_error(Some(&report.tool), e);
        }
    }

    if reports.len() > 1 {
        let (bold, reset) = if color_enabled(&std::io::stdout()) {
            ("\x1b[1m", "\x1b[0m")
        } else {
            ("", "")
        };
        const ORDER: &[&str] = &[
            "updated",
            "outdated",
            "reinstalled",
            "rerun",
            "eval refreshed",
            "no eval",
            "up to date",
            "unknown",
            "skipped (curl)",
            "not installed",
            "failed",
        ];
        let kind = |r: &update::Report| {
            let label = match &r.outcome {
                Ok(update::Outcome::Updated { from, to }) => {
                    sources::Phase::Update { from }.done_verb(to)
                }
                Ok(update::Outcome::Outdated { .. }) => "outdated",
                Ok(update::Outcome::Unknown) => "unknown",
                Ok(update::Outcome::Reran) => "rerun",
                Ok(update::Outcome::EvalRefreshed { .. }) => "eval refreshed",
                Ok(update::Outcome::NoEval) => "no eval",
                Ok(update::Outcome::UpToDate { .. }) => "up to date",
                Ok(update::Outcome::SkippedCurl) => "skipped (curl)",
                Ok(update::Outcome::NotInstalled) => "not installed",
                Err(_) => "failed",
            };
            (ORDER.iter().position(|l| *l == label), label)
        };
        let mut tally: BTreeMap<(Option<usize>, &str), usize> = BTreeMap::new();
        for report in &reports {
            *tally.entry(kind(report)).or_default() += 1;
        }
        let parts: Vec<String> = tally
            .iter()
            .map(|((_, label), n)| format!("{label} {n}"))
            .collect();
        println!(
            "{bold}{}{reset} ({:.1}s)",
            parts.join(" · "),
            elapsed.as_secs_f64()
        );
    }
    has_failed
}

pub(super) fn describe_outcome(outcome: &update::Outcome) -> String {
    match outcome {
        update::Outcome::UpToDate { version } => {
            format!("up to date ({})", display_version(version))
        }
        update::Outcome::Updated { from, to } => sources::Phase::Update { from }.describe_done(to),
        update::Outcome::Outdated { from, to } => format!(
            "outdated {} -> {}",
            display_version(from),
            display_version(to)
        ),
        update::Outcome::Unknown => "no version to check".to_string(),
        update::Outcome::Reran => "rerun".to_string(),
        update::Outcome::EvalRefreshed { cacheable } => {
            let label = match cacheable {
                Some(true) => "cacheable",
                Some(false) => "not cacheable, stays live",
                None => "probe failed, stays live",
            };
            format!("eval refreshed ({label})")
        }
        update::Outcome::NoEval => "no eval configured, nothing to refresh".to_string(),
        update::Outcome::SkippedCurl => {
            "skipped on blanket update (run `rig update <tool>` to rerun)".to_string()
        }
        update::Outcome::NotInstalled => "not installed by rig, skipped".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skipped_curl_shows_line_only_when_unfolded() {
        assert!(shows_line(&update::Outcome::SkippedCurl, false));
        assert!(!shows_line(&update::Outcome::SkippedCurl, true));
        assert!(!shows_line(&update::Outcome::NotInstalled, false));
    }
}
