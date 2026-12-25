#!/usr/bin/env bash
# Runs the data-safety cases for drives without rename flags on a small libfuse
# driver, once for each way of numbering files. Not part of the ordinary tests:
# it needs a C compiler, libfuse 3 with headers and fusermount3, but no root.
#
# Then moves a folder onto itself through a second mount of it: two of that
# driver, two of rclone (if it is installed; with a configuration of its own),
# and overlayfs in a user namespace.
#
# Usage: ./scripts/data-safety-fuse.sh [mode...]    (all of them by default;
#        see crates/duet-ops/tests/fuse/odd_numbers.c; "twice" for the second
#        mounts)
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
[ $# -gt 0 ] || set -- file name zero some one changing later twice

dir=$(mktemp -d)
drivers=()
down() { # Ending a driver, which was started here, unmounts.
    local driver
    for driver in "${drivers[@]}"; do kill "$driver" && wait "$driver" || true; done
    drivers=()
}
up() { # <mountpoint> <command...>
    local at=$1
    shift
    mkdir -p "$at"
    "$@" &
    drivers+=($!)
    until mountpoint -q "$at"; do kill -0 "${drivers[-1]}"; sleep 0.05; done
}
trap 'down; rm -rf --one-file-system "$dir"' EXIT

read -ra fuse < <(pkg-config --cflags --libs fuse3)
cc -O1 -Wall -Wextra -o "$dir/driver" crates/duet-ops/tests/fuse/odd_numbers.c "${fuse[@]}"
cargo test -p duet-ops --test data_safety --no-run
bad=()

given_mounts() { # <variable=value...>
    env "$@" cargo test -p duet-ops --test data_safety -- --ignored \
        --exact second_mount::on_the_given_mounts >"$dir/log" 2>&1
}
twice() { # <name> <store> <from> <to> [two]: the test on what is mounted.
    if given_mounts DUET_TEST_STORE="$2" DUET_TEST_FROM="$3" DUET_TEST_TO="$4" \
        DUET_TEST_TWO="${5:-}"; then
        echo "$1: as expected"
    else
        cat "$dir/log"; return 1
    fi
}

second_mounts() {
    local at n=0 name to two driver
    for driver in "$dir/driver" rclone; do
        [ -x "$(command -v "$driver")" ] || { echo "$driver: not installed"; continue; }
        for two in "" two; do
            at=$dir/twice/$((n += 1))
            mkdir -p "$at/store" "$at/other"
            given_mounts DUET_TEST_STORE="$at/store" || { cat "$dir/log"; return 1; }
            to=$at/${two:+other}
            [ -n "$two" ] || to=$at/store
            name="two mounts by $(basename "$driver") of ${two:-one} storage(s)"
            if [ "$driver" = rclone ]; then
                : >"$at/conf"
                rm "$at/store/d/s" # It shows no symbolic links.
                local rclone=(rclone --config "$at/conf" --quiet mount --vfs-cache-mode writes)
                up "$at/a" "${rclone[@]}" --cache-dir "$at/cache-a" "$at/store" "$at/a"
                # Named otherwise: the mount table does not tell.
                ln -s "$to" "$at/same"
                up "$at/b" "${rclone[@]}" --cache-dir "$at/cache-b" "$at/same" "$at/b"
            else
                up "$at/a" "$driver" file "$at/store" -f "$at/a"
                up "$at/b" "$driver" file "$to" -f "$at/b"
            fi
            twice "$name" "$at/store" "$at/a" "$at/b" "$two" || bad+=("$name")
            down
        done
    done
    # One bucket (no empty folders) under two names: nothing in the mount table
    # tells either. The server is rclone's own, on this machine only.
    if [ -x "$(command -v rclone)" ]; then
        at=$dir/twice/bucket
        mkdir -p "$at/served/bucket"
        given_mounts DUET_TEST_STORE="$at/served/bucket" || { cat "$dir/log"; return 1; }
        rm -r "$at/served/bucket/d/s" "$at/served/bucket/d/empty"
        for name in one two; do
            printf '[%s]\ntype = s3\nprovider = Rclone\nendpoint = http://127.0.0.1:18099\n' "$name"
            printf 'access_key_id = none\nsecret_access_key = none\n'
        done >"$at/conf"
        rclone --config /dev/null --quiet serve s3 --addr 127.0.0.1:18099 "$at/served" 2>/dev/null &
        drivers+=($!) # Ended by `down`, too.
        sleep 1
        for name in one two; do
            up "$at/$name" rclone --config "$at/conf" --quiet --cache-dir "$at/cache-$name" \
                mount "$name:bucket" "$at/$name" --vfs-cache-mode writes
        done
        twice "one bucket by rclone under two names" "$at/served/bucket" "$at/one" "$at/two" ||
            bad+=(bucket)
        down
    fi
    # A folder that is itself mounted where the job writes.
    at=$dir/twice/below
    mkdir -p "$at/store" "$at/to"
    given_mounts DUET_TEST_STORE="$at/store" || { cat "$dir/log"; return 1; }
    up "$at/a" "$dir/driver" file "$at/store" -f "$at/a"
    up "$at/to/d" "$dir/driver" file "$at/store/d" -f "$at/to/d"
    DUET_TEST_ITEMS=d twice "a folder mounted in the destination" "$at/store" "$at/a" "$at/to" ||
        bad+=(below)
    down
    export at=$dir/twice/over dir
    mkdir -p "$at"/{lower,upper,work,merged}
    given_mounts DUET_TEST_STORE="$at/upper" || { cat "$dir/log"; return 1; }
    export -f twice given_mounts
    unshare -Urm bash -euc 'o=lowerdir=$at/lower,upperdir=$at/upper,workdir=$at/work,userxattr
        mount -t overlay overlay -o "$o" "$at/merged"
        twice "overlayfs, upper layer to merged" "$at/upper" "$at/upper" "$at/merged"
        twice "overlayfs, merged to upper layer" "$at/upper" "$at/merged" "$at/upper"
    ' || bad+=(overlayfs)
}

for mode in "$@"; do
    [ "$mode" != twice ] || { second_mounts; continue; }
    # The cases that Duet refuses there, losing nothing (known_issues.md).
    case $mode in
        one) expected='failed cases: ["overwrite", "conflicts", "rename"]' ;;
        later) expected='failed cases: ["move"]' ;;
        *) expected='test result: ok. 1 passed' ;;
    esac
    mkdir -p "$dir/$mode/folder"
    up "$dir/$mode/drive" "$dir/driver" "$mode" "$dir/$mode/folder" -f "$dir/$mode/drive"
    DUET_TEST_DRIVE="$dir/$mode/drive" cargo test -p duet-ops --test data_safety -- --ignored \
        --exact no_rename_flags::every_job_works_on_the_given_drive >"$dir/log" 2>&1 || true
    down
    if grep -qF "$expected" "$dir/log"; then echo "$mode: as expected"; else
        cat "$dir/log"; bad+=("$mode")
    fi
done
[ ${#bad[@]} -eq 0 ] || { echo "not as expected: ${bad[*]}" >&2; exit 1; }
