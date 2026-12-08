//! Keeps a record of every panic in `panic.log` in the state directory
//! (`~/.local/state/tensaku/` unless `XDG_STATE_HOME` says otherwise).
//!
//! Tensaku is usually started by a launcher or a compositor bind, with
//! stderr going nowhere, so the standard panic message is lost. When a
//! later panic inside a GTK callback then aborts the process, a bug
//! report has only a core dump to go on. The log keeps the first
//! message, with where it came from, for the report to quote.

use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::panic;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use xdg::BaseDirectories;

const FILE_NAME: &str = "panic.log";

/// Once the log is larger than this, the next record starts it afresh,
/// so it cannot grow without limit.
const MAX_LOG_BYTES: u64 = 256 * 1024;

/// The most characters of a panic message that are kept, so that one
/// record stays small next to `MAX_LOG_BYTES` whatever a message holds.
const MAX_MESSAGE_CHARS: usize = 4096;

/// Record every panic in `panic.log`, then report it as before.
///
/// Call this first thing in `main`. Nothing in the hook may panic: a
/// panic while another is being reported aborts the process at once, so
/// every failure in there is ignored.
pub fn install() {
    // Worked out here, not in the hook, which should do as little as it can.
    let dir = BaseDirectories::with_prefix(env!("CARGO_PKG_NAME")).get_state_home();
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        if let Some(dir) = &dir {
            let location = info.location().map(|at| at.to_string());
            let record = format_record(
                SystemTime::now(),
                std::thread::current().name().unwrap_or("<unnamed>"),
                location.as_deref().unwrap_or("<unknown>"),
                info.payload_as_str().unwrap_or("Box<dyn Any>"),
            );
            let _ = append(dir, &record);
        }
        // The hook that was there before still prints to stderr.
        previous(info);
    }));
}

/// One panic as one line: the time in UTC, the version, the thread, the
/// place in the source, and the message.
fn format_record(when: SystemTime, thread: &str, location: &str, message: &str) -> String {
    let mut record = format!(
        "{} {} {} thread '{thread}' panicked at {location}: ",
        utc_timestamp(when),
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
    );
    for character in message.chars().take(MAX_MESSAGE_CHARS) {
        match character {
            // Line breaks are written out so the record stays on one line.
            '\n' => record.push_str("\\n"),
            '\r' => record.push_str("\\r"),
            other => record.push(other),
        }
    }
    record.push('\n');
    record
}

/// `when` in UTC, like `2026-01-31T23:59:59Z`. A clock set before 1970,
/// or past what chrono can hold, gives `unknown-time`.
fn utc_timestamp(when: SystemTime) -> String {
    let seconds = when
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_secs()).ok());
    let mut text = String::new();
    if let Some(time) = seconds.and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0)) {
        // `to_string` panics if formatting fails; `write!` hands the
        // failure back, and it is ignored.
        let _ = write!(text, "{}", time.format("%Y-%m-%dT%H:%M:%SZ"));
    }
    if text.is_empty() {
        text.push_str("unknown-time");
    }
    text
}

/// Add `record` to the end of `panic.log` in `dir`. The directory is
/// created if it is missing, and a log that has grown past
/// `MAX_LOG_BYTES` is emptied first.
fn append(dir: &Path, record: &str) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let path = dir.join(FILE_NAME);
    let overgrown = fs::metadata(&path).is_ok_and(|log| log.len() > MAX_LOG_BYTES);
    let mut options = OpenOptions::new();
    options.create(true);
    if overgrown {
        options.write(true).truncate(true);
    } else {
        options.append(true);
    }
    // One write for the whole record, so two panicking threads cannot
    // interleave theirs.
    options.open(path)?.write_all(record.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Duration;

    fn temporary_dir(test_name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tensaku-panic-log-{test_name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_record_is_one_line_with_time_version_thread_location_and_message() {
        let when = UNIX_EPOCH + Duration::from_secs(1_796_691_723);

        let record = format_record(
            when,
            "main",
            "src/sketch_board.rs:12:5",
            "index out of bounds\nsecond line",
        );

        assert_eq!(
            record,
            format!(
                "2026-12-08T01:02:03Z tensaku {} thread 'main' panicked at \
                 src/sketch_board.rs:12:5: index out of bounds\\nsecond line\n",
                env!("CARGO_PKG_VERSION")
            )
        );
    }

    #[test]
    fn a_very_long_message_is_cut_short() {
        let when = UNIX_EPOCH + Duration::from_secs(1_796_691_723);
        let header = format_record(when, "main", "src/main.rs:1:1", "");

        // Two-byte characters: a cut counted in bytes could split one.
        let record = format_record(
            when,
            "main",
            "src/main.rs:1:1",
            &"é".repeat(MAX_MESSAGE_CHARS + 100),
        );

        assert_eq!(
            record.chars().count(),
            header.chars().count() + MAX_MESSAGE_CHARS
        );
        assert!(record.ends_with("é\n"));
    }

    #[test]
    fn a_clock_before_1970_does_not_panic() {
        let when = UNIX_EPOCH - Duration::from_secs(60);

        assert_eq!(utc_timestamp(when), "unknown-time");
    }

    #[test]
    fn records_are_appended_and_a_missing_directory_is_created() {
        let root = temporary_dir("append");
        let dir = root.join("state").join("tensaku");

        append(&dir, "first\n").expect("write to a new directory");
        append(&dir, "second\n").expect("write to an existing log");

        assert_eq!(
            fs::read_to_string(dir.join(FILE_NAME)).expect("read the log"),
            "first\nsecond\n"
        );
        fs::remove_dir_all(&root).expect("remove the test directory");
    }

    #[test]
    fn an_overgrown_log_starts_afresh() {
        let dir = temporary_dir("overgrown");
        fs::create_dir_all(&dir).expect("create the test directory");
        let log = dir.join(FILE_NAME);

        // Exactly at the limit: still appended to.
        fs::write(&log, vec![b'x'; MAX_LOG_BYTES as usize]).expect("fill the log");
        append(&dir, "kept\n").expect("append at the limit");
        assert_eq!(
            fs::metadata(&log).expect("stat the log").len(),
            MAX_LOG_BYTES + 5
        );

        // Past it: the old records go, and the new one is not lost.
        append(&dir, "fresh\n").expect("write past the limit");
        assert_eq!(fs::read_to_string(&log).expect("read the log"), "fresh\n");
        fs::remove_dir_all(&dir).expect("remove the test directory");
    }

    #[test]
    fn a_log_that_cannot_be_written_is_an_error_not_a_panic() {
        let root = temporary_dir("unwritable");
        fs::create_dir_all(&root).expect("create the test directory");
        // A file where the directory should be.
        let blocked = root.join("tensaku");
        fs::write(&blocked, "").expect("create the blocking file");

        assert!(append(&blocked, "lost\n").is_err());
        fs::remove_dir_all(&root).expect("remove the test directory");
    }
}
