//! Resident daemon service state and JSON-over-D-Bus method logic.
//!
//! Owns one `RuntimeHandle` (created lazily or via prewarm after the D-Bus name
//! is acquired), serializes `Start`/`Toggle` transitions, persists last-used
//! language/input/`auto_paste` atomically through `mg-asr-core`'s config store,
//! and bridges runtime events to D-Bus `Event` signals and delivery hooks.
//!
//! Privacy: transcript text never appears in error strings, logs, `Doctor` JSON,
//! or saved config/state files. `CopyLast` only copies text to the clipboard sink.

use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Sender, bounded, select};
use mg_asr_audio::{InputDevice, list_inputs};
use mg_asr_core::paths::{
    MODEL_ASR_FILE, MODEL_VAD_FILE, config_path, model_dir_candidates, resolve_model_dir,
};
use mg_asr_core::{
    ClipboardSink, Config, DeliveryIntent, EngineSettings, InputSource, Language, RuntimeCommand,
    RuntimeEvent, SessionPhase, SessionSnapshot, StartRequest, load_config_from,
    save_config_atomic,
};
use mg_asr_engine::{EngineHandle, NativeBackend, child_backend_from_env};
use mg_asr_post::EnglishPunctuator;
use mg_asr_session::{CaptureFactory, PostprocResources, RuntimeHandle};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::clipboard::{SystemClipboard, find_on_path};
use crate::delivery::{
    DeliveryNotifier, DeliveryStatusInfo, PasteCapability, probe_paste_capability,
    sanitize_error_detail, system_delivery_hooks,
};

type InputLister = Arc<dyn Fn() -> Result<Vec<InputDevice>, String> + Send + Sync>;

/// Hooks for delivering finished session text (Task 3.4: clipboard + opt-in paste).
///
/// The default `DaemonOptions.delivery_hooks` (`None`) installs
/// [`crate::delivery::system_delivery_hooks`] using the resolved clipboard sink.
/// Implementations must never log or include `text` in error/status strings.
pub trait DeliveryHooks: Send + Sync {
    fn on_finished(&self, text: &str, intent: DeliveryIntent);

    fn paste_backend_name(&self) -> String {
        "unavailable".to_owned()
    }

    fn paste_available(&self) -> bool {
        false
    }

    /// Most recent text-free delivery status recorded by the hooks, if any.
    fn last_delivery_status(&self) -> Option<DeliveryStatusInfo> {
        None
    }

    /// Install a text-free delivery notifier (Task 3.5 notification seam).
    fn set_delivery_notifier(&self, _notifier: Arc<dyn DeliveryNotifier>) {}

    /// Cancel any in-flight paste and release delivery resources (idempotent).
    fn shutdown(&self) {}
}

/// Hooks for reporting global-shortcut capability status in `Doctor`.
///
/// Implemented by Task 3.3; default is an unavailable stub.
pub trait ShortcutHooks: Send + Sync {
    fn backend_name(&self) -> String {
        "unavailable".to_owned()
    }

    fn bindings(&self) -> Vec<Value> {
        Vec::new()
    }

    fn available(&self) -> bool {
        false
    }

    /// Non-transcript shortcut warnings (e.g. manual CLI binding instructions).
    fn warnings(&self) -> Vec<String> {
        Vec::new()
    }

    /// Stop background shortcut sources and release grabs/sessions. Idempotent.
    fn shutdown(&self) {}
}

/// `ClipboardSink` that always returns a fixed non-transcript reason.
pub struct UnavailableClipboard {
    reason: String,
}

impl UnavailableClipboard {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl ClipboardSink for UnavailableClipboard {
    fn copy(&self, _text: &str) -> Result<(), String> {
        Err(self.reason.clone())
    }
}

/// Configuration and dependency injection options for `DaemonService` and daemon runners.
pub struct DaemonOptions {
    /// Accepted `--hidden` flag (daemon never opens windows or a TUI).
    pub hidden: bool,
    /// Explicit D-Bus address (tests); `None` uses the session bus environment.
    pub bus_address: Option<String>,
    /// Explicit config file path (tests); `None` uses `config_path()`.
    pub config_path: Option<PathBuf>,
    /// Pre-built engine handle (tests/fake backend); `None` builds backend from env/models.
    pub engine: Option<EngineHandle>,
    /// Injected capture factory; `None` uses `mg-asr-session`'s default audio capture factory.
    pub capture_factory: Option<Arc<dyn CaptureFactory>>,
    /// Pre-loaded post-processing resources; `None` loads English punctuation pack if present.
    pub postproc_resources: Option<PostprocResources>,
    /// Injected clipboard sink; `None` detects `SystemClipboard` once at startup.
    pub clipboard: Option<Arc<dyn ClipboardSink>>,
    /// Display name of an injected clipboard backend for `Doctor`.
    pub clipboard_backend: Option<String>,
    /// Input inventory function; defaults to `mg_asr_audio::list_inputs`.
    pub input_lister: Option<InputLister>,
    /// Delivery hooks (`Finished` handling); `None` auto-wires real clipboard +
    /// session paste backend (`system_delivery_hooks`) sharing `clipboard`.
    pub delivery_hooks: Option<Arc<dyn DeliveryHooks>>,
    /// Shortcut capability hooks (`Doctor`); defaults to unavailable stub.
    pub shortcut_hooks: Option<Arc<dyn ShortcutHooks>>,
    /// Register SIGINT/SIGTERM clean-shutdown flags (`run_daemon` CLI entry; false in `spawn_daemon`).
    pub handle_signals: bool,
    /// Prewarm the session runtime/engine on a background thread after name acquisition.
    pub prewarm_runtime: bool,
    /// Spawn portal host-app identity registration when a graphical session is plausible.
    pub register_host_app: bool,
    /// Spawn global shortcut listeners automatically in the daemon runner when
    /// `shortcut_hooks` was not explicitly injected (`None`). Defaults to `true`.
    pub enable_shortcuts: bool,
}

impl Default for DaemonOptions {
    fn default() -> Self {
        Self {
            hidden: false,
            bus_address: None,
            config_path: None,
            engine: None,
            capture_factory: None,
            postproc_resources: None,
            clipboard: None,
            clipboard_backend: None,
            input_lister: None,
            delivery_hooks: None,
            shortcut_hooks: None,
            handle_signals: true,
            prewarm_runtime: true,
            register_host_app: true,
            enable_shortcuts: true,
        }
    }
}

struct RuntimeParts {
    engine: EngineHandle,
    postproc: PostprocResources,
    capture: Option<Arc<dyn CaptureFactory>>,
}

type RuntimeFactory = Box<dyn FnOnce() -> Result<RuntimeParts, String> + Send>;

struct RuntimeState {
    handle: Option<Arc<RuntimeHandle>>,
    factory: Option<RuntimeFactory>,
    error: Option<String>,
    shutting_down: bool,
    bridge_stop: Option<Sender<()>>,
    bridge_join: Option<JoinHandle<()>>,
}

struct ServiceInner {
    config: Mutex<Config>,
    config_path: PathBuf,
    last_snapshot: Arc<Mutex<SessionSnapshot>>,
    runtime_state: Mutex<RuntimeState>,
    transition_lock: Mutex<()>,
    clipboard: Arc<dyn ClipboardSink>,
    clipboard_backend: String,
    clipboard_available: bool,
    input_lister: InputLister,
    delivery_hooks: Arc<dyn DeliveryHooks>,
    last_copy_last_status: Mutex<Option<DeliveryStatusInfo>>,
    shortcut_hooks: Arc<dyn ShortcutHooks>,
    english_loaded: Arc<AtomicBool>,
    event_tx: UnboundedSender<String>,
    event_rx: Mutex<Option<UnboundedReceiver<String>>>,
    hidden: bool,
}

/// Cloneable handle to the daemon service state and operations.
#[derive(Clone)]
pub struct DaemonService {
    inner: Arc<ServiceInner>,
}

impl std::fmt::Debug for DaemonService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonService")
            .field("config_path", &self.inner.config_path)
            .field("hidden", &self.inner.hidden)
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn non_empty_env(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn save_config_at(path: &Path, config: &Config) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|err| {
            format!(
                "failed to create config directory {}: {err}",
                parent.display()
            )
        })?;
    }
    save_config_atomic(path, config).map_err(|err| err.to_string())
}

fn english_punct_dir() -> Option<PathBuf> {
    if let Some(override_dir) = env::var_os("MG_ASR_EN_PUNCT_DIR").filter(|v| !v.is_empty()) {
        let dir = PathBuf::from(override_dir);
        return EnglishPunctuator::is_available(&dir).then_some(dir);
    }
    for base in model_dir_candidates() {
        let candidate = base.join("en-punctuation");
        if EnglishPunctuator::is_available(&candidate) {
            return Some(candidate);
        }
    }
    let dev_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../models/en-punctuation");
    EnglishPunctuator::is_available(&dev_dir).then_some(dev_dir)
}

fn load_english_punctuator_once(threads: u16) -> Option<Arc<dyn mg_asr_post::Punctuator>> {
    let dir = english_punct_dir()?;
    EnglishPunctuator::load(&dir, threads.max(1))
        .ok()
        .map(|p| Arc::new(p) as Arc<dyn mg_asr_post::Punctuator>)
}

fn build_production_runtime_parts(
    postproc_override: Option<PostprocResources>,
    capture: Option<Arc<dyn CaptureFactory>>,
    config: &Config,
    english_loaded_flag: &AtomicBool,
) -> Result<RuntimeParts, String> {
    let postproc = match postproc_override {
        Some(resources) => {
            english_loaded_flag.store(resources.english.is_some(), Ordering::Relaxed);
            resources
        }
        None => {
            let english = load_english_punctuator_once(config.resolve_threads());
            english_loaded_flag.store(english.is_some(), Ordering::Relaxed);
            PostprocResources::new(english, None)
        }
    };
    let backend_kind = match env::var("MG_ASR_BACKEND") {
        Ok(raw) => match raw.trim() {
            "" | "native" => "native",
            "child" => "child",
            _ => {
                return Err(
                    "invalid MG_ASR_BACKEND value (expected 'native' or 'child')".to_owned(),
                );
            }
        },
        Err(env::VarError::NotPresent) => "native",
        Err(env::VarError::NotUnicode(_)) => {
            return Err("MG_ASR_BACKEND is not valid UTF-8".to_owned());
        }
    };

    let engine = match backend_kind {
        "child" => {
            let child = child_backend_from_env().map_err(|err| {
                format!(
                    "failed to initialize child ASR backend: {}",
                    safe_engine_diag(&err)
                )
            })?;
            EngineHandle::spawn(Box::new(child))
        }
        _ => {
            let model_dir = resolve_model_dir().ok_or_else(|| {
                format!(
                    "no model directory containing {MODEL_ASR_FILE} and {MODEL_VAD_FILE} found (set MG_ASR_MODEL_DIR)"
                )
            })?;
            let native = NativeBackend::load(&model_dir).map_err(|err| {
                format!(
                    "failed to load native ASR models: {}",
                    safe_engine_diag(&err)
                )
            })?;
            EngineHandle::spawn(Box::new(native))
        }
    };

    Ok(RuntimeParts {
        engine,
        postproc,
        capture,
    })
}

fn safe_engine_diag(err: &mg_asr_engine::EngineError) -> String {
    match err {
        mg_asr_engine::EngineError::Backend(_) => {
            "ASR backend error (diagnostic omitted for privacy)".to_owned()
        }
        other => other.to_string(),
    }
}

impl DaemonService {
    pub fn new(options: DaemonOptions) -> Self {
        let config_path = options.config_path.clone().unwrap_or_else(config_path);
        let config = load_config_from(&config_path)
            .map(|(c, _)| c)
            .unwrap_or_else(|_| Config::default());

        let (clipboard, clipboard_backend, clipboard_available) = match options.clipboard {
            Some(sink) => {
                let name = options
                    .clipboard_backend
                    .unwrap_or_else(|| "custom".to_owned());
                (sink, name, true)
            }
            None => match SystemClipboard::detect() {
                Ok(sys) => {
                    let name = sys.backend().tool_name().to_owned();
                    let sink: Arc<dyn ClipboardSink> = Arc::new(sys);
                    (sink, name, true)
                }
                Err(err) => {
                    let msg = err.to_string();
                    (
                        Arc::new(UnavailableClipboard::new(msg)) as Arc<dyn ClipboardSink>,
                        "unavailable".to_owned(),
                        false,
                    )
                }
            },
        };
        let english_loaded_flag = Arc::new(AtomicBool::new(
            options
                .postproc_resources
                .as_ref()
                .is_some_and(|r| r.english.is_some()),
        ));

        let capture = options.capture_factory;
        let postproc_override = options.postproc_resources;
        let initial_engine = options.engine;
        let config_for_factory = config.clone();
        let flag_for_factory = Arc::clone(&english_loaded_flag);
        let factory: RuntimeFactory = Box::new(move || match initial_engine {
            Some(engine) => Ok(RuntimeParts {
                engine,
                postproc: postproc_override.unwrap_or_default(),
                capture,
            }),
            None => build_production_runtime_parts(
                postproc_override,
                capture,
                &config_for_factory,
                &flag_for_factory,
            ),
        });

        let delivery_hooks = options
            .delivery_hooks
            .unwrap_or_else(|| system_delivery_hooks(Arc::clone(&clipboard)));

        let (event_tx, event_rx) = unbounded_channel::<String>();
        Self {
            inner: Arc::new(ServiceInner {
                config: Mutex::new(config),
                config_path,
                last_snapshot: Arc::new(Mutex::new(SessionSnapshot::default())),
                runtime_state: Mutex::new(RuntimeState {
                    handle: None,
                    factory: Some(factory),
                    error: None,
                    shutting_down: false,
                    bridge_stop: None,
                    bridge_join: None,
                }),
                transition_lock: Mutex::new(()),
                clipboard,
                clipboard_backend,
                clipboard_available,
                input_lister: options
                    .input_lister
                    .unwrap_or_else(|| Arc::new(|| list_inputs().map_err(|err| err.to_string()))),
                delivery_hooks,
                last_copy_last_status: Mutex::new(None),
                shortcut_hooks: options
                    .shortcut_hooks
                    .unwrap_or_else(|| Arc::new(DefaultShortcutHooks) as Arc<dyn ShortcutHooks>),
                english_loaded: english_loaded_flag,
                event_tx,
                event_rx: Mutex::new(Some(event_rx)),
                hidden: options.hidden,
            }),
        }
    }

    fn try_runtime(&self) -> Option<Arc<RuntimeHandle>> {
        lock(&self.inner.runtime_state).handle.clone()
    }

    fn current_snapshot(&self) -> SessionSnapshot {
        if let Some(rt) = self.try_runtime() {
            rt.snapshot()
        } else {
            lock(&self.inner.last_snapshot).clone()
        }
    }

    /// Get (building once if necessary) the session runtime handle.
    pub fn ensure_runtime(&self) -> Result<Arc<RuntimeHandle>, String> {
        let mut state = lock(&self.inner.runtime_state);
        if state.shutting_down {
            return Err("session runtime is shutting down".to_owned());
        }
        if let Some(handle) = &state.handle {
            return Ok(Arc::clone(handle));
        }
        if let Some(err) = &state.error {
            return Err(err.clone());
        }
        let Some(factory) = state.factory.take() else {
            return Err("session runtime is not available".to_owned());
        };
        match factory() {
            Ok(parts) => {
                let runtime = match parts.capture {
                    Some(capture) => {
                        RuntimeHandle::spawn_with_capture(parts.engine, parts.postproc, capture)
                    }
                    None => RuntimeHandle::spawn(parts.engine, parts.postproc),
                };
                let runtime = Arc::new(runtime);
                let (stop_tx, join) = spawn_event_bridge(
                    &runtime,
                    self.inner.event_tx.clone(),
                    Arc::clone(&self.inner.last_snapshot),
                    Arc::clone(&self.inner.delivery_hooks),
                );
                state.bridge_stop = Some(stop_tx);
                state.bridge_join = Some(join);
                state.handle = Some(Arc::clone(&runtime));
                Ok(runtime)
            }
            Err(err) => {
                state.error = Some(err.clone());
                Err(err)
            }
        }
    }

    /// Persist and update in-memory config only after atomic write succeeds.
    fn persist_config(&self, next: Config) -> Result<(), String> {
        save_config_at(&self.inner.config_path, &next)?;
        *lock(&self.inner.config) = next;
        Ok(())
    }

    pub fn start(&self, request_json: &str) -> Result<(), String> {
        // Parse into Value first only to detect omitted fields; never include raw
        // values or serde field values in error messages (privacy).
        let value: Value = serde_json::from_str(request_json).map_err(|err| {
            format!(
                "invalid StartRequest JSON syntax (line {}, column {})",
                err.line(),
                err.column()
            )
        })?;
        let mut request: StartRequest = serde_json::from_value(value.clone())
            .map_err(|_| "invalid StartRequest JSON (unexpected field type or value)".to_owned())?;
        let _guard = lock(&self.inner.transition_lock);
        let runtime = self.ensure_runtime()?;
        let phase = runtime.snapshot().phase;
        match phase {
            SessionPhase::Listening => {
                return Err(
                    "a session is already active (listening); stop or cancel it first".to_owned(),
                );
            }
            SessionPhase::Finishing => {
                return Err(
                    "a session is already active (finishing); wait for it to finish".to_owned(),
                );
            }
            SessionPhase::Idle | SessionPhase::Finished | SessionPhase::Error => {}
        }

        let mut next_cfg = lock(&self.inner.config).clone();
        // Config supplies post-processing and engine defaults unless request overrides.
        if value.get("postproc").is_none() {
            request.postproc = next_cfg.postproc;
        }
        if value.get("engine").is_none() {
            request.engine = next_cfg.engine;
        }
        if request.engine.threads.is_none() {
            request.engine.threads = Some(next_cfg.resolve_threads());
        }
        next_cfg.general.language = request.language;
        apply_input_to_config(&mut next_cfg, &request.input);
        self.persist_config(next_cfg)?;

        runtime
            .command(RuntimeCommand::Start(request))
            .map_err(|err| err.to_string())
    }

    pub fn stop(&self) -> Result<(), String> {
        let Some(runtime) = self.try_runtime() else {
            return Ok(());
        };
        runtime
            .command(RuntimeCommand::Stop)
            .map_err(|err| err.to_string())
    }

    pub fn cancel(&self) -> Result<(), String> {
        let Some(runtime) = self.try_runtime() else {
            return Ok(());
        };
        runtime
            .command(RuntimeCommand::Cancel)
            .map_err(|err| err.to_string())
    }

    pub fn toggle(&self, language: &str) -> Result<(), String> {
        let _guard = lock(&self.inner.transition_lock);
        self.toggle_locked(language)
    }

    /// Toggle implementation assuming `transition_lock` is already held by caller.
    fn toggle_locked(&self, language: &str) -> Result<(), String> {
        let requested_lang = match language.trim() {
            "" => None,
            "en" => Some(Language::En),
            "fa" => Some(Language::Fa),
            _ => {
                return Err(
                    "invalid toggle language: expected \"en\", \"fa\", or an empty string"
                        .to_owned(),
                );
            }
        };

        let runtime = self.ensure_runtime()?;
        match runtime.snapshot().phase {
            SessionPhase::Listening => {
                return runtime
                    .command(RuntimeCommand::Stop)
                    .map_err(|err| err.to_string());
            }
            SessionPhase::Finishing => {
                return Err(
                    "a session is still finishing; cannot toggle a new session yet".to_owned(),
                );
            }
            SessionPhase::Idle | SessionPhase::Finished | SessionPhase::Error => {}
        }

        let mut next_cfg = lock(&self.inner.config).clone();
        if let Some(lang) = requested_lang {
            next_cfg.general.language = lang;
        }
        // Toggle uses last-used microphone selection; system-output capture is Task 4.1.
        let request = StartRequest {
            language: next_cfg.general.language,
            input: InputSource::Microphone {
                device: next_cfg.input.microphone.clone(),
            },
            postproc: next_cfg.postproc,
            engine: EngineSettings {
                threads: Some(next_cfg.resolve_threads()),
                beam: next_cfg.engine.beam,
                low_cpu: next_cfg.engine.low_cpu,
            },
            delivery: if next_cfg.delivery.auto_paste {
                DeliveryIntent::ClipboardAndPaste
            } else {
                DeliveryIntent::Clipboard
            },
        };
        self.persist_config(next_cfg)?;
        runtime
            .command(RuntimeCommand::Start(request))
            .map_err(|err| err.to_string())
    }

    /// Handle one global shortcut command with phase-safe dispatch under
    /// `transition_lock`. Never opens a TUI and never surfaces `Finishing` errors
    /// for shortcut toggles (they are ignored before calling `toggle`).
    pub fn handle_shortcut_command(
        &self,
        command: crate::shortcuts::ShortcutCommand,
    ) -> Result<(), String> {
        use crate::shortcuts::ServiceAction;

        let _guard = lock(&self.inner.transition_lock);
        let phase = self.current_snapshot().phase;
        match crate::shortcuts::dispatch_for_phase(&command, phase) {
            None => Ok(()),
            Some(ServiceAction::Stop) => self.stop(),
            Some(ServiceAction::Toggle) => self.toggle_locked(""),
            Some(ServiceAction::ToggleLanguage(lang)) => {
                let code = match lang {
                    Language::En => "en",
                    Language::Fa => "fa",
                };
                self.toggle_locked(code)
            }
        }
    }

    pub fn get_snapshot(&self) -> SessionSnapshot {
        let mut snap = self.current_snapshot();
        if snap.phase == SessionPhase::Idle
            && snap.error.is_none()
            && let Some(err) = &lock(&self.inner.runtime_state).error
        {
            snap.error = Some(err.clone());
        }
        snap
    }

    pub fn get_snapshot_json(&self) -> String {
        serde_json::to_string(&self.get_snapshot())
            .unwrap_or_else(|_| "{\"phase\":\"idle\"}".to_owned())
    }

    pub fn list_inputs(&self) -> Result<Vec<InputDevice>, String> {
        (self.inner.input_lister)()
    }

    pub fn list_inputs_json(&self) -> Result<String, String> {
        let inputs = self.list_inputs()?;
        serde_json::to_string(&inputs).map_err(|err| err.to_string())
    }

    pub fn copy_last(&self) -> Result<(), String> {
        let snap = self.current_snapshot();
        if snap.phase != SessionPhase::Finished {
            return Err(format!(
                "no finished transcript available to copy (session phase is {})",
                phase_slug(snap.phase)
            ));
        }
        let text = if !snap.processed_text.is_empty() {
            snap.processed_text
        } else {
            snap.raw_text
        };
        if text.is_empty() {
            return Err("no finished transcript text available to copy".to_owned());
        }
        // CopyLast ALWAYS uses the clipboard sink only — never auto-paste.
        let result = self.inner.clipboard.copy(&text);
        let status_result = result
            .clone()
            .map_err(|err| sanitize_error_detail(&err, Some(&text)));
        *lock(&self.inner.last_copy_last_status) =
            Some(DeliveryStatusInfo::clipboard_only_copy(&status_result));
        result
    }

    /// Most recent text-free delivery outcome (from `Finished` delivery or `CopyLast`).
    pub fn last_delivery_status(&self) -> Option<DeliveryStatusInfo> {
        merge_delivery_status(
            lock(&self.inner.last_copy_last_status).clone(),
            self.inner.delivery_hooks.last_delivery_status(),
        )
    }

    /// Install a text-free delivery notifier on the active delivery hooks (Task 3.5 seam).
    pub fn set_delivery_notifier(&self, notifier: Arc<dyn DeliveryNotifier>) {
        self.inner.delivery_hooks.set_delivery_notifier(notifier);
    }

    pub fn set_auto_paste(&self, enabled: bool) -> Result<(), String> {
        let mut next = lock(&self.inner.config).clone();
        next.delivery.auto_paste = enabled;
        self.persist_config(next)
    }

    pub fn doctor_json(&self) -> String {
        let ctx = DoctorContext {
            config: lock(&self.inner.config).clone(),
            clipboard_backend: self.inner.clipboard_backend.clone(),
            clipboard_available: self.inner.clipboard_available,
            shortcut_hooks: self.inner.shortcut_hooks.as_ref(),
            delivery_hooks: self.inner.delivery_hooks.as_ref(),
            last_delivery: self.last_delivery_status(),
            english_loaded: self.inner.english_loaded.load(Ordering::Relaxed),
            engine_loaded: self.try_runtime().is_some(),
            dbus_running: true,
        };
        build_doctor_json(&ctx)
    }

    /// Stop bridge and session runtime cleanly. Idempotent.
    pub fn shutdown(&self) {
        shutdown_service_inner(&self.inner);
    }

    pub(crate) fn take_event_receiver(&self) -> Option<UnboundedReceiver<String>> {
        lock(&self.inner.event_rx).take()
    }
}

impl Drop for ServiceInner {
    fn drop(&mut self) {
        shutdown_service_inner(self);
    }
}

fn shutdown_service_inner(inner: &ServiceInner) {
    // Stop global shortcuts first so no new hotkey commands race runtime shutdown.
    inner.shortcut_hooks.shutdown();
    inner.delivery_hooks.shutdown();
    let (stop, join, handle) = {
        let mut state = lock(&inner.runtime_state);
        state.shutting_down = true;
        state.factory = None;
        (
            state.bridge_stop.take(),
            state.bridge_join.take(),
            state.handle.take(),
        )
    };
    if let Some(tx) = stop {
        let _ = tx.try_send(());
    }
    if let Some(j) = join {
        let _ = j.join();
    }
    if let Some(rt) = handle {
        let _ = rt.command(RuntimeCommand::Shutdown);
        drop(rt);
    }
}

fn spawn_event_bridge(
    runtime: &Arc<RuntimeHandle>,
    event_tx: UnboundedSender<String>,
    last_snapshot: Arc<Mutex<SessionSnapshot>>,
    delivery_hooks: Arc<dyn DeliveryHooks>,
) -> (Sender<()>, JoinHandle<()>) {
    let events = runtime.events().clone();
    let (stop_tx, stop_rx) = bounded::<()>(1);
    let join = std::thread::Builder::new()
        .name("mg-asr-event-bridge".to_owned())
        .spawn(move || {
            loop {
                select! {
                    recv(stop_rx) -> _ => break,
                    recv(events) -> msg => {
                        let Ok(event) = msg else { break };
                        match &event {
                            RuntimeEvent::Snapshot(snapshot) => {
                                *lock(&last_snapshot) = snapshot.clone();
                            }
                            RuntimeEvent::Finished { text, delivery } => {
                                let text = text.clone();
                                let intent = *delivery;
                                let hooks = Arc::clone(&delivery_hooks);
                                // Run delivery on its own thread so clipboard/paste I/O never
                                // stalls runtime event or D-Bus signal forwarding.
                                let _ = std::thread::Builder::new()
                                    .name("mg-asr-delivery".to_owned())
                                    .spawn(move || hooks.on_finished(&text, intent));
                            }
                            RuntimeEvent::Error(_) => {}
                        }
                        if let Ok(json) = serde_json::to_string(&event)
                            && event_tx.send(json).is_err()
                        {
                            break;
                        }
                    }
                }
            }
        })
        .expect("spawn event bridge thread");
    (stop_tx, join)
}

fn apply_input_to_config(config: &mut Config, input: &InputSource) {
    match input {
        InputSource::Microphone { device } => {
            config.input.microphone = device.clone();
        }
        InputSource::SystemOutput { sink } => {
            config.input.system_output = sink.clone();
        }
    }
}

fn phase_slug(phase: SessionPhase) -> &'static str {
    match phase {
        SessionPhase::Idle => "idle",
        SessionPhase::Listening => "listening",
        SessionPhase::Finishing => "finishing",
        SessionPhase::Finished => "finished",
        SessionPhase::Error => "error",
    }
}

struct DefaultShortcutHooks;
impl ShortcutHooks for DefaultShortcutHooks {
    fn warnings(&self) -> Vec<String> {
        vec![crate::shortcuts::manual_shortcut_instructions().to_owned()]
    }
}

fn merge_delivery_status(
    a: Option<DeliveryStatusInfo>,
    b: Option<DeliveryStatusInfo>,
) -> Option<DeliveryStatusInfo> {
    match (a, b) {
        (Some(x), Some(y)) => Some(if x.unix_timestamp_ms >= y.unix_timestamp_ms {
            x
        } else {
            y
        }),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

/// Lightweight `DeliveryHooks` for `standalone_doctor_json` that reports static
/// session paste capability without spawning workers or touching portals.
struct StaticPasteHooks {
    capability: PasteCapability,
}

impl DeliveryHooks for StaticPasteHooks {
    fn on_finished(&self, _text: &str, _intent: DeliveryIntent) {}

    fn paste_backend_name(&self) -> String {
        self.capability.backend_name.clone()
    }

    fn paste_available(&self) -> bool {
        self.capability.available
    }
}

fn probe_audio_server() -> String {
    if find_on_path("pactl").is_none() {
        return "unavailable".to_owned();
    }
    let mut child = match Command::new("pactl")
        .arg("info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return "unavailable".to_owned(),
    };
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return "unavailable".to_owned();
                }
                let mut text = String::new();
                if let Some(mut out) = child.stdout.take() {
                    let _ = (&mut out).take(16 * 1024).read_to_string(&mut text);
                }
                let lower = text.to_lowercase();
                if lower.contains("pipewire") {
                    return "pipewire".to_owned();
                }
                if lower.contains("pulse") {
                    return "pulseaudio".to_owned();
                }
                return "unknown".to_owned();
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return "timeout".to_owned();
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return "unavailable".to_owned(),
        }
    }
}

fn detect_input_backend() -> String {
    let pw = find_on_path("pw-record").is_some() && find_on_path("pactl").is_some();
    if pw {
        return "pw-record".to_owned();
    }
    if find_on_path("parecord").is_some() {
        return "parecord".to_owned();
    }
    "unavailable".to_owned()
}

struct DoctorContext<'a> {
    config: Config,
    clipboard_backend: String,
    clipboard_available: bool,
    shortcut_hooks: &'a dyn ShortcutHooks,
    delivery_hooks: &'a dyn DeliveryHooks,
    last_delivery: Option<DeliveryStatusInfo>,
    english_loaded: bool,
    engine_loaded: bool,
    dbus_running: bool,
}

fn build_doctor_json(ctx: &DoctorContext<'_>) -> String {
    let session_type = non_empty_env("XDG_SESSION_TYPE");
    let desktop = non_empty_env("XDG_CURRENT_DESKTOP");
    let has_display =
        non_empty_env("WAYLAND_DISPLAY").is_some() || non_empty_env("DISPLAY").is_some();

    let clipboard_usable = has_display && ctx.clipboard_available;
    let clipboard_backend = if clipboard_usable {
        ctx.clipboard_backend.clone()
    } else {
        "unavailable".to_owned()
    };
    let shortcut_usable = has_display && ctx.shortcut_hooks.available();
    let paste_usable = has_display && ctx.delivery_hooks.paste_available();
    let input_backend = detect_input_backend();
    let audio_server = probe_audio_server();
    let model_dir = resolve_model_dir();
    let models_available = model_dir.is_some();
    let english_pack_available = english_punct_dir().is_some();

    let mut warnings: Vec<String> = Vec::new();
    if !has_display {
        warnings.push(
            "missing graphical display (WAYLAND_DISPLAY and DISPLAY are unset): desktop capabilities (global shortcuts, clipboard, auto-paste) are missing and unavailable"
                .to_owned(),
        );
    }
    let session_type_valid = session_type
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("wayland") || s.eq_ignore_ascii_case("x11"));
    if !session_type_valid {
        warnings.push(
            "session_type is unset or not wayland/x11: desktop clipboard/shortcut capabilities may be missing"
                .to_owned(),
        );
    }
    if !clipboard_usable {
        warnings.push(
            "clipboard delivery helper is unavailable for this session (CopyLast and automatic copy report unavailable)"
                .to_owned(),
        );
    }
    if !shortcut_usable {
        warnings.push("global shortcuts backend is unavailable or not initialized".to_owned());
    }
    if !models_available {
        warnings.push(
            "ASR model files (en-fa.tzf, silero_vad.onnx) were not found in model search paths"
                .to_owned(),
        );
    }
    if ctx.config.delivery.auto_paste && !paste_usable {
        warnings.push(
            "auto_paste is enabled, but auto-paste backend is unavailable in this session; delivery falls back to clipboard for manual Ctrl+V"
                .to_owned(),
        );
    }
    if let Some(last) = &ctx.last_delivery {
        match last.outcome {
            "copied_paste_failed" => warnings.push(
                "last auto-paste failed; text remains on the clipboard for manual Ctrl+V"
                    .to_owned(),
            ),
            "copy_failed" => warnings.push(
                "last clipboard copy failed; use explicit Copy/Export in mg-asr TUI".to_owned(),
            ),
            _ => {}
        }
    }
    for w in ctx.shortcut_hooks.warnings() {
        if !w.trim().is_empty() && !warnings.contains(&w) {
            warnings.push(w);
        }
    }

    let value = json!({
        "session_type": session_type,
        "desktop": desktop,
        "dbus_running": ctx.dbus_running,
        "shortcut_backend": if has_display {
            ctx.shortcut_hooks.backend_name()
        } else {
            "unavailable".to_owned()
        },
        "shortcut_bindings": ctx.shortcut_hooks.bindings(),
        "clipboard_backend": clipboard_backend,
        "paste_backend": ctx.delivery_hooks.paste_backend_name(),
        "last_delivery": ctx.last_delivery,
        "audio_server": audio_server,
        "input_backend": input_backend,
        "model_dir": model_dir.as_ref().map(|p| p.display().to_string()),
        "models": {
            "available": models_available,
            "engine_loaded": ctx.engine_loaded,
        },
        "postproc": {
            "enabled": ctx.config.postproc.enabled,
            "normalize": ctx.config.postproc.normalize,
            "english_punctuation": ctx.config.postproc.english_punctuation,
            "persian_punctuation": ctx.config.postproc.persian_punctuation,
            "english_pack_available": english_pack_available,
            "english_loaded": ctx.english_loaded,
        },
        "capabilities": {
            "dbus": ctx.dbus_running,
            "display": has_display,
            "clipboard": clipboard_usable,
            "global_shortcuts": shortcut_usable,
            "shortcuts": shortcut_usable,
            "paste": paste_usable,
            "auto_paste": paste_usable,
            "audio_capture": input_backend != "unavailable",
            "models": models_available,
            "postproc_english": english_pack_available,
        },
        "warnings": warnings,
    });
    value.to_string()
}

/// Local `Doctor` report for `mg-asr doctor` when no running daemon answers on D-Bus.
/// Never loads models, spawns capture, or touches portals.
pub fn standalone_doctor_json(dbus_running: bool) -> String {
    let config = load_config_from(&config_path())
        .map(|(c, _)| c)
        .unwrap_or_default();
    let (clipboard_backend, clipboard_available) = match SystemClipboard::detect() {
        Ok(sys) => (sys.backend().tool_name().to_owned(), true),
        Err(_) => ("unavailable".to_owned(), false),
    };
    let shortcut_hooks = DefaultShortcutHooks;
    let delivery_hooks = StaticPasteHooks {
        capability: probe_paste_capability(),
    };
    build_doctor_json(&DoctorContext {
        config,
        clipboard_backend,
        clipboard_available,
        shortcut_hooks: &shortcut_hooks,
        delivery_hooks: &delivery_hooks,
        last_delivery: None,
        english_loaded: false,
        engine_loaded: false,
        dbus_running,
    })
}
