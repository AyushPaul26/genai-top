pub mod state;
pub mod theme;
pub mod views;

use std::io::{self, Stdout};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio_util::sync::CancellationToken;

use crate::error::{AppError, Result};
use crate::store::Store;
use crate::tui::state::AppState;

/// RAII guard that always restores raw mode and exits the alternate screen on drop (Amendment 6).
struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = Terminal::new(backend)?;
        terminal.clear()?;
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();
    }
}

fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        default_hook(info);
    }));
}

/// Runs the synchronous `crossterm`/`ratatui` TUI on a dedicated OS thread (Amendment 1)
/// so Tokio worker threads are never blocked.
pub async fn run_tui(
    store: Store,
    read_only: bool,
    http_addr: Option<SocketAddr>,
    grpc_addr: Option<SocketAddr>,
    refresh_ms: u64,
    cancel: CancellationToken,
) -> Result<()> {
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("genai-top-tui".to_string())
        .spawn(move || {
            let res = run_tui_loop(store, read_only, http_addr, grpc_addr, refresh_ms, cancel);
            let _ = done_tx.send(res);
        })?;

    done_rx
        .await
        .map_err(|_| AppError::Other("TUI thread exited unexpectedly".into()))?
}

fn run_tui_loop(
    store: Store,
    read_only: bool,
    http_addr: Option<SocketAddr>,
    grpc_addr: Option<SocketAddr>,
    refresh_ms: u64,
    cancel: CancellationToken,
) -> Result<()> {
    install_panic_hook();
    let mut guard = TerminalGuard::enter()?;

    let mut state = AppState::new(read_only, http_addr, grpc_addr);
    state.refresh_from_store(&store);

    let mut gen_rx = store.generation_receiver();
    let mut last_data_version = store.data_version().unwrap_or(0);
    let refresh_interval = Duration::from_millis(refresh_ms.max(50));
    let mut last_refresh = Instant::now();
    let mut dirty = true;

    loop {
        if state.should_quit || cancel.is_cancelled() {
            break;
        }

        if dirty {
            guard.terminal.draw(|f| views::render_app(f, &state))?;
            dirty = false;
        }

        // Poll keyboard/resize events without blocking long.
        if event::poll(Duration::from_millis(50))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    state.handle_key(key, &store);
                    dirty = true;
                }
                Event::Resize(_, _) => {
                    dirty = true;
                }
                _ => {}
            }
        }

        // Debounced live refresh:
        // - Writable mode: only reload when generation watch channel changes.
        // - Read-only mode: poll `PRAGMA data_version;` every refresh_ms for cross-process tailing (Amendment 1).
        if !state.paused && last_refresh.elapsed() >= refresh_interval {
            last_refresh = Instant::now();
            if read_only {
                if let Ok(ver) = store.data_version()
                    && ver != last_data_version
                {
                    last_data_version = ver;
                    state.refresh_from_store(&store);
                    dirty = true;
                }
            } else if gen_rx.has_changed().unwrap_or(false) {
                let _ = gen_rx.borrow_and_update();
                state.refresh_from_store(&store);
                dirty = true;
            }
        }
    }

    Ok(())
}
