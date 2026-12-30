//! What the command, the library under it and its cartridges log, for a
//! person: lines on stderr.
//!
//! The command installs the process's `tracing` subscriber. It shows warnings
//! and errors; `-v` adds info and `-vv` debug; `-q` shows errors only. An
//! installed cartridge that is refused is said by the commands it matters to,
//! from the roster, so the error logged for it is shown from `-v` on. What a
//! reading of the cartridges logs is shown once a command, however often the
//! command reads them. The
//! host starts each cartridge at the level shown here
//! (`capdag::bifaci::cartridge_log`), so a cartridge sends what is shown and
//! no more.
//!
//! A line reads `warning: <who>: <message>`, who being the crate that logged
//! it, and goes to stderr whatever the mode, so stdout stays what the command
//! writes for a program, `--json` records included. What a run's cartridges
//! log reaches the command as the LOG frames of their requests, which the
//! run's view shows the same way, who being the step ([`frame_line`]).
//! While an inline surface or the
//! full screen holds the terminal ([`hold`]), lines are kept, and printed
//! above the surface as it draws, or once the terminal is given back
//! ([`release`]).

use std::collections::BTreeSet;
use std::io::Write;
use std::sync::{Mutex, OnceLock};

use capdag::cartridge_discovery::{DISCOVERY, REFUSED};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::{Context, Filter, Layer, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;

use super::error::{CliError, CliResult};
use super::term::{Style, Term};

/// What is shown, how, and where lines go while the terminal is held.
struct Shown {
    level: LevelFilter,
    style: Style,
    /// How many surfaces hold the terminal: lines are kept while any does.
    holders: usize,
    kept: Vec<String>,
    /// What the command's readings of the cartridges logged, as it was shown.
    discovered: BTreeSet<String>,
}

static SHOWN: Mutex<Shown> = Mutex::new(Shown {
    level: LevelFilter::WARN,
    style: Style::plain(),
    holders: 0,
    kept: Vec::new(),
    discovered: BTreeSet::new(),
});

fn shown() -> std::sync::MutexGuard<'static, Shown> {
    SHOWN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The level a command shows: errors when quiet, warnings, then info and
/// debug for each `-v`.
pub fn level_of(verbosity: i8) -> LevelFilter {
    match verbosity {
        i8::MIN..=-1 => LevelFilter::ERROR,
        0 => LevelFilter::WARN,
        1 => LevelFilter::INFO,
        _ => LevelFilter::DEBUG,
    }
}

/// Show what is logged at the level `term` asks, in its style: the process's
/// subscriber is installed the first time, and each command after sets what
/// it shows. A process that already has another subscriber is refused,
/// saying so: what it logs would not be shown here.
pub fn install(term: &Term) -> CliResult<()> {
    static INSTALLED: OnceLock<Result<(), String>> = OnceLock::new();
    {
        let mut shown = shown();
        shown.level = level_of(term.verbosity);
        shown.style = term.style;
        shown.discovered.clear();
    }
    INSTALLED
        .get_or_init(|| {
            tracing_subscriber::registry()
                .with(Lines.with_filter(ShownLevel))
                .try_init()
                .map_err(|error| error.to_string())
        })
        .clone()
        .map_err(|error| CliError::failed("the command's log could not be set up").context(error).ours())?;
    // The level shown is read when each event is: what was decided of a
    // callsite under the level before is decided again.
    tracing::callsite::rebuild_interest_cache();
    Ok(())
}

/// A surface takes the terminal: lines are kept until it draws, or gives the
/// terminal back.
pub fn hold() {
    shown().holders += 1;
}

/// The lines kept while the terminal is held, taken: what a surface prints
/// above itself as it draws.
pub fn take_kept() -> Vec<String> {
    std::mem::take(&mut shown().kept)
}

/// A surface gives the terminal back: once none holds it, what was kept is
/// printed, and lines go to stderr as they come again.
pub fn release() {
    let mut shown = shown();
    shown.holders = shown.holders.saturating_sub(1);
    if shown.holders == 0 {
        let kept = std::mem::take(&mut shown.kept);
        let mut err = std::io::stderr().lock();
        for line in kept {
            let _ = err.write_all(line.as_bytes());
        }
        let _ = err.flush();
    }
}

/// Whether an event is shown at `level`.
fn is_shown(meta: &Metadata<'_>, level: LevelFilter) -> bool {
    let needs = if meta.target() == REFUSED { Level::INFO } else { *meta.level() };
    needs <= level
}

/// The filter: the level shown, read as each event comes.
struct ShownLevel;

impl<S> Filter<S> for ShownLevel {
    fn enabled(&self, meta: &Metadata<'_>, _: &Context<'_, S>) -> bool {
        is_shown(meta, shown().level)
    }

    fn callsite_enabled(&self, _: &'static Metadata<'static>) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::sometimes()
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(shown().level)
    }
}

/// The layer that makes a line of each event shown.
struct Lines;

impl<S: Subscriber> Layer<S> for Lines {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let meta = event.metadata();
        let who = fields
            .log_target
            .take()
            .unwrap_or_else(|| meta.target().to_string())
            .split("::")
            .next()
            .unwrap_or_default()
            .to_string();
        let mut shown = shown();
        let text = line(*meta.level(), &who, &fields.text(), &shown.style);
        if meta.target().starts_with(DISCOVERY) && !shown.discovered.insert(text.clone()) {
            return;
        }
        if shown.holders > 0 {
            shown.kept.push(text);
        } else {
            let mut err = std::io::stderr().lock();
            let _ = err.write_all(text.as_bytes());
            let _ = err.flush();
        }
    }
}

/// `warning: <who>: <message>`, a message of several lines continued
/// indented under it, ending with a newline.
pub fn line(level: Level, who: &str, message: &str, style: &Style) -> String {
    let label = match level {
        Level::ERROR => style.error("error:"),
        Level::WARN => style.warning("warning:"),
        Level::INFO => style.dim("info:"),
        Level::DEBUG => style.dim("debug:"),
        Level::TRACE => style.dim("trace:"),
    };
    labelled(&label, who, message)
}

/// The line of a LOG frame a run's step sent, by the level word it carries:
/// `warning: <step>: <message>`, the same shape as the command's own.
pub fn frame_line(level: &str, who: &str, message: &str, style: &Style) -> String {
    let label = match level {
        "error" => style.error("error:"),
        "warn" | "warning" => style.warning("warning:"),
        other => style.dim(&format!("{other}:")),
    };
    labelled(&label, who, message)
}

fn labelled(label: &str, who: &str, message: &str) -> String {
    let mut lines = message.lines();
    let mut out = format!("{label} {who}: {}\n", lines.next().unwrap_or_default());
    for more in lines {
        out.push_str("  ");
        out.push_str(more);
        out.push('\n');
    }
    out
}

/// An event's message, then its other fields as ` key=value`. An event that
/// came from the `log` crate names its own target in `log.target`; its other
/// `log.` fields are where it was logged and are left out.
#[derive(Default)]
struct Fields {
    message: String,
    rest: String,
    log_target: Option<String>,
}

impl Fields {
    fn text(&self) -> String {
        format!("{}{}", self.message, self.rest)
    }
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "message" => self.message.push_str(value),
            "log.target" => self.log_target = Some(value.to_string()),
            name if name.starts_with("log.") => {}
            name => self.rest.push_str(&format!(" {name}={value}")),
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "message" => self.message.push_str(&format!("{value:?}")),
            "log.target" => self.log_target = Some(format!("{value:?}")),
            name if name.starts_with("log.") => {}
            name => self.rest.push_str(&format!(" {name}={value:?}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST8074: the level shown is errors when quiet, warnings by default,
    // info at -v and debug at -vv and beyond.
    #[test]
    fn test8074_level_of_verbosity() {
        assert_eq!(level_of(-1), LevelFilter::ERROR);
        assert_eq!(level_of(0), LevelFilter::WARN);
        assert_eq!(level_of(1), LevelFilter::INFO);
        assert_eq!(level_of(2), LevelFilter::DEBUG);
    }

    // TEST8075: a line names its level and who said it, and a message of
    // several lines goes on indented under it; a run's LOG frame is shown in
    // the same shape by the level word it carries.
    #[test]
    fn test8075_line_shape() {
        let style = Style::plain();
        assert_eq!(
            line(Level::WARN, "capdag", "the fabric is read from its cache", &style),
            "warning: capdag: the fabric is read from its cache\n"
        );
        assert_eq!(
            line(Level::ERROR, "capdag", "the run could not be recorded\nthe disk is full", &style),
            "error: capdag: the run could not be recorded\n  the disk is full\n"
        );
        assert_eq!(
            frame_line("warn", "shout", "the shout is loud", &style),
            "warning: shout: the shout is loud\n"
        );
        assert_eq!(frame_line("error", "shout", "a line", &style), "error: shout: a line\n");
        assert_eq!(frame_line("status", "fetch", "model.gguf", &style), "status: fetch: model.gguf\n");
    }
}
