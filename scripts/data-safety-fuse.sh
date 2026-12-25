#!/usr/bin/env bash
# Runs the data-safety cases for drives without rename flags on a small libfuse
# driver, once for each way of numbering files. Not part of the ordinary tests:
# it needs a C compiler, libfuse 3 with headers and fusermount3, but no root.
#
# Then moves a folder onto itself through a second mount of it: two of that
# driver, rclone (if it is installed; with a configuration of its own, of
# folders made here), and overlayfs in a user namespace. For rclone also that no
# mark gets into the remote.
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

# Mounts an rclone remote, with a configuration of its own, and has every call
# that reaches the mount written down.
rclone_up() { # <folder of the case> <name of the mount> <remote> [option...]
    local at=$1 name=$2 remote=$3
    shift 3
    up "$at/$name" rclone --config "$at/conf" --cache-dir "$at/cache-$name" -vv \
        --log-file "$at/log-$name" mount "$remote" "$at/$name" --vfs-cache-mode full \
        --dir-cache-time 72h "$@"
}
# No mark was made, or looked for, through any of the case's rclone mounts.
nothing_in_the_cloud() { # <name> <folder of the case>
    local log
    for log in "$2"/log-*; do
        grep -q 'Lookup: name="d"' "$log" || { echo "$1: calls are not in $log"; return 1; }
        if grep -m3 duet-one-folder "$log"; then echo "$1: a mark in the cloud"; return 1; fi
    done
    echo "$1: no mark in the cloud"
}

filled() { # <folder of the case>: the files, without the links rclone has not
    mkdir -p "$1/store" "$1/other"
    given_mounts DUET_TEST_STORE="$1/store" || { cat "$dir/log"; return 1; }
    rm "$1/store/d/s" "$1/store/d/l2"
    printf '[cloud]\ntype = local\n' >"$1/conf"
}

rclone_mounts() {
    local at n=0 name a b two from to
    [ -x "$(command -v rclone)" ] || { echo "rclone: not installed"; return 0; }
    # name | first remote | second remote or "-" for the local folder | two?
    # (S: the folder, O: another one.)
    while IFS='|' read -r name a b two; do
        at=$dir/rclone/$((n += 1))
        filled "$at"
        name="rclone, $name"
        a=${a//S/$at/store} b=${b//S/$at/store} a=${a//O/$at/other} b=${b//O/$at/other}
        local size=()
        # Says how big it is, as a real account does.
        [ "$two" != alike ] || size=(--vfs-disk-space-total-size 15G)
        from=$at/one to=$at/two
        if [ "$a" = - ]; then from=$at/store; else rclone_up "$at" one "$a" "${size[@]}"; fi
        if [ "$b" = - ]; then to=$at/store; else rclone_up "$at" two "$b" "${size[@]}"; fi
        # As a panel can have it.
        ln -s "$from" "$at/link"
        twice "$name" "$at/store" "$at/link" "$to" "$two" || bad+=("$name")
        nothing_in_the_cloud "$name" "$at" || bad+=("$name (marks)")
        down
    done <<-END
	one name|cloud:S|cloud:S|
	one name with options|cloud,links=false:S|cloud,links=false:S|
	no name|:local:S|:local:S|
	two names|cloud:S|:local:S|
	name and name with options|cloud:S|cloud,links=false:S|
	name and path|cloud:S|S|
	local folder to itself|-|cloud:S|
	itself to local folder|cloud:S|-|
	two folders|cloud:S|cloud:O|empty
	local folder to another|-|cloud:O|empty
	local folder to a cloud with the same files|-|cloud:O|alike
	END

    # One bucket (no empty folders) under two names. The server is rclone's
    # own, on this machine only.
    at=$dir/rclone/bucket
    filled "$at"
    rm -r "$at/store/d/empty"
    for name in one two; do
        printf '[%s]\ntype = s3\nprovider = Rclone\nendpoint = http://127.0.0.1:18099\n' "$name"
        printf 'access_key_id = none\nsecret_access_key = none\n'
    done >"$at/conf"
    rclone --config /dev/null --quiet serve s3 --addr 127.0.0.1:18099 "$at" 2>/dev/null &
    drivers+=($!) # Ended by `down`, too.
    sleep 1
    for name in one two; do rclone_up "$at" $name $name:store; done
    name="rclone, one bucket under two names"
    twice "$name" "$at/store" "$at/one" "$at/two" || bad+=("$name")
    nothing_in_the_cloud "$name" "$at" || bad+=("$name (marks)")
    down
}

second_mounts() {
    local at to two name
    for two in "" empty; do
        at=$dir/twice/${two:-one}
        mkdir -p "$at/store" "$at/other"
        given_mounts DUET_TEST_STORE="$at/store" || { cat "$dir/log"; return 1; }
        to=$at/other
        [ -n "$two" ] || to=$at/store
        name="two mounts by the driver, ${two:-one folder}"
        up "$at/a" "$dir/driver" file "$at/store" -f "$at/a"
        up "$at/b" "$dir/driver" file "$to" -f "$at/b"
        twice "$name" "$at/store" "$at/a" "$at/b" "$two" || bad+=("$name")
        down
    done
    rclone_mounts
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
