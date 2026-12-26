//! Winit application loop and terminal window state.

use std::collections::{HashSet, VecDeque};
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
use winit::keyboard::{Key, ModifiersState, NamedKey, PhysicalKey};
use winit::window::{ImePurpose, Theme as WindowTheme, WindowId};

use crate::cli::Options;
use crate::config::{ColorScheme, Shortcut};
use crate::input::{self, MAX_DEFERRED_INPUT_BYTES, MAX_DEFERRED_INPUT_ENTRIES, MAX_PASTE_BYTES};
use crate::model::{TermMode, WindowSize};
use crate::mouse::{self, Mouse};
use crate::paste::{CAPTURE_TIMEOUT, CAPTURE_UI_TIMEOUT, PLAIN_PASTE_TIMEOUT, Paste, WorkerResult};
use crate::session::{self, Session};
use crate::terminal::{ClipboardEvent, Terminal};
use crate::theme::ThemeWatcher;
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum PasteRequestKind {
    Events { primary: bool, png_only: bool },
    Text { primary: bool },
}

struct PendingPaste {
    id: u64,
    kind: PasteRequestKind,
    deadline: Instant,
    term_mode: TermMode,
    fallback_press: Vec<u8>,
    fallback_physical: Option<PhysicalKey>,
}

struct QueuedPaste {
    kind: PasteRequestKind,
    term_mode: TermMode,
    deadline: Instant,
}

enum DeferredInput {
    Bytes(Vec<u8>),
    PngRelease {
        physical: PhysicalKey,
        bytes: Vec<u8>,
    },
    Paste(QueuedPaste),
}

impl DeferredInput {
    fn bytes_len(&self) -> usize {
        match self {
            Self::Bytes(bytes) | Self::PngRelease { bytes, .. } => bytes.len(),
            Self::Paste(_) => 0,
        }
    }
}

#[derive(Default)]
struct DeferredInputQueue {
    entries: VecDeque<DeferredInput>,
    bytes: usize,
}

impl DeferredInputQueue {
    fn has_room(&self, size: usize) -> bool {
        self.entries.len() < MAX_DEFERRED_INPUT_ENTRIES
            && self.bytes.saturating_add(size) <= MAX_DEFERRED_INPUT_BYTES
    }

    fn resolve_png_releases(&mut self, fallback: bool, forwarded: &mut ForwardedKeys) {
        self.entries.retain_mut(|entry| {
            if let DeferredInput::PngRelease { physical, bytes } = entry {
                if !fallback || !forwarded.release(*physical) {
                    self.bytes -= bytes.len();
                    return false;
                }
                *entry = DeferredInput::Bytes(std::mem::take(bytes));
            }
            true
        });
    }

    fn pop_front(&mut self) -> Option<DeferredInput> {
        let entry = self.entries.pop_front()?;
        self.bytes = self.bytes.saturating_sub(entry.bytes_len());
        Some(entry)
    }

    fn drain_prefix(&mut self) -> (Vec<u8>, Option<QueuedPaste>) {
        let mut bytes = Vec::new();
        while let Some(entry) = self.pop_front() {
            match entry {
                DeferredInput::Bytes(data) => bytes.extend_from_slice(&data),
                DeferredInput::PngRelease { bytes: data, .. } => {
                    bytes.extend_from_slice(&data);
                }
                DeferredInput::Paste(next) => return (bytes, Some(next)),
            }
        }
        (bytes, None)
    }
}

fn take_pending_input_state(
    pending: PendingPaste,
    deferred: DeferredInputQueue,
    emit_png: bool,
    forwarded: &mut ForwardedKeys,
) -> Vec<u8> {
    let mut out = Vec::new();
    let emit_press = emit_png
        && matches!(
            pending.kind,
            PasteRequestKind::Events { png_only: true, .. }
        );
    if emit_press {
        out.extend_from_slice(&pending.fallback_press);
        if !pending.fallback_press.is_empty()
            && let Some(physical) = pending.fallback_physical
        {
            forwarded.press(physical);
        }
    }
    for entry in deferred.entries {
        match entry {
            DeferredInput::Bytes(bytes) => out.extend_from_slice(&bytes),
            DeferredInput::PngRelease { physical, bytes } => {
                if emit_press && forwarded.release(physical) {
                    out.extend_from_slice(&bytes);
                }
            }
            DeferredInput::Paste(_) => {}
        }
    }
    out
}

fn result_is_current(pending: &PendingPaste, id: u64, now: Instant) -> bool {
    id == pending.id && now < pending.deadline
}

fn result_state_allows(kind: PasteRequestKind, focused: bool, paste_events: bool) -> bool {
    match kind {
        PasteRequestKind::Events { .. } => focused && paste_events,
        PasteRequestKind::Text { .. } => focused && !paste_events,
    }
}

fn paste_mode_changed(was: bool, now: bool, reset: bool) -> bool {
    reset || was != now
}

fn plain_paste_bytes(text: &str, mode: TermMode) -> Option<Vec<u8>> {
    if text.is_empty() {
        return Some(Vec::new());
    }
    if text.len() > MAX_PASTE_BYTES {
        return None;
    }
    Some(input::paste(text, mode))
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
    system_scheme: ColorScheme,
    theme_watcher: Option<ThemeWatcher>,
    paste: Paste,
    paste_pending: Option<PendingPaste>,
    paste_deferred: DeferredInputQueue,
    paste_next_id: u64,
    paste_due: Option<Instant>,
    forwarded: ForwardedKeys,
    mouse: Mouse,
    mods: ModifiersState,
    focused: bool,
    preedit: String,
    title: String,
    status: u8,
    url_mode_drawn: Option<u64>,
}

impl App {
    fn new(options: Options, proxy: EventLoopProxy<()>) -> Self {
        let size = WindowSize {
            num_cols: options.cols,
            num_lines: options.rows,
            ..WindowSize::default()
        };
        let system_scheme = ColorScheme::Dark;
        let mut terminal = Terminal::new(size);
        terminal.configure(&options.config, system_scheme);
        let title = options.title.clone();
        Self {
            options,
            proxy,
            pending: Arc::new(AtomicBool::new(false)),
            receiver: None,
            session: None,
            view: None,
            terminal,
            system_scheme,
            theme_watcher: None,
            paste: Paste::default(),
            paste_pending: None,
            paste_deferred: DeferredInputQueue::default(),
            paste_next_id: 0,
            paste_due: None,
            forwarded: ForwardedKeys::default(),
            mouse: Mouse::default(),
            mods: ModifiersState::empty(),
            focused: false,
            preedit: String::new(),
            title,
            status: 0,
            url_mode_drawn: None,
        }
    }

    fn init(&mut self, event_loop: &ActiveEventLoop) -> Result<(), (u8, Box<dyn Error>)> {
        self.pending.store(false, Ordering::Release);
        if self.options.config.follows_system_theme() {
            let pending = Arc::clone(&self.pending);
            let proxy = self.proxy.clone();
            let (scheme, watcher) = ThemeWatcher::spawn(move || {
                wake_event_loop(&pending, &proxy);
            });
            self.system_scheme = scheme;
            self.theme_watcher = watcher;
            self.terminal.configure(&self.options.config, scheme);
        }
        let light_theme = self
            .options
            .config
            .resolve_theme(self.system_scheme)
            .is_light();

        let pending = Arc::clone(&self.pending);
        let proxy = self.proxy.clone();
        let view = View::new(event_loop, &self.options, light_theme, move || {
            wake_event_loop(&pending, &proxy);
        })
        .map_err(|err| (1, err))?;
        view.window.set_ime_purpose(ImePurpose::Terminal);
        view.window.set_ime_allowed(true);
        let size = view.size;
        self.view = Some(view);
        self.apply_size(size).map_err(|err| (1, err))?;

        let (tx, rx) = mpsc::sync_channel(EVENT_CAPACITY);
        self.receiver = Some(rx);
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
        self.poll_theme_watcher();
        self.request_redraw();
        Ok(())
    }

    fn apply_system_scheme(&mut self, scheme: ColorScheme) {
        if !self.options.config.follows_system_theme() || self.system_scheme == scheme {
            return;
        }
        self.system_scheme = scheme;
        let resolved = self.options.config.resolve_theme(scheme);
        let changed = self.terminal.apply_theme(resolved);
        self.write_replies();
        if changed {
            if let Some(view) = &self.view {
                view.set_theme(resolved.is_light());
            }
            self.request_redraw();
        }
    }

    fn poll_theme_watcher(&mut self) {
        let mut latest = None;
        let mut disconnected = false;
        if let Some(watcher) = &self.theme_watcher {
            loop {
                match watcher.try_recv() {
                    Ok(scheme) => latest = Some(scheme),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            self.theme_watcher = None;
        }
        if let Some(scheme) = latest {
            self.apply_system_scheme(scheme);
        }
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
        if self.terminal.sync_deadline().is_none()
            && let Some(view) = &self.view
        {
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

    fn note_typed_input(&mut self) {
        self.terminal.scroll(i32::MIN);
        self.terminal.clear_selection();
        self.request_redraw();
    }

    fn paste_in_progress(&self) -> bool {
        self.paste_pending.is_some() || self.paste.transferring()
    }

    fn dispatch_typed(&mut self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        if self.paste_in_progress() {
            self.note_typed_input();
            self.queue_deferred(DeferredInput::Bytes(bytes));
        } else {
            self.type_bytes(bytes);
        }
    }

    fn dispatch_send(&mut self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        if self.paste_in_progress() {
            self.queue_deferred(DeferredInput::Bytes(bytes));
        } else {
            self.send(bytes);
        }
    }

    fn flush_deferred(&mut self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        self.send(bytes);
        self.write_replies();
    }

    fn queue_deferred(&mut self, entry: DeferredInput) {
        let size = entry.bytes_len();
        if !self.paste_deferred.has_room(size) {
            self.cancel_pending_paste(true, true);
            let mut bytes = Vec::new();
            match entry {
                DeferredInput::Bytes(data) => bytes.extend_from_slice(&data),
                DeferredInput::PngRelease {
                    physical,
                    bytes: data,
                } => {
                    if self.forwarded.release(physical) {
                        bytes.extend_from_slice(&data);
                    }
                }
                DeferredInput::Paste(_) => {}
            }
            self.flush_deferred(bytes);
            return;
        }
        self.paste_deferred.bytes += size;
        self.paste_deferred.entries.push_back(entry);
    }

    fn take_pending_input(&mut self, emit_png: bool) -> Vec<u8> {
        let pending = self.paste_pending.take().expect("pending paste");
        let deferred = std::mem::take(&mut self.paste_deferred);
        let typed_fallback = emit_png
            && matches!(
                pending.kind,
                PasteRequestKind::Events { png_only: true, .. }
            )
            && !pending.fallback_press.is_empty();
        let bytes = take_pending_input_state(pending, deferred, emit_png, &mut self.forwarded);
        if typed_fallback {
            self.note_typed_input();
        }
        bytes
    }

    fn next_paste_id(&mut self) -> u64 {
        self.paste_next_id = self.paste_next_id.wrapping_add(1);
        if self.paste_next_id == 0 {
            self.paste_next_id = 1;
        }
        self.paste_next_id
    }

    fn cancel_worker_request(&mut self) {
        let id = self.next_paste_id();
        if let Some(view) = &self.view {
            view.cancel_paste_worker(id);
        }
    }

    fn begin_paste_request(
        &mut self,
        kind: PasteRequestKind,
        worker_deadline: Instant,
        deadline: Instant,
        term_mode: TermMode,
        fallback_press: Vec<u8>,
        fallback_physical: Option<PhysicalKey>,
    ) -> bool {
        self.paste.revoke();
        let id = self.next_paste_id();
        let started = match &self.view {
            Some(view) => match kind {
                PasteRequestKind::Events { primary, png_only } => {
                    view.request_capture(id, primary, png_only, worker_deadline)
                }
                PasteRequestKind::Text { primary } => {
                    view.request_text(id, primary, worker_deadline)
                }
            },
            None => false,
        };
        if !started {
            return false;
        }
        self.paste_pending = Some(PendingPaste {
            id,
            kind,
            deadline,
            term_mode,
            fallback_press,
            fallback_physical,
        });
        true
    }

    // Keep input behind the announcement until the client has read the data
    // and the final OSC 5522 DONE has been enqueued on the PTY.
    fn resume_input(&mut self) {
        while !self.paste_in_progress() && !self.paste_deferred.entries.is_empty() {
            let (prefix, next) = self.paste_deferred.drain_prefix();
            self.flush_deferred(prefix);
            let Some(marker) = next else { break };
            let now = Instant::now();
            if now < marker.deadline
                && result_state_allows(marker.kind, self.focused, self.terminal.paste_events)
            {
                self.begin_paste_request(
                    marker.kind,
                    marker.deadline.min(now + CAPTURE_TIMEOUT),
                    marker.deadline,
                    marker.term_mode,
                    Vec::new(),
                    None,
                );
            }
        }
    }

    fn start_paste_request(
        &mut self,
        kind: PasteRequestKind,
        fallback_press: Vec<u8>,
        fallback_physical: Option<PhysicalKey>,
        now: Instant,
    ) -> bool {
        let (worker_deadline, deadline) = match kind {
            PasteRequestKind::Events { .. } => (now + CAPTURE_TIMEOUT, now + CAPTURE_UI_TIMEOUT),
            PasteRequestKind::Text { .. } => {
                let deadline = now + PLAIN_PASTE_TIMEOUT;
                (deadline, deadline)
            }
        };
        if self.paste_in_progress() {
            if !self.paste_deferred.has_room(0) || fallback_physical.is_some() {
                return false;
            }
            self.queue_deferred(DeferredInput::Paste(QueuedPaste {
                kind,
                term_mode: self.terminal.mode,
                deadline,
            }));
            return true;
        }
        self.begin_paste_request(
            kind,
            worker_deadline,
            deadline,
            self.terminal.mode,
            fallback_press,
            fallback_physical,
        )
    }

    fn cancel_pending_paste(&mut self, flush: bool, emit_png: bool) {
        if self.paste_pending.is_none() {
            let deferred = std::mem::take(&mut self.paste_deferred);
            if flush {
                let mut bytes = Vec::new();
                for entry in deferred.entries {
                    if let DeferredInput::Bytes(data) = entry {
                        bytes.extend_from_slice(&data);
                    }
                }
                self.flush_deferred(bytes);
            }
            return;
        }
        let bytes = self.take_pending_input(emit_png);
        self.cancel_worker_request();
        if flush {
            self.flush_deferred(bytes);
        }
    }

    fn png_only_pending(&self) -> bool {
        self.paste_pending.as_ref().is_some_and(|pending| {
            matches!(
                pending.kind,
                PasteRequestKind::Events { png_only: true, .. }
            )
        })
    }

    fn cancel_pending_on_mode_change(&mut self) {
        let emit_png = self.png_only_pending();
        self.cancel_pending_paste(true, emit_png);
    }

    /// Handle one explicit paste gesture.
    fn paste(&mut self, primary: bool) {
        if self.session.is_none() {
            return;
        }
        let now = Instant::now();
        if self.terminal.paste_events {
            if !self.focused {
                return;
            }
            let kind = PasteRequestKind::Events {
                primary,
                png_only: false,
            };
            let _ = self.start_paste_request(kind, Vec::new(), None, now);
            return;
        }
        if self.view.is_none() {
            return;
        }
        let kind = PasteRequestKind::Text { primary };
        let _ = self.start_paste_request(kind, Vec::new(), None, now);
    }

    fn paste_png_key(&mut self, event: &KeyEvent) -> bool {
        if self.session.is_none() {
            return true;
        }
        if !self.terminal.paste_events || !self.focused {
            return false;
        }
        if self.paste_in_progress() {
            return false;
        }
        let fallback_press = if self.preedit.is_empty() {
            self.encode_key(event)
        } else {
            Vec::new()
        };
        let fallback_physical = if fallback_press.is_empty() {
            None
        } else {
            Some(event.physical_key)
        };
        self.start_paste_request(
            PasteRequestKind::Events {
                primary: false,
                png_only: true,
            },
            fallback_press,
            fallback_physical,
            Instant::now(),
        )
    }

    fn poll_paste_worker(&mut self, now: Instant) {
        while let Some(result) = self.view.as_ref().and_then(View::poll_worker) {
            self.handle_worker_result(result, now);
        }
    }

    fn expire_pending_paste(&mut self, now: Instant) {
        if self
            .paste_pending
            .as_ref()
            .is_some_and(|pending| now >= pending.deadline)
        {
            let emit_png = self.png_only_pending();
            let bytes = self.take_pending_input(emit_png);
            self.cancel_worker_request();
            self.flush_deferred(bytes);
        }
    }

    fn handle_worker_result(&mut self, result: WorkerResult, now: Instant) {
        let Some(pending) = self.paste_pending.as_ref() else {
            return;
        };
        let id = match &result {
            WorkerResult::Capture { id, .. } | WorkerResult::Text { id, .. } => *id,
        };
        if !result_is_current(pending, id, now) {
            return;
        }
        let kind = pending.kind;
        if !result_state_allows(kind, self.focused, self.terminal.paste_events) {
            let emit_png =
                self.focused && matches!(kind, PasteRequestKind::Events { png_only: true, .. });
            let bytes = self.take_pending_input(emit_png);
            self.cancel_worker_request();
            self.flush_deferred(bytes);
            return;
        }
        match (kind, result) {
            (
                PasteRequestKind::Events { png_only, .. },
                WorkerResult::Capture { id: _, snapshot },
            ) => {
                let pending = self.paste_pending.take().expect("pending paste event");
                if png_only {
                    let fallback = snapshot.is_none();
                    if fallback && !pending.fallback_press.is_empty() {
                        self.type_bytes(pending.fallback_press);
                        if let Some(key) = pending.fallback_physical {
                            self.forwarded.press(key);
                        }
                    }
                    self.paste_deferred
                        .resolve_png_releases(fallback, &mut self.forwarded);
                }
                if let Some(snapshot) = snapshot
                    && let Some(response) = self.paste.install(snapshot)
                {
                    self.send(response);
                }
                self.resume_input();
            }
            (PasteRequestKind::Text { .. }, WorkerResult::Text { id: _, result }) => {
                let pending = self.paste_pending.take().expect("pending text paste");
                let pasted = match result {
                    Ok(text) => match plain_paste_bytes(&text, pending.term_mode) {
                        Some(bytes) => bytes,
                        None => {
                            eprintln!(
                                "xt: paste rejected: content exceeds {MAX_PASTE_BYTES} bytes"
                            );
                            Vec::new()
                        }
                    },
                    Err(_) => Vec::new(),
                };
                if !pasted.is_empty() {
                    self.type_bytes(pasted);
                }
                self.resume_input();
            }
            (PasteRequestKind::Text { .. }, WorkerResult::Capture { id: _, snapshot: _ })
            | (PasteRequestKind::Events { .. }, WorkerResult::Text { id: _, result: _ }) => {
                let bytes = self.take_pending_input(false);
                self.flush_deferred(bytes);
            }
        }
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
        let was_paste_events = self.terminal.paste_events;
        let paste = &mut self.paste;
        let mut paste_packet = false;
        let mut paste_reset = false;
        self.terminal
            .feed_with_clipboard(bytes, |event, out| match event {
                ClipboardEvent::Copy(payload) => {
                    if let Some(view) = &self.view
                        && let Some((text, primary)) = crate::paste::osc52_copy(payload, focused)
                    {
                        view.copy(text, primary);
                    }
                }
                ClipboardEvent::Paste(payload, enabled) => {
                    paste_packet |= payload.is_some();
                    paste_reset |= payload.is_none();
                    paste.packet(payload, enabled, focused, out);
                }
            });
        self.write_replies();
        self.sync_title();
        if paste_mode_changed(was_paste_events, self.terminal.paste_events, paste_reset) {
            self.cancel_pending_on_mode_change();
        }
        if paste_packet && self.paste_due.is_none() {
            self.paste_due = Some(Instant::now());
        }
        self.request_redraw();
    }

    fn drain_events(&mut self, event_loop: &ActiveEventLoop) {
        // Clear before try_recv so events queued during this drain can claim
        // a fresh wake instead of being hidden by the wake being consumed.
        self.pending.store(false, Ordering::Release);
        self.poll_theme_watcher();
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
                    self.session = None;
                    self.cancel_pending_paste(false, false);
                    self.paste.revoke();
                    self.paste_due = None;
                    self.request_redraw();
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
                        self.cancel_pending_paste(false, false);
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
        self.theme_watcher = None;
        self.cancel_pending_paste(false, false);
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
        // A redraw may already have been queued before the synchronized update began.
        if self.terminal.sync_deadline().is_some() {
            return;
        }
        let url_revision = self.terminal.url_mode_revision();
        let result = match &mut self.view {
            Some(view) => view.draw(&self.terminal, self.focused, &self.preedit),
            None => return,
        };
        match result {
            Ok(()) => self.url_mode_drawn = Some(url_revision),
            Err(err) => self.fail(event_loop, err),
        }
    }

    fn handle_mouse(&mut self, event: &WindowEvent) {
        let Some((size, origin)) = self.view.as_ref().map(|view| (view.size, view.origin)) else {
            return;
        };
        let had_highlight = self.terminal.selection_bounds().is_some();
        let action = self
            .mouse
            .handle(event, self.mods, &mut self.terminal, size, origin);
        // A click reported to the application can also dismiss a local selection.
        if had_highlight && self.terminal.selection_bounds().is_none() {
            self.request_redraw();
        }
        match action {
            mouse::Action::None => {}
            mouse::Action::Redraw => self.request_redraw(),
            mouse::Action::CopyPrimary(text) => {
                if let Some(view) = &mut self.view {
                    view.copy(text, true);
                }
            }
            mouse::Action::PastePrimary => {
                self.paste(true);
            }
            mouse::Action::Write(bytes) => self.dispatch_send(bytes),
        }
    }

    fn handle_key(&mut self, event_loop: &ActiveEventLoop, event: &KeyEvent) {
        let physical = event.physical_key;
        if event.state == ElementState::Released {
            let pending_png_release = self.paste_pending.as_ref().is_some_and(|pending| {
                pending.fallback_physical == Some(physical) && !self.forwarded.contains(physical)
            });
            if pending_png_release {
                let bytes = self.encode_key(event);
                self.queue_deferred(DeferredInput::PngRelease { physical, bytes });
                return;
            }
            if self.forwarded.release(physical) {
                let bytes = self.encode_key(event);
                if !bytes.is_empty() {
                    self.dispatch_send(bytes);
                }
            }
            return;
        }

        if self.terminal.url_mode_active() {
            if !event.repeat {
                self.handle_url_mode_key(event);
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
            } else if self.paste_png_key(event) {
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
        // A reported modifier may be the start of Copy. Preserve the selection
        // and scroll position while forwarding it in the usual input order.
        if input::is_modifier_key(&event.logical_key) {
            self.dispatch_send(bytes);
        } else {
            self.dispatch_typed(bytes);
        }
    }

    fn handle_url_mode_key(&mut self, event: &KeyEvent) {
        if event.logical_key == Key::Named(NamedKey::Escape) {
            self.terminal.exit_url_mode();
            self.request_redraw();
            return;
        }
        if self.mods.control_key() || self.mods.alt_key() || self.mods.super_key() {
            return;
        }
        let Key::Character(text) = &event.logical_key else {
            return;
        };
        let mut chars = text.chars();
        let (Some(ch), None) = (chars.next(), chars.next()) else {
            return;
        };
        // Only accept labels after the frame for this URL-mode revision has
        // been drawn; otherwise a background update could leave older labels
        // visible while their keys map to links on the newer screen.
        if self.url_mode_drawn != Some(self.terminal.url_mode_revision()) {
            return;
        }
        if let Some(uri) = self.terminal.open_url_hint(ch) {
            self.request_redraw();
            open_url(&uri);
        } else if !self.terminal.url_mode_active() {
            // A stale label may have invalidated URL mode; repaint to remove it.
            self.request_redraw();
        }
    }

    fn encode_key(&self, event: &KeyEvent) -> Vec<u8> {
        let mods = if event.state == ElementState::Released {
            self.forwarded.after_release(event.physical_key, self.mods)
        } else {
            self.mods
        };
        input::encode_key(
            event,
            mods,
            self.terminal.mode,
            self.terminal.keyboard_flags(),
            self.terminal.modify_other_keys,
        )
    }

    fn handle_shortcut(&mut self, event_loop: &ActiveEventLoop, shortcut: Shortcut) {
        match shortcut {
            Shortcut::Copy => {
                if let Some(text) = self.terminal.copy_selection_text()
                    && let Some(view) = &self.view
                {
                    view.copy(text, false);
                }
            }
            Shortcut::Paste => {
                self.paste(false);
            }
            Shortcut::PastePrimary => {
                self.paste(true);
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
            Shortcut::UrlMode => {
                if self.terminal.enter_url_mode() {
                    self.request_redraw();
                }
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
                    self.dispatch_typed(bytes);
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
            self.cancel_pending_paste(true, false);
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
            WindowEvent::ThemeChanged(theme) => {
                let scheme = match theme {
                    WindowTheme::Dark => ColorScheme::Dark,
                    WindowTheme::Light => ColorScheme::Light,
                };
                self.apply_system_scheme(scheme);
            }
            WindowEvent::RedrawRequested => self.draw(event_loop),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        self.poll_theme_watcher();
        self.paste.expire(now);
        self.poll_paste_worker(now);
        self.expire_pending_paste(now);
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
        self.resume_input();
        let sync_expired = self.terminal.expire_sync(now);
        let view_frame = self
            .terminal
            .sync_deadline()
            .or_else(|| self.view.as_ref().and_then(View::next_frame));
        if sync_expired
            || view_frame.is_some_and(|frame| frame <= now)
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
                self.paste_pending.as_ref().map(|pending| pending.deadline),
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
        self.theme_watcher = None;
        self.cancel_pending_paste(false, false);
        self.paste.revoke();
        self.paste_due = None;
        // Drops the view, signaling the clipboard worker to close without joining it.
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

    // Wayland may deliver ModifiersChanged after the key event. Account for
    // the opposite physical key before encoding this release for Kitty.
    fn after_release(&self, key: PhysicalKey, mut mods: ModifiersState) -> ModifiersState {
        use winit::keyboard::KeyCode::*;
        let PhysicalKey::Code(code) = key else {
            return mods;
        };
        let (flag, other) = match code {
            ShiftLeft => (ModifiersState::SHIFT, ShiftRight),
            ShiftRight => (ModifiersState::SHIFT, ShiftLeft),
            ControlLeft => (ModifiersState::CONTROL, ControlRight),
            ControlRight => (ModifiersState::CONTROL, ControlLeft),
            AltLeft => (ModifiersState::ALT, AltRight),
            AltRight => (ModifiersState::ALT, AltLeft),
            SuperLeft => (ModifiersState::SUPER, SuperRight),
            SuperRight => (ModifiersState::SUPER, SuperLeft),
            _ => return mods,
        };
        mods.set(flag, self.contains(PhysicalKey::Code(other)));
        mods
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

fn url_open_command(uri: &str) -> std::process::Command {
    use std::process::{Command, Stdio};

    let mut command = Command::new("xdg-open");
    command
        .arg(uri)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn open_url(uri: &str) {
    match url_open_command(uri).spawn() {
        Ok(mut child) => {
            let _ = std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(err) => eprintln!("xt: failed to open URL: {err}"),
    }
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
    fn url_open_runs_xdg_open_directly_without_shell() {
        let uri = "https://example.com/?q=$(touch /tmp/xt-url-test)&x=;echo";
        let command = url_open_command(uri);
        assert_eq!(command.get_program(), OsStr::new("xdg-open"));
        let args: Vec<&OsStr> = command.get_args().collect();
        assert_eq!(args, vec![OsStr::new(uri)]);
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
    fn releasing_only_one_control_keeps_the_other_active() {
        let mut keys = ForwardedKeys::default();
        let left = PhysicalKey::Code(KeyCode::ControlLeft);
        let right = PhysicalKey::Code(KeyCode::ControlRight);
        keys.press(left);
        keys.press(right);
        keys.release(left);
        assert_eq!(keys.after_release(left, SHIFT), CTRL | SHIFT);
        keys.release(right);
        assert_eq!(keys.after_release(right, CTRL | SHIFT), SHIFT);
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

    fn pending_for(id: u64, kind: PasteRequestKind, deadline: Instant) -> PendingPaste {
        PendingPaste {
            id,
            kind,
            deadline,
            term_mode: TermMode::default(),
            fallback_press: Vec::new(),
            fallback_physical: None,
        }
    }

    #[test]
    fn late_or_stale_worker_results_are_ignored() {
        let now = Instant::now();
        let deadline = now + Duration::from_millis(750);
        let pending = pending_for(
            7,
            PasteRequestKind::Events {
                primary: false,
                png_only: false,
            },
            deadline,
        );
        assert!(result_is_current(&pending, 7, now));
        assert!(!result_is_current(&pending, 6, now));
        assert!(!result_is_current(&pending, 7, deadline));
        assert!(result_state_allows(pending.kind, true, true));
        assert!(!result_state_allows(pending.kind, true, false));
        assert!(!result_state_allows(pending.kind, false, true));

        // Disable/re-enable clears the pending request; an old id cannot match
        // a later request, and a text request is rejected after mode switch.
        let fresh = pending_for(
            9,
            PasteRequestKind::Events {
                primary: false,
                png_only: false,
            },
            deadline,
        );
        assert!(!result_is_current(&fresh, 7, now));
        let text = pending_for(8, PasteRequestKind::Text { primary: true }, deadline);
        assert!(result_state_allows(text.kind, true, false));
        assert!(!result_state_allows(text.kind, true, true));
        assert!(paste_mode_changed(true, true, true));
        assert!(paste_mode_changed(true, false, false));
        assert!(!paste_mode_changed(true, true, false));
    }

    #[test]
    fn png_fallback_and_success_preserve_order_and_release() {
        let physical = PhysicalKey::Code(winit::keyboard::KeyCode::KeyV);
        let deadline = Instant::now() + Duration::from_secs(1);
        let pending = |id| PendingPaste {
            id,
            kind: PasteRequestKind::Events {
                primary: false,
                png_only: true,
            },
            deadline,
            term_mode: TermMode::default(),
            fallback_press: vec![0x16],
            fallback_physical: Some(physical),
        };
        let queue = || DeferredInputQueue {
            entries: VecDeque::from([
                DeferredInput::PngRelease {
                    physical,
                    bytes: vec![0x99],
                },
                DeferredInput::Bytes(b"a".to_vec()),
                DeferredInput::Bytes(b"\r".to_vec()),
            ]),
            bytes: 3,
        };
        let mut forwarded = ForwardedKeys::default();
        let bytes = take_pending_input_state(pending(1), queue(), true, &mut forwarded);
        assert_eq!(bytes, vec![0x16, 0x99, b'a', b'\r']);
        assert!(!forwarded.contains(physical));

        let mut forwarded = ForwardedKeys::default();
        let bytes = take_pending_input_state(pending(2), queue(), false, &mut forwarded);
        assert_eq!(bytes, b"a\r".to_vec());
        assert!(!forwarded.contains(physical));
    }

    #[test]
    fn repeated_paste_events_stay_between_the_surrounding_keys() {
        let mut queue = DeferredInputQueue::default();
        for primary in [false, true] {
            queue.entries.push_back(DeferredInput::Bytes(vec![b'a']));
            queue.entries.push_back(DeferredInput::Paste(QueuedPaste {
                kind: PasteRequestKind::Events {
                    primary,
                    png_only: false,
                },
                term_mode: TermMode::empty(),
                deadline: Instant::now() + CAPTURE_UI_TIMEOUT,
            }));
        }
        queue.entries.push_back(DeferredInput::Bytes(vec![b'b']));
        queue.bytes = 3;
        for expected in [false, true] {
            let (bytes, marker) = queue.drain_prefix();
            assert_eq!(bytes, b"a");
            assert!(
                matches!(marker.unwrap().kind, PasteRequestKind::Events { primary, png_only: false } if primary == expected)
            );
        }
        assert_eq!(queue.drain_prefix().0, b"b");
        assert_eq!(queue.bytes, 0);
    }

    #[test]
    fn deferred_text_paste_markers_and_limits_preserve_order() {
        let now = Instant::now();
        let mut queue = DeferredInputQueue::default();
        queue.entries.push_back(DeferredInput::Bytes(b"x".to_vec()));
        queue.entries.push_back(DeferredInput::Paste(QueuedPaste {
            kind: PasteRequestKind::Text { primary: true },
            term_mode: TermMode::BRACKETED_PASTE,
            deadline: now + Duration::from_secs(2),
        }));
        queue.entries.push_back(DeferredInput::Bytes(b"y".to_vec()));
        queue.bytes = 2;
        let (bytes, marker) = queue.drain_prefix();
        let marker = marker.unwrap();
        assert_eq!(bytes, b"x");
        assert!(matches!(
            marker.kind,
            PasteRequestKind::Text { primary: true }
        ));
        assert_eq!(marker.term_mode, TermMode::BRACKETED_PASTE);
        assert_eq!(queue.entries.len(), 1);
        assert_eq!(queue.bytes, 1);

        let full = DeferredInputQueue {
            entries: VecDeque::from([DeferredInput::Bytes(vec![0; 64 * 1024])]),
            bytes: 64 * 1024,
        };
        assert!(!full.has_room(1));
        assert!(DeferredInputQueue::default().has_room(64 * 1024));
    }

    #[test]
    fn plain_paste_bytes_keeps_bracketed_markers_and_limit() {
        let mode = TermMode::BRACKETED_PASTE;
        assert_eq!(
            plain_paste_bytes("a\r\nb", mode).unwrap(),
            b"\x1b[200~a\nb\x1b[201~".to_vec()
        );
        assert_eq!(plain_paste_bytes("", mode).unwrap(), Vec::<u8>::new());
        assert!(plain_paste_bytes(&"x".repeat(MAX_PASTE_BYTES + 1), mode).is_none());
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
