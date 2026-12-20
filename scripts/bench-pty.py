#!/usr/bin/env python3
# 可复现 PTY 吞吐基准，用法: python3 scripts/bench-pty.py EXE [EXE...]
# 可用 taskset -c 2 绑定 CPU。每个 EXE 以 -W 120x36 -e 启动本脚本自身作为子进程，
# 在真实 PTY 中跑 1 次预热 + 9 次实测，取中位数 MiB/s 与每轮字节数。
# 只依赖标准库；隔离 XDG_CONFIG_HOME 与结果文件，不读取用户环境中的配置。

import fcntl
import json
import os
import select
import signal
import statistics
import struct
import subprocess
import sys
import tempfile
import termios
import time
import tty

COLS, ROWS = 120, 36
QUERY, REPLY = b"\x1b[6n", b"\x1b[36;1R"
ROUND_TIMEOUT = 10.0   # 单次（单轮）超时，包含写入与等待查询回复
TOTAL_TIMEOUT = 120.0  # worker 总超时
PARENT_TIMEOUT = TOTAL_TIMEOUT + 30.0
DATASETS = (
    ("ascii", b"2026-01-01T01:23:45Z INFO worker completed request /index.html in 14ms\r\n"),
    ("ansi", b"\x1b[32mINFO\x1b[0m GET \x1b[1;34m/api/test\x1b[0m 200 128 bytes\r\n"),
    ("unicode", "终端输出测试，快速滚动中英文混合日志和宽字符。\r\n".encode()),
)


def check_size():
    size = os.get_terminal_size(0)
    rows, cols, xpix, ypix = struct.unpack("HHHH", fcntl.ioctl(0, termios.TIOCGWINSZ, b"\0" * 8))
    if (size.columns, size.lines) != (COLS, ROWS) or (cols, rows) != (COLS, ROWS):
        raise RuntimeError(f"终端尺寸 {size.columns}x{size.lines} / TIOCGWINSZ {cols}x{rows}，期望 {COLS}x{ROWS}")
    if xpix <= 0 or ypix <= 0 or xpix % COLS or ypix % ROWS:
        raise RuntimeError(f"TIOCGWINSZ 像素 {xpix}x{ypix} 与 {COLS}x{ROWS} 不符")
    return xpix, ypix


def write_all(fd, payload, deadline):
    # os.write 可能短写，循环写入直到 data+查询全部写完
    view = memoryview(payload)
    while view:
        left = deadline - time.monotonic()
        if left <= 0:
            raise TimeoutError("写入超时")
        _, ready, _ = select.select([], [fd], [], left)
        if not ready:
            raise TimeoutError("写入超时")
        try:
            n = os.write(fd, view)
        except (BlockingIOError, InterruptedError):
            continue
        if n <= 0:
            raise RuntimeError(f"os.write 返回 {n}")
        view = view[n:]


def read_reply(fd, deadline):
    buf = bytearray()
    while len(buf) < len(REPLY):
        left = deadline - time.monotonic()
        if left <= 0:
            raise TimeoutError("等待查询回复超时")
        ready, _, _ = select.select([fd], [], [], left)
        if not ready:
            raise TimeoutError("等待查询回复超时")
        try:
            chunk = os.read(fd, 64)
        except (BlockingIOError, InterruptedError):
            continue
        if not chunk:
            raise RuntimeError("PTY 在查询回复前关闭")
        buf.extend(chunk)
    if bytes(buf) != REPLY:
        raise RuntimeError(f"查询回复 {bytes(buf)!r}，期望 {REPLY!r}")


def save(path, obj):
    with open(path, "w", encoding="utf-8") as f:
        json.dump(obj, f, ensure_ascii=False)


def worker(result_path):
    try:
        if not os.isatty(0):
            raise RuntimeError("stdin 不是 PTY")
        tty.setraw(0)
        os.set_blocking(0, False)
        os.set_blocking(1, False)
        xpix, ypix = check_size()
        total_deadline = time.monotonic() + TOTAL_TIMEOUT
        datasets = []
        for name, line in DATASETS:
            data = line * (1048576 // len(line))
            payload = data + QUERY
            samples = []
            for index in range(10):  # 1 次预热 + 9 次实测
                now = time.monotonic()
                if now >= total_deadline:
                    raise TimeoutError(f"总超时 {TOTAL_TIMEOUT:g}s")
                deadline = min(now + ROUND_TIMEOUT, total_deadline)
                start = time.monotonic()
                write_all(1, payload, deadline)
                read_reply(0, deadline)
                elapsed = time.monotonic() - start
                if index == 0:
                    continue
                if elapsed <= 0:
                    raise RuntimeError("计时结果异常")
                samples.append(len(data) / elapsed / 1048576.0)
            datasets.append({"name": name, "bytes": len(data), "median_mib_s": statistics.median(samples)})
        save(result_path, {"ok": True, "size": [COLS, ROWS], "pixels": [xpix, ypix], "datasets": datasets})
        return 0
    except Exception as exc:
        try:
            save(result_path, {"ok": False, "error": f"{type(exc).__name__}: {exc}"})
        except OSError:
            pass
        return 1


def stop(proc):
    if proc.poll() is not None:
        return
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except ProcessLookupError:
        proc.wait()
        return
    try:
        proc.wait(timeout=2)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        proc.wait()


def run_one(exe):
    with tempfile.TemporaryDirectory(prefix="xt-bench-") as tmp:
        config = os.path.abspath(os.path.join(tmp, "config"))
        os.mkdir(config)
        result = os.path.abspath(os.path.join(tmp, "result.json"))
        env = os.environ.copy()
        env["XDG_CONFIG_HOME"] = config  # 隔离用户配置，避免读取 zoot.ini 等
        python = sys.executable or "python3"
        cmd = [exe, "-W", f"{COLS}x{ROWS}", "-e", python, "-I", os.path.abspath(__file__), "--worker", result]
        proc = subprocess.Popen(cmd, env=env, start_new_session=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        try:
            _, err = proc.communicate(timeout=PARENT_TIMEOUT)
        except subprocess.TimeoutExpired:
            stop(proc)
            proc.communicate()
            raise RuntimeError(f"终端进程超过 {PARENT_TIMEOUT:g}s 未退出")
        finally:
            if proc.poll() is None:
                stop(proc)
        try:
            with open(result, "r", encoding="utf-8") as f:
                data = json.load(f)
        except (OSError, ValueError) as exc:
            detail = err.decode("utf-8", "replace").strip()
            suffix = f" ({detail})" if detail else ""
            raise RuntimeError(f"未生成结果文件，退出码 {proc.returncode}{suffix}") from exc
        if not data.get("ok"):
            raise RuntimeError(data.get("error", "worker 失败"))
        if proc.returncode != 0:
            detail = err.decode("utf-8", "replace").strip()
            suffix = f" ({detail})" if detail else ""
            raise RuntimeError(f"终端退出码 {proc.returncode}{suffix}")
        return data


def main():
    if len(sys.argv) >= 2 and sys.argv[1] == "--worker":
        if len(sys.argv) != 3:
            print("用法: python3 scripts/bench-pty.py EXE [EXE...]", file=sys.stderr)
            return 2
        return worker(sys.argv[2])
    exes = sys.argv[1:]
    if not exes:
        print("用法: python3 scripts/bench-pty.py EXE [EXE...]", file=sys.stderr)
        return 2
    status = 0
    for exe in exes:
        try:
            data = run_one(exe)
        except Exception as exc:
            print(f"bench-pty: {exe}: {exc}", file=sys.stderr)
            status = 1
            continue
        xpix, ypix = data["pixels"]
        print(f"{exe}  {COLS}x{ROWS}  pixels={xpix}x{ypix}")
        for item in data["datasets"]:
            print(f"  {item['name']:<7} median {item['median_mib_s']:.3f} MiB/s  {item['bytes']} bytes")
    return status


if __name__ == "__main__":
    sys.exit(main())
