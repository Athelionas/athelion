//! The last lines of the daemon's log, kept in memory for the web UI.
//!
//! The journal stays the log of record. What is kept here is lost when
//! the daemon stops, and is bounded in lines and in the length of a line.

use std::collections::VecDeque;
use std::fmt::Write;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

/// How many lines are kept, and how long one can be.
pub const MAX_LINES: usize = 500;
const MAX_LINE: usize = 600;

static LINES: Mutex<VecDeque<Line>> = Mutex::new(VecDeque::new());

/// One line of the log.
#[derive(Debug, Clone, Serialize)]
pub struct Line {
    /// When it was written, in seconds since 1970.
    pub at: u64,
    /// `error`, `warning` or `info`.
    pub level: &'static str,
    /// The message, then what was noted with it as `name=value`.
    pub text: String,
}

/// The lines kept, oldest first.
pub fn lines() -> Vec<Line> {
    LINES.lock().map(|lines| lines.iter().cloned().collect()).unwrap_or_default()
}

/// Keeps what is logged at the level of information or above.
pub struct Recorder;

struct Text(String);

impl Visit for Text {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let _ = match field.name() {
            "message" => write!(self.0, "{value:?}"),
            name => write!(self.0, " {name}={value:?}"),
        };
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        let _ = match field.name() {
            "message" => write!(self.0, "{value}"),
            name => write!(self.0, " {name}={value}"),
        };
    }
}

impl<S: Subscriber> Layer<S> for Recorder {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        let level = match *event.metadata().level() {
            Level::ERROR => "error",
            Level::WARN => "warning",
            Level::INFO => "info",
            _ => return,
        };
        let mut text = Text(String::new());
        event.record(&mut text);
        // Nothing that could change how the line is shown; and a bound.
        let text: String = text.0.trim().chars().filter(|c| !c.is_control()).take(MAX_LINE).collect();
        let at = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs());
        if let Ok(mut lines) = LINES.lock() {
            if lines.len() >= MAX_LINES {
                lines.pop_front();
            }
            lines.push_back(Line { at, level, text });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn keeps_the_last_lines_and_bounds_them() {
        let subscriber = tracing_subscriber::registry().with(Recorder);
        tracing::subscriber::with_default(subscriber, || {
            tracing::debug!("not kept");
            tracing::warn!(port = 6881, reason = "mock\nreason", "could not listen");
            for n in 0..MAX_LINES + 10 {
                tracing::info!(n, "{}", "x".repeat(MAX_LINE * 2));
            }
        });
        let kept = lines();
        assert_eq!(kept.len(), MAX_LINES);
        assert!(kept.iter().all(|line| line.text.chars().count() <= MAX_LINE && line.level == "info"), "the warning has made room");
        LINES.lock().unwrap().clear();
        let subscriber = tracing_subscriber::registry().with(Recorder);
        tracing::subscriber::with_default(subscriber, || tracing::warn!(port = 6881, reason = "mock\nreason", "could not listen"));
        let kept = lines();
        assert_eq!((kept[0].level, kept[0].text.as_str()), ("warning", "could not listen port=6881 reason=mockreason"));
    }
}
