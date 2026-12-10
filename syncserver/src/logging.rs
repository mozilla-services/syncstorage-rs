#[cfg(target_os = "linux")]
use std::fs;

use std::{
    io::{self, IsTerminal},
    sync::{Mutex, Once, OnceLock, PoisonError, mpsc},
    thread,
    time::{Duration, Instant},
};

#[cfg(target_os = "linux")]
use std::os::linux::fs::MetadataExt;

use crate::error::ApiResult;

use tracing_appender::non_blocking::{ErrorCounter, NonBlocking, NonBlockingBuilder, WorkerGuard};
use tracing_log::AsLog;
use tracing_subscriber::{
    EnvFilter, Layer, Registry, filter::LevelFilter, fmt::MakeWriter, layer::Layered, prelude::*,
    registry::LookupSpan,
};

#[cfg(test)]
pub(crate) mod capture;
mod mozlog;
#[cfg(any(feature = "last_seen", test))]
mod rows;

use mozlog::{HumanFields, MozLogFormatter};
#[cfg(test)]
pub(crate) use rows::row_layer;
#[cfg(any(feature = "last_seen", test))]
pub use rows::row_write_failures;

/// The target of last-seen upload failures and shutdown drops, which the dedicated row-log
/// thread writes.
pub const ROW_LOG_TARGET: &str = "syncserver::tokenserver::last_seen::rows";

/// Keeps the tracing writer thread running until `reset_logging` drops it.
static TRACING_GUARD: Mutex<Option<WorkerGuard>> = Mutex::new(None);

/// How long `reset_logging` waits for log cleanup when the caller gives no deadline.
const RESET_BUDGET: Duration = Duration::from_secs(2);

/// Lines the tracing writer dropped because its queue was full.
static DROPPED_LINES: OnceLock<ErrorCounter> = OnceLock::new();

type OutputLayer = Box<dyn Layer<Layered<EnvFilter, Registry>> + Send + Sync>;

#[cfg(target_os = "linux")]
fn connected_to_journal() -> bool {
    fs::metadata("/dev/stderr")
        .map(|meta| format!("{}:{}", meta.st_dev(), meta.st_ino()))
        .ok()
        .and_then(|stderr| std::env::var_os("JOURNAL_STREAM").map(|s| s == stderr.as_str()))
        .unwrap_or(false)
}

pub(crate) fn hostname() -> String {
    hostname::get()
        .expect("Couldn't get hostname")
        .into_string()
        .expect("Couldn't get hostname")
}

/// The `RUST_LOG` filter: errors only when unset or empty, as slog_envlogger did.
fn env_filter() -> EnvFilter {
    let rust_log = std::env::var("RUST_LOG").unwrap_or_default();
    EnvFilter::builder()
        .with_default_directive(LevelFilter::ERROR.into())
        .parse_lossy(directives(&rust_log))
}

/// The directives of a `RUST_LOG` value. slog_envlogger allowed a `/regex` message filter after
/// them, which tracing would read as part of a target and then match nothing, so it is dropped.
/// Like slog_envlogger, a value with more than one `/` is ignored.
fn directives(rust_log: &str) -> &str {
    let mut parts = rust_log.split('/');
    let directives = parts.next().unwrap_or_default();
    match (parts.next(), parts.next()) {
        (_, Some(_)) => "",
        _ => directives,
    }
}

/// A writer thread with a bounded queue that drops lines when full, so a stalled output never
/// blocks the caller.
fn non_blocking(out: impl io::Write + Send + 'static) -> (NonBlocking, WorkerGuard) {
    NonBlockingBuilder::default()
        .lossy(true)
        .thread_name("log-writer")
        .finish(out)
}

fn json_layer<S, W>(hostname: String, writer: W) -> impl Layer<S> + Send + Sync
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    tracing_subscriber::fmt::layer()
        .event_format(MozLogFormatter::new(hostname))
        .with_writer(writer)
}

fn human_layer<S, W>(writer: W, ansi: bool) -> impl Layer<S> + Send + Sync
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    tracing_subscriber::fmt::layer()
        .fmt_fields(HumanFields)
        .with_target(false)
        .with_ansi(ansi)
        .with_writer(writer)
}

/// A non-blocking writer's guard and its count of dropped lines.
type Writer = (WorkerGuard, ErrorCounter);

/// journald when stderr is connected to it, otherwise human-readable lines on stderr.
fn journal_or_stderr() -> (OutputLayer, Option<Writer>) {
    #[cfg(target_os = "linux")]
    if connected_to_journal()
        && let Ok(layer) = tracing_journald::layer()
    {
        return (layer.with_field_prefix(None).boxed(), None);
    }
    let (writer, guard) = non_blocking(io::stderr());
    let dropped = writer.error_counter();
    let layer = human_layer(writer, io::stderr().is_terminal()).boxed();
    (layer, Some((guard, dropped)))
}

/// Returns how many lines the tracing writer has dropped since it started.
pub fn dropped_lines() -> u64 {
    DROPPED_LINES
        .get()
        .map_or(0, |dropped| dropped.dropped_lines() as u64)
}

/// Installs the global tracing subscriber: MozLog JSON on stdout, or human-readable lines on
/// stderr (or journald), filtered by `RUST_LOG`. Only the first call does anything (tests call
/// `init_logging` repeatedly).
fn init_tracing(json: bool) {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let hostname = json.then(hostname);
        let (output, writer) = match &hostname {
            Some(hostname) => {
                let (writer, guard) = non_blocking(io::stdout());
                let dropped = writer.error_counter();
                (
                    json_layer(hostname.clone(), writer).boxed(),
                    Some((guard, dropped)),
                )
            }
            None => journal_or_stderr(),
        };
        // Only journald has no writer thread.
        #[cfg(any(feature = "last_seen", test))]
        let output = rows::with_row_layer(output, hostname, writer.is_none());
        let filter = env_filter();
        let max_level = filter.max_level_hint().unwrap_or(LevelFilter::TRACE);
        let subscriber = tracing_subscriber::registry().with(filter).with(output);
        if tracing::subscriber::set_global_default(subscriber).is_ok() {
            if let Some((guard, dropped)) = writer {
                *TRACING_GUARD.lock().unwrap_or_else(PoisonError::into_inner) = Some(guard);
                let _ = DROPPED_LINES.set(dropped);
            }
            // `log` crate records, mostly from dependencies, go to the same subscriber.
            if let Err(e) = tracing_log::LogTracer::init_with_filter(max_level.as_log()) {
                tracing::warn!(error = %e, "log crate records won't be logged");
            }
        }
    });
}

pub fn init_logging(json: bool) -> ApiResult<()> {
    init_tracing(json);
    Ok(())
}

/// Stops the tracing writer. Dropping its guard flushes the queue for up to about a second; that
/// runs on a separate thread and the caller waits only until `limit` (or `RESET_BUDGET`), so
/// stalled log output cannot block shutdown. Later events are dropped without blocking: the
/// writer is lossy.
pub fn reset_logging(limit: Option<Instant>) {
    let dropped = dropped_lines();
    if dropped > 0 {
        tracing::error!(dropped, "Log output was full; lines were dropped");
    }
    let Some(guard) = TRACING_GUARD
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
    else {
        return;
    };
    let limit = limit.unwrap_or_else(|| Instant::now() + RESET_BUDGET);
    // If its queue is still full, tracing-appender prints a notice to stdout while dropping.
    drop_until(guard, limit, |cleanup| {
        thread::Builder::new()
            .name("log-reset".to_owned())
            .spawn(cleanup)
            .map(drop)
    });
}

/// Drops `old` on a separate thread, waiting at most until `limit`. Transfer it only after
/// `spawn` succeeds: on failure, Rust drops the closure on the calling thread. If spawning fails,
/// keep it alive until process exit to avoid blocking cleanup.
fn drop_until<T: Send + 'static>(
    old: T,
    limit: Instant,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> io::Result<()>,
) {
    let (hand_over, take) = mpsc::channel::<T>();
    let (dropped, wait) = mpsc::channel();
    let started = spawn(Box::new(move || {
        drop(take.recv());
        let _ = dropped.send(());
    }));
    match started {
        Ok(()) => {
            let _ = hand_over.send(old);
            let _ = wait.recv_timeout(limit.saturating_duration_since(Instant::now()));
        }
        Err(_) => std::mem::forget(old),
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, time::Duration};

    use super::*;
    use capture::Capture;

    /// Stalls its first write until released, like a stuck log output.
    struct StalledWriter {
        entered: mpsc::Sender<()>,
        release: Option<mpsc::Receiver<()>>,
    }

    impl io::Write for StalledWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if let Some(release) = self.release.take() {
                let _ = self.entered.send(());
                let _ = release.recv();
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A tracing writer with a 4-line queue whose thread is stalled for 2 s, so dropping its
    /// guard blocks for about a second (tracing-appender's own shutdown timeouts).
    fn stalled_writer() -> (NonBlocking, WorkerGuard) {
        use std::io::Write;

        let (entered, stalled) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let (mut writer, guard) = NonBlockingBuilder::default()
            .lossy(true)
            .buffered_lines_limit(4)
            .finish(StalledWriter {
                entered,
                release: Some(wait),
            });
        writer.write_all(b"stall the output\n").unwrap();
        stalled.recv_timeout(Duration::from_secs(5)).unwrap();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(2));
            drop(release);
        });
        (writer, guard)
    }

    #[test]
    fn test_drop_until_ends_by_the_limit() {
        use std::io::Write;

        let (mut writer, guard) = stalled_writer();
        let limit = Instant::now() + Duration::from_millis(100);
        drop_until(guard, limit, |cleanup| {
            thread::Builder::new().spawn(cleanup).map(drop)
        });
        let late = Instant::now().saturating_duration_since(limit);
        assert!(
            late < Duration::from_millis(250),
            "ended {late:?} after the limit"
        );
        // More lines than the queue holds: the extra ones are dropped and counted.
        let began = Instant::now();
        for _ in 0..100 {
            writer.write_all(b"after reset\n").unwrap();
        }
        assert!(
            began.elapsed() < Duration::from_millis(500),
            "writes do not block"
        );
        assert!(writer.error_counter().dropped_lines() > 90);
    }

    #[test]
    fn test_drop_until_keeps_the_guard_if_no_thread_starts() {
        let (_writer, guard) = stalled_writer();
        let limit = Instant::now() + Duration::from_millis(100);
        drop_until(guard, limit, |_cleanup| {
            Err(io::Error::from(io::ErrorKind::WouldBlock))
        });
        let late = Instant::now().saturating_duration_since(limit);
        assert!(
            late < Duration::from_millis(250),
            "ended {late:?} after the limit"
        );
    }

    const HOST: &str = "test-host";

    fn json_subscriber(directives: &str, capture: &Capture) -> impl tracing::Subscriber {
        tracing_subscriber::registry()
            .with(EnvFilter::new(directives))
            .with(json_layer(HOST.to_owned(), capture.clone()))
    }

    /// The fixed part of every line before `Severity`.
    fn prefix() -> String {
        format!(
            r#"{{"Logger":"syncserver-{}","Type":"syncserver:log","Hostname":"{HOST}","Pid":{}"#,
            env!("CARGO_PKG_VERSION"),
            std::process::id()
        )
    }

    #[test]
    fn test_mozlog_golden_lines() {
        let capture = Capture::default();
        tracing::subscriber::with_default(json_subscriber("trace", &capture), || {
            tracing::info!("native {}", "event");
            tracing::warn!(
                uid = "abc",
                attempt = 2_u64,
                ok = true,
                error = %"timed out",
                "with fields"
            );
            // The shape of a last-seen row log.
            tracing::error!(
                uid = "abc",
                client_id = "client",
                last_seen = "2026-10-30T00:00:00+00:00",
                reason = "rejected",
                "Last-seen upload failed; dropping observation"
            );
        });

        let prefix = prefix();
        assert_eq!(
            capture.normalized(),
            [
                format!(
                    r#"{prefix},"Severity":6,"Timestamp":0,"Fields":{{"msg":"native event"}}}}"#
                ),
                format!(
                    r#"{prefix},"Severity":4,"Timestamp":0,"Fields":{{"msg":"with fields","uid":"abc","attempt":2,"ok":true,"error":"timed out"}}}}"#
                ),
                format!(
                    r#"{prefix},"Severity":3,"Timestamp":0,"Fields":{{"msg":"Last-seen upload failed; dropping observation","uid":"abc","client_id":"client","last_seen":"2026-10-30T00:00:00+00:00","reason":"rejected"}}}}"#
                ),
            ]
        );
        for line in capture.json() {
            assert!(line.get("EnvVersion").is_none());
        }
    }

    #[test]
    fn test_mozlog_severity() {
        let capture = Capture::default();
        tracing::subscriber::with_default(json_subscriber("trace", &capture), || {
            tracing::error!("e");
            tracing::warn!("w");
            tracing::info!("i");
            tracing::debug!("d");
            tracing::trace!("t");
        });
        let severities: Vec<_> = capture
            .json()
            .iter()
            .map(|line| line["Severity"].as_u64().unwrap())
            .collect();
        assert_eq!(severities, [3, 4, 6, 7, 7]);
    }

    #[test]
    fn test_mozlog_field_named_msg_keeps_the_message() {
        let capture = Capture::default();
        tracing::subscriber::with_default(json_subscriber("info", &capture), || {
            tracing::info!(msg = "a field", "the message");
        });
        let line = &capture.lines()[0];
        assert!(
            line.ends_with(r#""Fields":{"msg":"the message","msg_field":"a field"}}"#),
            "{line}"
        );
    }

    #[test]
    fn test_directives_drop_the_regex_filter() {
        assert_eq!(directives(""), "");
        assert_eq!(directives("info"), "info");
        assert_eq!(directives("warn,syncserver=debug"), "warn,syncserver=debug");
        assert_eq!(directives("info/foo.*bar"), "info");
        assert_eq!(directives("/foo"), "");
        assert_eq!(directives("info/a/b"), "", "too many '/'s");
    }

    #[test]
    fn test_env_filter_defaults_to_errors() {
        let hint = |value: Option<&str>| {
            temp_env::with_var("RUST_LOG", value, || env_filter().max_level_hint())
        };
        assert_eq!(hint(None), Some(LevelFilter::ERROR));
        assert_eq!(hint(Some("")), Some(LevelFilter::ERROR));
        assert_eq!(hint(Some("info")), Some(LevelFilter::INFO));
        assert_eq!(hint(Some("info/regex")), Some(LevelFilter::INFO));
        assert_eq!(hint(Some("info/a/b")), Some(LevelFilter::ERROR));
        assert_eq!(
            hint(Some("warn,syncserver::tokenserver=debug")),
            Some(LevelFilter::DEBUG)
        );
    }

    #[test]
    fn test_env_filter_with_regex_filter_still_logs() {
        let capture = Capture::default();
        let filter = temp_env::with_var("RUST_LOG", Some("info/regex"), env_filter);
        let subscriber = tracing_subscriber::registry()
            .with(filter)
            .with(json_layer(HOST.to_owned(), capture.clone()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("kept");
            tracing::debug!("filtered");
        });
        assert_eq!(capture.lines().len(), 1);
    }

    #[test]
    fn test_human_fields() {
        let capture = Capture::default();
        let subscriber = tracing_subscriber::registry()
            .with(EnvFilter::new("info"))
            .with(human_layer(capture.clone(), false));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(uid = "abc", attempt = 2_u64, "native event");
        });
        let lines = capture.lines();
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].ends_with(" INFO native event uid=abc attempt=2"),
            "{}",
            lines[0]
        );
    }

    #[test]
    fn test_log_records_reach_mozlog_without_metadata_fields() {
        use tracing_log::log::{self, Log};

        let capture = Capture::default();
        tracing::subscriber::with_default(json_subscriber("info", &capture), || {
            tracing_log::LogTracer::new().log(
                &log::Record::builder()
                    .args(format_args!("from {}", "log"))
                    .level(log::Level::Warn)
                    .target("some_crate::module")
                    .module_path_static(Some("some_crate::module"))
                    .file_static(Some("module.rs"))
                    .line(Some(7))
                    .build(),
            );
        });
        let lines = capture.json();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["Severity"], 4);
        assert_eq!(lines[0]["Fields"], serde_json::json!({"msg": "from log"}));
    }

    #[test]
    fn test_native_log_named_fields_are_kept() {
        let capture = Capture::default();
        tracing::subscriber::with_default(json_subscriber("info", &capture), || {
            tracing::info!(log.offset = 5, log.target = "x", "rotated");
        });
        let lines = capture.json();
        assert_eq!(
            lines[0]["Fields"],
            serde_json::json!({"msg": "rotated", "log.offset": 5, "log.target": "x"})
        );
    }
}
