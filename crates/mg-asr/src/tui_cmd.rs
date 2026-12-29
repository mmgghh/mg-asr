//! TUI entry wiring:
//! - `mg-asr tui --embedded`: standalone Phase 2 embedded TUI (own `RuntimeHandle`,
//!   `mg_asr_session::EmbeddedClient`, no daemon or D-Bus required).
//! - Bare `mg-asr` / `mg-asr tui` (Task 3.5): attached TUI over D-Bus via desktop
//!   `mg_asr_desktop::DbusClient`. Starts/ensures the daemon BEFORE raw mode is
//!   enabled, `q` only detaches, `d` cancels, and quitting leaves daemon running.

use std::sync::Arc;

use crossbeam_channel::{Receiver, Sender, unbounded};
use mg_asr_core::paths::{MODEL_ASR_FILE, MODEL_VAD_FILE, config_path, resolve_model_dir};
use mg_asr_core::{
    ClientError, ClipboardSink, Config, InputDevice, Language, RuntimeEvent, SessionSnapshot,
    StartRequest, TuiClient, load_config_from,
};
use mg_asr_desktop::clipboard::system_clipboard;
use mg_asr_engine::{AsrBackend, EngineHandle, NativeBackend, child_backend_from_env};
use mg_asr_post::{
    Punctuator, punctuation::english::ENGLISH_PUNCTUATOR_ID,
    punctuation::persian::PERSIAN_PUNCTUATOR_ID,
};
use mg_asr_session::{EmbeddedClient, PostprocResources, RuntimeHandle};
use mg_asr_tui::{AppMode, AppState, ModelStatus, StatusKind, default_save_handler};

use crate::cli::TuiArgs;
use crate::file_cmd::{
    BackendKind, backend_env_value, load_english_punctuator, load_persian_punctuator,
    resolve_backend_kind, safe_engine_error,
};

const EMBED_THREADS: u16 = 4;

/// Load startup config safely from the XDG config path; failures fall back to
/// schema defaults so the TUI always opens.
fn load_startup_config() -> Config {
    load_config_from(&config_path())
        .map(|(config, _warnings)| config)
        .unwrap_or_default()
}

/// Seed next-session TUI draft settings from loaded config for both embedded
/// and attached modes. `--lang` overrides only the draft language.
fn apply_config_draft(app: &mut AppState, config: &Config, lang_override: Option<Language>) {
    app.language = lang_override.unwrap_or(config.general.language);
    app.input = config.input.to_source();
    app.postproc = config.postproc;
    app.engine = config.engine;
}

/// Entry point for `mg-asr tui [--embedded]` and bare `mg-asr`.
pub fn run(args: &TuiArgs) -> Result<(), String> {
    if !args.embedded {
        return run_attached(args);
    }

    let config = load_startup_config();
    let env_backend = backend_env_value()?;
    let backend_kind = resolve_backend_kind(args.backend, env_backend.as_deref())?;

    // Detect desktop clipboard once (non-blocking: only checks XDG_SESSION_TYPE and PATH).
    // If unavailable, TUI still opens and Copy reports the clear reason in status.
    let (clipboard_sink, clipboard_unavailable_reason) = match system_clipboard() {
        Ok(sink) => (Some(sink), None),
        Err(err) => (None, Some(err.to_string())),
    };

    // Load English punctuation once; load the optional Persian punctuation pack
    // once when present (off by default; the TUI toggle gates it for next Start).
    let english: Option<Arc<dyn Punctuator>> = load_english_punctuator(EMBED_THREADS);
    let persian: Option<Arc<dyn Punctuator>> = load_persian_punctuator(EMBED_THREADS);
    let english_status = if english.is_some() {
        format!("available ({ENGLISH_PUNCTUATOR_ID})")
    } else {
        "unavailable (English punctuation pack not found or failed to load)".to_owned()
    };
    let persian_available = persian.is_some();
    let persian_status = if persian_available {
        format!("available ({PERSIAN_PUNCTUATOR_ID})")
    } else {
        "not installed".to_owned()
    };
    let resources = PostprocResources::new(english, persian);

    let (client, model_status, startup_error) = match build_runtime_client(
        backend_kind,
        resources,
        clipboard_sink.clone(),
    ) {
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
    apply_config_draft(&mut app, &config, args.lang.map(Language::from));
    app.model_status = model_status;
    app.persian_punct_available = persian_available;
    configure_export_handlers(&mut app, clipboard_sink, clipboard_unavailable_reason);
    if let Some(message) = startup_error {
        app.set_status(StatusKind::Error, message);
    }

    // Runs the TUI loop; on return `client` drops, shutting down runtime, capture and engine.
    mg_asr_tui::run(client.as_ref(), app)
}

/// Attached TUI (`mg-asr` / `mg-asr tui`): connects to daemon over D-Bus first (never
/// entering raw mode until the client is ensured), uses `AppMode::Attached` so `q`
/// only detaches, and leaves the daemon running on quit.
fn run_attached(args: &TuiArgs) -> Result<(), String> {
    let client = crate::commands::connect_or_ensure_client()?;

    // Local clipboard sink honors the TUI's selected Raw/Processed view for Copy.
    let (clipboard_sink, clipboard_unavailable_reason) = match system_clipboard() {
        Ok(sink) => (Some(sink), None),
        Err(err) => (None, Some(err.to_string())),
    };

    let config = load_startup_config();
    let mut app = AppState::with_client(&client, AppMode::Attached);
    apply_config_draft(&mut app, &config, args.lang.map(Language::from));
    if let Ok(doctor_json) = client.doctor()
        && let Some((ms, persian_available)) = model_status_from_doctor_json(&doctor_json)
    {
        app.model_status = ms;
        app.persian_punct_available = persian_available;
    }
    configure_export_handlers(&mut app, clipboard_sink, clipboard_unavailable_reason);

    mg_asr_tui::run(&client, app)
}

fn model_status_from_doctor_json(raw: &str) -> Option<(ModelStatus, bool)> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    if !value.is_object() {
        return None;
    }
    let models_available = value
        .get("models")
        .and_then(|m| m.get("available"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let asr = if models_available {
        "available (daemon model dir)".to_owned()
    } else {
        "missing on daemon (set MG_ASR_MODEL_DIR)".to_owned()
    };
    let postproc = value.get("postproc");
    let english_loaded = postproc
        .and_then(|p| p.get("english_loaded"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let english_pack = postproc
        .and_then(|p| p.get("english_pack_available"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let persian_loaded = postproc
        .and_then(|p| p.get("persian_loaded"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let persian_pack = postproc
        .and_then(|p| p.get("persian_pack_available"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let english_punct = if english_loaded {
        "available (loaded by daemon)".to_owned()
    } else if english_pack {
        "available (pack found on daemon)".to_owned()
    } else {
        "unavailable on daemon (English punctuation pack not found)".to_owned()
    };
    let persian_available = persian_loaded || persian_pack;
    let persian_punct = if persian_loaded {
        "available (daemon ready; worker starts on demand)".to_owned()
    } else if persian_pack {
        "available (pack found on daemon)".to_owned()
    } else {
        "not installed".to_owned()
    };
    Some((
        ModelStatus {
            asr,
            english_punct,
            persian_punct,
        },
        persian_available,
    ))
}

/// Wire explicit TUI Save and Copy actions to atomic export and the system clipboard.
///
/// Save writes only the chosen file after TUI prompt/overwrite confirmation (no
/// hidden history). Copy passes the currently selected view text (Processed by
/// default, Raw after Tab) to `ClipboardSink` on stdin. When clipboard is
/// unavailable, Copy and Save + Copy report the clear reason in status while Save
/// and the rest of the TUI continue working.
fn configure_export_handlers(
    app: &mut AppState,
    clipboard: Option<Arc<dyn ClipboardSink>>,
    unavailable_reason: Option<String>,
) {
    app.default_save_path = mg_asr_core::default_save_path();
    app.set_save_handler(Some(default_save_handler()));
    app.set_copy_handler(Some(Arc::new(move |text: &str| match &clipboard {
        Some(sink) => sink.copy(text),
        None => Err(unavailable_reason
            .clone()
            .unwrap_or_else(|| "clipboard unavailable: no clipboard backend detected".to_owned())),
    })));
}

fn build_runtime_client(
    backend_kind: BackendKind,
    resources: PostprocResources,
    clipboard: Option<Arc<dyn ClipboardSink>>,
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
    let client = match clipboard {
        Some(sink) => EmbeddedClient::new(runtime).with_clipboard_sink(sink),
        None => EmbeddedClient::new(runtime),
    };
    Ok((client, status))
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
            "no transcript available to copy because the session engine is unavailable".to_owned(),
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
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use mg_asr_core::{SessionPhase, SessionSnapshot};
    use std::path::Path;
    use std::sync::Mutex;

    struct FakeSink {
        copied: Mutex<Vec<String>>,
        fail_with: Option<String>,
    }

    impl ClipboardSink for FakeSink {
        fn copy(&self, text: &str) -> Result<(), String> {
            if let Some(err) = &self.fail_with {
                return Err(err.clone());
            }
            self.copied.lock().unwrap().push(text.to_owned());
            Ok(())
        }
    }

    #[test]
    fn attached_model_status_parses_daemon_doctor_json_without_leaking() {
        let raw = serde_json::json!({
            "models": {"available": true, "engine_loaded": false},
            "postproc": {
                "english_pack_available": true,
                "english_loaded": false,
                "persian_pack_available": true,
                "persian_loaded": false
            }
        })
        .to_string();
        let (ms, persian_available) =
            model_status_from_doctor_json(&raw).expect("doctor model status");
        assert!(ms.asr.contains("daemon"));
        assert!(ms.english_punct.contains("pack found"));
        assert!(ms.persian_punct.contains("pack found"));
        assert!(persian_available);
        assert!(model_status_from_doctor_json("not json").is_none());
        assert!(model_status_from_doctor_json("[]").is_none());

        let no_persian = serde_json::json!({
            "models": {"available": false, "engine_loaded": false},
            "postproc": {"english_pack_available": false, "english_loaded": false}
        })
        .to_string();
        let (ms2, persian2) =
            model_status_from_doctor_json(&no_persian).expect("doctor without persian");
        assert!(!persian2);
        assert!(ms2.persian_punct.contains("not installed"));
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

        // CopyLast fallback reports clear non-transcript unavailability (no Task 2.4 placeholder text).
        let copy_err = client.copy_last().unwrap_err();
        assert!(matches!(copy_err, ClientError::Unavailable(ref m) if m.contains("transcript")));
        assert!(!copy_err.to_string().contains("Task 2.4"));
    }

    #[test]
    fn config_draft_seeding_honors_language_input_postproc_and_engine_in_both_modes() {
        struct RecordingClient {
            starts: Mutex<Vec<StartRequest>>,
        }
        impl TuiClient for RecordingClient {
            fn snapshot(&self) -> Result<SessionSnapshot, ClientError> {
                Ok(SessionSnapshot::default())
            }
            fn start(&self, request: StartRequest) -> Result<(), ClientError> {
                self.starts.lock().unwrap().push(request);
                Ok(())
            }
            fn stop(&self) -> Result<(), ClientError> {
                Ok(())
            }
            fn cancel(&self) -> Result<(), ClientError> {
                Ok(())
            }
            fn copy_last(&self) -> Result<(), ClientError> {
                Ok(())
            }
            fn list_inputs(&self) -> Result<Vec<InputDevice>, ClientError> {
                Ok(Vec::new())
            }
            fn subscribe(&self) -> Result<Receiver<RuntimeEvent>, ClientError> {
                Err(ClientError::Unavailable("not used".to_owned()))
            }
        }

        let mut config = Config::default();
        config.general.language = Language::Fa;
        config
            .input
            .update_from_source(&mg_asr_core::InputSource::SystemOutput {
                sink: Some("configured-sink.monitor".to_owned()),
            });
        config.postproc.enabled = false;
        config.postproc.normalize = false;
        config.engine = mg_asr_core::EngineSettings {
            threads: None,
            beam: 7,
            low_cpu: true,
        };

        let client = RecordingClient {
            starts: Mutex::new(Vec::new()),
        };
        let mut app = AppState::with_client(&client, AppMode::Attached);
        apply_config_draft(&mut app, &config, None);
        assert_eq!(app.language, Language::Fa);
        assert_eq!(
            app.input,
            mg_asr_core::InputSource::SystemOutput {
                sink: Some("configured-sink.monitor".to_owned())
            }
        );
        assert_eq!(app.postproc, config.postproc);
        assert_eq!(app.engine, config.engine);

        // Attached start sends the configured draft, never clobbering configured input/postproc.
        app.handle_key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            &client,
        );
        let starts = client.starts.lock().unwrap();
        assert_eq!(starts.len(), 1);
        assert_eq!(starts[0].language, Language::Fa);
        assert_eq!(starts[0].input, app.input);
        assert_eq!(starts[0].postproc, config.postproc);
        assert_eq!(starts[0].engine, config.engine);
        assert!(!starts[0].postproc.enabled);
        drop(starts);

        // `--lang` overrides only language; input/postproc/engine still come from config.
        let mut embedded_app = AppState::with_client(&client, AppMode::Embedded);
        apply_config_draft(&mut embedded_app, &config, Some(Language::En));
        assert_eq!(embedded_app.language, Language::En);
        assert_eq!(embedded_app.input, app.input);
        assert_eq!(embedded_app.postproc, config.postproc);
        assert_eq!(embedded_app.engine, config.engine);
    }

    #[test]
    fn export_handlers_wire_selected_view_and_atomic_save_with_fake_sink() {
        let client = UnavailableEngineClient::new("not running".to_owned());
        let mut app = AppState::with_client(&client, AppMode::Embedded);
        app.apply_snapshot(SessionSnapshot {
            phase: SessionPhase::Finished,
            raw_text: "raw selected words".to_owned(),
            processed_text: "Processed selected words.".to_owned(),
            ..SessionSnapshot::default()
        });

        let sink = Arc::new(FakeSink {
            copied: Mutex::new(Vec::new()),
            fail_with: None,
        });
        configure_export_handlers(&mut app, Some(sink.clone()), None);

        // Copy defaults to Processed view via sink.
        app.handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
            &client,
        );
        assert_eq!(
            sink.copied.lock().unwrap().as_slice(),
            &["Processed selected words.".to_owned()]
        );

        // Tab -> Raw view Copy uses selected view text.
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &client);
        app.handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
            &client,
        );
        assert_eq!(
            sink.copied.lock().unwrap().last().unwrap(),
            "raw selected words"
        );

        // Save via Save+Copy writes chosen file atomically and reports both.
        let dir =
            std::env::temp_dir().join(format!("mg-asr-tui-cmd-wire-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target: &Path = &dir.join("chosen.txt");
        app.default_save_path = target.to_path_buf();
        app.handle_key(
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE),
            &client,
        );
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &client);
        assert_eq!(
            std::fs::read_to_string(target).unwrap(),
            "raw selected words"
        );
        assert_eq!(app.status_kind, StatusKind::Success);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unavailable_clipboard_keeps_tui_and_save_working_with_clear_status() {
        let client = UnavailableEngineClient::new("not running".to_owned());
        let mut app = AppState::with_client(&client, AppMode::Embedded);
        app.apply_snapshot(SessionSnapshot {
            phase: SessionPhase::Finished,
            raw_text: "private raw".to_owned(),
            processed_text: "Private processed.".to_owned(),
            ..SessionSnapshot::default()
        });
        configure_export_handlers(
            &mut app,
            None,
            Some("clipboard unavailable: test session has no display".to_owned()),
        );

        app.handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
            &client,
        );
        assert_eq!(app.status_kind, StatusKind::Error);
        let status = app.status_message.clone().unwrap_or_default();
        assert!(status.contains("unavailable"), "{status}");
        assert!(!status.contains("Private processed"));
        assert!(!app.should_quit);

        // Save + Copy still saves file and reports both results.
        let dir = std::env::temp_dir().join(format!(
            "mg-asr-tui-cmd-unavail-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        app.default_save_path = dir.join("keep.txt");
        app.handle_key(
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE),
            &client,
        );
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &client);
        assert_eq!(
            std::fs::read_to_string(dir.join("keep.txt")).unwrap(),
            "Private processed."
        );
        assert_eq!(app.status_kind, StatusKind::Error);
        let status = app.status_message.unwrap_or_default();
        assert!(
            status.contains("Saved") && status.contains("unavailable"),
            "{status}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
