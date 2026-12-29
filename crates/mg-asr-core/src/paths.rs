//! XDG path resolution shared by the engine, session runtime, and UI.
//!
//! Model discovery follows the global constraints:
//! `MG_ASR_MODEL_DIR`, `$XDG_DATA_HOME/mg-asr/models/` (falling back to
//! `$HOME/.local/share/mg-asr/models/`), `/usr/share/mg-asr/models`, then
//! `/usr/local/share/tinyasr/models`.

use std::path::{Path, PathBuf};

/// Environment variable that overrides model directory discovery.
pub const MODEL_DIR_ENV: &str = "MG_ASR_MODEL_DIR";

/// Recognizer model file expected in every model directory.
pub const MODEL_ASR_FILE: &str = "en-fa.tzf";

/// VAD model file expected in every model directory.
pub const MODEL_VAD_FILE: &str = "silero_vad.onnx";

/// Files a candidate model directory must contain to be selected.
pub const REQUIRED_MODEL_FILES: [&str; 2] = [MODEL_ASR_FILE, MODEL_VAD_FILE];

/// Model directory candidates in global resolution order.
pub fn model_dir_candidates() -> Vec<PathBuf> {
    let model_dir = std::env::var_os(MODEL_DIR_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let xdg_data_home = std::env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    model_dir_candidates_from(
        model_dir.as_deref(),
        xdg_data_home.as_deref(),
        home.as_deref(),
    )
}

/// Candidate order from explicit environment values, without touching process state.
pub fn model_dir_candidates_from(
    model_dir: Option<&Path>,
    xdg_data_home: Option<&Path>,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut candidates = Vec::with_capacity(4);
    if let Some(dir) = model_dir {
        candidates.push(dir.to_path_buf());
    }
    let data_home = xdg_data_home
        .map(Path::to_path_buf)
        .or_else(|| home.map(|dir| dir.join(".local").join("share")));
    if let Some(data_home) = data_home {
        candidates.push(data_home.join("mg-asr").join("models"));
    }
    candidates.push(PathBuf::from("/usr/share/mg-asr/models"));
    candidates.push(PathBuf::from("/usr/local/share/tinyasr/models"));
    candidates
}

/// Whether `dir` contains every required model file.
pub fn dir_has_required_models(dir: &Path) -> bool {
    REQUIRED_MODEL_FILES
        .iter()
        .all(|name| dir.join(name).is_file())
}

/// First candidate directory containing all required model files.
pub fn resolve_model_dir_from(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates
        .iter()
        .find(|dir| dir_has_required_models(dir))
        .cloned()
}

/// First model directory in global resolution order containing required files.
pub fn resolve_model_dir() -> Option<PathBuf> {
    resolve_model_dir_from(&model_dir_candidates())
}

/// Resolve `name` inside the first model directory with required files.
pub fn resolve_model_file_from(candidates: &[PathBuf], name: impl AsRef<Path>) -> Option<PathBuf> {
    resolve_model_dir_from(candidates).map(|dir| dir.join(name.as_ref()))
}

/// Resolve `name` inside the selected model directory.
pub fn resolve_model_file(name: impl AsRef<Path>) -> Option<PathBuf> {
    resolve_model_file_from(&model_dir_candidates(), name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "mg-asr-paths-test-{}-{id}-{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn candidates_follow_global_resolution_order() {
        assert_eq!(
            model_dir_candidates_from(
                Some(Path::new("/custom/models")),
                Some(Path::new("/xdg-data")),
                Some(Path::new("/home/user")),
            ),
            vec![
                PathBuf::from("/custom/models"),
                PathBuf::from("/xdg-data/mg-asr/models"),
                PathBuf::from("/usr/share/mg-asr/models"),
                PathBuf::from("/usr/local/share/tinyasr/models"),
            ]
        );
        assert_eq!(
            model_dir_candidates_from(None, None, Some(Path::new("/home/user"))),
            vec![
                PathBuf::from("/home/user/.local/share/mg-asr/models"),
                PathBuf::from("/usr/share/mg-asr/models"),
                PathBuf::from("/usr/local/share/tinyasr/models"),
            ]
        );
        assert_eq!(
            model_dir_candidates_from(None, None, None),
            vec![
                PathBuf::from("/usr/share/mg-asr/models"),
                PathBuf::from("/usr/local/share/tinyasr/models"),
            ]
        );
    }

    #[test]
    fn resolver_selects_first_directory_with_all_required_files() {
        let root = temp_dir("resolve");
        let incomplete = root.join("incomplete");
        let complete = root.join("complete");
        let later = root.join("later");
        for dir in [&incomplete, &complete, &later] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(incomplete.join(MODEL_ASR_FILE), b"").unwrap();
        for dir in [&complete, &later] {
            fs::write(dir.join(MODEL_ASR_FILE), b"").unwrap();
            fs::write(dir.join(MODEL_VAD_FILE), b"").unwrap();
        }

        let candidates = vec![incomplete, complete.clone(), later];
        assert_eq!(resolve_model_dir_from(&candidates), Some(complete.clone()));
        assert_eq!(
            resolve_model_file_from(&candidates, MODEL_VAD_FILE),
            Some(complete.join(MODEL_VAD_FILE))
        );
        assert_eq!(
            resolve_model_file_from(&candidates, "optional.bin"),
            Some(complete.join("optional.bin"))
        );

        fs::remove_dir_all(&root).unwrap();
    }
}
