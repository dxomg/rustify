//! Persistent file logger for debugging playback/caching/proxy issues.
//! Writes `<config>/rustify.log` with a bounded size (rotates to
//! `rustify.log.old` on startup), always enabled so users can reproduce an
//! issue and hand over the log without setting environment variables.

use std::{
    fs::{self, OpenOptions},
    io::Write,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use log::{Level, LevelFilter, Log, Metadata, Record};

const MAX_BYTES: u64 = 2 * 1024 * 1024;

struct FileLogger {
    file: Mutex<fs::File>,
    stderr: bool,
}

impl Log for FileLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        // Keep DEBUG for rustify's own timeline logs (binary crate modules are
        // named `rich_presence`, `http_stream`, ... without a crate prefix),
        // but avoid noisy DEBUG traces from external crates.
        // Allow DEBUG from rustify's own modules whether the target is
        // `rustify::rich_presence` or plain `rich_presence`; external crates
        // (`reqwest::client`, `librespot_core::session`, ...) stay at INFO.
        let target = metadata.target();
        metadata.level() <= Level::Info
            || (metadata.level() == Level::Debug
                && (target.starts_with("rustify") || !target.contains("::")))
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        // Symphonia's MP3 demuxer emits hundreds of "skipping junk" warnings
        // when probing a truncated/non-MP3 stream; they drown out the timeline.
        // Crate targets use underscores (`symphonia_bundle_mp3::demuxer`), while
        // file paths use hyphens, so filter both plus the noisy message texts.
        let target = record.target();
        if target.contains("symphonia_bundle_mp3") || target.contains("symphonia-bundle-mp3") {
            return;
        }
        let msg = record.args().to_string();
        if msg.contains("skipping junk")
            || msg.contains("invalid mpeg audio header")
            || msg.contains("estimating duration from bitrate")
        {
            return;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let millis = now.as_millis() % 1000;
        let secs = now.as_secs();
        let line = format!(
            "[{secs}.{millis:03}] {:>5} {}:{}: {}\n",
            record.level(),
            record.file().unwrap_or("?"),
            record.line().unwrap_or(0),
            record.args()
        );
        if let Ok(mut f) = self.file.lock() {
            let _ = f.write_all(line.as_bytes());
        }
        if self.stderr {
            eprint!("{line}");
        }
    }

    fn flush(&self) {
        if let Ok(mut f) = self.file.lock() {
            let _ = f.flush();
        }
    }
}

/// Install the file logger. Also mirrors to stderr when `RUST_LOG` is set.
pub fn init() {
    let Some(dir) = crate::config::Config::dir().ok() else { return };
    let path = dir.join("rustify.log");
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() > MAX_BYTES {
            let _ = fs::rename(&path, dir.join("rustify.log.old"));
        }
    }
    let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) else {
        return;
    };
    let stderr = std::env::var_os("RUST_LOG").is_some();
    let logger = Box::new(FileLogger {
        file: Mutex::new(file),
        stderr,
    });
    if log::set_boxed_logger(logger).is_ok() {
        log::set_max_level(LevelFilter::Debug);
    }
    log::info!("rustify started; logging to {}", path.display());
}

#[cfg(test)]
mod tests {
    use super::*;
    use log::MetadataBuilder;

    #[test]
    fn debug_enabled_only_for_rustify_modules() {
        let path = std::env::temp_dir().join(format!("rustify-log-test-{}", crate::cache::now_secs()));
        let logger = FileLogger {
            file: OpenOptions::new().create(true).append(true).open(&path).unwrap().into(),
            stderr: false,
        };
        let debug = |target| {
            logger.enabled(&MetadataBuilder::new().level(Level::Debug).target(target).build())
        };
        assert!(debug("rustify::rich_presence"));
        assert!(debug("rich_presence"));
        assert!(!debug("reqwest::client"));
        assert!(!debug("symphonia_bundle_mp3::demuxer"));
        assert!(logger.enabled(&MetadataBuilder::new().level(Level::Warn).target("reqwest::client").build()));
        let _ = fs::remove_file(path);
    }
}
