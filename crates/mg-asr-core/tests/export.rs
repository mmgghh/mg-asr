//! Tests for atomic text export and default save-path resolution (Task 2.4).

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mg_asr_core::export::{default_save_path_for, write_text_atomic};
use mg_asr_core::{ClipboardSink, default_save_path};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);
// Serializes tests that temporarily override HOME.
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn lock_tests() -> MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        for _ in 0..100 {
            let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "mg-asr-export-test-{tag}-{}-{id}-{nanos}",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => {
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                        .expect("set temp dir permissions");
                    return Self { path };
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("failed to create temp dir {}: {err}", path.display()),
            }
        }
        panic!("failed to create a unique temp dir after retries");
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct EnvGuard {
    key: &'static str,
    previous: Option<OsString>,
}

impl EnvGuard {
    fn set(key: &'static str, value: &OsStr) -> Self {
        let previous = std::env::var_os(key);
        // SAFETY: caller holds ENV_LOCK and tests in this binary never spawn threads
        // that read HOME without holding ENV_LOCK.
        unsafe { std::env::set_var(key, value) };
        Self { key, previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: protected by ENV_LOCK held by the test.
        unsafe {
            match &self.previous {
                Some(prev) => std::env::set_var(self.key, prev),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("read dir")
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn assert_timestamp_filename(name: &str) {
    // mg-asr-YYYYMMDD-HHMMSS.txt or mg-asr-YYYYMMDD-HHMMSS-<n>.txt
    assert!(
        name.starts_with("mg-asr-") && name.ends_with(".txt"),
        "unexpected filename: {name}"
    );
    let stem = &name["mg-asr-".len()..name.len() - ".txt".len()];
    let (base, suffix) = match stem.rsplit_once('-') {
        Some((base, tail))
            if tail.chars().all(|c| c.is_ascii_digit()) && tail.len() <= 6 && base.len() == 15 =>
        {
            (base, Some(tail))
        }
        _ => (stem, None),
    };
    if let Some(suffix) = suffix {
        assert!(
            suffix.parse::<u32>().is_ok(),
            "bad collision suffix: {suffix}"
        );
    }
    assert_eq!(base.len(), 15, "expected YYYYMMDD-HHMMSS base: {base}");
    assert!(
        base[..8].chars().all(|c| c.is_ascii_digit()),
        "bad date: {base}"
    );
    assert_eq!(&base[8..9], "-", "missing hyphen: {base}");
    assert!(
        base[9..].chars().all(|c| c.is_ascii_digit()),
        "bad time: {base}"
    );
    let month: u32 = base[4..6].parse().unwrap();
    let day: u32 = base[6..8].parse().unwrap();
    let hour: u32 = base[9..11].parse().unwrap();
    let minute: u32 = base[11..13].parse().unwrap();
    let second: u32 = base[13..15].parse().unwrap();
    assert!((1..=12).contains(&month), "month out of range: {base}");
    assert!((1..=31).contains(&day), "day out of range: {base}");
    assert!(
        hour < 24 && minute < 60 && second <= 60,
        "time out of range: {base}"
    );
}

#[test]
fn atomic_write_creates_and_replaces_files_leaving_no_temp() {
    let dir = TempDir::new("create-replace");
    let target = dir.path().join("notes.txt");

    write_text_atomic(&target, "first version\nline two\n").expect("initial atomic write");
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "first version\nline two\n"
    );

    // Atomic helper replaces existing file when called (overwrite gating is in TUI).
    write_text_atomic(&target, "second").expect("atomic overwrite");
    assert_eq!(fs::read_to_string(&target).unwrap(), "second");
    assert_eq!(fs::metadata(&target).unwrap().len(), 6);

    // Shorter replacement never leaves trailing bytes from previous contents.
    write_text_atomic(&target, "x").expect("short atomic overwrite");
    assert_eq!(fs::read_to_string(&target).unwrap(), "x");
    assert_eq!(entries(dir.path()), vec!["notes.txt".to_owned()]);
}

#[test]
fn atomic_write_missing_directory_is_clear_not_found_error_without_side_effects() {
    let dir = TempDir::new("missing-dir");
    let missing_parent = dir.path().join("no-such-subdir");
    let target = missing_parent.join("out.txt");
    let sentinel = "SENTINEL_MUST_NOT_APPEAR_IN_ERROR_77";

    let err = write_text_atomic(&target, sentinel).expect_err("missing dir must fail");
    assert_eq!(err.kind(), ErrorKind::NotFound, "unexpected kind: {err:?}");
    let message = err.to_string();
    assert!(
        message.contains("directory") && message.contains("does not exist"),
        "expected clear missing-directory error, got: {message}"
    );
    assert!(
        !message.contains(sentinel),
        "error message must not contain transcript text: {message}"
    );
    assert!(
        !missing_parent.exists(),
        "write_text_atomic must not silently create missing directories"
    );
    assert!(
        entries(dir.path()).is_empty(),
        "nothing should be created in parent"
    );
}

#[test]
fn atomic_write_cleans_up_temp_on_rename_and_create_failures() {
    let dir = TempDir::new("cleanup");

    // 1. Target is a non-empty directory: temp file is created and written, rename fails.
    let occupied = dir.path().join("occupied");
    fs::create_dir_all(occupied.join("child")).unwrap();
    fs::write(occupied.join("keep.txt"), b"keep me").unwrap();

    let err = write_text_atomic(&occupied, "replacement text").expect_err("rename onto dir fails");
    assert!(!err.to_string().is_empty());
    assert_eq!(entries(dir.path()), vec!["occupied".to_owned()]);
    assert_eq!(
        entries(&occupied),
        vec!["child".to_owned(), "keep.txt".to_owned()]
    );
    assert_eq!(
        fs::read_to_string(occupied.join("keep.txt")).unwrap(),
        "keep me"
    );

    // 2. Target path with no file name (root-like trailing slash path) fails cleanly.
    let slash_target = PathBuf::from(format!("{}/", dir.path().display()));
    assert!(write_text_atomic(&slash_target, "nope").is_err());
    assert_eq!(entries(dir.path()), vec!["occupied".to_owned()]);

    // 3. Read-only directory (non-root): create_new fails and leaves directory empty.
    let ro_dir = dir.path().join("read-only");
    fs::create_dir(&ro_dir).unwrap();
    fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let ro_result = write_text_atomic(&ro_dir.join("cannot.txt"), "data");
    fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755)).unwrap();
    if !is_root() {
        assert!(ro_result.is_err(), "read-only dir must fail for non-root");
        assert!(entries(&ro_dir).is_empty(), "no temp left in read-only dir");
    }
}

fn is_root() -> bool {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(1).map(str::to_owned))
        })
        .and_then(|u| u.parse::<u32>().ok())
        == Some(0)
}

#[test]
fn default_save_path_prefers_documents_else_home_and_has_timestamp() {
    let dir = TempDir::new("default-path");
    let home = dir.path().join("home");
    fs::create_dir(&home).unwrap();

    // Fixed time: 2024-01-01 00:00:00 UTC (exact wall clock depends on TZ, pattern is invariant).
    let fixed = UNIX_EPOCH + Duration::from_secs(1_704_067_200);

    let fallback = default_save_path_for(Some(&home), fixed);
    assert_eq!(fallback.parent(), Some(home.as_path()));
    assert_timestamp_filename(fallback.file_name().unwrap().to_str().unwrap());

    fs::create_dir(home.join("Documents")).unwrap();
    let docs = default_save_path_for(Some(&home), fixed);
    assert_eq!(docs.parent(), Some(home.join("Documents").as_path()));
    assert_timestamp_filename(docs.file_name().unwrap().to_str().unwrap());

    // Documents exists as a regular file, not a directory -> fall back to HOME.
    fs::remove_dir(home.join("Documents")).unwrap();
    fs::write(home.join("Documents"), b"not a dir").unwrap();
    let not_dir = default_save_path_for(Some(&home), fixed);
    assert_eq!(not_dir.parent(), Some(home.as_path()));

    // HOME unset fallback still returns a well-formed filename without panicking.
    let no_home = default_save_path_for(None, fixed);
    assert_timestamp_filename(no_home.file_name().unwrap().to_str().unwrap());
}

#[test]
fn default_save_path_collision_appends_numeric_suffixes_without_creating_files() {
    let dir = TempDir::new("collisions");
    let home = dir.path();
    let fixed = UNIX_EPOCH + Duration::from_secs(1_704_067_200);

    let first = default_save_path_for(Some(home), fixed);
    assert!(!first.exists(), "helper must not create candidate files");

    fs::write(&first, b"existing first").unwrap();
    let second = default_save_path_for(Some(home), fixed);
    assert_ne!(second, first);
    let stem = first.file_stem().unwrap().to_str().unwrap();
    assert_eq!(
        second.file_name().unwrap().to_str().unwrap(),
        format!("{stem}-1.txt")
    );

    fs::write(&second, b"existing second").unwrap();
    let third = default_save_path_for(Some(home), fixed);
    assert_eq!(
        third.file_name().unwrap().to_str().unwrap(),
        format!("{stem}-2.txt")
    );
    // Original files untouched and no hidden history/state files created by path resolution.
    assert_eq!(fs::read(&first).unwrap(), b"existing first");
    assert_eq!(fs::read(&second).unwrap(), b"existing second");
    assert_eq!(
        entries(home).len(),
        2,
        "only explicit fixtures exist; no history files created"
    );
}

#[test]
fn default_save_path_reads_home_from_env_each_call() {
    let _lock = lock_tests();
    let dir = TempDir::new("env-home");
    let _guard = EnvGuard::set("HOME", dir.path().as_os_str());

    let docs_dir = dir.path().join("Documents");
    let in_home = default_save_path();
    assert_eq!(in_home.parent(), Some(dir.path()));

    fs::create_dir(&docs_dir).unwrap();
    let in_docs = default_save_path();
    assert_eq!(in_docs.parent(), Some(docs_dir.as_path()));
    assert_timestamp_filename(in_docs.file_name().unwrap().to_str().unwrap());

    // Calling default_save_path() twice without saving yields the same free name;
    // once that name exists on disk, next call avoids it.
    assert_eq!(default_save_path(), in_docs);
    fs::write(&in_docs, b"taken").unwrap();
    let next = default_save_path();
    assert_ne!(next, in_docs, "existing file must not be proposed again");
}

#[test]
fn hostile_leading_dash_newlines_control_chars_and_one_mib_round_trip() {
    let dir = TempDir::new("hostile");
    let target = dir.path().join("hostile.txt");

    let mut text =
        String::from("-leading-flag\n--not-an-argv\0tab\there\n\r\n\x1b[31m\nسلام\u{200c}دنیا");
    while text.len() < 1024 * 1024 + 4096 {
        text.push_str("سلام دنیا — mg-asr line with trailing spaces   \n- dash line\n");
    }
    assert!(text.len() >= 1024 * 1024);

    write_text_atomic(&target, &text).expect("write hostile megabyte text");
    assert_eq!(fs::read(&target).unwrap(), text.as_bytes());
    assert_eq!(entries(dir.path()), vec!["hostile.txt".to_owned()]);

    // Overwrite hostile large file with small text; exact byte length only.
    write_text_atomic(&target, "-ok\n").unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"-ok\n");
    assert_eq!(entries(dir.path()), vec!["hostile.txt".to_owned()]);
}

#[test]
fn clipboard_sink_trait_is_send_sync_and_object_safe() {
    struct VecSink(std::sync::Mutex<Vec<String>>);
    impl ClipboardSink for VecSink {
        fn copy(&self, text: &str) -> Result<(), String> {
            self.0.lock().unwrap().push(text.to_owned());
            Ok(())
        }
    }
    let sink: std::sync::Arc<dyn ClipboardSink> =
        std::sync::Arc::new(VecSink(std::sync::Mutex::new(Vec::new())));
    sink.copy("-hello\nworld").unwrap();
    let _ = mg_asr_core::export::EXPORT_VERSION;
    // Ensure core root re-exports match module paths.
    let _: fn(&Path, &str) -> Result<(), std::io::Error> = mg_asr_core::write_text_atomic;
    let _: fn() -> PathBuf = mg_asr_core::default_save_path;
}
