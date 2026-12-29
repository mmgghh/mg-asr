//! Versioned text/JSON export schema and atomic text file helpers shared by CLI and TUI save.
//!
//! Schema version 1 shape:
//! `{version, language, source:{kind,path}, postprocessing:{enabled,stages}, raw:{words:[...],text}, segments:[{index,raw,processed,stages,fallback}], text}`.
//! Raw words and timestamps are immutable; processed fields are derived and never overwrite them.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::{Language, Word};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Current export JSON schema version.
pub const EXPORT_VERSION: u32 = 1;

/// Complete version 1 transcript export document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportDocument {
    pub version: u32,
    pub language: Language,
    pub source: ExportSource,
    pub postprocessing: ExportPostprocessing,
    pub raw: ExportRaw,
    pub segments: Vec<ExportSegment>,
    pub text: String,
}

/// Origin of the exported transcript (`kind` is `"file"` for `mg-asr file`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportSource {
    pub kind: String,
    pub path: String,
}

/// Whether post-processing was enabled and which stage IDs actually ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportPostprocessing {
    pub enabled: bool,
    pub stages: Vec<String>,
}

/// Immutable raw layer: original committed words (with timestamps and `join`) and joined text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportRaw {
    pub words: Vec<Word>,
    pub text: String,
}

/// One finalized segment with immutable `raw` and derived `processed` text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportSegment {
    pub index: usize,
    pub raw: String,
    pub processed: String,
    pub stages: Vec<String>,
    pub fallback: Option<String>,
}

/// Atomically write `text` to `path` via a `create_new` temporary file in the
/// destination directory, write all bytes, flush, and rename over `path`.
///
/// The helper itself atomically replaces an existing regular file when called;
/// user-facing overwrite confirmation belongs to the caller (TUI overwrite prompt).
/// On any failure after temp creation, the temporary file is removed so no temp
/// files or partial outputs are left behind. Missing destination directories are
/// reported as `ErrorKind::NotFound` without creating them. Error messages contain
/// only paths/OS error details, never `text`.
pub fn write_text_atomic(path: &Path, text: &str) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    if path.file_name().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("output path {} has no file name", path.display()),
        ));
    }

    let metadata = fs::metadata(parent).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("output directory {} does not exist", parent.display()),
            )
        } else {
            io::Error::new(
                err.kind(),
                format!("cannot access output directory {}: {err}", parent.display()),
            )
        }
    })?;
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("output directory {} is not a directory", parent.display()),
        ));
    }

    let mut opened = None;
    for _ in 0..128 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".mg-asr-{}-{counter}.tmp", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                opened = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(io::Error::new(
                    err.kind(),
                    format!(
                        "failed to create temporary file in {}: {err}",
                        parent.display()
                    ),
                ));
            }
        }
    }

    let Some((temp_path, mut file)) = opened else {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "could not allocate a unique temporary file in {}",
                parent.display()
            ),
        ));
    };

    let write_result = file.write_all(text.as_bytes()).and_then(|()| file.flush());
    drop(file);
    if let Err(err) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(io::Error::new(
            err.kind(),
            format!("failed to write temporary output file: {err}"),
        ));
    }

    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(io::Error::new(
            err.kind(),
            format!(
                "failed to atomically replace output {}: {err}",
                path.display()
            ),
        ));
    }

    Ok(())
}

/// Default save target for TUI Save prompt: `$HOME/Documents` if that directory
/// exists, otherwise `$HOME`, named `mg-asr-YYYYMMDD-HHMMSS.txt` (local time).
/// If a candidate already exists, appends `-1`, `-2`, … before `.txt` so a default
/// target never overwrites an existing file. Purely returns a path; never creates
/// files or directories and never writes session history.
pub fn default_save_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    default_save_path_for(home.as_deref(), SystemTime::now())
}

/// Pure variant of [`default_save_path`] with explicit `home` and `now` so tests
/// and callers can compute deterministic targets without mutating process env.
pub fn default_save_path_for(home: Option<&Path>, now: SystemTime) -> PathBuf {
    let dir = match home.filter(|dir| !dir.as_os_str().is_empty()) {
        Some(home_dir) if home_dir.join("Documents").is_dir() => home_dir.join("Documents"),
        Some(home_dir) => home_dir.to_path_buf(),
        None => PathBuf::from("."),
    };

    let unix_secs = match now.duration_since(UNIX_EPOCH) {
        Ok(dur) => i64::try_from(dur.as_secs()).unwrap_or(i64::MAX),
        Err(err) => -i64::try_from(err.duration().as_secs()).unwrap_or(i64::MAX),
    };
    let stamp = local_timestamp(unix_secs);

    for index in 0u32.. {
        let name = if index == 0 {
            format!("mg-asr-{stamp}.txt")
        } else {
            format!("mg-asr-{stamp}-{index}.txt")
        };
        let candidate = dir.join(name);
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }

    // Unreachable in practice (u32 range exhausted); return base candidate.
    dir.join(format!("mg-asr-{stamp}.txt"))
}

#[cfg(all(unix, target_pointer_width = "64"))]
fn local_timestamp(unix_secs: i64) -> String {
    use std::os::raw::{c_char, c_int, c_long};

    #[repr(C)]
    struct Tm {
        tm_sec: c_int,
        tm_min: c_int,
        tm_hour: c_int,
        tm_mday: c_int,
        tm_mon: c_int,
        tm_year: c_int,
        tm_wday: c_int,
        tm_yday: c_int,
        tm_isdst: c_int,
        tm_gmtoff: c_long,
        tm_zone: *const c_char,
    }

    unsafe extern "C" {
        fn localtime_r(timep: *const i64, result: *mut Tm) -> *mut Tm;
    }

    let mut tm = Tm {
        tm_sec: 0,
        tm_min: 0,
        tm_hour: 0,
        tm_mday: 1,
        tm_mon: 0,
        tm_year: 70,
        tm_wday: 0,
        tm_yday: 0,
        tm_isdst: 0,
        tm_gmtoff: 0,
        tm_zone: std::ptr::null(),
    };
    // SAFETY: `tm` is a valid writable `#[repr(C)]` tm buffer matching glibc's layout
    // on 64-bit Linux; `localtime_r` writes only into `tm` and does not retain pointers.
    let ptr = unsafe { localtime_r(&unix_secs, &mut tm) };
    if ptr.is_null() {
        return format_timestamp_utc(unix_secs);
    }
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

#[cfg(not(all(unix, target_pointer_width = "64")))]
fn local_timestamp(unix_secs: i64) -> String {
    format_timestamp_utc(unix_secs)
}

/// Proleptic Gregorian UTC calendar formatting from Unix seconds (no dependencies).
fn format_timestamp_utc(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

/// Howard Hinnant's civil-from-days algorithm: days since 1970-01-01 -> (y, m, d).
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod timestamp_tests {
    use super::*;

    #[test]
    fn utc_timestamp_formatting_known_epochs() {
        assert_eq!(format_timestamp_utc(0), "19700101-000000");
        assert_eq!(format_timestamp_utc(1_704_067_200), "20240101-000000");
        assert_eq!(format_timestamp_utc(1_784_406_047), "20260718-202047");
        assert_eq!(format_timestamp_utc(86_399), "19700101-235959");
    }

    #[test]
    fn local_timestamp_matches_expected_length_and_digits() {
        let ts = local_timestamp(1_704_067_200);
        assert_eq!(ts.len(), 15);
        assert!(ts[..8].chars().all(|c| c.is_ascii_digit()));
        assert_eq!(&ts[8..9], "-");
        assert!(ts[9..].chars().all(|c| c.is_ascii_digit()));
    }
}
