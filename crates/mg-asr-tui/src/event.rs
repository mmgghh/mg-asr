//! Terminal event loop for the TUI (crossterm input + crossbeam runtime events).
//!
//! Redraws happen on key/paste input, on runtime snapshot/events, or on the
//! 250 ms tick — never via a tight busy-poll loop. Raw mode and the alternate
//! screen are always restored through an RAII guard, including on error returns
//! and unwinding panics. Nothing transcript-related is written to stdout/stderr
//! unless the explicit global `--debug-transcripts` flag is enabled (finished
//! events are then logged to stderr by `mg_asr_core::logging`).

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use crossbeam_channel::{never, tick, unbounded};
use crossterm::event::{self, Event};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use mg_asr_core::TuiClient;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::app::{AppState, StatusKind};

/// Periodic redraw interval required by the plan (no high-frequency polling).
pub const TICK_INTERVAL: Duration = Duration::from_millis(250);
/// Poll interval used only inside the background input reader thread so it joins promptly.
const INPUT_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Route one crossterm event into `AppState`. Testable without a real terminal.
pub fn handle_crossterm_event(app: &mut AppState, event: Event, client: &dyn TuiClient) {
    match event {
        Event::Key(key) => app.handle_key(key, client),
        Event::Paste(text) => app.handle_paste(&text),
        Event::Resize(_, _) | Event::FocusGained | Event::FocusLost | Event::Mouse(_) => {}
    }
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self, String> {
        enable_raw_mode().map_err(|err| format!("failed to enable raw mode: {err}"))?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(stdout, EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(format!("failed to enter alternate screen: {err}"));
        }
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        let _ = disable_raw_mode();
    }
}

struct InputReaderGuard {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl InputReaderGuard {
    fn spawn() -> Result<(Self, crossbeam_channel::Receiver<Event>), String> {
        let (input_tx, input_rx) = unbounded::<Event>();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("mg-asr-tui-input".to_owned())
            .spawn(move || {
                while !worker_stop.load(Ordering::Relaxed) {
                    match event::poll(INPUT_POLL_INTERVAL) {
                        Ok(true) => match event::read() {
                            Ok(input) => {
                                if input_tx.send(input).is_err() {
                                    break;
                                }
                            }
                            Err(_) => break,
                        },
                        Ok(false) => {}
                        Err(_) => break,
                    }
                }
            })
            .map_err(|err| format!("failed to spawn terminal input reader: {err}"))?;
        Ok((
            Self {
                stop,
                handle: Some(handle),
            },
            input_rx,
        ))
    }
}

impl Drop for InputReaderGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Run the interactive TUI loop until `app.should_quit` (or terminal input closes).
///
/// On exit in `Embedded` mode, any still-active capture session is cancelled and
/// `TuiClient`/`RuntimeHandle` teardown stops child capture processes.
pub fn run(client: &dyn TuiClient, mut app: AppState) -> Result<(), String> {
    // Declaration order ensures input reader stops before raw mode is disabled.
    let _guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))
        .map_err(|err| format!("failed to create terminal backend: {err}"))?;
    let _ = terminal.clear();

    app.refresh_from_client(client);

    let (mut event_rx, mut events_connected) = match client.subscribe() {
        Ok(rx) => (rx, true),
        Err(err) => {
            app.set_status(
                StatusKind::Info,
                format!("Live events unavailable ({err}); refreshing on timer"),
            );
            (never(), false)
        }
    };

    let (input_guard, input_rx) = InputReaderGuard::spawn()?;
    let tick_rx = tick(TICK_INTERVAL);

    loop {
        if app.should_quit {
            break;
        }

        terminal
            .draw(|frame| crate::ui::render(frame, &app))
            .map_err(|err| format!("failed to draw TUI frame: {err}"))?;

        crossbeam_channel::select! {
            recv(input_rx) -> msg => {
                match msg {
                    Ok(event) => handle_crossterm_event(&mut app, event, client),
                    Err(_) => {
                        app.quit_on_input_closed(client);
                        break;
                    }
                }
            }
            recv(event_rx) -> msg => {
                match msg {
                    Ok(event) => {
                        app.apply_event(event, client);
                        // Coalesce bursts up to a bounded batch so input stays responsive.
                        for _ in 0..64 {
                            match event_rx.try_recv() {
                                Ok(next) => app.apply_event(next, client),
                                Err(_) => break,
                            }
                        }
                    }
                    Err(_) => {
                        event_rx = never();
                        events_connected = false;
                        app.set_status(
                            StatusKind::Info,
                            "Live event channel closed; refreshing on timer",
                        );
                    }
                }
            }
            recv(tick_rx) -> _ => {
                // Snapshot fallback only when live events are not flowing; otherwise
                // this tick purely triggers a periodic redraw.
                if !events_connected {
                    app.refresh_from_client(client);
                }
            }
        }
    }

    drop(input_guard);
    let _ = terminal.clear();
    Ok(())
}
