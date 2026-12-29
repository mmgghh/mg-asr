//! Atomic `0600` RemoteDesktop restore-token store.
//!
//! Default path is `mg_asr_core::state_dir()/remote-desktop.token` (i.e.
//! `$XDG_STATE_HOME/mg-asr/remote-desktop.token`, falling back to
//! `$HOME/.local/state/mg-asr/remote-desktop.token`) inside a `0700` state dir.
//!
//! Security properties:
//! - Restore tokens are single-use capability credentials: they are never logged,
//!   formatted by `Debug` (via [`RestoreToken`]'s redacted `Debug`), or included in
//!   error strings.
//! - Loads refuse symlinks, non-regular files, oversized files (> 4 KiB read cap),
//!   invalid UTF-8, and control characters. Corrupt/old content is reported as
//!   [`TokenLoadOutcome::InvalidIgnored`] so callers perform at most ONE fresh
//!   consent request (never a prompt loop).
//! - Saves/rotations write a fresh `0600` temp file in the same directory, `fsync`
//!   it, atomically `rename` over the destination (replacing any symlink itself
//!   rather than writing through it), set `0600`, and fsync the parent directory.
//!   Read-back and mode verification confirm the result.

use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};

pub use crate::probe::{RestoreToken, TokenLoadOutcome};
use crate::probe::{load_restore_token, save_restore_token, verify_saved_token};

pub use crate::probe::MAX_TOKEN_BYTES;

/// Exact token filename required by Task 3.4.
pub const TOKEN_FILE_NAME: &str = "remote-desktop.token";

/// Store for the RemoteDesktop restore token with atomic `0600` rotation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreTokenStore {
    path: PathBuf,
}

impl RestoreTokenStore {
    /// Store at `state_dir()/remote-desktop.token`.
    ///
    /// Computes the exact `state_dir()` path without creating directories until
    /// `save()` (which creates/verifies a `0700` directory).
    pub fn new() -> Self {
        let xdg = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from);
        let home = std::env::var_os("HOME").map(PathBuf::from);
        Self {
            path: mg_asr_core::state_dir_from(xdg.as_deref(), home.as_deref())
                .join(TOKEN_FILE_NAME),
        }
    }

    /// Store inside an explicit state directory (`dir/remote-desktop.token`).
    /// Useful for tests and callers that already resolved a private directory.
    pub fn in_dir(dir: impl AsRef<Path>) -> Self {
        Self {
            path: dir.as_ref().join(TOKEN_FILE_NAME),
        }
    }

    /// Store at an explicit full file path (tests/custom state locations).
    pub fn with_path(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Full path of the token file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load the token without following symlinks or reading unbounded data.
    ///
    /// Returns `Ok(TokenLoadOutcome::Missing)` when absent,
    /// `Ok(TokenLoadOutcome::Loaded(token))` for a well-formed token, and
    /// `Ok(TokenLoadOutcome::InvalidIgnored(reason))` (fixed non-token reason) for
    /// symlinks, non-regular files, oversize, or invalid characters.
    pub fn load(&self) -> io::Result<TokenLoadOutcome> {
        load_restore_token(&self.path)
    }

    /// Convenience wrapper returning `Some(token)` only for a valid stored token.
    pub fn load_token(&self) -> Option<RestoreToken> {
        match self.load() {
            Ok(TokenLoadOutcome::Loaded(token)) => Some(token),
            _ => None,
        }
    }

    /// Atomically persist `token` with mode `0600` in a `0700` state directory,
    /// then verify mode `0600` and exact content read-back.
    ///
    /// Empty, whitespace-padded, oversized (> 4 KiB), or control-containing tokens
    /// are refused with `ErrorKind::InvalidInput` and never touch the existing file.
    pub fn save(&self, token: impl AsRef<str>) -> io::Result<()> {
        let raw = token.as_ref();
        if raw.trim() != raw {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to save restore token with leading/trailing whitespace",
            ));
        }
        let token = RestoreToken::new(raw).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to save empty, oversized, or control-containing restore token",
            )
        })?;
        let mode = save_restore_token(&self.path, &token)?;
        if !verify_saved_token(&self.path, &token, mode) {
            return Err(io::Error::other(
                "restore token failed mode 0600 / content read-back verification",
            ));
        }
        Ok(())
    }

    /// Atomically rotate the stored token to `new_token` (same guarantees as [`Self::save`]).
    pub fn rotate(&self, new_token: impl AsRef<str>) -> io::Result<()> {
        self.save(new_token)
    }

    /// Remove the token file if present. Never follows symlinks (`remove_file`).
    pub fn clear(&self) -> io::Result<()> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Non-secret 64-bit fingerprint of the current token file state used only
    /// in memory to detect external token-file changes before reusing a cached
    /// session. Never logged or serialized.
    pub(crate) fn fingerprint(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        match fs::read(&self.path) {
            Ok(bytes) => {
                1u8.hash(&mut hasher);
                bytes.hash(&mut hasher);
            }
            Err(err) => {
                0u8.hash(&mut hasher);
                err.kind().to_string().hash(&mut hasher);
            }
        }
        hasher.finish()
    }
}

impl Default for RestoreTokenStore {
    fn default() -> Self {
        Self::new()
    }
}
