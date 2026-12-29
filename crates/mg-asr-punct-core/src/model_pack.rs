//! Optional post-processing model pack manifest loading and validation.
//!
//! A "pack" is a directory containing a `manifest.toml` (acquisition record:
//! version, license, and per-file SHA-256 checksums) plus the model assets it
//! describes. This module reads and validates that record for the optional
//! Persian punctuation pack. It never reads, writes, or includes transcript
//! text, secrets, or any content beyond the local pack files.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

use serde::Deserialize;

use crate::error::PostError;

/// Manifest filename inside a model pack directory.
pub const MANIFEST_FILE_NAME: &str = "manifest.toml";
/// ONNX model filename consumed by token-classification packs.
pub const MODEL_FILE_NAME: &str = "model.onnx";
/// Tokenizer filename consumed by token-classification packs.
pub const TOKENIZER_FILE_NAME: &str = "tokenizer.json";
/// Optional generated labels file (derived from `manifest.toml` `[labels]`).
pub const LABELS_FILE_NAME: &str = "labels.json";

/// Minimum supported `[package] version` in `manifest.toml`.
pub const MIN_MANIFEST_VERSION: u64 = 1;
/// Maximum supported `[package] version` in `manifest.toml`.
pub const MAX_MANIFEST_VERSION: u64 = 1;

/// A validated model pack manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPack {
    /// `[package] version` (must be in [`MIN_MANIFEST_VERSION`]..=[`MAX_MANIFEST_VERSION`]).
    pub version: u64,
    /// `[package] license` identifier (must be non-empty).
    pub license: String,
    /// Label index -> rendered mark string. Index `0` (and any label whose mark
    /// is recorded as `"0"`) maps to `None` ("no mark").
    pub labels: Vec<Option<String>>,
    /// Declared files with their recorded checksums and required flags.
    pub files: Vec<PackFile>,
}

/// One declared file inside a pack manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackFile {
    pub name: String,
    pub sha256: Option<String>,
    pub required: bool,
}

#[derive(Debug, Deserialize)]
struct RawManifest {
    package: RawPackage,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    files: Vec<RawFile>,
}

#[derive(Debug, Deserialize)]
struct RawPackage {
    version: Option<u64>,
    license: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawFile {
    name: String,
    sha256: Option<String>,
    #[serde(default = "default_true")]
    required: bool,
}

fn default_true() -> bool {
    true
}

/// Parse a `manifest.toml` source string into a validated [`ModelPack`].
///
/// Missing or unparseable manifests, an absent/out-of-range `[package] version`,
/// a missing/empty license, missing required `model.onnx`/`tokenizer.json`
/// entries, or a missing/malformed SHA-256 for any required file return
/// [`PostError::ModelLoad`]. Error messages never include transcript text (they
/// only describe pack metadata).
pub fn parse_manifest(src: &str) -> Result<ModelPack, PostError> {
    let raw: RawManifest = toml::from_str(src)
        .map_err(|err| PostError::ModelLoad(format!("manifest.toml parse failed: {err}")))?;

    let version = raw.package.version.ok_or_else(|| {
        PostError::ModelLoad("manifest.toml is missing [package] version".to_owned())
    })?;
    if !(MIN_MANIFEST_VERSION..=MAX_MANIFEST_VERSION).contains(&version) {
        return Err(PostError::ModelLoad(format!(
            "manifest.toml [package] version {version} is unsupported (supported {MIN_MANIFEST_VERSION}..={MAX_MANIFEST_VERSION})"
        )));
    }
    let license = raw
        .package
        .license
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty())
        .ok_or_else(|| {
            PostError::ModelLoad("manifest.toml is missing [package] license".to_owned())
        })?;

    let labels = parse_labels(&raw.labels)?;
    let files: Vec<PackFile> = raw
        .files
        .into_iter()
        .map(|f| PackFile {
            name: f.name,
            sha256: f
                .sha256
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            required: f.required,
        })
        .collect();

    for required_name in [MODEL_FILE_NAME, TOKENIZER_FILE_NAME] {
        let Some(file) = files.iter().find(|file| file.name == required_name) else {
            return Err(PostError::ModelLoad(format!(
                "manifest.toml must declare required file {required_name}"
            )));
        };
        if !file.required {
            return Err(PostError::ModelLoad(format!(
                "manifest.toml entry {required_name} must be required = true"
            )));
        }
    }
    for file in &files {
        if !file.required {
            continue;
        }
        let Some(sha256) = &file.sha256 else {
            return Err(PostError::ModelLoad(format!(
                "manifest.toml required file {} is missing sha256",
                file.name
            )));
        };
        if !is_valid_sha256(sha256) {
            return Err(PostError::ModelLoad(format!(
                "manifest.toml required file {} has invalid sha256",
                file.name
            )));
        }
    }

    Ok(ModelPack {
        version,
        license,
        labels,
        files,
    })
}

fn is_valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Load and parse `manifest.toml` from `model_dir` without touching model files.
pub fn load_manifest(model_dir: &Path) -> Result<ModelPack, PostError> {
    let path = model_dir.join(MANIFEST_FILE_NAME);
    let src = std::fs::read_to_string(&path)
        .map_err(|err| PostError::ModelLoad(format!("cannot read {}: {err}", path.display())))?;
    parse_manifest(&src)
}

/// Validate a pack directory's manifest and required files without hashing
/// their contents: parse `manifest.toml` and verify every `required` file
/// exists as a non-empty regular file. Used by the parent process before
/// lazily spawning the worker; the worker performs full checksum validation
/// once with [`validate_pack`] at startup.
pub fn validate_pack_files(model_dir: &Path) -> Result<ModelPack, PostError> {
    let pack = load_manifest(model_dir)?;
    check_model_file(&model_dir.join(MODEL_FILE_NAME), MODEL_FILE_NAME)?;
    check_model_file(&model_dir.join(TOKENIZER_FILE_NAME), TOKENIZER_FILE_NAME)?;
    for file in &pack.files {
        if file.required {
            check_model_file(&model_dir.join(&file.name), &file.name)?;
        }
    }
    Ok(pack)
}

/// Validate a pack directory: parse its manifest, verify every `required` file
/// exists, is non-empty, and matches its recorded SHA-256. Every required
/// manifest entry must carry a valid SHA-256 (enforced by [`parse_manifest`]).
/// Returns the parsed [`ModelPack`]. The worker calls this once when it starts;
/// the parent only uses [`validate_pack_files`] to avoid hashing the same model
/// files twice.
pub fn validate_pack(model_dir: &Path) -> Result<ModelPack, PostError> {
    let pack = validate_pack_files(model_dir)?;
    for file in &pack.files {
        if !file.required {
            continue;
        }
        let Some(sha256) = &file.sha256 else {
            return Err(PostError::ModelLoad(format!(
                "{} is missing a required sha256",
                file.name
            )));
        };
        let path = model_dir.join(&file.name);
        let actual = sha256_file(&path, &file.name)?;
        if !actual.eq_ignore_ascii_case(sha256) {
            return Err(PostError::ModelLoad(format!(
                "{} checksum mismatch (expected {sha256}, computed {actual})",
                file.name
            )));
        }
    }
    Ok(pack)
}

/// Resolve labels for a validated pack: prefer a `labels.json` beside the model
/// when present, otherwise use the `[labels]` table from the manifest.
pub fn labels_from_json_or_manifest(
    model_dir: &Path,
    pack: &ModelPack,
) -> Result<Vec<Option<String>>, PostError> {
    let labels_path = model_dir.join(LABELS_FILE_NAME);
    if labels_path.is_file() {
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&labels_path).map_err(|err| {
                PostError::ModelLoad(format!("cannot read {}: {err}", labels_path.display()))
            })?)
            .map_err(|err| PostError::ModelLoad(format!("labels.json parse failed: {err}")))?;
        return parse_labels_json(&raw);
    }
    Ok(pack.labels.clone())
}

/// Generate `labels.json` content for a label table (used by packaging tooling;
/// not required at runtime, which derives labels from the manifest).
pub fn labels_json_content(labels: &[Option<String>]) -> String {
    let mut map = serde_json::Map::new();
    for (idx, mark) in labels.iter().enumerate() {
        let value = match mark {
            Some(mark) => mark.clone(),
            None => "0".to_owned(),
        };
        map.insert(idx.to_string(), serde_json::Value::String(value));
    }
    serde_json::Value::Object(map).to_string()
}

fn parse_labels(map: &BTreeMap<String, String>) -> Result<Vec<Option<String>>, PostError> {
    if map.is_empty() {
        return Ok(Vec::new());
    }
    let mut max_index = 0usize;
    let mut pairs = Vec::with_capacity(map.len());
    for (key, value) in map {
        let index: usize = key.trim().parse().map_err(|_| {
            PostError::ModelLoad(format!("invalid label index {key:?} in manifest [labels]"))
        })?;
        max_index = max_index.max(index);
        pairs.push((index, value.trim().to_owned()));
    }
    let mut labels = vec![None; max_index + 1];
    for (index, value) in pairs {
        labels[index] = if value == "0" { None } else { Some(value) };
    }
    Ok(labels)
}

fn parse_labels_json(value: &serde_json::Value) -> Result<Vec<Option<String>>, PostError> {
    let obj = value.as_object().ok_or_else(|| {
        PostError::ModelLoad("labels.json must be an object of \"index\" -> mark".to_owned())
    })?;
    let as_map: BTreeMap<String, String> = obj
        .iter()
        .map(|(k, v)| {
            let mark = v.as_str().ok_or_else(|| {
                PostError::ModelLoad("labels.json values must be mark strings".to_owned())
            })?;
            Ok((k.clone(), mark.to_owned()))
        })
        .collect::<Result<_, PostError>>()?;
    parse_labels(&as_map)
}

fn check_model_file(path: &Path, label: &str) -> Result<(), PostError> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() && meta.len() > 0 => Ok(()),
        Ok(meta) if !meta.is_file() => Err(PostError::ModelLoad(format!(
            "{label} is not a regular file: {}",
            path.display()
        ))),
        Ok(_) => Err(PostError::ModelLoad(format!(
            "{label} file is empty: {}",
            path.display()
        ))),
        Err(err) => Err(PostError::ModelLoad(format!(
            "cannot access {label} {}: {err}",
            path.display()
        ))),
    }
}

fn sha256_file(path: &Path, label: &str) -> Result<String, PostError> {
    use sha2::{Digest, Sha256};

    let mut file = std::fs::File::open(path)
        .map_err(|err| PostError::ModelLoad(format!("cannot open {label}: {err}")))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|err| PostError::ModelLoad(format!("cannot read {label}: {err}")))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}
