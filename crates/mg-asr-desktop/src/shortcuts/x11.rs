//! X11 global shortcuts via root-window passive grabs (`x11rb`).
//!
//! Runs on a dedicated OS thread with a polling event loop (`poll_for_event` +
//! bounded park timeout woken immediately on shutdown via `Thread::unpark`).
//! Only used on X11 sessions: Wayland sessions select the portal backend and never
//! touch XWayland grabs. Supports `KeyPress` and `KeyRelease` (push-to-talk ready).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use mg_asr_core::ShortcutConfig;
use tokio::sync::watch;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xkb::ConnectionExt as _;
use x11rb::protocol::xkb::{BoolCtrl, PerClientFlag};
use x11rb::protocol::xproto::{ConnectionExt as _, GrabMode, ModMask};
use x11rb::rust_connection::RustConnection;

use crate::probe::SHORTCUT_ACTION_IDS;

use super::dispatch::{EventDispatcher, ShortcutCommand, ShortcutEdge};
use super::report::SharedShortcutStatus;
use super::{ShortcutError, ShortcutRuntime};

fn relevant_mod_mask() -> u16 {
    u16::from(ModMask::CONTROL)
        | u16::from(ModMask::SHIFT)
        | u16::from(ModMask::M1)
        | u16::from(ModMask::M3)
        | u16::from(ModMask::M4)
        | u16::from(ModMask::M5)
}

const X11_STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
const X11_IDLE_PARK: Duration = Duration::from_millis(30);

/// Parsed X11 trigger (modifier bitmask + X11 keysym, before keymap lookup).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedTrigger {
    pub modifiers: ModMask,
    pub keysym: u32,
}

impl ParsedTrigger {
    /// Modifier mask bits as raw `u16`.
    pub fn modifier_bits(&self) -> u16 {
        u16::from(self.modifiers)
    }
}

fn brief(text: &str) -> String {
    text.chars().take(40).collect()
}

fn modifier_token_bits(lower: &str) -> Option<ModMask> {
    match lower {
        "ctrl" | "control" => Some(ModMask::CONTROL),
        "alt" | "mod1" => Some(ModMask::M1),
        "shift" => Some(ModMask::SHIFT),
        "super" | "win" | "meta" | "mod4" => Some(ModMask::M4),
        "mod2" => Some(ModMask::M2),
        "mod3" => Some(ModMask::M3),
        "mod5" => Some(ModMask::M5),
        _ => None,
    }
}

fn named_key_keysym(lower: &str) -> Option<u32> {
    match lower {
        "space" => Some(0x0020),
        "tab" => Some(0xFF09),
        "return" | "enter" => Some(0xFF0D),
        "esc" | "escape" => Some(0xFF1B),
        "backspace" => Some(0xFF08),
        "delete" | "del" => Some(0xFFFF),
        "insert" | "ins" => Some(0xFF63),
        "home" => Some(0xFF50),
        "end" => Some(0xFF57),
        "pageup" | "page_up" | "prior" => Some(0xFF55),
        "pagedown" | "page_down" | "next" => Some(0xFF56),
        "up" => Some(0xFF52),
        "down" => Some(0xFF54),
        "left" => Some(0xFF51),
        "right" => Some(0xFF53),
        "print" | "printscreen" => Some(0xFF61),
        "pause" => Some(0xFF13),
        "menu" => Some(0xFF67),
        _ => {
            // Function keys F1..=F35.
            if let Some(rest) = lower.strip_prefix('f')
                && !rest.is_empty()
                && rest.chars().all(|c| c.is_ascii_digit())
            {
                let n: u32 = rest.parse().ok()?;
                if (1..=35).contains(&n) {
                    return Some(0xFFBE + (n - 1));
                }
                return None;
            }
            None
        }
    }
}

/// Parse an X11 shortcut trigger such as `Ctrl+Alt+Space` case-insensitively.
///
/// Returns `ShortcutError::Config` for empty strings, unknown/unsupported
/// modifiers or keys, missing keys (only modifiers supplied), and malformed
/// `+` sequences.
pub fn parse_trigger(trigger: &str) -> Result<ParsedTrigger, ShortcutError> {
    if trigger.chars().any(char::is_control) {
        return Err(ShortcutError::Config(
            "X11 shortcut trigger contains control characters".to_owned(),
        ));
    }
    let trimmed = trigger.trim();
    if trimmed.is_empty() {
        return Err(ShortcutError::Config(
            "X11 shortcut trigger is empty".to_owned(),
        ));
    }
    let raw_parts: Vec<&str> = trimmed.split('+').collect();
    let mut parts = Vec::with_capacity(raw_parts.len());
    for raw in raw_parts {
        let t = raw.trim();
        if t.is_empty() {
            return Err(ShortcutError::Config(format!(
                "malformed X11 shortcut trigger (empty component in {:?})",
                brief(trimmed)
            )));
        }
        let unwrapped = t
            .strip_prefix('<')
            .and_then(|s| s.strip_suffix('>'))
            .map(str::trim)
            .unwrap_or(t);
        if unwrapped.is_empty() {
            return Err(ShortcutError::Config(
                "empty angle-bracket component in X11 trigger".to_owned(),
            ));
        }
        parts.push(unwrapped.to_ascii_lowercase());
    }

    let (key_lower, mod_lowers): (&str, &[String]) = parts
        .split_last()
        .map(|(last, rest)| (last.as_str(), rest))
        .unwrap_or(("", &[]));

    let mut modifiers = ModMask::from(0u16);
    for m in mod_lowers {
        let Some(bits) = modifier_token_bits(m) else {
            return Err(ShortcutError::Config(format!(
                "unsupported X11 modifier '{}'",
                brief(m)
            )));
        };
        modifiers = ModMask::from(u16::from(modifiers) | u16::from(bits));
    }

    if modifier_token_bits(key_lower).is_some() {
        return Err(ShortcutError::Config(format!(
            "X11 shortcut trigger must end with a non-modifier key, got '{key_lower}'"
        )));
    }

    let keysym = if let Some(sym) = named_key_keysym(key_lower) {
        sym
    } else {
        let mut chars = key_lower.chars();
        match (chars.next(), chars.next()) {
            (Some(ch), None) if ch.is_ascii_graphic() || ch == ' ' => {
                if ch.is_ascii_uppercase() {
                    u32::from(ch.to_ascii_lowercase())
                } else {
                    u32::from(ch)
                }
            }
            _ => {
                return Err(ShortcutError::Config(format!(
                    "unsupported or unknown X11 key '{}'",
                    brief(key_lower)
                )));
            }
        }
    };

    Ok(ParsedTrigger { modifiers, keysym })
}

/// Find a keycode for `target_keysym` in an X11 `GetKeyboardMapping` keysym array.
///
/// Prefers an unshifted (column 0) match across the map; otherwise returns a
/// shifted-level (column 1) match with `needs_shift = true`.
/// Returns `(keycode, needs_shift)`.
pub fn find_keycode_in_mapping(
    keysyms: &[u32],
    min_keycode: u8,
    keysyms_per_keycode: u8,
    target_keysym: u32,
) -> Option<(u8, bool)> {
    let per = usize::from(keysyms_per_keycode);
    if per == 0 {
        return None;
    }
    let mut shifted_fallback: Option<(u8, bool)> = None;
    for (idx, chunk) in keysyms.chunks_exact(per).enumerate() {
        let Ok(offset) = u8::try_from(idx) else {
            break;
        };
        let Some(keycode) = min_keycode.checked_add(offset) else {
            break;
        };
        if chunk.first().copied() == Some(target_keysym) {
            return Some((keycode, false));
        }
        if shifted_fallback.is_none() && per > 1 && chunk.get(1).copied() == Some(target_keysym) {
            shifted_fallback = Some((keycode, true));
        }
    }
    shifted_fallback
}

fn clean_mod_bits(state_u16: u16) -> u16 {
    let lock_masks = u16::from(ModMask::LOCK) | u16::from(ModMask::M2);
    state_u16 & !lock_masks & relevant_mod_mask()
}

/// Pure X11 key-event mapper (deduplicates auto-repeat presses and maps release
/// to the exact action that started the press). Used by the X11 worker loop.
pub struct X11EventMapper {
    dispatcher: EventDispatcher,
    held: HashMap<u8, &'static str>,
    bindings: Vec<(u8, u16, &'static str)>,
}

impl X11EventMapper {
    /// Build from `push_to_talk` and `(keycode, base_mod_bits, action_id)` triples.
    pub fn new(push_to_talk: bool, bindings: Vec<(u8, u16, &'static str)>) -> Self {
        Self {
            dispatcher: EventDispatcher::new(push_to_talk, true),
            held: HashMap::new(),
            bindings,
        }
    }

    /// Handle an X11 `KeyPress` (`state_bits` is `KeyButMask` as raw `u16`).
    pub fn on_key_press(&mut self, keycode: u8, state_bits: u16) -> Option<ShortcutCommand> {
        let clean = clean_mod_bits(state_bits);
        let action = self
            .bindings
            .iter()
            .find(|(kc, mods, _)| *kc == keycode && *mods == clean)
            .map(|(_, _, action)| *action)?;
        if self.held.contains_key(&keycode) {
            return None;
        }
        self.held.insert(keycode, action);
        self.dispatcher.handle_event(action, ShortcutEdge::Press)
    }

    /// Handle an X11 `KeyRelease` (`state_bits` unused for matching; PTT/toggle mapping).
    pub fn on_key_release(&mut self, keycode: u8, _state_bits: u16) -> Option<ShortcutCommand> {
        let action = self.held.remove(&keycode)?;
        self.dispatcher.handle_event(action, ShortcutEdge::Release)
    }
}

fn enable_detectable_auto_repeat(conn: &RustConnection) -> bool {
    let supported = match conn.xkb_use_extension(1, 0) {
        Ok(cookie) => match cookie.reply() {
            Ok(reply) => reply.supported,
            Err(_) => return false,
        },
        Err(_) => return false,
    };
    if !supported {
        return false;
    }
    let flag = PerClientFlag::DETECTABLE_AUTO_REPEAT;
    // 0x0100 is XkbUseCoreKbd (DeviceSpec alias is u16).
    match conn.xkb_per_client_flags(
        0x0100u16,
        flag,
        flag,
        BoolCtrl::from(0u32),
        BoolCtrl::from(0u32),
        BoolCtrl::from(0u32),
    ) {
        Ok(cookie) => cookie.reply().is_ok(),
        Err(_) => false,
    }
}

struct X11GrabPlan {
    action: &'static str,
    requested: String,
    parsed: Result<ParsedTrigger, ShortcutError>,
}

fn config_plans(config: &ShortcutConfig) -> Vec<X11GrabPlan> {
    [
        (SHORTCUT_ACTION_IDS[0], &config.toggle),
        (SHORTCUT_ACTION_IDS[1], &config.english),
        (SHORTCUT_ACTION_IDS[2], &config.persian),
    ]
    .into_iter()
    .map(|(action, requested)| X11GrabPlan {
        action,
        requested: requested.clone(),
        parsed: parse_trigger(requested),
    })
    .collect()
}

pub(crate) fn spawn_x11_backend(
    config: &ShortcutConfig,
    push_to_talk: bool,
    display: String,
    shared: Arc<SharedShortcutStatus>,
    external_stopping: Arc<AtomicBool>,
) -> Result<(ShortcutRuntime, Receiver<ShortcutCommand>), ShortcutError> {
    let plans = config_plans(config);
    if plans.iter().all(|p| p.parsed.is_err()) {
        return Err(ShortcutError::Config(
            "all configured X11 shortcut triggers are invalid or unsupported".to_owned(),
        ));
    }

    let (command_tx, command_rx) = unbounded::<ShortcutCommand>();
    let (startup_tx, startup_rx) = crossbeam_channel::bounded::<Result<(), ShortcutError>>(1);
    let (stop_tx, stop_rx) = watch::channel(false);

    let thread_name = "mg-asr-x11-shortcuts".to_owned();
    let thread_params = X11ThreadParams {
        display,
        plans,
        push_to_talk,
        shared: Arc::clone(&shared),
        command_tx,
        external_stopping,
        startup_tx,
    };
    let join = thread::Builder::new()
        .name(thread_name)
        .spawn(move || run_x11_thread(thread_params, stop_rx))
        .map_err(|err| {
            ShortcutError::Backend(format!("failed to spawn X11 shortcut thread: {err}"))
        })?;

    let deadline = Instant::now() + X11_STARTUP_TIMEOUT;
    loop {
        match startup_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Ok(())) => {
                return Ok((ShortcutRuntime::new(shared, stop_tx, join), command_rx));
            }
            Ok(Err(err)) => {
                let _ = join.join();
                return Err(err);
            }
            Err(RecvTimeoutError::Timeout) => {
                if Instant::now() >= deadline {
                    stop_tx.send_replace(true);
                    join.thread().unpark();
                    // Detach rather than risk blocking on a blackhole TCP X server;
                    // thread checks stop before grabbing any keys.
                    return Err(ShortcutError::unavailable_with_instructions(
                        "timed out opening X11 display for global shortcuts",
                    ));
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = join.join();
                return Err(ShortcutError::Backend(
                    "X11 shortcut worker exited unexpectedly during startup".to_owned(),
                ));
            }
        }
    }
}

struct X11ThreadParams {
    display: String,
    plans: Vec<X11GrabPlan>,
    push_to_talk: bool,
    shared: Arc<SharedShortcutStatus>,
    command_tx: Sender<ShortcutCommand>,
    external_stopping: Arc<AtomicBool>,
    startup_tx: Sender<Result<(), ShortcutError>>,
}

fn run_x11_thread(params: X11ThreadParams, stop_rx: watch::Receiver<bool>) {
    let X11ThreadParams {
        display,
        plans,
        push_to_talk,
        shared,
        command_tx,
        external_stopping,
        startup_tx,
    } = params;
    let (conn, screen_num) = match x11rb::connect(Some(&display)) {
        Ok(pair) => pair,
        Err(err) => {
            let msg = format!("cannot open X11 display {display}: {err}");
            shared.mark_unavailable(&msg);
            let _ = startup_tx.send(Err(ShortcutError::unavailable_with_instructions(msg)));
            return;
        }
    };

    let is_stopping = |stop_rx: &watch::Receiver<bool>| {
        *stop_rx.borrow() || external_stopping.load(Ordering::SeqCst)
    };
    if is_stopping(&stop_rx) {
        let _ = startup_tx.try_send(Err(ShortcutError::unavailable_with_instructions(
            "shortcut startup cancelled",
        )));
        return;
    }

    let root = match conn.setup().roots.get(screen_num) {
        Some(screen) => screen.root,
        None => {
            let msg = "X11 connection has no screen for display".to_owned();
            shared.mark_unavailable(&msg);
            let _ = startup_tx.send(Err(ShortcutError::unavailable_with_instructions(msg)));
            return;
        }
    };

    let detectable_auto_repeat = enable_detectable_auto_repeat(&conn);

    let setup = conn.setup();
    let min_keycode = setup.min_keycode;
    let keycode_count = setup
        .max_keycode
        .saturating_sub(min_keycode)
        .saturating_add(1);
    let mapping = match conn.get_keyboard_mapping(min_keycode, keycode_count) {
        Ok(cookie) => match cookie.reply() {
            Ok(reply) => reply,
            Err(err) => {
                let msg = format!("X11 GetKeyboardMapping failed: {err}");
                shared.mark_unavailable(&msg);
                let _ = startup_tx.send(Err(ShortcutError::unavailable_with_instructions(msg)));
                return;
            }
        },
        Err(err) => {
            let msg = format!("X11 GetKeyboardMapping failed: {err}");
            shared.mark_unavailable(&msg);
            let _ = startup_tx.send(Err(ShortcutError::unavailable_with_instructions(msg)));
            return;
        }
    };

    let mut grabbed: Vec<(u8, ModMask)> = Vec::new();
    let mut mapper_bindings: Vec<(u8, u16, &'static str)> = Vec::new();
    let mut bound_map: BTreeMap<String, String> = BTreeMap::new();
    let mut extra_warnings: Vec<String> = Vec::new();

    for plan in &plans {
        let parsed = match &plan.parsed {
            Ok(p) => *p,
            Err(err) => {
                extra_warnings.push(format!("invalid X11 trigger for {}: {err}", plan.action));
                continue;
            }
        };
        let Some((keycode, needs_shift)) = find_keycode_in_mapping(
            &mapping.keysyms,
            min_keycode,
            mapping.keysyms_per_keycode,
            parsed.keysym,
        ) else {
            extra_warnings.push(format!(
                "keysym for {} not present in X11 keyboard mapping",
                plan.action
            ));
            continue;
        };

        let mut base_mods = parsed.modifiers;
        if needs_shift {
            base_mods = ModMask::from(u16::from(base_mods) | u16::from(ModMask::SHIFT));
        }

        let base_grab = conn
            .grab_key(
                false,
                root,
                base_mods,
                keycode,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .map_err(|e| e.to_string())
            .and_then(|cookie| cookie.check().map_err(|e| e.to_string()));

        match base_grab {
            Ok(()) => {
                grabbed.push((keycode, base_mods));
                mapper_bindings.push((
                    keycode,
                    u16::from(base_mods) & relevant_mod_mask(),
                    plan.action,
                ));
                bound_map.insert(plan.action.to_owned(), plan.requested.clone());
                // Also grab with CapsLock/NumLock so lock keys do not break shortcuts.
                for extra in [
                    ModMask::LOCK,
                    ModMask::M2,
                    ModMask::from(u16::from(ModMask::LOCK) | u16::from(ModMask::M2)),
                ] {
                    let variant = ModMask::from(u16::from(base_mods) | u16::from(extra));
                    let ok = conn
                        .grab_key(
                            false,
                            root,
                            variant,
                            keycode,
                            GrabMode::ASYNC,
                            GrabMode::ASYNC,
                        )
                        .map_err(|e| e.to_string())
                        .and_then(|cookie| cookie.check().map_err(|e| e.to_string()))
                        .is_ok();
                    if ok {
                        grabbed.push((keycode, variant));
                    }
                }
            }
            Err(err) => {
                extra_warnings.push(format!(
                    "X11 grab for {} failed (shortcut already in use by another app or unavailable): {err}",
                    plan.action
                ));
            }
        }
    }

    shared.apply_bound_triggers(&bound_map);
    if !extra_warnings.is_empty() {
        shared.add_transient_warnings(extra_warnings);
    }

    let _ = conn.flush();

    if bound_map.is_empty() {
        let reason = "no configured X11 shortcut could be grabbed (keys already in use or unsupported keymap)";
        shared.mark_unavailable(reason);
        for (keycode, mods) in &grabbed {
            let _ = conn.ungrab_key(*keycode, root, *mods);
        }
        let _ = conn.flush();
        let _ = startup_tx.send(Err(ShortcutError::unavailable_with_instructions(reason)));
        return;
    }

    if startup_tx.send(Ok(())).is_err() {
        // Caller dropped receiver during startup -> clean up immediately.
        for (keycode, mods) in &grabbed {
            let _ = conn.ungrab_key(*keycode, root, *mods);
        }
        let _ = conn.flush();
        return;
    }

    let mut mapper = X11EventMapper::new(push_to_talk, mapper_bindings);
    let mut pending: VecDeque<Event> = VecDeque::new();
    let mut disconnected = false;

    'event_loop: loop {
        if is_stopping(&stop_rx) {
            break;
        }

        let event = if let Some(ev) = pending.pop_front() {
            Some(ev)
        } else {
            match conn.poll_for_event() {
                Ok(ev) => ev,
                Err(_) => {
                    disconnected = true;
                    None
                }
            }
        };

        let Some(ev) = event else {
            if disconnected {
                break;
            }
            thread::park_timeout(X11_IDLE_PARK);
            continue;
        };

        let command = match ev {
            Event::KeyPress(kp) => mapper.on_key_press(kp.detail, u16::from(kp.state)),
            Event::KeyRelease(kr) => {
                if !detectable_auto_repeat {
                    // Classic X11 auto-repeat emits KeyRelease immediately followed by
                    // KeyPress for the same keycode; suppress the pair so PTT/toggle
                    // never flap while a key is held.
                    let _ = conn.flush();
                    let mut peeked: Vec<Event> = Vec::new();
                    for _ in 0..32 {
                        match conn.poll_for_event() {
                            Ok(Some(next)) => peeked.push(next),
                            _ => break,
                        }
                    }
                    let mut repeat_pos = None;
                    for (idx, next) in peeked.iter().enumerate() {
                        if let Event::KeyPress(np) = next
                            && np.detail == kr.detail
                        {
                            repeat_pos = Some(idx);
                            break;
                        }
                    }
                    if let Some(idx) = repeat_pos {
                        peeked.remove(idx);
                        for next in peeked {
                            pending.push_back(next);
                        }
                        continue;
                    }
                    for next in peeked {
                        pending.push_back(next);
                    }
                }
                mapper.on_key_release(kr.detail, u16::from(kr.state))
            }
            _ => None,
        };

        if let Some(cmd) = command
            && command_tx.send(cmd).is_err()
        {
            break 'event_loop;
        }
    }

    for (keycode, mods) in &grabbed {
        let _ = conn.ungrab_key(*keycode, root, *mods);
    }
    let _ = conn.flush();

    if disconnected && !is_stopping(&stop_rx) {
        shared.mark_unavailable("X11 server connection lost");
    }
}
