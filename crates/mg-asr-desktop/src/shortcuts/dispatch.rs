//! Pure shortcut command mapping and session-phase dispatch planning.
//!
//! These functions are pure and deterministic: no I/O, no D-Bus, no process
//! spawning, and no TUI launch paths. `DaemonService` uses [`dispatch_for_phase`]
//! under its `transition_lock` before calling `toggle`/`stop`.

use mg_asr_core::{Language, SessionPhase};

/// Commands emitted by shortcut backends and consumed by the daemon service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutCommand {
    /// Toggle last-used language session (start when idle, stop when listening).
    Toggle,
    /// Start the given language when idle, or stop any active session.
    ToggleLanguage(Language),
    /// Push-to-talk key/button press: start a session (never stops one).
    PushToTalkStart,
    /// Push-to-talk key/button release: stop an active listening session.
    PushToTalkStop,
}

/// Physical/portal key edge delivered by a shortcut backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutEdge {
    /// Key/button press (or portal `Activated`).
    Press,
    /// Key/button release (or portal `Deactivated`).
    Release,
}

/// Service-level action chosen for a `ShortcutCommand` in a `SessionPhase`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceAction {
    /// Call `DaemonService::toggle("")` (uses last-used language + delivery config).
    Toggle,
    /// Call `DaemonService::toggle("en" | "fa")`.
    ToggleLanguage(Language),
    /// Call `DaemonService::stop()`.
    Stop,
}

/// Map exact action IDs (`toggle`, `toggle-en`, `toggle-fa`) to toggle commands.
pub fn command_for_action(action_id: &str) -> Option<ShortcutCommand> {
    match action_id {
        "toggle" => Some(ShortcutCommand::Toggle),
        "toggle-en" => Some(ShortcutCommand::ToggleLanguage(Language::En)),
        "toggle-fa" => Some(ShortcutCommand::ToggleLanguage(Language::Fa)),
        _ => None,
    }
}

/// Map a press/release edge for an action ID to a `ShortcutCommand`.
///
/// - Push-to-talk is only active when both requested (`push_to_talk`) and
///   supported by the backend (`supports_release`).
/// - In push-to-talk mode, `toggle` press emits `PushToTalkStart` once per hold
///   (key repeat ignored while `ptt_held` is true) and `toggle` release emits
///   `PushToTalkStop` once (`PushToTalkStart` always precedes its matching
///   `PushToTalkStop`).
/// - Language-specific actions stay `ToggleLanguage` commands on press (so their
///   language choice is never lost) and never emit `PushToTalkStop` on release.
pub fn map_shortcut_event(
    edge: ShortcutEdge,
    action_id: &str,
    push_to_talk: bool,
    supports_release: bool,
    ptt_held: &mut bool,
) -> Option<ShortcutCommand> {
    let ptt_active = push_to_talk && supports_release;
    match edge {
        ShortcutEdge::Press => {
            if ptt_active && action_id == "toggle" {
                if *ptt_held {
                    None
                } else {
                    *ptt_held = true;
                    Some(ShortcutCommand::PushToTalkStart)
                }
            } else {
                command_for_action(action_id)
            }
        }
        ShortcutEdge::Release => {
            if ptt_active && action_id == "toggle" && *ptt_held {
                *ptt_held = false;
                Some(ShortcutCommand::PushToTalkStop)
            } else {
                None
            }
        }
    }
}

/// Stateful press/release mapper for one shortcut backend instance.
#[derive(Debug)]
pub struct EventDispatcher {
    push_to_talk_requested: bool,
    supports_release: bool,
    ptt_held: bool,
}

impl EventDispatcher {
    /// Create a dispatcher for `push_to_talk` preference and backend capability.
    pub fn new(push_to_talk: bool, supports_release: bool) -> Self {
        Self {
            push_to_talk_requested: push_to_talk,
            supports_release,
            ptt_held: false,
        }
    }

    /// Whether push-to-talk mode is active (requested AND backend supports release).
    pub fn push_to_talk_active(&self) -> bool {
        self.push_to_talk_requested && self.supports_release
    }

    /// Handle one backend event, returning a command to deliver (if any).
    pub fn handle_event(&mut self, action_id: &str, edge: ShortcutEdge) -> Option<ShortcutCommand> {
        map_shortcut_event(
            edge,
            action_id,
            self.push_to_talk_requested,
            self.supports_release,
            &mut self.ptt_held,
        )
    }
}

/// Pure session-phase decision for a shortcut command.
///
/// - `Toggle`: `Idle` (and inactive terminal `Finished`/`Error`) -> start/toggle;
///   `Listening` -> `Stop`; `Finishing` -> `None` (ignored before touching
///   `DaemonService::toggle`, which returns an error on `Finishing`).
/// - `ToggleLanguage(lang)`: `Idle` (or inactive `Finished`/`Error`) ->
///   `ToggleLanguage(lang)`; any active session (`Listening` or `Finishing`) ->
///   `Stop`.
/// - `PushToTalkStart`: starts when inactive; ignored (`None`) while `Listening`
///   or `Finishing` (never toggles an active session off).
/// - `PushToTalkStop`: stops `Listening`; ignored in all other phases.
pub fn dispatch_for_phase(command: &ShortcutCommand, phase: SessionPhase) -> Option<ServiceAction> {
    match command {
        ShortcutCommand::Toggle => match phase {
            SessionPhase::Idle | SessionPhase::Finished | SessionPhase::Error => {
                Some(ServiceAction::Toggle)
            }
            SessionPhase::Listening => Some(ServiceAction::Stop),
            SessionPhase::Finishing => None,
        },
        ShortcutCommand::ToggleLanguage(lang) => match phase {
            SessionPhase::Idle | SessionPhase::Finished | SessionPhase::Error => {
                Some(ServiceAction::ToggleLanguage(*lang))
            }
            SessionPhase::Listening | SessionPhase::Finishing => Some(ServiceAction::Stop),
        },
        ShortcutCommand::PushToTalkStart => match phase {
            SessionPhase::Idle | SessionPhase::Finished | SessionPhase::Error => {
                Some(ServiceAction::Toggle)
            }
            SessionPhase::Listening | SessionPhase::Finishing => None,
        },
        ShortcutCommand::PushToTalkStop => match phase {
            SessionPhase::Listening => Some(ServiceAction::Stop),
            SessionPhase::Idle
            | SessionPhase::Finishing
            | SessionPhase::Finished
            | SessionPhase::Error => None,
        },
    }
}
