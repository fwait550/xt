//! Bounded background clipboard worker.
//!
//! One background worker thread owns the smithay clipboard and a
//! persistent Wayland display handle. All potentially blocking clipboard I/O
//! runs there; the UI only sends bounded commands and polls bounded results.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;
use std::time::Instant;

use smithay_clipboard::Clipboard;
use winit::event_loop::OwnedDisplayHandle;

use super::{Snapshot, capture};

const COMMAND_CAPACITY: usize = 16;
const RESULT_CAPACITY: usize = 8;

enum Command {
    Store {
        text: String,
        primary: bool,
    },
    Capture {
        id: u64,
        primary: bool,
        png_only: bool,
        deadline: Instant,
    },
    LoadText {
        id: u64,
        primary: bool,
        deadline: Instant,
    },
}

pub(crate) enum WorkerResult {
    Capture { id: u64, snapshot: Option<Snapshot> },
    Text { id: u64, result: io::Result<String> },
}

pub(crate) struct ClipboardWorker {
    commands: SyncSender<Command>,
    results: Receiver<WorkerResult>,
    active: Arc<AtomicU64>,
    closed: Arc<AtomicBool>,
}

struct ClipboardOwner {
    // Field order is the drop order: the clipboard worker thread must be gone
    // before the owned display handle that keeps its wl_display alive.
    clipboard: Clipboard,
    display: OwnedDisplayHandle,
}

impl ClipboardWorker {
    pub(crate) fn spawn(
        clipboard: Clipboard,
        display: OwnedDisplayHandle,
        wake: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        let (commands, command_rx) = mpsc::sync_channel(COMMAND_CAPACITY);
        let (result_tx, results) = mpsc::sync_channel(RESULT_CAPACITY);
        let active = Arc::new(AtomicU64::new(0));
        let worker_active = Arc::clone(&active);
        let closed = Arc::new(AtomicBool::new(false));
        let worker_closed = Arc::clone(&closed);
        let owner = ClipboardOwner { clipboard, display };
        thread::Builder::new()
            .name("xt-clipboard".to_owned())
            .spawn(move || {
                worker_main(
                    owner,
                    command_rx,
                    result_tx,
                    wake,
                    worker_active,
                    worker_closed,
                )
            })?;
        Ok(Self {
            commands,
            results,
            active,
            closed,
        })
    }

    pub(crate) fn store(&self, text: String, primary: bool) -> bool {
        self.commands
            .try_send(Command::Store { text, primary })
            .is_ok()
    }

    pub(crate) fn request_capture(
        &self,
        id: u64,
        primary: bool,
        png_only: bool,
        deadline: Instant,
    ) -> bool {
        self.active.store(id, Ordering::Release);
        self.commands
            .try_send(Command::Capture {
                id,
                primary,
                png_only,
                deadline,
            })
            .is_ok()
    }

    pub(crate) fn request_text(&self, id: u64, primary: bool, deadline: Instant) -> bool {
        self.active.store(id, Ordering::Release);
        self.commands
            .try_send(Command::LoadText {
                id,
                primary,
                deadline,
            })
            .is_ok()
    }

    pub(crate) fn cancel(&self, id: u64) {
        self.active.store(id, Ordering::Release);
    }

    pub(crate) fn poll(&self) -> Option<WorkerResult> {
        self.results.try_recv().ok()
    }
}

impl Drop for ClipboardWorker {
    fn drop(&mut self) {
        // The UI does not wait for the worker thread; signal it to drop any
        // queued commands, including stores that must not touch the clipboard.
        self.closed.store(true, Ordering::Release);
        self.active.store(0, Ordering::Release);
    }
}

fn is_current(active: &Arc<AtomicU64>, id: u64) -> bool {
    active.load(Ordering::Acquire) == id
}

fn worker_main(
    owner: ClipboardOwner,
    commands: Receiver<Command>,
    results: SyncSender<WorkerResult>,
    wake: impl Fn() + Send,
    active: Arc<AtomicU64>,
    closed: Arc<AtomicBool>,
) {
    while let Ok(command) = commands.recv() {
        if closed.load(Ordering::Acquire) {
            break;
        }
        let result = match command {
            Command::Store { text, primary } => {
                if primary {
                    owner.clipboard.store_primary(text);
                } else {
                    owner.clipboard.store(text);
                }
                continue;
            }
            Command::Capture {
                id,
                primary,
                png_only,
                deadline,
            } => {
                if !is_current(&active, id) || Instant::now() >= deadline {
                    continue;
                }
                let snapshot = capture(&owner.clipboard, primary, png_only, deadline, || {
                    !closed.load(Ordering::Acquire) && is_current(&active, id)
                });
                if closed.load(Ordering::Acquire) || !is_current(&active, id) {
                    continue;
                }
                WorkerResult::Capture { id, snapshot }
            }
            Command::LoadText {
                id,
                primary,
                deadline,
            } => {
                if !is_current(&active, id) || Instant::now() >= deadline {
                    continue;
                }
                let result = if primary {
                    owner.clipboard.load_primary()
                } else {
                    owner.clipboard.load()
                };
                if closed.load(Ordering::Acquire) || !is_current(&active, id) {
                    continue;
                }
                WorkerResult::Text { id, result }
            }
        };
        if results.send(result).is_err() {
            break;
        }
        wake();
    }
    let ClipboardOwner { clipboard, display } = owner;
    drop(clipboard);
    drop(display);
}
