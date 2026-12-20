//! Winit application loop and terminal window state.

use std::collections::HashSet;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::event::{ElementState, Ime, KeyEvent, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, PhysicalKey};
use winit::window::{ImePurpose, WindowId};

use crate::cli::Options;
use crate::config::Shortcut;
use crate::input::{self, MAX_PASTE_BYTES};
use crate::model::{TermMode, WindowSize};
use crate::mouse::{self, Mouse};
use crate::paste::Paste;
use crate::session::{self, Session};
use crate::terminal::Terminal;
use crate::window::View;

/// PTY events buffered between the session reader thread and the UI thread.
const EVENT_CAPACITY: usize = 256;
/// Maximum PTY events handled per wakeup before yielding to the event loop.
const EVENT_BUDGET: usize = 16;
/// Maximum time spent draining PTY events per wakeup.
const TIME_BUDGET: Duration = Duration::from_millis(4);
/// Fallback search path used when `PATH` is unset.
const DEFAULT_PATH: &str = "/bin:/usr/bin";
/// Delay between bounded OSC 5522 reply batches.
const PASTE_PUMP_INTERVAL: Duration = Duration::from_millis(5);

/// Run the terminal UI until the window closes, returning the exit status.
pub fn run(options: Options) -> Result<u8, Box<dyn Error>> {
    if !wayland_configured() {
        eprintln!("xt: a Wayland session is required");
        return Ok(1);
    }
    let event_loop = match EventLoop::<()>::with_user_event().build() {
        Ok(event_loop) => event_loop,
        Err(_) => {
            eprintln!("xt: a Wayland session is required");
            return Ok(1);
        }
    };
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();
    let mut app = App::new(options, proxy);
    event_loop.run_app(&mut app)?;
    Ok(app.status)
}

fn wayland_configured() -> bool {
    ["WAYLAND_DISPLAY", "WAYLAND_SOCKET"]
        .into_iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

/// Claim the single UI user-event wake and notify only the winning caller.
///
/// Producers enqueue their work before calling this, and `drain_events`
/// clears `pending` before `try_recv`; a producer racing with a drain either
/// relies on the wake already queued or publishes exactly one new wake.
fn request_wake(pending: &AtomicBool, notify: impl FnOnce()) {
    if !pending.swap(true, Ordering::AcqRel) {
        notify();
    }
}

fn wake_event_loop(pending: &AtomicBool, proxy: &EventLoopProxy<()>) {
    request_wake(pending, || {
        let _ = proxy.send_event(());
    });
}

struct App {
    options: Options,
    proxy: EventLoopProxy<()>,
    pending: Arc<AtomicBool>,
    /// Declared before `session` so dropping the receiver unblocks the PTY
    /// reader thread before the session joins it.
    receiver: Option<Receiver<session::Event>>,
    session: Option<Session>,
    view: Option<View>,
    terminal: Terminal,
    paste: Paste,
    paste_due: Option<Instant>,
    forwarded: ForwardedKeys,
    mouse: Mouse,
    mods: ModifiersState,
    focused: bool,
    preedit: String,
    title: String,
    status: u8,
}

impl App {
    fn new(options: Options, proxy: EventLoopProxy<()>) -> Self {
        let size = WindowSize {
            num_cols: options.cols,
            num_lines: options.rows,
            ..WindowSize::default()
        };
        let mut terminal = Terminal::new(size);
        terminal.configure(&options.config);
        let title = options.title.clone();
        Self {
            options,
            proxy,
            pending: Arc::new(AtomicBool::new(false)),
            receiver: None,
            session: None,
            view: None,
            terminal,
            paste: Paste::default(),
            paste_due: None,
            forwarded: ForwardedKeys::default(),
            mouse: Mouse::default(),
            mods: ModifiersState::empty(),
            focused: false,
            preedit: String::new(),
            title,
            status: 0,
        }
    }

    fn init(&mut self, event_loop: &ActiveEventLoop) -> Result<(), (u8, Box<dyn Error>)> {
        let view = View::new(event_loop, &self.options).map_err(|err| (1, err))?;
        view.window.set_ime_purpose(ImePurpose::Terminal);
        view.window.set_ime_allowed(true);
        let size = view.size;
        self.view = Some(view);
        self.apply_size(size).map_err(|err| (1, err))?;

        let (tx, rx) = mpsc::sync_channel(EVENT_CAPACITY);
        self.receiver = Some(rx);
        self.pending.store(false, Ordering::Release);
        let pending = Arc::clone(&self.pending);
        let proxy = self.proxy.clone();
        let emit = move |event: session::Event| {
            if tx.send(event).is_err() {
                return;
            }
            wake_event_loop(&pending, &proxy);
        };
        let session = Session::spawn(&self.options, size, emit)
            .map_err(|err| spawn_failure(&self.options, err))?;
        self.session = Some(session);
        self.request_redraw();
        Ok(())
    }

    fn apply_size(&mut self, size: WindowSize) -> Result<(), Box<dyn Error>> {
        if self.terminal.size == size {
            return Ok(());
        }
        self.terminal.resize(size);
        self.terminal.clear_selection();
        self.mouse.cancel_drag();
        if let Some(session) = &self.session {
            session.resize(size)?;
        }
        self.write_replies();
        Ok(())
    }

    fn sync_size(&mut self, event_loop: &ActiveEventLoop) {
        let Some(size) = self.view.as_ref().map(|view| view.size) else {
            return;
        };
        if let Err(err) = self.apply_size(size) {
            self.fail(event_loop, err);
        }
    }

    fn update_view<E: fmt::Display>(
        &mut self,
        event_loop: &ActiveEventLoop,
        update: impl FnOnce(&mut View) -> Result<(), E>,
    ) {
        let result = match &mut self.view {
            Some(view) => update(view),
            None => return,
        };
        match result {
            Ok(()) => {
                self.sync_size(event_loop);
                self.request_redraw();
            }
            Err(err) => self.fail(event_loop, err),
        }
    }

    fn request_redraw(&self) {
        if let Some(view) = &self.view {
            view.window.request_redraw();
        }
    }

    fn send(&mut self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        if let Some(session) = &self.session
            && !session.send(bytes)
        {
            eprintln!("xt: PTY write rejected: write queue is full or disconnected");
        }
    }

    fn write_replies(&mut self) {
        let replies = self.terminal.take_replies();
        self.send(replies);
    }

    fn type_bytes(&mut self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        self.terminal.scroll(i32::MIN);
        self.terminal.clear_selection();
        self.send(bytes);
        self.write_replies();
        self.request_redraw();
    }

    /// Handle one explicit paste gesture. Returns true when the gesture was
    /// consumed, or false for a png-only Ctrl+V that should fall back to a
    /// normal key press.
    fn paste(&mut self, primary: bool, png_only: bool) -> bool {
        if self.session.is_none() {
            return true;
        }
        if self.terminal.paste_events {
            if !self.focused {
                return !png_only;
            }
            let response = {
                let paste = &mut self.paste;
                let view = self.view.as_ref();
                paste.begin(primary, png_only, || match view {
                    Some(view) => view.paste(primary),
                    None => Err(io::Error::other("clipboard unavailable")),
                })
            };
            return match response {
                Some(bytes) => {
                    self.send(bytes);
                    true
                }
                None => !png_only,
            };
        }
        if png_only {
            return false;
        }
        let Some(view) = self.view.as_ref() else {
            return true;
        };
        let Ok(text) = view.paste(primary) else {
            return true;
        };
        if text.is_empty() {
            return true;
        }
        if text.len() > MAX_PASTE_BYTES {
            eprintln!("xt: paste rejected: content exceeds {MAX_PASTE_BYTES} bytes");
            return true;
        }
        let bytes = input::paste(&text, self.terminal.mode);
        self.type_bytes(bytes);
        true
    }

    fn sync_title(&mut self) {
        let title = match self.terminal.title.as_deref() {
            Some(title) if !title.is_empty() => title,
            _ => &self.options.title,
        };
        if title == self.title {
            return;
        }
        self.title.clear();
        self.title.push_str(title);
        if let Some(view) = &self.view {
            view.window.set_title(&self.title);
        }
    }

    fn handle_output(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let focused = self.focused;
        let paste = &mut self.paste;
        let mut paste_packet = false;
        self.terminal
            .feed_with_paste(bytes, |payload, enabled, out| {
                if payload.is_some() {
                    paste_packet = true;
                }
                paste.packet(payload, enabled, focused, out);
            });
        self.write_replies();
        self.sync_title();
        if paste_packet && self.paste_due.is_none() {
            self.paste_due = Some(Instant::now());
        }
        self.request_redraw();
    }

    fn drain_events(&mut self, event_loop: &ActiveEventLoop) {
        // Clear before try_recv so events queued during this drain can claim
        // a fresh wake instead of being hidden by the wake being consumed.
        self.pending.store(false, Ordering::Release);
        let start = Instant::now();
        let mut processed = 0usize;
        loop {
            if processed >= EVENT_BUDGET || start.elapsed() >= TIME_BUDGET {
                // Share the pending claim with producers: if one already
                // queued a wake, the next drain will consume it. Otherwise,
                // schedule the wake needed to drain the remaining channel.
                if self.receiver.is_some() {
                    wake_event_loop(&self.pending, &self.proxy);
                }
                break;
            }
            let event = match self.receiver.as_ref().map(Receiver::try_recv) {
                Some(Ok(event)) => event,
                Some(Err(TryRecvError::Empty)) | None => break,
                Some(Err(TryRecvError::Disconnected)) => {
                    self.receiver = None;
                    break;
                }
            };
            match event {
                session::Event::Output(bytes) => self.handle_output(&bytes),
                session::Event::Exit(code) => {
                    self.status = code;
                    if self.options.hold {
                        self.receiver = None;
                        self.session = None;
                        self.paste.revoke();
                        self.paste_due = None;
                        self.request_redraw();
                        break;
                    }
                    self.shutdown(event_loop);
                    break;
                }
                session::Event::Error(message) => {
                    eprintln!("xt: {message}");
                    self.status = 1;
                    self.shutdown(event_loop);
                    break;
                }
            }
            processed += 1;
        }
    }

    /// Stop the UI without altering the child exit status.
    fn shutdown(&mut self, event_loop: &ActiveEventLoop) {
        // Unblock a session thread waiting on the bounded channel before the
        // session is dropped and joins it.
        self.receiver = None;
        self.session = None;
        self.paste.revoke();
        self.paste_due = None;
        event_loop.exit();
    }

    fn fail(&mut self, event_loop: &ActiveEventLoop, err: impl fmt::Display) {
        self.fail_with(event_loop, 1, err);
    }

    fn fail_with(&mut self, event_loop: &ActiveEventLoop, status: u8, err: impl fmt::Display) {
        eprintln!("xt: {err}");
        self.status = status;
        self.shutdown(event_loop);
    }

    fn draw(&mut self, event_loop: &ActiveEventLoop) {
        let result = match &mut self.view {
            Some(view) => view.draw(&self.terminal, self.focused, &self.preedit),
            None => return,
        };
        if let Err(err) = result {
            self.fail(event_loop, err);
        }
    }

    fn handle_mouse(&mut self, event: &WindowEvent) {
        let Some((size, origin)) = self.view.as_ref().map(|view| (view.size, view.origin)) else {
            return;
        };
        let action = self
            .mouse
            .handle(event, self.mods, &mut self.terminal, size, origin);
        match action {
            mouse::Action::None => {}
            mouse::Action::Redraw => self.request_redraw(),
            mouse::Action::CopyPrimary(text) => {
                if let Some(view) = &mut self.view {
                    view.copy(text, true);
                }
            }
            mouse::Action::PastePrimary => {
                self.paste(true, false);
            }
            mouse::Action::Write(bytes) => self.send(bytes),
        }
    }

    fn handle_key(&mut self, event_loop: &ActiveEventLoop, event: &KeyEvent) {
        let physical = event.physical_key;
        if event.state == ElementState::Released {
            if self.forwarded.release(physical) {
                let bytes = self.encode_key(event);
                if !bytes.is_empty() {
                    self.send(bytes);
                }
            }
            return;
        }

        let ctrl_fallback = input::ctrl_ascii_fallback(&event.logical_key, physical, self.mods);
        if let Some(shortcut) = resolve_shortcut(
            &self.options.config,
            &event.logical_key,
            ctrl_fallback.as_ref(),
            self.mods,
        ) {
            if event.repeat
                && matches!(
                    shortcut,
                    Shortcut::Copy | Shortcut::Paste | Shortcut::PastePrimary
                )
            {
                return;
            }
            self.handle_shortcut(event_loop, shortcut);
            return;
        }

        let paste_key = ctrl_fallback.as_ref().unwrap_or(&event.logical_key);
        if prefers_png_paste(
            self.options.config.default_paste(),
            self.terminal.paste_events,
            self.focused,
            paste_key,
            self.mods,
        ) {
            if event.repeat {
                if !self.forwarded.contains(physical) {
                    return;
                }
            } else if self.paste(false, true) {
                return;
            }
        }

        if !self.preedit.is_empty() {
            return;
        }
        if event.repeat && !self.forwarded.contains(physical) {
            return;
        }
        let bytes = self.encode_key(event);
        if bytes.is_empty() {
            return;
        }
        if !event.repeat {
            self.forwarded.press(physical);
        }
        self.type_bytes(bytes);
    }

    fn encode_key(&self, event: &KeyEvent) -> Vec<u8> {
        input::encode_key(
            event,
            self.mods,
            self.terminal.mode,
            self.terminal.keyboard_flags(),
            self.terminal.modify_other_keys,
        )
    }

    fn handle_shortcut(&mut self, event_loop: &ActiveEventLoop, shortcut: Shortcut) {
        match shortcut {
            Shortcut::Copy => {
                if let Some(text) = self.terminal.selection_text()
                    && let Some(view) = &self.view
                {
                    view.copy(text, false);
                }
            }
            Shortcut::Paste => {
                self.paste(false, false);
            }
            Shortcut::PastePrimary => {
                self.paste(true, false);
            }
            Shortcut::ScrollUp => {
                self.terminal.scroll(page(self.terminal.size.num_lines));
                self.request_redraw();
            }
            Shortcut::ScrollDown => {
                self.terminal.scroll(-page(self.terminal.size.num_lines));
                self.request_redraw();
            }
            Shortcut::Zoom(delta) => {
                self.update_view(event_loop, |view| view.zoom(delta));
            }
        }
    }

    fn handle_ime(&mut self, ime: &Ime) {
        match ime {
            Ime::Enabled => {}
            Ime::Preedit(text, _) => {
                if self.preedit != *text {
                    self.preedit.clone_from(text);
                    self.request_redraw();
                }
            }
            Ime::Commit(text) => {
                let bytes = text.as_bytes().to_vec();
                self.preedit.clear();
                if bytes.is_empty() {
                    self.request_redraw();
                } else {
                    self.type_bytes(bytes);
                }
            }
            Ime::Disabled => {
                if !self.preedit.is_empty() {
                    self.preedit.clear();
                    self.request_redraw();
                }
            }
        }
    }

    fn focus(&mut self, focused: bool) {
        self.focused = focused;
        if !focused {
            self.mods = ModifiersState::empty();
            self.preedit.clear();
            self.forwarded.clear();
            self.paste.revoke();
            self.paste_due = None;
        }
        if self.terminal.mode.contains(TermMode::FOCUS_IN_OUT) {
            let report = if focused {
                b"\x1b[I".to_vec()
            } else {
                b"\x1b[O".to_vec()
            };
            self.send(report);
        }
        self.request_redraw();
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.view.is_some() {
            return;
        }
        if let Err((status, err)) = self.init(event_loop) {
            self.fail_with(event_loop, status, err);
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, _event: ()) {
        self.drain_events(event_loop);
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if self
            .view
            .as_ref()
            .is_none_or(|view| view.window.id() != window_id)
        {
            return;
        }
        if matches!(
            &event,
            WindowEvent::CursorMoved { .. }
                | WindowEvent::CursorLeft { .. }
                | WindowEvent::MouseInput { .. }
                | WindowEvent::MouseWheel { .. }
                | WindowEvent::Focused(false)
        ) {
            self.handle_mouse(&event);
        }
        match &event {
            WindowEvent::CloseRequested => self.shutdown(event_loop),
            WindowEvent::Resized(size) => {
                self.update_view(event_loop, |view| view.resize(*size));
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.update_view(event_loop, |view| view.rescale(*scale_factor));
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.mods = modifiers.state();
            }
            WindowEvent::Focused(focused) => self.focus(*focused),
            WindowEvent::KeyboardInput { event: key, .. } => {
                self.handle_key(event_loop, key);
            }
            WindowEvent::Ime(ime) => self.handle_ime(ime),
            WindowEvent::RedrawRequested => self.draw(event_loop),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        self.paste.expire(now);
        let (graphics_changed, graphics_next) = self.terminal.graphics_mut().tick(now);
        if graphics_changed {
            self.request_redraw();
        }
        let view_geometry = self.view.as_ref().map(|view| (view.size, view.origin));
        let (mouse_changed, mouse_next) = match view_geometry {
            Some((size, origin)) => self.mouse.tick(now, &mut self.terminal, size, origin),
            None => (false, None),
        };
        if mouse_changed {
            self.request_redraw();
        }
        if let Some(due) = self.paste_due
            && due <= now
        {
            if let Some(session) = &self.session {
                let more = self.paste.pump(|bytes| session.send(bytes));
                self.paste_due = paste_pump_deadline(now, more);
            } else {
                self.paste_due = None;
                self.paste.revoke();
            }
        }
        let view_frame = self.view.as_ref().and_then(View::next_frame);
        if view_frame.is_some_and(|frame| frame <= now)
            || graphics_next.is_some_and(|next| next <= now)
        {
            self.request_redraw();
        }
        let deadline = earliest_after(
            now,
            [
                view_frame,
                graphics_next,
                mouse_next,
                self.paste.expires_at(),
                self.paste_due,
            ],
        );
        event_loop.set_control_flow(match deadline {
            Some(deadline) => ControlFlow::WaitUntil(deadline),
            None => ControlFlow::Wait,
        });
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.receiver = None;
        self.session = None;
        self.paste.revoke();
        self.paste_due = None;
        // Ends the clipboard thread before the event loop returns.
        self.view = None;
    }
}

/// Classify a failed spawn for an explicit command: 127 when the program
/// cannot be found, 126 when it exists but is a directory or not executable,
/// and 1 for invalid paths or other spawn errors. Only replace the raw
/// portable-pty error when it may echo the whole PATH; the session already
/// provides precise cwd and PTY errors.
fn spawn_failure(options: &Options, error: Box<dyn Error>) -> (u8, Box<dyn Error>) {
    if options
        .directory
        .as_deref()
        .is_some_and(|directory| !directory.is_dir())
    {
        return (1, error);
    }
    let Some(program) = options.command.first() else {
        return (1, error);
    };
    let Some(command) = explicit_command_status(options) else {
        return (1, error);
    };
    let message = match command {
        CommandStatus::NotFound => format!("{program}: command not found"),
        CommandStatus::NotExecutable => format!("{program}: permission denied"),
        CommandStatus::InvalidPath => format!("{program}: invalid path"),
        CommandStatus::Other => return (1, error),
    };
    (command.code(), Box::new(io::Error::other(message)))
}

fn explicit_command_status(options: &Options) -> Option<CommandStatus> {
    let program = options.command.first()?;
    let cwd = child_cwd(options.directory.as_deref())?;
    let path = std::env::var_os("PATH").unwrap_or_else(|| OsString::from(DEFAULT_PATH));
    Some(classify_command(&cwd, OsStr::new(program), &path))
}

fn child_cwd(directory: Option<&Path>) -> Option<PathBuf> {
    let cwd = match directory {
        Some(directory) if directory.is_absolute() => directory.to_path_buf(),
        Some(directory) => std::env::current_dir().ok()?.join(directory),
        None => std::env::current_dir().ok()?,
    };
    cwd.is_dir().then_some(cwd)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommandStatus {
    NotFound,
    NotExecutable,
    InvalidPath,
    Other,
}

impl CommandStatus {
    fn code(self) -> u8 {
        match self {
            Self::NotFound => 127,
            Self::NotExecutable => 126,
            Self::InvalidPath | Self::Other => 1,
        }
    }
}

fn classify_command(cwd: &Path, program: &OsStr, path: &OsStr) -> CommandStatus {
    if program.is_empty() || program.as_bytes().contains(&0) {
        return CommandStatus::InvalidPath;
    }
    let program_path = Path::new(program);
    if program.as_bytes().contains(&b'/') {
        return match classify(&cwd.join(program_path)) {
            Candidate::Missing => CommandStatus::NotFound,
            Candidate::NotExecutable => CommandStatus::NotExecutable,
            Candidate::Executable => CommandStatus::Other,
            Candidate::Invalid => CommandStatus::InvalidPath,
        };
    }

    let mut denied = false;
    for directory in std::env::split_paths(path) {
        let candidate = cwd.join(&directory).join(program_path);
        match classify(&candidate) {
            Candidate::Missing | Candidate::Invalid => {}
            Candidate::NotExecutable => denied = true,
            Candidate::Executable => return CommandStatus::Other,
        }
    }
    if denied {
        CommandStatus::NotExecutable
    } else {
        CommandStatus::NotFound
    }
}

enum Candidate {
    Missing,
    NotExecutable,
    Executable,
    Invalid,
}

fn classify(path: &Path) -> Candidate {
    match fs::metadata(path) {
        Ok(metadata) => {
            if metadata.is_dir() || metadata.permissions().mode() & 0o111 == 0 {
                Candidate::NotExecutable
            } else {
                Candidate::Executable
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Candidate::Missing,
        Err(_) => Candidate::Invalid,
    }
}

#[derive(Default)]
struct ForwardedKeys {
    keys: HashSet<PhysicalKey>,
}

impl ForwardedKeys {
    fn press(&mut self, key: PhysicalKey) {
        self.keys.insert(key);
    }

    fn contains(&self, key: PhysicalKey) -> bool {
        self.keys.contains(&key)
    }

    fn release(&mut self, key: PhysicalKey) -> bool {
        self.keys.remove(&key)
    }

    fn clear(&mut self) {
        self.keys.clear();
    }
}

fn resolve_shortcut(
    config: &crate::config::Config,
    key: &Key,
    fallback: Option<&Key>,
    mods: ModifiersState,
) -> Option<Shortcut> {
    config
        .shortcut(key, mods)
        .or_else(|| fallback.and_then(|fallback_key| config.shortcut(fallback_key, mods)))
}

fn is_ctrl_v_key(key: &Key, mods: ModifiersState) -> bool {
    mods == ModifiersState::CONTROL
        && matches!(key, Key::Character(chars) if chars.as_str().eq_ignore_ascii_case("v"))
}

fn prefers_png_paste(
    default_paste: bool,
    paste_events: bool,
    focused: bool,
    key: &Key,
    mods: ModifiersState,
) -> bool {
    default_paste && paste_events && focused && is_ctrl_v_key(key, mods)
}

fn paste_pump_deadline(now: Instant, more: bool) -> Option<Instant> {
    more.then(|| now + PASTE_PUMP_INTERVAL)
}

fn earliest_after(
    now: Instant,
    deadlines: impl IntoIterator<Item = Option<Instant>>,
) -> Option<Instant> {
    deadlines
        .into_iter()
        .flatten()
        .filter(|&deadline| deadline > now)
        .min()
}

fn page(rows: u16) -> i32 {
    i32::from(rows.saturating_sub(1).max(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use winit::keyboard::KeyCode;

    const CTRL: ModifiersState = ModifiersState::CONTROL;
    const SHIFT: ModifiersState = ModifiersState::SHIFT;
    const ALT: ModifiersState = ModifiersState::ALT;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "xt-app-{}-{}-{label}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&path).expect("create test directory");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn file(&self, relative: &str, mode: u32) -> PathBuf {
            let path = self.0.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            path
        }

        fn dir(&self, relative: &str) -> PathBuf {
            let path = self.0.join(relative);
            fs::create_dir_all(&path).unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn os(path: &Path) -> &OsStr {
        path.as_os_str()
    }

    fn command_status(cwd: &Path, program: &OsStr, path: &OsStr) -> u8 {
        classify_command(cwd, program, path).code()
    }

    fn spawn_failure_status(options: &Options) -> u8 {
        explicit_command_status(options).map_or(1, CommandStatus::code)
    }

    #[test]
    fn explicit_command_failure_status() {
        let temp = TempDir::new("explicit");
        let executable = temp.file("bin/run", 0o755);
        let plain = temp.file("plain", 0o644);
        let directory = temp.dir("folder");
        let missing = temp.path().join("missing");
        let path = OsStr::new(DEFAULT_PATH);

        assert_eq!(command_status(temp.path(), os(&executable), path), 1);
        assert_eq!(command_status(temp.path(), os(&plain), path), 126);
        assert_eq!(command_status(temp.path(), os(&directory), path), 126);
        assert_eq!(command_status(temp.path(), os(&missing), path), 127);

        assert_eq!(
            command_status(temp.path(), OsStr::new("./bin/run"), path),
            1
        );
        assert_eq!(
            command_status(temp.path(), OsStr::new("./plain"), path),
            126
        );
        assert_eq!(
            command_status(temp.path(), OsStr::new("./missing"), path),
            127
        );

        assert_eq!(command_status(temp.path(), OsStr::new(""), path), 1);
        assert_eq!(
            command_status(temp.path(), OsStr::new("plain/child"), path),
            1
        );
        assert_eq!(
            command_status(temp.path(), OsStr::new("bad\0name"), path),
            1
        );
        assert_eq!(
            command_status(temp.path(), OsStr::new("bad\0/path"), path),
            1
        );
    }

    #[test]
    fn path_search_failure_status() {
        let temp = TempDir::new("path");
        let other = temp.dir("other");
        let bin = temp.dir("bin");
        let path = std::env::join_paths([&other, &bin]).unwrap();
        let path = path.as_os_str();

        assert_eq!(
            command_status(temp.path(), OsStr::new("missing"), path),
            127
        );

        temp.file("other/plain", 0o644);
        assert_eq!(command_status(temp.path(), OsStr::new("plain"), path), 126);

        temp.dir("other/adirectory");
        assert_eq!(
            command_status(temp.path(), OsStr::new("adirectory"), path),
            126
        );

        temp.file("bin/tool", 0o755);
        assert_eq!(command_status(temp.path(), OsStr::new("tool"), path), 1);

        temp.file("other/later", 0o644);
        temp.file("bin/later", 0o755);
        assert_eq!(command_status(temp.path(), OsStr::new("later"), path), 1);

        let empty = OsStr::new("");
        assert_eq!(command_status(temp.path(), OsStr::new("tool"), empty), 127);
        temp.file("cwd-tool", 0o755);
        assert_eq!(
            command_status(temp.path(), OsStr::new("cwd-tool"), empty),
            1
        );
        assert_eq!(
            command_status(temp.path(), OsStr::new("tool"), OsStr::new("bin")),
            1
        );
    }

    #[test]
    fn spawn_failure_status_uses_explicit_command_and_cwd() {
        let temp = TempDir::new("options");
        let missing = temp.path().join("missing");
        let plain = temp.file("plain", 0o644);

        let options = Options {
            command: vec![missing.to_string_lossy().into_owned()],
            directory: Some(temp.path().to_path_buf()),
            ..Options::default()
        };
        assert_eq!(spawn_failure_status(&options), 127);

        let options = Options {
            command: vec![plain.to_string_lossy().into_owned()],
            directory: Some(temp.path().to_path_buf()),
            ..Options::default()
        };
        assert_eq!(spawn_failure_status(&options), 126);

        let options = Options {
            command: vec!["sh".to_owned()],
            directory: Some(temp.path().join("absent")),
            ..Options::default()
        };
        assert_eq!(spawn_failure_status(&options), 1);

        let options = Options {
            command: Vec::new(),
            directory: Some(temp.path().to_path_buf()),
            ..Options::default()
        };
        assert_eq!(spawn_failure_status(&options), 1);
    }

    #[test]
    fn spawn_failure_reports_short_message_without_path() {
        let temp = TempDir::new("message");
        let missing = temp.path().join("missing");
        let plain = temp.file("plain", 0o644);
        let executable = temp.file("bin/run", 0o755);
        let raw = || -> Box<dyn Error> { io::Error::other("raw PATH=/secret").into() };

        let options = Options {
            command: vec![missing.to_string_lossy().into_owned()],
            directory: Some(temp.path().to_path_buf()),
            ..Options::default()
        };
        let missing_text = missing.to_string_lossy();
        let (status, error) = spawn_failure(&options, raw());
        assert_eq!(status, 127);
        let message = error.to_string();
        assert!(message.contains(missing_text.as_ref()), "{message}");
        assert!(message.contains("command not found"), "{message}");
        assert!(!message.contains("PATH"), "{message}");

        let options = Options {
            command: vec![plain.to_string_lossy().into_owned()],
            directory: Some(temp.path().to_path_buf()),
            ..Options::default()
        };
        let plain_text = plain.to_string_lossy();
        let (status, error) = spawn_failure(&options, raw());
        assert_eq!(status, 126);
        let message = error.to_string();
        assert!(message.contains(plain_text.as_ref()), "{message}");
        assert!(message.contains("permission denied"), "{message}");
        assert!(!message.contains("PATH"), "{message}");

        let options = Options {
            command: vec!["plain/child".to_owned()],
            directory: Some(temp.path().to_path_buf()),
            ..Options::default()
        };
        let (status, error) = spawn_failure(&options, raw());
        assert_eq!(status, 1);
        assert!(error.to_string().contains("invalid path"), "{error}");

        let options = Options {
            command: vec![executable.to_string_lossy().into_owned()],
            directory: Some(temp.path().to_path_buf()),
            ..Options::default()
        };
        let (status, error) = spawn_failure(&options, raw());
        assert_eq!(status, 1);
        assert_eq!(error.to_string(), "raw PATH=/secret");

        let options = Options {
            command: vec!["/bin/true".to_owned()],
            directory: Some(temp.path().join("absent")),
            ..Options::default()
        };
        let cwd_error: Box<dyn Error> =
            io::Error::other("working directory /absent: No such file or directory").into();
        let (status, error) = spawn_failure(&options, cwd_error);
        assert_eq!(status, 1);
        assert_eq!(
            error.to_string(),
            "working directory /absent: No such file or directory"
        );

        let options = Options {
            command: Vec::new(),
            directory: Some(temp.path().to_path_buf()),
            ..Options::default()
        };
        let (status, error) = spawn_failure(&options, raw());
        assert_eq!(status, 1);
        assert_eq!(error.to_string(), "raw PATH=/secret");
    }

    #[test]
    fn forwarded_keys_track_press_and_release() {
        let mut keys = ForwardedKeys::default();
        let a = PhysicalKey::Code(winit::keyboard::KeyCode::KeyA);
        let b = PhysicalKey::Code(winit::keyboard::KeyCode::KeyB);

        keys.press(a);
        assert!(keys.contains(a));
        assert!(keys.release(a));
        assert!(!keys.release(a));
        assert!(!keys.contains(a));

        // A press swallowed by a shortcut or IME never enters the tracker.
        assert!(!keys.release(b));

        keys.press(a);
        keys.press(b);
        keys.clear();
        assert!(!keys.release(a));
        assert!(!keys.release(b));
    }

    #[test]
    fn ctrl_v_png_paste_requires_default_enabled_and_focus() {
        let v = Key::Character("v".into());
        let upper = Key::Character("V".into());
        let cyr_v = Key::Character("м".into());
        let fallback_v =
            input::ctrl_ascii_fallback(&cyr_v, PhysicalKey::Code(KeyCode::KeyV), CTRL).unwrap();
        assert!(prefers_png_paste(true, true, true, &v, CTRL));
        assert!(prefers_png_paste(true, true, true, &upper, CTRL));
        assert!(prefers_png_paste(true, true, true, &fallback_v, CTRL));
        assert!(!prefers_png_paste(false, true, true, &v, CTRL));
        assert!(!prefers_png_paste(true, false, true, &v, CTRL));
        assert!(!prefers_png_paste(true, true, false, &v, CTRL));
        assert!(!prefers_png_paste(true, true, true, &v, CTRL | SHIFT));
        assert!(!prefers_png_paste(true, true, true, &v, CTRL | ALT));
        assert!(!prefers_png_paste(true, true, true, &cyr_v, CTRL));
    }

    fn load_config(text: &str) -> crate::config::Config {
        let temp = TempDir::new("config");
        let path = temp.path().join("xt.ini");
        fs::write(&path, text).unwrap();
        crate::config::Config::load(Some(&path)).unwrap()
    }

    #[test]
    fn ctrl_fallback_shortcuts_keep_original_custom_conflict_and_none() {
        let mods = CTRL | SHIFT;
        let cyr_c = Key::Character("с".into());
        let cyr_v = Key::Character("м".into());
        let fallback_c = input::ctrl_ascii_fallback(&cyr_c, PhysicalKey::Code(KeyCode::KeyC), mods);
        let fallback_v = input::ctrl_ascii_fallback(&cyr_v, PhysicalKey::Code(KeyCode::KeyV), mods);
        let default = crate::config::Config::default();
        assert_eq!(
            resolve_shortcut(&default, &cyr_c, fallback_c.as_ref(), mods),
            Some(Shortcut::Copy)
        );
        assert_eq!(
            resolve_shortcut(&default, &cyr_v, fallback_v.as_ref(), mods),
            Some(Shortcut::Paste)
        );
        let v = Key::Character("v".into());
        let c = Key::Character("c".into());
        assert_eq!(
            resolve_shortcut(&default, &c, Some(&v), mods),
            Some(Shortcut::Copy)
        );
        let conflict = load_config("[key-bindings]\ncopy=Ctrl+Shift+V\npaste=none\n");
        assert_eq!(
            resolve_shortcut(&conflict, &cyr_v, fallback_v.as_ref(), mods),
            Some(Shortcut::Copy)
        );
        assert_eq!(
            resolve_shortcut(&conflict, &cyr_c, fallback_c.as_ref(), mods),
            None
        );
        let disabled = load_config("[key-bindings]\npaste=none\n");
        assert_eq!(
            resolve_shortcut(&disabled, &cyr_v, fallback_v.as_ref(), mods),
            None
        );
    }

    #[test]
    fn deadlines_ignore_expired_instants_and_choose_earliest() {
        let now = Instant::now();
        let expired = now.checked_sub(Duration::from_millis(1)).unwrap_or(now);
        let soon = now + Duration::from_millis(10);
        let later = now + Duration::from_millis(50);
        assert_eq!(
            earliest_after(now, [Some(expired), Some(later), Some(soon), None]),
            Some(soon)
        );
        assert_eq!(earliest_after(now, [Some(expired), Some(now), None]), None);
        assert_eq!(earliest_after(now, [None]), None);
        assert_eq!(
            paste_pump_deadline(now, true),
            Some(now + PASTE_PUMP_INTERVAL)
        );
        assert_eq!(paste_pump_deadline(now, false), None);
        assert!(now + PASTE_PUMP_INTERVAL > now);
    }

    #[test]
    fn page_size_leaves_a_visible_row() {
        assert_eq!(page(0), 1);
        assert_eq!(page(1), 1);
        assert_eq!(page(24), 23);
    }

    #[test]
    fn wake_claim_coalesces_and_rearms_budget_tail() {
        let pending = AtomicBool::new(false);
        let (tx, rx) = mpsc::sync_channel::<usize>(EVENT_CAPACITY);
        let mut wakes = 0usize;
        for event in 0..EVENT_BUDGET {
            tx.send(event).unwrap();
            request_wake(&pending, || wakes += 1);
        }
        assert_eq!(wakes, 1);
        assert!(pending.load(Ordering::Acquire));

        // A producer wake during a drain overlaps the budget yield.
        pending.store(false, Ordering::Release);
        for expected in 0..EVENT_BUDGET {
            assert_eq!(rx.try_recv().unwrap(), expected);
            if expected == 4 {
                tx.send(100).unwrap();
                request_wake(&pending, || wakes += 1);
            }
        }
        request_wake(&pending, || wakes += 1);
        assert_eq!(wakes, 2);

        // The next drain clears first and collects the tail.
        pending.store(false, Ordering::Release);
        assert_eq!(rx.try_recv().unwrap(), 100);
        assert!(rx.try_recv().is_err());
        assert!(!pending.load(Ordering::Acquire));

        // Without a producer wake, the budget yield re-arms once.
        request_wake(&pending, || wakes += 1);
        assert_eq!(wakes, 3);
        assert!(pending.load(Ordering::Acquire));
    }
}
