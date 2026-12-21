#!/usr/bin/env bash
set -euo pipefail
umask 077

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
cd -- "$repo_root" || exit 1

if ! command -v weston >/dev/null 2>&1; then
    echo "test-wayland.sh: weston not found in PATH" >&2
    exit 1
fi

work=$(mktemp -d "${TMPDIR:-/tmp}/xt-wayland-test.XXXXXX")
runtime="$work/runtime"
weston_log="$work/weston.log"
weston_pid=""

cleanup() {
    local rc=$1
    trap - EXIT
    if [[ -n "$weston_pid" ]]; then
        kill "$weston_pid" 2>/dev/null || true
        wait "$weston_pid" 2>/dev/null || true
    fi
    if (( rc != 0 )) && [[ -s "$weston_log" ]]; then
        printf -- '--- weston log ---\n' >&2
        cat "$weston_log" >&2 || true
    fi
    rm -rf -- "$work"
    exit "$rc"
}
trap 'cleanup "$?"' EXIT

mkdir -p -- "$runtime" "$work/config" "$work/cache" "$work/state" "$work/tmp"
unset WAYLAND_SOCKET WAYLAND_DISPLAY DISPLAY SWAYSOCK WAYLAND_DEBUG
export XDG_RUNTIME_DIR="$runtime"
export WAYLAND_DISPLAY="wayland-xt"
export XDG_CONFIG_HOME="$work/config"
export XDG_CACHE_HOME="$work/cache"
export XDG_STATE_HOME="$work/state"
export TMPDIR="$work/tmp"
export LIBGL_ALWAYS_SOFTWARE=1

weston --backend=headless-backend.so --renderer=pixman --socket=wayland-xt --idle-time=0 --no-config >>"$weston_log" 2>&1 &
weston_pid=$!
deadline=$((SECONDS + 15))
ready=0
while (( SECONDS < deadline )); do
    if ! kill -0 "$weston_pid" 2>/dev/null; then
        break
    fi
    if [[ -S "$runtime/wayland-xt" ]]; then
        ready=1
        break
    fi
    sleep 0.1
done
if (( ready == 0 )); then
    echo "test-wayland.sh: weston headless backend failed to become ready" >&2
    exit 1
fi

cargo test --workspace --all-features --locked --release -- --include-ignored --test-threads=1
if ! kill -0 "$weston_pid" 2>/dev/null; then
    echo "test-wayland.sh: weston exited before tests completed" >&2
    exit 1
fi
