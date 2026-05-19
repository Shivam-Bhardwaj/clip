//! Pure filename + path helpers for recording outputs.
//!
//! Format: `YYYY-MM-DD-HHMMSS.mp4`. Collisions (rare — would need two F8
//! presses inside the same wall-clock second) get a numeric suffix appended
//! before the extension.

use std::path::{Path, PathBuf};
use time::OffsetDateTime;
use time::format_description::FormatItem;
use time::macros::format_description;

const FILENAME_FORMAT: &[FormatItem<'_>] =
    format_description!("[year]-[month]-[day]-[hour][minute][second]");

/// Format an `OffsetDateTime` as the recording filename stem (no extension).
pub fn format_timestamp(ts: OffsetDateTime) -> String {
    ts.format(FILENAME_FORMAT)
        .expect("static format description cannot fail")
}

/// Build the full recording path: `<dir>/<stem>.mp4`.
pub fn recording_path(dir: &Path, ts: OffsetDateTime) -> PathBuf {
    dir.join(format!("{}.mp4", format_timestamp(ts)))
}

/// Append a numeric suffix before the extension. `a/b.mp4` + 1 → `a/b-1.mp4`.
/// Used for collision avoidance when two recordings start within one second.
pub fn with_suffix(path: &Path, n: u32) -> PathBuf {
    let stem = path
        .file_stem()
        .expect("path must have a filename")
        .to_string_lossy();
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    let new_name = if ext.is_empty() {
        format!("{stem}-{n}")
    } else {
        format!("{stem}-{n}.{ext}")
    };
    path.with_file_name(new_name)
}

/// Expand a leading `~/` or bare `~` against `$HOME`. Leaves absolute or
/// other paths unchanged. Reads `$HOME` from the environment so it is
/// trivially mockable via `std::env::set_var` in tests.
pub fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home);
        }
    }
    if let Some(rest) = path.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn timestamp_format_is_stable() {
        let ts = datetime!(2026-05-18 22:57:01 UTC);
        assert_eq!(format_timestamp(ts), "2026-05-18-225701");
    }

    #[test]
    fn timestamp_pads_single_digit_fields() {
        let ts = datetime!(2026-01-02 03:04:05 UTC);
        assert_eq!(format_timestamp(ts), "2026-01-02-030405");
    }

    #[test]
    fn recording_path_joins_dir_and_extension() {
        let ts = datetime!(2026-05-18 22:57:01 UTC);
        let p = recording_path(Path::new("/home/curious/recordings"), ts);
        assert_eq!(p, Path::new("/home/curious/recordings/2026-05-18-225701.mp4"));
    }

    #[test]
    fn with_suffix_inserts_before_extension() {
        let base = Path::new("/r/2026-05-18-225701.mp4");
        assert_eq!(with_suffix(base, 1), Path::new("/r/2026-05-18-225701-1.mp4"));
        assert_eq!(with_suffix(base, 42), Path::new("/r/2026-05-18-225701-42.mp4"));
    }

    #[test]
    fn with_suffix_handles_no_extension() {
        let base = Path::new("/r/raw");
        assert_eq!(with_suffix(base, 7), Path::new("/r/raw-7"));
    }

    #[test]
    fn expand_tilde_replaces_home_prefix() {
        // Save/restore HOME so other tests aren't affected.
        let prev = std::env::var("HOME").ok();
        unsafe {
            std::env::set_var("HOME", "/home/curious");
        }
        assert_eq!(expand_tilde("~/recordings"), PathBuf::from("/home/curious/recordings"));
        assert_eq!(expand_tilde("~"), PathBuf::from("/home/curious"));
        if let Some(p) = prev {
            unsafe {
                std::env::set_var("HOME", p);
            }
        }
    }

    #[test]
    fn expand_tilde_passes_through_absolute_and_relative() {
        assert_eq!(expand_tilde("/abs/path"), PathBuf::from("/abs/path"));
        assert_eq!(expand_tilde("./rel"), PathBuf::from("./rel"));
        assert_eq!(expand_tilde("rel"), PathBuf::from("rel"));
        // `~user` (other user) is intentionally NOT supported; passes through.
        assert_eq!(expand_tilde("~root"), PathBuf::from("~root"));
    }
}
