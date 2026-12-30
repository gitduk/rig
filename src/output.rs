//! Process-wide output mode. Streaming (the default) prints step lines and
//! lets child processes write straight to the terminal; batch mode — several
//! parallel workers on a TTY — suppresses both so the summary stays readable,
//! and shows a single live counter line instead.

use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

static STREAMING: AtomicBool = AtomicBool::new(true);
static PROMPTING: AtomicUsize = AtomicUsize::new(0);

/// Holds the batch-mode live counter paused until dropped.
pub struct PromptGuard(());

impl Drop for PromptGuard {
    fn drop(&mut self) {
        PROMPTING.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Clears the batch counter line and suppresses redraws until the returned
/// guard drops (supports nesting with `prompt()`).
pub fn pause_counter() -> PromptGuard {
    PROMPTING.fetch_add(1, Ordering::Relaxed);
    if !streaming() {
        eprint!("{}", clear_seq());
        let _ = std::io::stderr().flush();
    }
    PromptGuard(())
}

pub fn set_streaming(on: bool) {
    STREAMING.store(on, Ordering::Relaxed);
}

pub fn streaming() -> bool {
    STREAMING.load(Ordering::Relaxed)
}

/// Batch mode only: redraws the live `done/total` line in place.
pub fn counter(done: usize, total: usize) {
    if !streaming() && PROMPTING.load(Ordering::Relaxed) == 0 {
        eprint!("{}rig: {done}/{total} done", clear_seq());
        let _ = std::io::stderr().flush();
    }
}

/// Asks on stderr, beside the counter; the counter holds still until answered
/// so a redraw can't erase the question.
pub fn prompt(question: &str) -> std::io::Result<String> {
    let _guard = pause_counter();
    eprint!("{question}");
    let mut line = String::new();
    let read = std::io::stderr()
        .flush()
        .and_then(|()| std::io::stdin().read_line(&mut line));
    read.map(|_| line)
}

/// Batch mode only: erases the live counter line before other output.
pub fn clear_line() {
    eprint!("{}", clear_seq());
}

/// The erase sequence, empty while streaming; `warning!` inlines it so the
/// erase and the message land in one write.
pub fn clear_seq() -> &'static str {
    if streaming() { "" } else { "\r\x1b[K" }
}

/// A step line (`foo: updating …`), printed only while streaming.
macro_rules! progress {
    ($($arg:tt)*) => {
        if $crate::output::streaming() {
            eprintln!($($arg)*);
        }
    };
}

/// Always printed; clears the batch counter first so the two don't merge.
macro_rules! warning {
    ($($arg:tt)*) => {
        eprintln!("{}{}", $crate::output::clear_seq(), format_args!($($arg)*))
    };
}

pub(crate) use {progress, warning};
