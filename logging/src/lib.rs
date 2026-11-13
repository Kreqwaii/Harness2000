use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use chrono::Local;
use tracing_subscriber::fmt::format::{FormatEvent, FormatFields, Writer};
use tracing_subscriber::fmt::{FmtContext, MakeWriter};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

/// Formats tracing events as clean, non-ANSI lines:
/// `YYYY-MM-DD HH:MM:SS.mmm LEVEL target: message`
struct PlainFormatter;

impl<S, N> FormatEvent<S, N> for PlainFormatter
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> std::fmt::Result {
        let timestamp = Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let meta = event.metadata();
        write!(writer, "{} {} {}: ", timestamp, meta.level(), meta.target())?;
        ctx.field_format().format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

/// Thread-safe `MakeWriter` that mirrors log lines to both stdout and the log file.
#[derive(Clone)]
struct TeeMakeWriter {
    file: Arc<Mutex<File>>,
}

impl<'a> MakeWriter<'a> for TeeMakeWriter {
    type Writer = TeeWriter;

    fn make_writer(&'a self) -> Self::Writer {
        TeeWriter {
            file: Arc::clone(&self.file),
        }
    }
}

struct TeeWriter {
    file: Arc<Mutex<File>>,
}

impl Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        {
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(buf);
            let _ = stdout.flush();
        }
        {
            let mut file = self.file.lock().unwrap_or_else(|err| err.into_inner());
            file.write_all(buf)?;
            file.flush()?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let _ = io::stdout().lock().flush();
        let mut file = self.file.lock().unwrap_or_else(|err| err.into_inner());
        file.flush()
    }
}

/// Initializes structured logging to stdout and `log_path` (truncated on each startup),
/// and installs a panic hook that records panic details via `tracing` and directly to `log_path`.
pub fn init_logging(
    log_path: &Path,
    default_filter: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if let Some(parent) = log_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(log_path)?;
    let shared_file = Arc::new(Mutex::new(file));

    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));

    let fmt_layer = tracing_subscriber::fmt::layer()
        .event_format(PlainFormatter)
        .with_ansi(false)
        .with_writer(TeeMakeWriter {
            file: Arc::clone(&shared_file),
        });

    tracing_subscriber::registry()
        .with(env_filter)
        .with(fmt_layer)
        .try_init()?;

    let panic_log_path = log_path.to_path_buf();
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown panic payload".to_string()
        };

        let location = match info.location() {
            Some(loc) => format!("{}:{}:{}", loc.file(), loc.line(), loc.column()),
            None => "unknown location".to_string(),
        };

        tracing::error!(target: "panic", "Panic at {}: {}", location, payload);

        if let Ok(mut safeguard) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&panic_log_path)
        {
            let timestamp = Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
            let _ = writeln!(
                safeguard,
                "{} ERROR panic_safeguard: Panic at {}: {}",
                timestamp, location, payload
            );
            let _ = safeguard.flush();
        }

        prev_hook(info);
    }));

    Ok(())
}

/// Masks a secret string for safe logging while preserving non-empty boundaries.
pub fn mask_secret(secret: &str) -> String {
    if secret.is_empty() {
        return String::new();
    }

    let char_count = secret.chars().count();
    if char_count <= 8 {
        return "***".to_string();
    }

    let prefix_end = secret
        .char_indices()
        .nth(4)
        .map(|(idx, _)| idx)
        .unwrap_or(secret.len());
    let suffix_start = secret
        .char_indices()
        .nth(char_count - 4)
        .map(|(idx, _)| idx)
        .unwrap_or(0);

    format!("{}...{}", &secret[..prefix_end], &secret[suffix_start..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_secret_handles_edge_cases_and_utf8() {
        assert_eq!(mask_secret(""), "");
        assert_eq!(mask_secret("a"), "***");
        assert_eq!(mask_secret("12345678"), "***");
        assert_eq!(mask_secret("123456789"), "1234...6789");
        assert_eq!(mask_secret("sk-1234567890abcdef"), "sk-1...cdef");
        assert_eq!(mask_secret("αβγδεζηθι"), "αβγδ...ζηθι");
    }

    #[test]
    fn init_logging_truncates_and_writes_formatted_lines() {
        let dir = std::env::temp_dir().join(format!(
            "harness2000_logging_test_{}",
            std::process::id()
        ));
        let log_path = dir.join("nested").join("AppLogs.txt");
        std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        std::fs::write(&log_path, "stale old log line\n").unwrap();

        init_logging(&log_path, "info").unwrap();
        tracing::info!(target: "test_target", key = "val", "hello world");

        let content = std::fs::read_to_string(&log_path).unwrap();
        assert!(!content.contains("stale old log line"));
        assert!(content.contains("INFO test_target:"));
        assert!(content.contains("hello world"));
        assert!(!content.contains('\x1b'));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
