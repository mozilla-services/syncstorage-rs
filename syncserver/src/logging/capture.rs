//! Captures formatted log output in memory, for tests.

use std::{
    io::{self, Write},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};

use tracing::{Level, Subscriber};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::fmt::MakeWriter;

use super::mozlog::HumanFields;

#[derive(Clone, Default)]
pub struct Capture(Arc<Mutex<Vec<u8>>>);

impl io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Capture {
    type Writer = Capture;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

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

/// The guard of a tracing writer whose output is stalled for 2 s, so dropping it blocks for about
/// a second (tracing-appender's own shutdown timeout).
pub fn stalled_guard() -> WorkerGuard {
    let (entered, stalled) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let (mut writer, guard) = tracing_appender::non_blocking(StalledWriter {
        entered,
        release: Some(wait),
    });
    writer.write_all(b"stall the output\n").unwrap();
    stalled.recv_timeout(Duration::from_secs(5)).unwrap();
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(2));
        drop(release);
    });
    guard
}

/// A stalled writer behind the guard `main` owns, for tests of a shutdown that cannot write.
pub fn stalled_log_guard() -> super::LogGuard {
    super::LogGuard(Some(stalled_guard()))
}

/// A subscriber that writes events at `level` and above as `message key=value` lines.
pub fn line_subscriber<W>(writer: W, level: Level) -> impl Subscriber + Send + Sync
where
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    tracing_subscriber::fmt()
        .fmt_fields(HumanFields)
        .without_time()
        .with_level(false)
        .with_target(false)
        .with_ansi(false)
        .with_max_level(level)
        .with_writer(writer)
        .finish()
}

impl Capture {
    pub fn subscriber(&self, level: Level) -> impl Subscriber + Send + Sync + use<> {
        line_subscriber(self.clone(), level)
    }

    pub fn lines(&self) -> Vec<String> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Lines with the timestamp replaced by 0, after checking it is an integer.
    pub fn normalized(&self) -> Vec<String> {
        self.lines()
            .iter()
            .map(|line| {
                let value: serde_json::Value = serde_json::from_str(line).unwrap();
                let timestamp = value["Timestamp"].as_i64().expect("an i64 Timestamp");
                line.replacen(
                    &format!("\"Timestamp\":{timestamp},"),
                    "\"Timestamp\":0,",
                    1,
                )
            })
            .collect()
    }

    pub fn json(&self) -> Vec<serde_json::Value> {
        self.lines()
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}
