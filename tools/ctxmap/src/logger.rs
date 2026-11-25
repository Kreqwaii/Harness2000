use chrono::Local;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

static LOG_FILE: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();

pub fn default_app_data_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("CTXMAP_CACHE_DIR") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        if !local.trim().is_empty() {
            return PathBuf::from(local).join("CtxMap");
        }
    }
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join(".ctxmap");
        }
    }
    std::env::temp_dir().join("CtxMap")
}

pub fn init_logger() {
    let path = if let Ok(p) = std::env::var("CTXMAP_LOG_PATH") {
        PathBuf::from(p)
    } else {
        default_app_data_dir().join("AppLogs.txt")
    };

    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }

    // Clear AppLogs.txt on each run so the latest execution is cleanly diagnosable.
    let init_line = format!(
        "[{}] [INFO] CtxMap v{} started (pid={})\n",
        Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
        env!("CARGO_PKG_VERSION"),
        std::process::id()
    );
    let _ = fs::write(&path, init_line);

    let cell = LOG_FILE.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = cell.lock() {
        *guard = Some(path);
    }

    install_panic_hook();
}

fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_string());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_string()
        };
        log_error(&format!("PANIC at {}: {}", location, payload));
        prev(info);
    }));
}

pub fn log_info(msg: &str) {
    write_entry("INFO", msg);
}

pub fn log_warn(msg: &str) {
    write_entry("WARN", msg);
}

pub fn log_error(msg: &str) {
    write_entry("ERROR", msg);
}

fn write_entry(level: &str, msg: &str) {
    let Some(cell) = LOG_FILE.get() else {
        return;
    };
    let Ok(guard) = cell.lock() else {
        return;
    };
    let Some(path) = guard.as_ref() else {
        return;
    };
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(
            file,
            "[{}] [{}] {}",
            Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
            level,
            msg
        );
    }
}
