//! PTY-backed shell session.

use portable_pty::{
    Child, ChildKiller, CommandBuilder, ExitStatus, MasterPty, PtyPair, PtySize, native_pty_system,
};
use std::fs;
use std::io::{self, Read, Write};
#[cfg(target_os = "linux")]
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::cli::Options;
use crate::input::{BRACKETED_PASTE_MARKER_BYTES, MAX_DEFERRED_INPUT_BYTES, MAX_PASTE_BYTES};
use crate::model::WindowSize;

const TERMINAL_ENV_TO_CLEAR: [&str; 12] = [
    "KITTY_WINDOW_ID",
    "KITTY_PID",
    "KITTY_PUBLIC_KEY",
    "KITTY_LISTEN_ON",
    "KITTY_INSTALLATION_DIR",
    "VTE_VERSION",
    "WEZTERM_PANE",
    "WEZTERM_UNIX_SOCKET",
    "XTERM_VERSION",
    "WINDOWID",
    "COLUMNS",
    "LINES",
];
/// Maximum queued PTY bytes, allowing one maximum bracketed paste and its
/// markers plus deferred keyboard input.
const MAX_WRITE_QUEUE_BYTES: usize =
    MAX_PASTE_BYTES + BRACKETED_PASTE_MARKER_BYTES + MAX_DEFERRED_INPUT_BYTES;
const EXIT_DRAIN_GRACE: Duration = Duration::from_millis(50);

/// Events emitted by a running session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Output(Vec<u8>),
    Exit(u8),
    Error(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReaderState {
    /// Blocked in or about to block on a PTY read.
    Reading,
    /// Handling a read result (including emitting output).
    Busy,
    /// The PTY reached EOF or a read error.
    Done,
}

struct State {
    reader: ReaderState,
    exit_code: Option<u8>,
    drain_until: Option<Instant>,
    exit_emitted: bool,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn new() -> Self {
        Self {
            state: Mutex::new(State {
                reader: ReaderState::Busy,
                exit_code: None,
                drain_until: None,
                exit_emitted: false,
            }),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn wait<'a>(&self, guard: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.changed
            .wait(guard)
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn wait_timeout<'a>(
        &self,
        guard: MutexGuard<'a, State>,
        timeout: Duration,
    ) -> (MutexGuard<'a, State>, bool) {
        match self.changed.wait_timeout(guard, timeout) {
            Ok((guard, result)) => (guard, result.timed_out()),
            Err(poisoned) => {
                let (guard, result) = poisoned.into_inner();
                (guard, result.timed_out())
            }
        }
    }
}

/// A running child process attached to a pseudo-terminal.
pub struct Session {
    master: Box<dyn MasterPty + Send>,
    input: Option<mpsc::Sender<Vec<u8>>>,
    pending_writes: Arc<AtomicUsize>,
    shared: Arc<Shared>,
    closing: Arc<AtomicBool>,
    killer: Option<Box<dyn ChildKiller + Send + Sync>>,
    reader: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
    waiter: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Session").finish_non_exhaustive()
    }
}

impl Session {
    /// Spawn the configured command in a new PTY with the requested dimensions.
    pub fn spawn(
        options: &crate::cli::Options,
        size: crate::model::WindowSize,
        emit: impl Fn(Event) + Send + Sync + 'static,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let directory = working_directory(options.directory.as_deref())?;
        let command = configure_command(options, &directory);

        let pty_system = native_pty_system();
        let PtyPair { slave, master } = pty_system
            .openpty(pty_size(size))
            .map_err(|error| boxed_error(format!("failed to open pty: {error}")))?;
        #[cfg(target_os = "linux")]
        enable_utf8_input(master.as_ref())
            .map_err(|error| boxed_error(format!("failed to enable UTF-8 pty input: {error}")))?;

        let reader = master
            .try_clone_reader()
            .map_err(|error| boxed_error(format!("failed to read from pty: {error}")))?;
        let writer = master
            .take_writer()
            .map_err(|error| boxed_error(format!("failed to write to pty: {error}")))?;

        let mut child = slave
            .spawn_command(command)
            .map_err(|error| boxed_error(format!("failed to start command: {error}")))?;
        drop(slave);

        let killer = child.clone_killer();
        let emit: Arc<dyn Fn(Event) + Send + Sync> = Arc::new(emit);
        let shared = Arc::new(Shared::new());
        let closing = Arc::new(AtomicBool::new(false));
        let pending_writes = Arc::new(AtomicUsize::new(0));
        let (input_tx, input_rx) = mpsc::channel::<Vec<u8>>();

        let reader_handle = match spawn_thread("xt-pty-reader", {
            let shared = Arc::clone(&shared);
            let emit = Arc::clone(&emit);
            let closing = Arc::clone(&closing);
            move || reader_loop(reader, shared, emit, closing)
        }) {
            Ok(handle) => handle,
            Err(error) => {
                terminate_child(&mut child);
                return Err(io::Error::new(
                    error.kind(),
                    format!("failed to start pty reader thread: {error}"),
                )
                .into());
            }
        };

        let writer_handle = match spawn_thread("xt-pty-writer", {
            let pending_writes = Arc::clone(&pending_writes);
            let emit = Arc::clone(&emit);
            let closing = Arc::clone(&closing);
            move || writer_loop(writer, input_rx, pending_writes, emit, closing)
        }) {
            Ok(handle) => handle,
            Err(error) => {
                closing.store(true, Ordering::Release);
                terminate_child(&mut child);
                drop(input_tx);
                return Err(io::Error::new(
                    error.kind(),
                    format!("failed to start pty writer thread: {error}"),
                )
                .into());
            }
        };

        let child_slot = Arc::new(Mutex::new(Some(child)));
        let waiter_slot = Arc::clone(&child_slot);
        let waiter_handle = match spawn_thread("xt-pty-waiter", {
            let shared = Arc::clone(&shared);
            let emit = Arc::clone(&emit);
            let closing = Arc::clone(&closing);
            move || {
                let child = waiter_slot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                if let Some(child) = child {
                    waiter_loop(child, shared, emit, closing);
                }
            }
        }) {
            Ok(handle) => handle,
            Err(error) => {
                closing.store(true, Ordering::Release);
                if let Some(mut child) = child_slot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                {
                    terminate_child(&mut child);
                }
                drop(input_tx);
                return Err(io::Error::new(
                    error.kind(),
                    format!("failed to start pty waiter thread: {error}"),
                )
                .into());
            }
        };

        Ok(Self {
            master,
            input: Some(input_tx),
            pending_writes,
            shared,
            closing,
            killer: Some(killer),
            reader: Some(reader_handle),
            writer: Some(writer_handle),
            waiter: Some(waiter_handle),
        })
    }

    /// Queue bytes for the child without blocking the caller.
    ///
    /// Returns true for empty input or when the bytes were enqueued, and false
    /// when the write queue is full or the writer is disconnected.
    pub fn send(&self, bytes: Vec<u8>) -> bool {
        if bytes.is_empty() {
            return true;
        }
        let Some(input) = &self.input else {
            return false;
        };
        let len = bytes.len();
        if !reserve_write(&self.pending_writes, len) {
            return false;
        }
        if input.send(bytes).is_err() {
            self.pending_writes.fetch_sub(len, Ordering::AcqRel);
            return false;
        }
        true
    }

    /// Resize the PTY and update its pixel dimensions.
    pub fn resize(&self, size: WindowSize) -> Result<(), Box<dyn std::error::Error>> {
        self.master
            .resize(pty_size(size))
            .map_err(|error| boxed_error(format!("failed to resize pty: {error}")))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Release);
        self.input.take();

        if self.shared.lock().exit_code.is_none()
            && let Some(mut killer) = self.killer.take()
        {
            let _ = killer.kill();
        }

        // emit may block on the application's bounded event queue. Never wait
        // indefinitely for worker threads that may be blocked in the callback.
        for handle in [self.reader.take(), self.writer.take(), self.waiter.take()]
            .into_iter()
            .flatten()
        {
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}

fn spawn_thread(name: &str, run: impl FnOnce() + Send + 'static) -> io::Result<JoinHandle<()>> {
    thread::Builder::new().name(name.to_owned()).spawn(run)
}

fn terminate_child(child: &mut Box<dyn Child + Send + Sync>) {
    let _ = child.kill();
    let _ = child.wait();
}

fn reader_loop(
    mut reader: Box<dyn Read + Send>,
    shared: Arc<Shared>,
    emit: Arc<dyn Fn(Event) + Send + Sync>,
    closing: Arc<AtomicBool>,
) {
    let mut buffer = [0u8; 32 * 1024];
    loop {
        {
            let mut state = shared.lock();
            // Finish an in-flight callback, but do not let a background writer
            // start another read after the child exit deadline.
            if state.exit_emitted || state.drain_until.is_some_and(|end| Instant::now() >= end) {
                break;
            }
            state.reader = ReaderState::Reading;
            shared.changed.notify_all();
        }
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                let mut state = shared.lock();
                if state.exit_emitted {
                    break;
                }
                state.reader = ReaderState::Busy;
                shared.changed.notify_all();
                drop(state);
                emit(Event::Output(buffer[..count].to_vec()));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                let mut state = shared.lock();
                let emit_error = !state.exit_emitted;
                if emit_error {
                    state.reader = ReaderState::Busy;
                    shared.changed.notify_all();
                }
                drop(state);
                if emit_error && !closing.load(Ordering::Acquire) {
                    emit(Event::Error(format!("failed to read from pty: {error}")));
                }
                break;
            }
        }
    }
    let mut state = shared.lock();
    state.reader = ReaderState::Done;
    shared.changed.notify_all();
}

fn writer_loop(
    mut writer: Box<dyn Write + Send>,
    input: mpsc::Receiver<Vec<u8>>,
    pending_writes: Arc<AtomicUsize>,
    emit: Arc<dyn Fn(Event) + Send + Sync>,
    closing: Arc<AtomicBool>,
) {
    while let Ok(bytes) = input.recv() {
        let len = bytes.len();
        let result = writer.write_all(&bytes);
        pending_writes.fetch_sub(len, Ordering::AcqRel);
        if let Err(error) = result {
            if !is_pty_closed(&error) && !closing.load(Ordering::Acquire) {
                emit(Event::Error(format!("failed to write to pty: {error}")));
            }
            break;
        }
    }
    while let Ok(bytes) = input.try_recv() {
        pending_writes.fetch_sub(bytes.len(), Ordering::AcqRel);
    }
}

fn waiter_loop(
    mut child: Box<dyn Child + Send + Sync>,
    shared: Arc<Shared>,
    emit: Arc<dyn Fn(Event) + Send + Sync>,
    closing: Arc<AtomicBool>,
) {
    let code = match wait_child(&mut child) {
        Ok(code) => code,
        Err(error) => {
            if !closing.load(Ordering::Acquire) {
                emit(Event::Error(format!("failed to wait for child: {error}")));
            }
            1
        }
    };

    let deadline = Instant::now() + EXIT_DRAIN_GRACE;
    {
        let mut state = shared.lock();
        state.exit_code = Some(code);
        state.drain_until = Some(deadline);
        shared.changed.notify_all();
    }
    if closing.load(Ordering::Acquire) {
        return;
    }

    let mut state = shared.lock();
    loop {
        if state.exit_emitted {
            return;
        }
        match state.reader {
            ReaderState::Done => break,
            ReaderState::Busy => state = shared.wait(state),
            ReaderState::Reading => {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let (next, timed_out) = shared.wait_timeout(state, remaining);
                state = next;
                if state.reader != ReaderState::Reading {
                    continue;
                }
                if timed_out {
                    break;
                }
            }
        }
    }
    state.exit_emitted = true;
    shared.changed.notify_all();
    drop(state);
    emit(Event::Exit(code));
}

fn reserve_write(pending: &AtomicUsize, len: usize) -> bool {
    pending
        .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            current
                .checked_add(len)
                .filter(|next| *next <= MAX_WRITE_QUEUE_BYTES)
        })
        .is_ok()
}

fn is_pty_closed(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::NotConnected | io::ErrorKind::ConnectionReset
    ) || error.raw_os_error() == Some(5) // EIO when the slave side is gone.
}

fn working_directory(directory: Option<&Path>) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let Some(path) = directory else {
        return std::env::current_dir()
            .map_err(|error| boxed_error(format!("cannot determine current directory: {error}")));
    };

    let metadata = fs::metadata(path)
        .map_err(|error| boxed_error(format!("working directory {}: {error}", path.display())))?;
    if !metadata.is_dir() {
        return Err(boxed_error(format!(
            "working directory is not a directory: {}",
            path.display()
        )));
    }
    fs::canonicalize(path)
        .map_err(|error| boxed_error(format!("working directory {}: {error}", path.display())))
}

fn configure_command(options: &Options, directory: &Path) -> CommandBuilder {
    let mut command = match options.command.split_first() {
        Some((program, args)) => {
            // portable-pty searches PATH for names like bin/tool unless the
            // path is absolute or explicitly begins with ./ or ../.
            let path = Path::new(program);
            let mut command = if path.is_relative() && program.contains('/') {
                CommandBuilder::new(directory.join(path))
            } else {
                CommandBuilder::new(program)
            };
            command.args(args);
            command
        }
        None => {
            let shell = std::env::var_os("SHELL")
                .filter(|shell| !shell.is_empty())
                .unwrap_or_else(|| "/bin/sh".into());
            CommandBuilder::new(shell)
        }
    };

    command.cwd(directory);
    if options.directory.is_some() {
        command.env("PWD", directory);
    }

    for key in TERMINAL_ENV_TO_CLEAR {
        command.env_remove(key);
    }
    command.env("TERM", &options.term);
    command.env("COLORTERM", "truecolor");
    command.env("TERM_PROGRAM", "xt");
    command.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
    command
}

fn pty_size(size: WindowSize) -> PtySize {
    PtySize {
        rows: size.num_lines,
        cols: size.num_cols,
        pixel_width: size.num_cols.saturating_mul(size.cell_width),
        pixel_height: size.num_lines.saturating_mul(size.cell_height),
    }
}

/// Enable UTF-8 aware canonical erase on the PTY slave before starting the
/// child so backspace removes a whole multibyte character.
#[cfg(target_os = "linux")]
pub(crate) fn enable_utf8_input(master: &dyn MasterPty) -> io::Result<()> {
    let raw = master
        .as_raw_fd()
        .ok_or_else(|| io::Error::other("pty master has no file descriptor"))?;
    // SAFETY: `master` owns `raw` for this call and the borrowed descriptor is
    // only used for the immediately following termios calls; it is not closed.
    let fd = unsafe { BorrowedFd::borrow_raw(raw) };
    let mut termios = rustix::termios::tcgetattr(fd)?;
    termios.input_modes |= rustix::termios::InputModes::IUTF8;
    rustix::termios::tcsetattr(fd, rustix::termios::OptionalActions::Now, &termios)?;
    Ok(())
}

fn exit_code(status: &ExitStatus) -> u8 {
    u8::try_from(status.exit_code()).unwrap_or(1)
}

#[cfg(unix)]
fn wait_child(child: &mut Box<dyn Child + Send + Sync>) -> io::Result<u8> {
    use std::os::unix::process::ExitStatusExt;

    let child: &mut dyn Child = child.as_mut();
    if let Some(child) = child.downcast_mut::<std::process::Child>() {
        let status = child.wait()?;
        return Ok(match status.signal() {
            Some(signal) => u8::try_from(128 + signal).unwrap_or(1),
            None => u8::try_from(status.code().unwrap_or(1)).unwrap_or(1),
        });
    }
    Ok(exit_code(&child.wait()?))
}

#[cfg(not(unix))]
fn wait_child(child: &mut Box<dyn Child + Send + Sync>) -> io::Result<u8> {
    Ok(exit_code(&child.wait()?))
}

fn boxed_error(error: impl std::fmt::Display) -> Box<dyn std::error::Error> {
    Box::new(io::Error::other(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::io::Errno;
    use rustix::process::{Pid, test_kill_process};
    use std::env;
    use std::ffi::OsStr;
    use std::path::PathBuf;
    use std::sync::mpsc::Receiver;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    fn event_channel() -> (impl Fn(Event) + Send + Sync + 'static, Receiver<Event>) {
        let (sender, receiver) = mpsc::channel();
        (
            move |event| {
                let _ = sender.send(event);
            },
            receiver,
        )
    }

    fn shell_options(script: &str) -> Options {
        Options {
            command: vec!["/bin/sh".to_owned(), "-c".to_owned(), script.to_owned()],
            ..Options::default()
        }
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        needle.is_empty()
            || haystack
                .windows(needle.len())
                .any(|window| window == needle)
    }

    fn wait_for_pid(receiver: &Receiver<Event>) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut output = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out; output: {}",
                String::from_utf8_lossy(&output)
            );
            match receiver.recv_timeout(remaining) {
                Ok(Event::Output(chunk)) => {
                    output.extend_from_slice(&chunk);
                    if let Some(newline) = output.iter().position(|&byte| byte == b'\n') {
                        let line = std::str::from_utf8(&output[..newline])
                            .expect("pid line utf8")
                            .trim();
                        if !line.is_empty() {
                            return line.parse::<u32>().expect("child pid");
                        }
                    }
                }
                Ok(Event::Exit(code)) => panic!("child exited early with {code}"),
                Ok(Event::Error(error)) => panic!("unexpected pty error: {error}"),
                Err(error) => panic!(
                    "timed out waiting for pid: {error}; output: {}",
                    String::from_utf8_lossy(&output)
                ),
            }
        }
    }

    fn process_alive(pid: u32) -> bool {
        let pid = i32::try_from(pid)
            .ok()
            .and_then(Pid::from_raw)
            .expect("nonzero pid");
        match test_kill_process(pid) {
            Ok(()) => true,
            Err(error) if error == Errno::SRCH => false,
            Err(error) => panic!("test_kill_process failed: {error}"),
        }
    }

    fn assert_reaped(pid: u32) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while process_alive(pid) {
            assert!(Instant::now() < deadline, "child {pid} still exists");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_exit(
        receiver: &Receiver<Event>,
        session: &Session,
        mut on_output: impl FnMut(&[u8], &Session),
    ) -> (Vec<u8>, u8) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut output = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out; output: {}",
                String::from_utf8_lossy(&output)
            );
            match receiver.recv_timeout(remaining) {
                Ok(Event::Output(chunk)) => {
                    output.extend_from_slice(&chunk);
                    on_output(&output, session);
                }
                Ok(Event::Exit(code)) => return (output, code),
                Ok(Event::Error(error)) => panic!("unexpected pty error: {error}"),
                Err(error) => panic!(
                    "timed out waiting for pty event: {error}; output: {}",
                    String::from_utf8_lossy(&output)
                ),
            }
        }
    }

    fn unique_temp_dir(label: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time")
            .as_nanos();
        let path = env::temp_dir().join(format!(
            "xt-session-test-{}-{label}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&path).expect("create temp directory");
        path
    }

    #[test]
    fn sh_bidirectional_io_and_exit_code() {
        let options = shell_options(
            "printf 'ready\\n'; IFS= read -r line; printf 'got:%s\\n' \"$line\"; exit 7",
        );
        let (emit, receiver) = event_channel();
        let session = Session::spawn(&options, WindowSize::default(), emit).expect("spawn shell");

        let mut sent = false;
        let (output, code) = wait_for_exit(&receiver, &session, |output, session| {
            if !sent && contains(output, b"ready") {
                sent = session.send(b"hello world\n".to_vec());
            }
        });

        assert!(sent, "never saw ready output");
        assert!(
            contains(&output, b"got:hello world"),
            "output: {}",
            String::from_utf8_lossy(&output)
        );
        assert_eq!(code, 7);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn utf8_backspace_erases_whole_character() {
        let options =
            shell_options("printf 'ready'; IFS= read -r line; printf 'got:<%s>' \"$line\"; exit 0");
        let (emit, receiver) = event_channel();
        let session = Session::spawn(&options, WindowSize::default(), emit).expect("spawn shell");

        let mut sent = false;
        let (output, code) = wait_for_exit(&receiver, &session, |output, session| {
            if !sent && contains(output, b"ready") {
                sent = session.send(b"A\xe4\xb8\xad\x7f\n".to_vec());
            }
        });

        assert!(
            sent,
            "never sent test input; output: {:?}",
            String::from_utf8_lossy(&output)
        );
        assert!(
            contains(&output, b"got:<A>"),
            "expected UTF-8 erase to leave only A; output: {:?}",
            String::from_utf8_lossy(&output)
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn resize_updates_pty_size_and_pixels_saturate() {
        let options = shell_options(
            "printf 'initial:'; stty size; printf 'ready\\n'; IFS= read -r _; printf 'resized:'; stty size; exit 0",
        );
        let initial = WindowSize {
            num_cols: 80,
            num_lines: 24,
            cell_width: 8,
            cell_height: 16,
        };
        let (emit, receiver) = event_channel();
        let session = Session::spawn(&options, initial, emit).expect("spawn shell");

        let mut resized = false;
        let (output, code) = wait_for_exit(&receiver, &session, |output, session| {
            if !resized && contains(output, b"ready") {
                session
                    .resize(WindowSize {
                        num_cols: 100,
                        num_lines: 30,
                        cell_width: 9,
                        cell_height: 17,
                    })
                    .expect("resize pty");
                assert!(session.send(b"\n".to_vec()));
                resized = true;
            }
        });

        assert!(resized, "never saw ready output");
        assert!(
            contains(&output, b"initial:24 80"),
            "output: {}",
            String::from_utf8_lossy(&output)
        );
        assert!(
            contains(&output, b"resized:30 100"),
            "output: {}",
            String::from_utf8_lossy(&output)
        );
        assert_eq!(code, 0);

        let saturated = pty_size(WindowSize {
            num_cols: 1000,
            num_lines: 900,
            cell_width: 80,
            cell_height: 100,
        });
        assert_eq!((saturated.cols, saturated.rows), (1000, 900));
        assert_eq!(
            (saturated.pixel_width, saturated.pixel_height),
            (u16::MAX, u16::MAX)
        );
    }

    #[test]
    fn preserves_final_output_and_exit_code() {
        let options = shell_options("printf 'final output'; exit 23");
        let (emit, receiver) = event_channel();
        let session = Session::spawn(&options, WindowSize::default(), emit).expect("spawn shell");

        let (output, code) = wait_for_exit(&receiver, &session, |_, _| {});
        assert!(
            contains(&output, b"final output"),
            "output: {}",
            String::from_utf8_lossy(&output)
        );
        assert_eq!(code, 23);
    }

    #[test]
    fn exit_emitted_when_background_holds_pty() {
        let options = shell_options("printf 'tail'; (trap '' HUP; sleep 1.5) & sleep 0.1; exit 23");
        let (emit, receiver) = event_channel();
        let session = Session::spawn(&options, WindowSize::default(), emit).expect("spawn shell");

        let started = Instant::now();
        let (output, code) = wait_for_exit(&receiver, &session, |_, _| {});
        assert!(
            contains(&output, b"tail"),
            "output: {}",
            String::from_utf8_lossy(&output)
        );
        assert_eq!(code, 23);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "exit delayed: {:?}",
            started.elapsed()
        );

        let dropped = Instant::now();
        drop(session);
        assert!(
            dropped.elapsed() < Duration::from_secs(1),
            "drop delayed: {:?}",
            dropped.elapsed()
        );
    }

    #[test]
    fn background_output_cannot_extend_exit_drain() {
        let options = shell_options(
            "printf tail; (trap '' HUP; i=0; while [ $i -lt 150 ]; do printf x; sleep 0.01; i=$((i+1)); done) & sleep 0.1; exit 23",
        );
        let (emit, receiver) = event_channel();
        let session = Session::spawn(&options, WindowSize::default(), emit).unwrap();
        let started = Instant::now();
        let (output, code) = wait_for_exit(&receiver, &session, |_, _| {});
        assert_eq!(code, 23);
        assert!(contains(&output, b"tail"));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[cfg(unix)]
    #[test]
    fn preserves_signal_exit_code() {
        let options = shell_options("kill -TERM $$");
        let (emit, receiver) = event_channel();
        let session = Session::spawn(&options, WindowSize::default(), emit).expect("spawn shell");

        let (_, code) = wait_for_exit(&receiver, &session, |_, _| {});
        assert_eq!(code, 143);
    }

    #[test]
    fn blocked_output_emit_preserves_tail_before_exit() {
        let options = shell_options("printf 'tail'; exit 3");
        let (sender, receiver) = mpsc::channel();
        let emit = move |event: Event| {
            if matches!(event, Event::Output(_)) {
                thread::sleep(Duration::from_millis(200));
            }
            let _ = sender.send(event);
        };
        let session = Session::spawn(&options, WindowSize::default(), emit).expect("spawn shell");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut output = Vec::new();
        let code = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for exit");
            match receiver.recv_timeout(remaining) {
                Ok(Event::Output(chunk)) => output.extend_from_slice(&chunk),
                Ok(Event::Exit(code)) => break code,
                Ok(Event::Error(error)) => panic!("unexpected pty error: {error}"),
                Err(error) => panic!("timed out waiting for pty event: {error}"),
            }
        };
        assert!(
            contains(&output, b"tail"),
            "output: {}",
            String::from_utf8_lossy(&output)
        );
        assert_eq!(code, 3);
        drop(session);
    }

    #[test]
    fn write_queue_limit_is_nonblocking() {
        let options = shell_options("exec sleep 60");
        let (emit, _receiver) = event_channel();
        let session = Session::spawn(&options, WindowSize::default(), emit).expect("spawn shell");

        assert!(session.send(Vec::new()));
        let started = Instant::now();
        assert!(!session.send(vec![b'x'; MAX_WRITE_QUEUE_BYTES + 1]));
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "send blocked for {:?}",
            started.elapsed()
        );

        let pending = AtomicUsize::new(0);
        assert!(reserve_write(&pending, MAX_WRITE_QUEUE_BYTES));
        assert!(!reserve_write(&pending, 1));
        pending.fetch_sub(MAX_WRITE_QUEUE_BYTES, Ordering::AcqRel);
        assert!(reserve_write(&pending, 1));
    }

    #[test]
    fn queue_limit_covers_encoded_paste_and_preserves_pending() {
        let pending = AtomicUsize::new(0);
        for text_len in [
            MAX_PASTE_BYTES - BRACKETED_PASTE_MARKER_BYTES,
            MAX_PASTE_BYTES - BRACKETED_PASTE_MARKER_BYTES + 1,
            MAX_PASTE_BYTES,
        ] {
            assert!(reserve_write(&pending, text_len));
            pending.fetch_sub(text_len, Ordering::AcqRel);
            let bracketed = text_len + BRACKETED_PASTE_MARKER_BYTES;
            assert!(reserve_write(&pending, bracketed));
            pending.fetch_sub(bracketed, Ordering::AcqRel);
        }
        assert_eq!(pending.load(Ordering::Acquire), 0);
        assert!(reserve_write(&pending, MAX_WRITE_QUEUE_BYTES));
        assert!(!reserve_write(&pending, 1));
        assert_eq!(pending.load(Ordering::Acquire), MAX_WRITE_QUEUE_BYTES);
        pending.fetch_sub(MAX_WRITE_QUEUE_BYTES, Ordering::AcqRel);
        assert!(reserve_write(&pending, 5));
        assert!(!reserve_write(&pending, MAX_WRITE_QUEUE_BYTES - 4));
        assert_eq!(pending.load(Ordering::Acquire), 5);
        assert!(reserve_write(&pending, MAX_WRITE_QUEUE_BYTES - 5));
        assert_eq!(pending.load(Ordering::Acquire), MAX_WRITE_QUEUE_BYTES);
        assert!(!reserve_write(&pending, MAX_WRITE_QUEUE_BYTES + 1));
        assert_eq!(pending.load(Ordering::Acquire), MAX_WRITE_QUEUE_BYTES);
    }

    #[test]
    fn queue_limit_covers_paste_plus_deferred_keyboard_input() {
        let pending = AtomicUsize::new(0);
        assert!(reserve_write(
            &pending,
            MAX_PASTE_BYTES + BRACKETED_PASTE_MARKER_BYTES
        ));
        assert!(reserve_write(&pending, MAX_DEFERRED_INPUT_BYTES));
        assert!(!reserve_write(&pending, 1));
        assert_eq!(pending.load(Ordering::Acquire), MAX_WRITE_QUEUE_BYTES);
    }

    #[test]
    fn rejected_write_preserves_queued_order() {
        let options = shell_options(
            "printf ready; IFS= read -r a; IFS= read -r b; printf '%s|%s' \"$a\" \"$b\"",
        );
        let (emit, receiver) = event_channel();
        let session = Session::spawn(&options, WindowSize::default(), emit).expect("spawn shell");

        let mut sent = false;
        let (output, code) = wait_for_exit(&receiver, &session, |output, session| {
            if !sent && contains(output, b"ready") {
                assert!(session.send(b"A\n".to_vec()));
                assert!(!session.send(vec![b'x'; MAX_WRITE_QUEUE_BYTES + 1]));
                assert!(session.send(b"B\n".to_vec()));
                sent = true;
            }
        });

        assert!(sent, "never saw ready output");
        assert!(
            contains(&output, b"A|B"),
            "output: {}",
            String::from_utf8_lossy(&output)
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn child_environment_matches_zoot() {
        let options = Options {
            term: "vt100".to_owned(),
            command: vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "printf '%s|%s|%s|%s' \"$TERM_PROGRAM\" \"$TERM_PROGRAM_VERSION\" \"$TERM\" \"$COLORTERM\""
                    .to_owned(),
            ],
            ..Options::default()
        };
        let (emit, receiver) = event_channel();
        let session = Session::spawn(&options, WindowSize::default(), emit).expect("spawn shell");
        let (output, code) = wait_for_exit(&receiver, &session, |_, _| {});
        let expected = format!("xt|{}|vt100|truecolor", env!("CARGO_PKG_VERSION"));
        assert!(
            contains(&output, expected.as_bytes()),
            "output: {}",
            String::from_utf8_lossy(&output)
        );
        assert_eq!(code, 0);

        let command = configure_command(&Options::default(), Path::new("/tmp"));
        assert_eq!(command.get_env("TERM"), Some(OsStr::new("xterm-256color")));
        assert_eq!(command.get_env("COLORTERM"), Some(OsStr::new("truecolor")));
        assert_eq!(command.get_env("TERM_PROGRAM"), Some(OsStr::new("xt")));
        assert_eq!(
            command.get_env("TERM_PROGRAM_VERSION"),
            Some(OsStr::new(env!("CARGO_PKG_VERSION")))
        );
        assert_eq!(
            command.get_cwd().map(|cwd| cwd.as_os_str()),
            Some(OsStr::new("/tmp"))
        );
        for key in TERMINAL_ENV_TO_CLEAR {
            assert!(command.get_env(key).is_none(), "{key} was not cleared");
        }
    }

    #[test]
    fn relative_program_paths_resolve_in_the_child_directory() {
        let directory = unique_temp_dir("program");
        fs::create_dir(directory.join("bin")).unwrap();
        std::os::unix::fs::symlink("/bin/sh", directory.join("bin/example")).unwrap();
        for program in ["bin/example", "./bin/example", "bin/../bin/example"] {
            let mut options = shell_options("printf resolved");
            options.directory = Some(directory.clone());
            options.command[0] = program.to_owned();
            let (emit, receiver) = event_channel();
            let session = Session::spawn(&options, WindowSize::default(), emit).unwrap();
            let (output, code) = wait_for_exit(&receiver, &session, |_, _| {});
            assert_eq!(code, 0);
            assert_eq!(output, b"resolved");
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn working_directory_is_inherited_and_validated() {
        let current = fs::canonicalize(env::current_dir().expect("current directory"))
            .expect("canonicalize current directory");
        let options = shell_options("pwd -P");
        let (emit, receiver) = event_channel();
        let session = Session::spawn(&options, WindowSize::default(), emit).expect("spawn shell");
        let (output, code) = wait_for_exit(&receiver, &session, |_, _| {});
        assert!(
            contains(&output, current.to_string_lossy().as_bytes()),
            "output: {}",
            String::from_utf8_lossy(&output)
        );
        assert_eq!(code, 0);

        let directory = unique_temp_dir("work");
        let expected = fs::canonicalize(&directory).expect("canonicalize temp directory");
        let options = Options {
            directory: Some(directory.clone()),
            ..shell_options("pwd -P")
        };
        let (emit, receiver) = event_channel();
        let session =
            Session::spawn(&options, WindowSize::default(), emit).expect("spawn shell in dir");
        let (output, code) = wait_for_exit(&receiver, &session, |_, _| {});
        assert!(
            contains(&output, expected.to_string_lossy().as_bytes()),
            "output: {}",
            String::from_utf8_lossy(&output)
        );
        assert_eq!(code, 0);

        let file = directory.join("file");
        fs::write(&file, b"x").expect("write temp file");
        let bad_file = Options {
            directory: Some(file),
            ..Options::default()
        };
        let (emit, _receiver) = event_channel();
        let error =
            Session::spawn(&bad_file, WindowSize::default(), emit).expect_err("file should fail");
        assert!(error.to_string().contains("not a directory"), "{error}");

        let missing = Options {
            directory: Some(directory.join("missing")),
            ..Options::default()
        };
        let (emit, _receiver) = event_channel();
        let error = Session::spawn(&missing, WindowSize::default(), emit)
            .expect_err("missing dir should fail");
        assert!(error.to_string().contains("working directory"), "{error}");

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn drop_terminates_and_reaps_running_child() {
        let options = shell_options("printf '%s\\n' \"$$\"; exec sleep 60");
        let (emit, receiver) = event_channel();
        let session = Session::spawn(&options, WindowSize::default(), emit).expect("spawn shell");
        let pid = wait_for_pid(&receiver);

        drop(session);
        assert_reaped(pid);
    }

    #[test]
    fn drop_is_fast_and_ignored_hup_child_finishes_and_is_reaped() {
        let directory = unique_temp_dir("hup-ignore");
        let options = Options {
            directory: Some(directory.clone()),
            ..shell_options(
                "trap '' HUP; printf '%s\\n' \"$$\"; i=0; while [ ! -e go ] && [ \"$i\" -lt 60 ]; do sleep 0.05; i=$((i + 1)); done; if [ -e go ]; then printf done > done.tmp && mv done.tmp done; fi; exit 0",
            )
        };
        let (emit, receiver) = event_channel();
        let session = Session::spawn(&options, WindowSize::default(), emit).expect("spawn shell");
        let pid = wait_for_pid(&receiver);

        assert!(process_alive(pid), "child exited before drop");
        let start = Instant::now();
        drop(session);
        let dropped = start.elapsed();
        assert!(process_alive(pid), "drop waited for HUP-ignoring child");

        fs::write(directory.join("go"), b"").expect("release child");
        assert!(
            dropped < Duration::from_millis(200),
            "drop waited for HUP-ignoring child: {dropped:?}"
        );
        let marker = directory.join("done");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if fs::read(&marker).is_ok_and(|contents| contents == b"done") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "HUP-ignoring child did not finish"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert_reaped(pid);
        let _ = fs::remove_dir_all(directory);
    }
}
