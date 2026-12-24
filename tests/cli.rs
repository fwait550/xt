use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_xt");
const VERSION: &str = env!("CARGO_PKG_VERSION");

fn headless(args: &[&str]) -> Command {
    let mut command = Command::new(BIN);
    command
        .args(args)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("DISPLAY")
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("HOME");
    command
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = env::temp_dir().join(format!(
            "xt-cli-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.path().join(name);
        fs::write(&path, contents).expect("write temp file");
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_cli_error(args: &[&str], expected: &str) {
    let output = headless(args).output().expect("run xt");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "stderr: {stderr}");
    assert!(
        output.stdout.is_empty(),
        "stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(stderr.starts_with("xt: "), "stderr: {stderr}");
    assert!(stderr.contains(expected), "stderr: {stderr}");
}

#[test]
fn help_and_version_without_display() {
    let output = headless(&["--help"]).output().expect("run xt --help");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(stdout.contains("Usage: xt"), "stdout: {stdout}");
    assert!(
        stdout.contains("Open a Wayland terminal"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("--window-size-chars"), "stdout: {stdout}");
    assert!(stdout.contains("Ctrl+Shift+C/V"), "stdout: {stdout}");
    assert!(stdout.contains("Ctrl+Shift++/-"), "stdout: {stdout}");
    assert!(stdout.contains("Ctrl+0"), "stdout: {stdout}");
    assert!(stderr.is_empty(), "stderr: {stderr}");

    let output = headless(&["--version"]).output().expect("run xt --version");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected = format!("xt {VERSION}\n");
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert_eq!(stdout.as_ref(), expected.as_str());
    assert!(stderr.is_empty(), "stderr: {stderr}");
}

#[test]
fn invalid_size_and_missing_command_without_display() {
    assert_cli_error(&["-W", "0x24"], "invalid window size");
    assert_cli_error(&["-e"], "missing command after -e");
}

#[test]
fn config_path_errors_and_help_version_without_display() {
    let dir = TempDir::new();
    let bad = dir.write("bad.ini", "[main]\ntheme=bad\n");
    let good = dir.write(
        "good.ini",
        "[main]\ntheme=auto\ndark-theme=catppuccin-macchiato\nlight-theme=catppuccin-latte\n[cursor]\ncolor=auto\nblink=no\n",
    );
    let missing = dir.path().join("missing.ini");
    let bad_arg = bad.to_string_lossy().into_owned();
    let good_arg = good.to_string_lossy().into_owned();
    let missing_arg = missing.to_string_lossy().into_owned();

    let output = headless(&["-c", bad_arg.as_str()])
        .output()
        .expect("run xt -c");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "stderr: {stderr}");
    assert!(
        output.stdout.is_empty(),
        "stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(stderr.starts_with("xt: "), "stderr: {stderr}");
    assert!(
        stderr.contains(&format!("{bad_arg}:2:")),
        "stderr: {stderr}"
    );
    assert!(stderr.contains("unknown theme"), "stderr: {stderr}");

    let output = headless(&["--config", missing_arg.as_str()])
        .output()
        .expect("run xt --config");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "stderr: {stderr}");
    assert!(stderr.contains(&missing_arg), "stderr: {stderr}");

    let long = format!("--config={good_arg}");
    let output = headless(&[long.as_str()])
        .output()
        .expect("run xt --config=good");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("a Wayland session is required"),
        "stderr: {stderr}"
    );

    for flag in ["--help", "--version"] {
        let output = headless(&["-c", bad_arg.as_str(), flag])
            .output()
            .expect("run xt help/version");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{flag} stderr: {stderr}");
        assert!(stderr.is_empty(), "{flag} stderr: {stderr}");
        if flag == "--help" {
            assert!(stdout.contains("Usage: xt"), "{flag} stdout: {stdout}");
        } else {
            let expected = format!("xt {VERSION}\n");
            assert_eq!(stdout.as_ref(), expected.as_str());
        }
    }
}

#[test]
#[ignore = "requires an isolated Wayland compositor"]
fn wayland_acceptance() {
    let temp_dir = env::temp_dir();
    let expected_dir = fs::canonicalize(&temp_dir).expect("canonicalize temp dir");
    let script = r#"
test -t 0 || exit 10
test -t 1 || exit 11
test -t 2 || exit 12
test "$(pwd -P)" = "$1" || exit 13
test "$TERM_PROGRAM" = "xt" || exit 14
test "$TERM_PROGRAM_VERSION" = "$2" || exit 15
test "$TERM" = "xterm-256color" || exit 16
test "$(stty size)" = "24 80" || exit 18
exit 17
"#;
    let output = Command::new("timeout")
        .args([
            "-s",
            "KILL",
            "30s",
            BIN,
            "-W",
            "80x24",
            "-t",
            "xterm-256color",
            "-D",
        ])
        .arg(&temp_dir)
        .args(["-e", "/bin/sh", "-c", script, "sh"])
        .arg(&expected_dir)
        .arg(VERSION)
        .output()
        .expect("run xt under isolated Wayland");
    assert_eq!(
        output.status.code(),
        Some(17),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "requires an isolated Wayland compositor"]
fn wayland_cursor_query_roundtrip() {
    let script = r#"
stty raw -echo || exit 19
printf '\e[3;4H'
printf '中e\xcc\x81'
printf '\e[6n'
read -r -d R -t 3 reply
status=$?
[ "$status" -eq 0 ] || exit 20
[ "${reply}R" = $'\e[3;7R' ] || exit 21
printf '\e[2;3H'
printf '\e[?1049h'
printf '\e[5;6H'
printf '\e[?1049l'
printf '\e[6n'
read -r -d R -t 3 reply
status=$?
[ "$status" -eq 0 ] || exit 22
[ "${reply}R" = $'\e[2;3R' ] || exit 23
exit 17
"#;
    let output = Command::new("timeout")
        .args([
            "-s",
            "KILL",
            "30s",
            BIN,
            "-W",
            "80x24",
            "-e",
            "/bin/bash",
            "--noprofile",
            "--norc",
            "-c",
            script,
        ])
        .output()
        .expect("run xt cursor query roundtrip");
    assert_eq!(
        output.status.code(),
        Some(17),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "requires an isolated Wayland compositor"]
fn wayland_synchronized_output_defers_frames_and_recovers_after_timeout() {
    // Window titles mark PTY updates in the Wayland trace, even when drawing is paused.
    let script = r#"
printf '\e[?25lold\r\nprogress'
sleep 0.25
printf '\e[?2026h\e]2;sync-start\a\r\e[1A\e[J'
sleep 0.03
printf 'building'
sleep 0.03
printf '\e[?2026l\e]2;sync-end\a'
sleep 0.25
printf '\e[?2026h\e]2;sync-unfinished\a\r\e[Jdone'
sleep 0.5
"#;
    let output = Command::new("timeout")
        .args([
            "10s",
            BIN,
            "-e",
            "/bin/bash",
            "--noprofile",
            "--norc",
            "-c",
            script,
        ])
        .env("WAYLAND_DEBUG", "client")
        .output()
        .expect("run xt synchronized output");
    let trace = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{trace}");
    let (_, updates) = trace
        .split_once("set_title(\"sync-start\")")
        .expect("start update");
    let (partial, released) = updates
        .split_once("set_title(\"sync-end\")")
        .expect("end update");
    let (complete, timeout) = released
        .split_once("set_title(\"sync-unfinished\")")
        .expect("unfinished update");
    assert!(!partial.contains(".attach(wl_buffer"), "{partial}");
    assert!(complete.contains(".attach(wl_buffer"), "{complete}");
    assert!(timeout.contains(".attach(wl_buffer"), "{timeout}");
}

#[test]
#[ignore = "requires an isolated Wayland compositor"]
fn wayland_pty_protocol_roundtrip() {
    let dir = TempDir::new();
    let config = dir.write(
        "xt.ini",
        "[main]\ntheme=catppuccin-latte\naccent=blue\n[cursor]\nstyle=beam\ncolor=#123456\nblink=no\n",
    );
    let result = dir.path().join("result");
    let script = r#"
import os, select, sys, time, tty

tty.setraw(0)
pending = bytearray()
sentinel = b"\x1b[0n"

def exchange(payload, expected):
    os.write(1, payload)
    deadline = time.monotonic() + 3
    while not pending.endswith(sentinel):
        if time.monotonic() >= deadline:
            raise AssertionError(f"timeout: got {bytes(pending)!r}, expected {expected!r}")
        ready, _, _ = select.select([0], [], [], 0.2)
        if not ready:
            continue
        chunk = os.read(0, 4096)
        if not chunk:
            raise AssertionError(f"EOF: got {bytes(pending)!r}, expected {expected!r}")
        pending.extend(chunk)
    got = bytes(pending)
    pending.clear()
    if got != expected:
        raise AssertionError(f"got {got!r}, expected {expected!r}")

try:
    exchange(
        b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b]12;?\x1b\\\x1b]4;4;?\x1b\\\x1b[?12$p\x1bP$q q\x1b\\\x1b[?996n\x1b[?2031$p\x1b[?2031h\x1b[?2031$p\x1b[?2031l\x1b[?2031$p\x1b[5n",
        b"\x1b]10;rgb:4c4c/4f4f/6969\x1b\\\x1b]11;rgb:efef/f1f1/f5f5\x1b\\\x1b]12;rgb:1212/3434/5656\x1b\\\x1b]4;4;rgb:1e1e/6666/f5f5\x1b\\\x1b[?12;2$y\x1bP1$r6 q\x1b\\\x1b[?997;2n\x1b[?2031;2$y\x1b[?2031;1$y\x1b[?2031;2$y\x1b[0n",
    )
    exchange(
        b"\x1b]10;#010203\x1b\\\x1b]11;#040506\x1b\\\x1b]12;#070809\x1b\\\x1b]4;4;#0a0b0c\x1b\\\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b]12;?\x1b\\\x1b]4;4;?\x1b\\\x1b[5n",
        b"\x1b]10;rgb:0101/0202/0303\x1b\\\x1b]11;rgb:0404/0505/0606\x1b\\\x1b]12;rgb:0707/0808/0909\x1b\\\x1b]4;4;rgb:0a0a/0b0b/0c0c\x1b\\\x1b[0n",
    )
    exchange(
        b"\x1b]110\x1b\\\x1b]111\x1b\\\x1b]112\x1b\\\x1b]104;4\x1b\\\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b]12;?\x1b\\\x1b]4;4;?\x1b\\\x1b[5n",
        b"\x1b]10;rgb:4c4c/4f4f/6969\x1b\\\x1b]11;rgb:efef/f1f1/f5f5\x1b\\\x1b]12;rgb:1212/3434/5656\x1b\\\x1b]4;4;rgb:1e1e/6666/f5f5\x1b\\\x1b[0n",
    )
    exchange(
        b"\x1b[?u\x1b[>7u\x1b[?u\x1b[?1049h\x1b[?u\x1b[>31u\x1b[?u\x1b[?1049l\x1b[?u\x1b[<u\x1b[?u\x1b[6n\x1b[5n",
        b"\x1b[?0u\x1b[?7u\x1b[?0u\x1b[?31u\x1b[?7u\x1b[?0u\x1b[1;1R\x1b[0n",
    )
    exchange(
        b"\x1b[?5522$p\x1b[?5522h\x1b[?5522$p\x1b]5522;type=read;dGV4dC9wbGFpbg==\x1b\\\x1b[?5522l\x1b[?5522$p\x1b[6n\x1b[5n",
        b"\x1b[?5522;2$y\x1b[?5522;1$y\x1b]5522;type=read:status=EPERM\x1b\\\x1b[?5522;2$y\x1b[1;1R\x1b[0n",
    )
    exchange(
        b"\x1b_Gi=9,a=q,f=24,s=1,v=1;AAAA\x1b\\\x1b_Ga=T,f=24,i=42,s=1,v=1,C=1;/wAA\x1b\\\x1b_Ga=f,i=42,s=1,v=1,f=24;AP8A\x1b\\\x1b[6n\x1b[5n",
        b"\x1b_Gi=9;OK\x1b\\\x1b_Gi=42;OK\x1b\\\x1b_Gi=42,r=2;OK\x1b\\\x1b[1;1R\x1b[0n",
    )
    exchange(
        b"\x1b[3;5H\x1b_Ga=T,i=1,m=1,s=2,v=1,f=24,p=3;/wAA\x1b\\\x1b_Ga=q,i=31,e=T,C=1,U=1\x1b\\\x1b_Gm=0;AAAA\x1b\\\x1b[6n\x1b[5n",
        b"\x1b_Gi=31,e=T,C=1,U=1;OK\x1b\\\x1b_Gi=1,p=3;OK\x1b\\\x1b[3;6R\x1b[0n",
    )
except Exception as exc:
    with open(sys.argv[1], "w") as report:
        report.write(repr(exc))
    sys.exit(1)
"#;
    let config_arg = config.to_string_lossy().into_owned();
    let result_arg = result.to_string_lossy().into_owned();
    let output = Command::new("timeout")
        .args([
            "-s",
            "KILL",
            "30s",
            BIN,
            "-c",
            config_arg.as_str(),
            "-W",
            "80x24",
            "-t",
            "xterm-256color",
            "-e",
            "/usr/bin/python3",
            "-I",
            "-S",
            "-c",
            script,
            result_arg.as_str(),
        ])
        .env("XDG_CONFIG_HOME", dir.path())
        .output()
        .expect("run xt protocol roundtrip");
    let report = fs::read_to_string(&result).unwrap_or_default();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}\nreport: {report}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
