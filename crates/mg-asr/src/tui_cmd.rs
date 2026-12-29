//! `mg-asr tui --embedded` wiring: constructs engine, post-processing resources,
//! session runtime, and the embedded `TuiClient` (`mg_asr_session::EmbeddedClient`).
//!
//! Bare `mg-asr` / `mg-asr tui` without `--embedded` remain a clear placeholder
//! until the D-Bus daemon client lands in Task 3.5.

use std::sync::Arc;

use crossbeam_channel::{Receiver, Sender, unbounded};
use mg_asr_core::paths::{MODEL_ASR_FILE, MODEL_VAD_FILE, resolve_model_dir};
use mg_asr_core::{
    ClientError, InputDevice, Language, RuntimeEvent, SessionSnapshot, StartRequest, TuiClient,
};
use mg_asr_engine::{AsrBackend, EngineHandle, NativeBackend, child_backend_from_env};
use mg_asr_post::{Punctuator, punctuation::english::ENGLISH_PUNCTUATOR_ID};
use mg_asr_session::{EmbeddedClient, PostprocResources, RuntimeHandle};
use mg_asr_tui::{AppMode, AppState, ModelStatus, StatusKind};

use crate::cli::TuiArgs;
use crate::file_cmd::{
    BackendKind, backend_env_value, load_english_punctuator, resolve_backend_kind,
    safe_engine_error,
};

const EMBED_THREADS: u16 = 4;

/// Entry point for `mg-asr tui [--embedded]` and bare `mg-asr`.
pub fn run(args: &TuiArgs) -> Result<(), String> {
    if !args.embedded {
        return Err(
            "attaching `mg-asr tui` to a daemon requires the D-Bus client (Task 3.5); run `mg-asr tui --embedded` for standalone TUI or `mg-asr file` to transcribe a file"
                .to_owned(),
        );
    }

    let env_backend = backend_env_value()?;
    let backend_kind = resolve_backend_kind(args.backend, env_backend.as_deref())?;

    // Load English punctuation once; Persian punctuator stays None until Task 4.2.
    let english: Option<Arc<dyn Punctuator>> = load_english_punctuator(EMBED_THREADS);
    let english_status = if english.is_some() {
        format!("available ({ENGLISH_PUNCTUATOR_ID})")
    } else {
        "unavailable (English punctuation pack not found or failed to load)".to_owned()
    };
    let persian_status = "not enabled (Persian pack lands in Task 4.2)".to_owned();
    let resources = PostprocResources::new(english, None);

    let (client, model_status, startup_error) = match build_runtime_client(backend_kind, resources)
    {
        Ok((embedded, asr_status)) => (
            Box::new(embedded) as Box<dyn TuiClient>,
            ModelStatus {
                asr: asr_status,
                english_punct: english_status,
                persian_punct: persian_status,
            },
            None,
        ),
        Err(reason) => (
            Box::new(UnavailableEngineClient::new(reason.clone())) as Box<dyn TuiClient>,
            ModelStatus {
                asr: format!("unavailable ({reason})"),
                english_punct: english_status,
                persian_punct: persian_status,
            },
            Some(format!(
                "ASR engine not loaded: {reason} (TUI is open; fix models/backend and restart, or press q to quit)"
            )),
        ),
    };

    let mut app = AppState::with_client(client.as_ref(), AppMode::Embedded);
    app.language = args.lang.map(Language::from).unwrap_or(Language::En);
    app.model_status = model_status;
    if let Some(message) = startup_error {
        app.set_status(StatusKind::Error, message);
    }

    // Runs the TUI loop; on return `client` drops, shutting down runtime, capture and engine.
    mg_asr_tui::run(client.as_ref(), app)
}

fn build_runtime_client(
    backend_kind: BackendKind,
    resources: PostprocResources,
) -> Result<(EmbeddedClient, String), String> {
    let (backend, status): (Box<dyn AsrBackend>, String) = match backend_kind {
        BackendKind::Native => {
            let model_dir = resolve_model_dir().ok_or_else(|| {
                format!(
                    "no model directory containing {MODEL_ASR_FILE} and {MODEL_VAD_FILE} found (set MG_ASR_MODEL_DIR)"
                )
            })?;
            let native = NativeBackend::load(&model_dir).map_err(|err| safe_engine_error(&err))?;
            let label = format!("available (native, {})", model_dir.display());
            (Box::new(native) as Box<dyn AsrBackend>, label)
        }
        BackendKind::Child => {
            let child = child_backend_from_env().map_err(|err| safe_engine_error(&err))?;
            (
                Box::new(child) as Box<dyn AsrBackend>,
                "available (child tinyasr-listen-core)".to_owned(),
            )
        }
    };

    let engine = EngineHandle::spawn(backend);
    let runtime = RuntimeHandle::spawn(engine, resources);
    Ok((EmbeddedClient::new(runtime), status))
}

/// Fallback client used when ASR models/backend fail to construct at startup so
/// the TUI still opens, displays the error, and never panics. Start attempts
/// return the non-transcript model/backend error via `ClientError::Unavailable`.
struct UnavailableEngineClient {
    reason: String,
    _keepalive: Sender<RuntimeEvent>,
    rx: Receiver<RuntimeEvent>,
}

impl UnavailableEngineClient {
    fn new(reason: String) -> Self {
        let (tx, rx) = unbounded();
        Self {
            reason,
            _keepalive: tx,
            rx,
        }
    }
}

impl TuiClient for UnavailableEngineClient {
    fn snapshot(&self) -> Result<SessionSnapshot, ClientError> {
        Ok(SessionSnapshot {
            phase: mg_asr_core::SessionPhase::Idle,
            error: Some(self.reason.clone()),
            ..SessionSnapshot::default()
        })
    }

    fn start(&self, _request: StartRequest) -> Result<(), ClientError> {
        Err(ClientError::Unavailable(self.reason.clone()))
    }

    fn stop(&self) -> Result<(), ClientError> {
        Ok(())
    }

    fn cancel(&self) -> Result<(), ClientError> {
        Ok(())
    }

    fn copy_last(&self) -> Result<(), ClientError> {
        Err(ClientError::Unavailable(
            "clipboard sink is not configured (wired in Task 2.4)".to_owned(),
        ))
    }

    fn list_inputs(&self) -> Result<Vec<InputDevice>, ClientError> {
        mg_asr_audio::list_inputs().map_err(|err| ClientError::Unavailable(err.to_string()))
    }

    fn subscribe(&self) -> Result<Receiver<RuntimeEvent>, ClientError> {
        Ok(self.rx.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_embedded_tui_is_a_clear_placeholder_until_task_3_5() {
        let args = TuiArgs::default();
        let err = run(&args).expect_err("bare tui is a placeholder until Task 3.5");
        assert!(err.contains("--embedded"), "unexpected message: {err}");
        assert!(!err.contains("PANIC"));
    }

    #[test]
    fn unavailable_engine_client_opens_cleanly_and_reports_start_error() {
        let client = UnavailableEngineClient::new("model files missing".to_owned());
        let snap = client.snapshot().expect("snapshot ok");
        assert_eq!(snap.phase, mg_asr_core::SessionPhase::Idle);
        assert_eq!(snap.error.as_deref(), Some("model files missing"));

        let req = StartRequest {
            language: Language::En,
            input: mg_asr_core::InputSource::Microphone { device: None },
            postproc: mg_asr_core::PostprocSettings::default(),
            engine: mg_asr_core::EngineSettings::default(),
            delivery: mg_asr_core::DeliveryIntent::None,
        };
        let err = client.start(req).expect_err("start fails with model error");
        assert!(matches!(err, ClientError::Unavailable(ref m) if m == "model files missing"));
        client.stop().unwrap();
        client.cancel().unwrap();
        // Subscription stays connected (does not spin on disconnect) and quiet.
        let rx = client.subscribe().unwrap();
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(10))
                .is_err()
        );
    }
}
