#!/usr/bin/env bash
# Install and start one local Stack instance for the current user.
set -euo pipefail
umask 077
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"
fail() { printf '%s\n' "$*" >&2; exit 1; }

with_skill=false
if [[ $# == 1 && "$1" == --with-skill ]]; then
    with_skill=true
elif [[ $# != 0 ]]; then
    fail "Usage: bash setup.sh [--with-skill]"
fi

install_skill() {
    if "$with_skill"; then
        "$bin" skill --help >/dev/null 2>&1 ||
            fail "Upgrade to Stack 0.4.0 or later with stackq update, then run stackq skill install."
        "$bin" skill install
    fi
}

for tool in cargo rustc cc; do
    command -v "$tool" >/dev/null || fail "Missing $tool. See README.md for prerequisites."
done

data="$HOME/.local/share/stackq"
bin="$HOME/.local/bin/stackq"
db="$data/stack.db"
pidfile="$data/server.pid"
log="$data/server.log"
mkdir -p "$HOME/.local/share" "$(dirname "$bin")"
marker="$data/.stackq-v1"
if mkdir "$data" 2>/dev/null; then
    printf '%s\n' stackq > "$marker"
else
    [[ -d "$data" && -O "$data" && ! -L "$data" &&
       -f "$marker" && ! -L "$marker" && "$(cat "$marker")" == stackq ]] ||
        fail "Refusing to use unmanaged directory $data"
fi
for path in "$data/stackq" "$pidfile" "$log" "$db" "$db-wal" "$db-shm" "$db-journal"; do
    [[ ! -L "$path" && ( ! -e "$path" || ( -f "$path" && -O "$path" ) ) ]] ||
        fail "Unsafe installation path: $path"
done
mkdir "$data/setup.lock" 2>/dev/null || fail "Setup already running or stale lock in $data"
trap 'rmdir "$data/setup.lock"' EXIT

if [[ -e "$bin" || -L "$bin" ]]; then
    [[ -L "$bin" && "$(readlink "$bin")" == "$data/stackq" ]] ||
        fail "Refusing to replace $bin"
fi

if [[ -s "$pidfile" ]]; then
    pid=$(cat "$pidfile")
    if [[ "$pid" =~ ^[1-9][0-9]*$ ]] && kill -0 "$pid" 2>/dev/null; then
        [[ "$(ps -ww -p "$pid" -o command=)" == "$data/stackq serve --db $db" ]] ||
            fail "PID $pid is in use. Inspect $pidfile before retrying."
        "$data/stackq" --json list >/dev/null || fail "Server PID $pid is not responding"
        "$data/stackq" --json settings >/dev/null 2>&1 ||
            fail "Lease support not confirmed. Stop the old server and follow docs/queue.md before upgrading."
        [[ -L "$bin" ]] || ln -s "$data/stackq" "$bin"
        echo "Stack already running (PID $pid). List tasks with $bin list"
        install_skill
        exit 0
    fi
fi

build=(cargo build --locked --jobs 1 --target-dir "$PWD/target")
if [[ -x "$HOME/.local/bin/codex-heavy" && -z "${CODEX_HEAVY_OWNER:-}" ]]; then
    "$HOME/.local/bin/codex-heavy" -- "${build[@]}"
else
    "${build[@]}"
fi

# Never overwrite an existing executable in place.
tmp=$(mktemp "$data/build.XXXXXX")
install -m 700 target/debug/stackq "$tmp"
mv -f "$tmp" "$data/stackq"
[[ -L "$bin" ]] || ln -s "$data/stackq" "$bin"
nohup "$data/stackq" serve --db "$db" </dev/null >>"$log" 2>&1 &
pid=$!
printf '%s\n' "$pid" > "$pidfile"
for ((i=0; i<50; i++)); do
    sleep 0.1
    kill -0 "$pid" 2>/dev/null || fail "Stack did not start. Check $log and port 7878."
    if "$bin" --json list >/dev/null 2>&1 && kill -0 "$pid" 2>/dev/null; then
        echo "Stack running on 127.0.0.1:7878 (PID $pid). List tasks with $bin list"
        install_skill
        exit 0
    fi
done
fail "Stack readiness not confirmed. Check PID $pid and $log."
