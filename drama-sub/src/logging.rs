use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LOG_LINES: usize = 200;

struct LogState {
    lines: VecDeque<String>,
    echo_stderr: bool,
}

static LOG_STATE: OnceLock<Mutex<LogState>> = OnceLock::new();

fn state() -> &'static Mutex<LogState> {
    LOG_STATE.get_or_init(|| {
        Mutex::new(LogState {
            lines: VecDeque::with_capacity(MAX_LOG_LINES),
            echo_stderr: false,
        })
    })
}

pub fn set_echo_stderr(enabled: bool) {
    if let Ok(mut guard) = state().lock() {
        guard.echo_stderr = enabled;
    }
}

fn fallback_log_file_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("drama-sub").join("drama-sub.log")
}

pub fn log_file_path() -> PathBuf {
    if let Ok(exe_path) = std::env::current_exe()
        && let Some(exe_dir) = exe_path.parent()
    {
        return exe_dir.join("drama-sub.log");
    }
    fallback_log_file_path()
}

fn timestamp_string() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let s = secs % 60;
    let m = (secs / 60) % 60;
    let h = (secs / 3600) % 24;
    format!("{h:02}:{m:02}:{s:02}Z")
}

fn push_line(level: &str, msg: &str) {
    let line = format!("[{} {}] {}", timestamp_string(), level, msg);

    if let Ok(mut guard) = state().lock() {
        if guard.lines.len() >= MAX_LOG_LINES {
            guard.lines.pop_front();
        }
        guard.lines.push_back(line.clone());
        if guard.echo_stderr {
            eprintln!("{line}");
        }
    }

    let path = log_file_path();
    let written = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut f| writeln!(f, "{line}"))
        .is_ok();
    if !written {
        let fb = fallback_log_file_path();
        if let Some(parent) = fb.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&fb) {
            let _ = writeln!(f, "{line}");
        }
    }
}

pub fn log_info(msg: impl AsRef<str>) {
    push_line("INFO", msg.as_ref());
}

pub fn log_error(msg: impl AsRef<str>) {
    push_line("ERROR", msg.as_ref());
}

pub fn recent_logs() -> String {
    match state().lock() {
        Ok(guard) => {
            if guard.lines.is_empty() {
                "(no log entries yet)".to_string()
            } else {
                guard.lines.iter().cloned().collect::<Vec<_>>().join("\r\n")
            }
        }
        Err(_) => "(log buffer unavailable)".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_file_is_next_to_exe() {
        let exe = std::env::current_exe().unwrap();
        let expected = exe.parent().unwrap().join("drama-sub.log");
        assert_eq!(log_file_path(), expected);
    }
}
