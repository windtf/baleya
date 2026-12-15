//! Baleya's own log, kept on this computer: `<data>/logs/`, one file a day,
//! the last seven kept. Nothing is sent anywhere.
//!
//! The app and the CLI both call [`start`] first thing. Lines are written
//! straight to the file, not through a background thread, so the last lines
//! before a crash are never lost. [`on_panic`] adds the crash itself: what
//! failed, where, and a backtrace, plus a note that the next launch finds
//! with [`take_crash`].

use crate::paths::Dirs;
use anyhow::{Context, Result};
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{EnvFilter, Layer as _};

/// Days of logs kept.
const KEEP_DAYS: usize = 7;
/// Written when the main thread panics; read and removed by the next launch.
fn crash_note(dirs: &Dirs, name: &str) -> std::path::PathBuf {
    dirs.logs().join(format!("{name}-last-crash.txt"))
}

/// What is logged unless `RUST_LOG` says otherwise: what Baleya itself does,
/// and only warnings from the libraries it uses.
const DEFAULT_FILTER: &str = "warn,baleya=info,baleya_core=info,baleya_cli=info";

/// Starts logging to `<data>/logs/<name>.<date>.log`. With `echo`, warnings
/// also go to the terminal (the CLI, and debug builds of the app).
/// `RUST_LOG`, when set, chooses what both get.
pub fn start(dirs: &Dirs, name: &str, echo: bool) -> Result<()> {
    let filter =
        |default: &str| EnvFilter::try_from_default_env().unwrap_or_else(|_| default.into());
    let file = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix(name)
        .filename_suffix("log")
        .max_log_files(KEEP_DAYS)
        .build(dirs.logs())
        .with_context(|| format!("could not open the log in {}", dirs.logs().display()))?;
    let to_file = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_writer(file)
        .with_filter(filter(DEFAULT_FILTER));
    let to_terminal = echo.then(|| {
        tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .with_filter(filter("warn"))
    });
    tracing_subscriber::registry()
        .with(to_file)
        .with(to_terminal)
        .try_init()
        .context("logging was already started")?;
    tracing::info!(
        "{name} {} started on {} ({})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    Ok(())
}

/// Logs every panic: what failed, where, on which thread, and a backtrace.
/// A panic on the main thread ends Baleya, so it also leaves a note for the
/// next launch and calls `show` with a short message for the user.
/// Background tasks that panic are only logged: Baleya carries on.
pub fn on_panic(dirs: &Dirs, name: &str, show: impl Fn(&str) + Send + Sync + 'static) {
    let note = crash_note(dirs, name);
    let logs = dirs.logs();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let thread = thread.name().unwrap_or("unnamed").to_string();
        let what = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown".into());
        let at = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let backtrace = std::backtrace::Backtrace::force_capture();
        tracing::error!("panic on thread {thread} at {at}: {what}\n{backtrace}");
        if thread == "main" {
            let _ = std::fs::write(&note, format!("{what} ({at})"));
            show(&format!(
                "Baleya hit an error it could not recover from and has to close.\n\n\
                 {what}\n\nThe details are in the log, in {}",
                logs.display()
            ));
        }
        previous(info);
    }));
}

/// What made program `name` close last time, if it crashed. Reading it
/// removes the note, so it is reported once.
pub fn take_crash(dirs: &Dirs, name: &str) -> Option<String> {
    let note = crash_note(dirs, name);
    let what = std::fs::read_to_string(&note).ok()?;
    let _ = std::fs::remove_file(&note);
    Some(what)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_crash_on_the_main_thread_is_shown_and_reported_next_time() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let home = tempfile::tempdir().unwrap();
        let dirs = Dirs::new(home.path());
        dirs.create_all().unwrap();
        assert_eq!(take_crash(&dirs, "test"), None);

        let shown = Arc::new(AtomicBool::new(false));
        let seen = shown.clone();
        on_panic(&dirs, "test", move |message| {
            assert!(message.contains("boom"));
            seen.store(true, Ordering::SeqCst);
        });
        // A background thread's panic is only logged.
        let background = std::thread::Builder::new()
            .name("worker".into())
            .spawn(|| panic!("quiet"))
            .unwrap();
        assert!(background.join().is_err());
        assert!(!shown.load(Ordering::SeqCst));
        assert_eq!(take_crash(&dirs, "test"), None);
        // The main thread's panic is shown, and noted for next time.
        let main = std::thread::Builder::new()
            .name("main".into())
            .spawn(|| panic!("boom"))
            .unwrap();
        assert!(main.join().is_err());
        let _ = std::panic::take_hook();
        assert!(shown.load(Ordering::SeqCst));
        let note = take_crash(&dirs, "test").unwrap();
        assert!(note.starts_with("boom ("), "{note}");
        assert_eq!(take_crash(&dirs, "test"), None);
    }
}
