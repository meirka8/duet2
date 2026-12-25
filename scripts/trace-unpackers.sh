#!/usr/bin/env bash
# Runs the comparisons with unrar, bsdtar and 7z (crates/duet-archive/tests/
# rar.rs) under strace and prints which system calls the programs were
# refused, and how they ended. For CI, where their versions differ from a
# developer's. The sandbox stays as it is: strace only watches.
set -euo pipefail
cd "$(dirname "$0")/.."

if ! command -v strace >/dev/null; then
    [ -n "${CI:-}" ] || { echo "strace is not installed" >&2; exit 1; }
    sudo apt-get install -y --no-install-recommends strace
fi
traces=$(mktemp -d)
trap 'rm -rf "$traces"' EXIT

# One file per process; the tests one after another. Whether they pass has
# been said before.
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="strace -ff -qq -s 80 \
    -e trace=!read,write,pread64,mmap,munmap,mprotect,brk,futex -o $traces/t"
cargo test --workspace --test rar -- --test-threads=1 agrees apart unlinked || true

for f in "$traces"/t.*; do
    # From where it became the program.
    program=$(grep -m1 -E '^execve\("[^"]*/(unrar[^"/]*|bsdtar|7z+)",.* = 0$' "$f") || continue
    echo "== ${program:0:200}"
    sed -n '/^execve(.* = 0$/,$p' "$f" | grep -E ' = -1 E|^\+\+\+|^---' \
        | cut -c1-200 | head -n 60 || true
    echo "-- its last calls"
    tail -n 12 "$f" | cut -c1-200
done | head -n 1500
