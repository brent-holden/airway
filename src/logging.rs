//! Logging. Normally Airway logs its own info-level messages to stderr
//! (the journal when started from the desktop). With Settings → Detailed
//! Logging it also logs its debug messages and copies everything to a file
//! (`log_path`) that's easy to send for troubleshooting. Switches at run
//! time; `RUST_LOG`, when set, decides instead.

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

/// The detailed log, while Detailed Logging is on, and its size so far.
static FILE: Mutex<Option<(File, u64)>> = Mutex::new(None);
/// The file is started over past this size.
const MAX_BYTES: u64 = 50 * 1024 * 1024;

pub fn log_path() -> PathBuf {
    dirs::cache_dir().unwrap_or_else(std::env::temp_dir).join("airway").join("airway-debug.log")
}

fn env_filter() -> Option<String> {
    std::env::var("RUST_LOG").ok().filter(|v| !v.trim().is_empty())
}

/// Writes log lines to stderr and, with Detailed Logging on, the file.
struct Tee;

impl Write for Tee {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = std::io::stderr().write_all(buf);
        if let Some((f, size)) = FILE.lock().unwrap().as_mut() {
            if *size + buf.len() as u64 > MAX_BYTES {
                let _ = f.set_len(0);
                *size = 0;
            }
            if f.write_all(buf).is_ok() {
                *size += buf.len() as u64;
            }
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        if let Some((f, _)) = FILE.lock().unwrap().as_mut() {
            let _ = f.flush();
        }
        std::io::stderr().flush()
    }
}

/// Sets up logging; call once, first thing.
pub fn init() {
    let mut b = env_logger::Builder::new();
    // Airway's debug messages are always let through the filter; the
    // global level (set_detailed) decides whether they're produced.
    b.parse_filters(&env_filter().unwrap_or_else(|| "info,airway=debug".into()));
    b.target(env_logger::Target::Pipe(Box::new(Tee)));
    b.init();
    if env_filter().is_none() {
        log::set_max_level(log::LevelFilter::Info);
    }
}

/// Turns Detailed Logging on or off: Airway's debug messages, and the file.
pub fn set_detailed(on: bool) {
    if env_filter().is_none() {
        log::set_max_level(if on { log::LevelFilter::Debug } else { log::LevelFilter::Info });
    }
    let mut f = FILE.lock().unwrap();
    if on && f.is_none() {
        let path = log_path();
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        match File::create(&path) {
            Ok(mut file) => {
                let head = format!("Airway {} detailed log\n", env!("CARGO_PKG_VERSION"));
                let _ = file.write_all(head.as_bytes());
                *f = Some((file, head.len() as u64));
            }
            Err(e) => eprintln!("can't write {}: {e}", path.display()),
        }
    } else if !on {
        *f = None;
    }
    drop(f);
    if on {
        log::info!("detailed logging on: {}", log_path().display());
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn writes_the_file_only_while_detailed() {
        let dir = std::env::temp_dir().join(format!("airway-log-test-{}", std::process::id()));
        // SAFETY: tests in this module don't run concurrently with other
        // readers of XDG_CACHE_HOME.
        unsafe { std::env::set_var("XDG_CACHE_HOME", &dir) };
        super::set_detailed(true);
        use std::io::Write;
        super::Tee.write_all(b"hello\n").unwrap();
        super::set_detailed(false);
        super::Tee.write_all(b"not kept\n").unwrap();
        let text = std::fs::read_to_string(super::log_path()).unwrap();
        assert!(text.starts_with("Airway "));
        assert!(text.contains("hello") && !text.contains("not kept"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
