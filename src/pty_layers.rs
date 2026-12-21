//! Compact headless real-PTY layers benchmark (manual, ignored tests).

use crate::cli::Options;
use crate::model::WindowSize;
use crate::session::{self, Session};
use crate::terminal::Terminal;
use portable_pty::{Child, CommandBuilder, PtyPair, PtySize, native_pty_system};
use std::io::{ErrorKind, Read, Write};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

const ROWS: u16 = 36;
const WINDOW: WindowSize = WindowSize {
    num_cols: 120,
    num_lines: ROWS,
    cell_width: 10,
    cell_height: 23,
};
const BUF: usize = 32 * 1024;
const TOTAL: usize = 10;
const REPLY: &[u8] = b"\x1b[36;1R";
const EXPECTED_ROW: &str = "2026-01-01T01:23:45Z INFO worker completed request /index.html in 14ms";
const PAYLOAD_BYTES: usize =
    (1_048_576 / (EXPECTED_ROW.len() + 2)) * (EXPECTED_ROW.len() + 2) + b"\x1b[6n".len();
const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/bench-pty.py");
const ARGS: [&str; 4] = ["python3", "-I", SCRIPT, "--worker-ascii"];

struct State {
    term: Terminal,
    replies: usize,
    bytes: usize,
    tail: Vec<u8>,
}

impl State {
    fn new() -> Self {
        Self {
            term: Terminal::new(WINDOW),
            replies: 0,
            bytes: 0,
            tail: Vec::new(),
        }
    }

    fn feed(&mut self, chunk: &[u8], mut send: impl FnMut(Vec<u8>)) {
        if self.replies == TOTAL {
            self.tail.extend_from_slice(chunk);
            return;
        }
        self.term.feed(chunk);
        self.bytes += chunk.len();
        let reply = self.term.take_replies();
        if reply.is_empty() {
            return;
        }
        assert_eq!(reply.as_slice(), REPLY, "unexpected terminal reply");
        assert_eq!(
            self.bytes,
            PAYLOAD_BYTES,
            "round {} bytes",
            self.replies + 1
        );
        self.bytes = 0;
        self.replies += 1;
        send(reply);
    }
}

fn row_text(state: &State, y: usize) -> String {
    let text: String = state.term.row(y).cells.iter().map(|c| c.ch).collect();
    text.trim_end().to_owned()
}

fn finish(name: &str, state: &State, code: u32) -> f64 {
    let tail = String::from_utf8_lossy(&state.tail);
    let bottom = usize::from(ROWS - 1);
    assert_eq!(
        code,
        0,
        "{name}: status {code}, tail {tail:?}, screen {:?}",
        row_text(state, bottom)
    );
    assert_eq!(state.replies, TOTAL, "{name}: reply count");
    assert_eq!(state.term.cursor(), Some((0, bottom)), "{name}: cursor");
    assert_eq!(row_text(state, bottom - 1), EXPECTED_ROW, "{name}: row");
    assert!(row_text(state, bottom).is_empty(), "{name}: bottom");
    let median: f64 = tail.trim().parse().expect("median number");
    assert!(median.is_finite() && median > 0.0, "{name}: median");
    median
}

struct Proc(Option<Box<dyn Child + Send + Sync>>);

impl Proc {
    fn wait(&mut self) -> u32 {
        let mut child = self.0.take().expect("child handle");
        child.wait().expect("child wait").exit_code()
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn open_pty() -> (Box<dyn Read + Send>, Box<dyn Write + Send>, Proc) {
    let size = PtySize {
        rows: WINDOW.num_lines,
        cols: WINDOW.num_cols,
        pixel_width: WINDOW.num_cols * WINDOW.cell_width,
        pixel_height: WINDOW.num_lines * WINDOW.cell_height,
    };
    let PtyPair { slave, master } = native_pty_system().openpty(size).expect("openpty");
    #[cfg(target_os = "linux")]
    session::enable_utf8_input(master.as_ref()).expect("enable UTF-8 pty input");
    let reader = master.try_clone_reader().expect("pty reader");
    let writer = master.take_writer().expect("pty writer");
    let mut command = CommandBuilder::new(ARGS[0]);
    command.args(ARGS[1..].iter().copied());
    let child = slave.spawn_command(command).expect("spawn child");
    drop(slave);
    (reader, writer, Proc(Some(child)))
}

fn read_chunks(mut reader: Box<dyn Read + Send>, mut on_chunk: impl FnMut(&[u8])) {
    let mut buffer = [0u8; BUF];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => on_chunk(&buffer[..count]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => panic!("read pty: {error}"),
        }
    }
}

fn write_reply(writer: &mut dyn Write, reply: Vec<u8>) {
    writer.write_all(&reply).expect("write reply");
    writer.flush().expect("flush reply");
}

fn run_direct() -> f64 {
    let (reader, mut writer, mut child) = open_pty();
    let mut state = State::new();
    read_chunks(reader, |chunk| {
        state.feed(chunk, |reply| write_reply(&mut writer, reply));
    });
    let code = child.wait();
    finish("direct", &state, code)
}

fn run_channel() -> f64 {
    let (reader, mut writer, mut child) = open_pty();
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(256);
    let handle = thread::spawn(move || {
        read_chunks(reader, |chunk| {
            let _ = tx.send(chunk.to_vec());
        });
    });
    let mut state = State::new();
    for chunk in rx {
        state.feed(&chunk, |reply| write_reply(&mut writer, reply));
    }
    handle.join().expect("pty reader thread");
    let code = child.wait();
    finish("channel", &state, code)
}

fn run_session() -> f64 {
    let (tx, rx) = mpsc::sync_channel::<session::Event>(256);
    let emit = move |event| {
        let _ = tx.send(event);
    };
    let options = Options {
        command: ARGS.map(String::from).to_vec(),
        ..Options::default()
    };
    let session = Session::spawn(&options, WINDOW, emit).expect("session spawn");
    let mut state = State::new();
    let mut send = |reply| assert!(session.send(reply), "session.send");
    let code = loop {
        let event = rx.recv_timeout(Duration::from_secs(150)).expect("event");
        match event {
            session::Event::Output(chunk) => state.feed(&chunk, &mut send),
            session::Event::Exit(code) => break u32::from(code),
            session::Event::Error(error) => panic!("session error: {error}"),
        }
    };
    finish("session", &state, code)
}

#[test]
#[ignore = "manual real-PTY benchmark"]
fn direct() {
    println!("pty_layers direct {:.3} MiB/s", run_direct());
}

#[test]
#[ignore = "manual real-PTY benchmark"]
fn channel() {
    println!("pty_layers channel {:.3} MiB/s", run_channel());
}

#[test]
#[ignore = "manual real-PTY benchmark"]
fn session() {
    println!("pty_layers session {:.3} MiB/s", run_session());
}
