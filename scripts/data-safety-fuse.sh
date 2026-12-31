#!/usr/bin/env bash
# Runs the data-safety cases for drives without rename flags on a small libfuse
# driver, once for each way of numbering files. Not part of the ordinary tests:
# it needs a C compiler, libfuse 3 with headers and fusermount3, but no root.
#
# Then moves a folder onto itself through a second mount of it: two of that
# driver, rclone (if it is installed; with a configuration of its own, of
# folders made here), and overlayfs. For rclone also that no
# mark gets into the remote.
#
# Everything is mounted in a mount namespace of its own: a driver that hangs
# would else hang every program of this machine that looks at the mounts. The
# drivers are in a process namespace too, which ends them with this script,
# however that ends, and the network is one of its own, without a way out.
# Nothing here waits for a mount without a time limit.
#
# Usage: ./scripts/data-safety-fuse.sh [mode...]    (all of them by default;
#        see crates/duet-ops/tests/fuse/odd_numbers.c; "twice" for the second
#        mounts; "dead": the driver is killed; "late": it reports a
#        failed write only when the file is closed)
set -euo pipefail
if [ "${DUET_FUSE_NAMESPACE-}" != "$$" ]; then
    cd "$(dirname "${BASH_SOURCE[0]}")/.."
    # (The script is process 1 there. A copy: it may be edited meanwhile.)
    script=$(<"$PWD/scripts/data-safety-fuse.sh")
    DUET_FUSE_NAMESPACE=1 exec unshare --user --map-root-user --mount --propagation private \
        --net --pid --fork --kill-child --mount-proc bash -c "$script" "$0" "$@"
fi
ip link set lo up # The servers below, on ports nobody else has.
export CARGO_NET_OFFLINE=true
[ $# -gt 0 ] || set -- file name zero some one changing later twice dead late late-close late-range \
    late-fsync late-once

dir=$(mktemp -d)
drivers=()
mounts=()
is_running() { [ -d "/proc/$1" ] && [ "$(ps -o stat= -p "$1")" != Z ]; }
down() { # Ending a driver, which was started here, unmounts.
    local driver at tries
    for driver in "${drivers[@]}"; do kill "$driver" 2>/dev/null || true; done
    for driver in "${drivers[@]}"; do
        for ((tries = 0; tries < 100; tries++)); do
            is_running "$driver" || break
            sleep 0.1
        done
        if is_running "$driver"; then kill -9 "$driver" || true; fi
        wait "$driver" || true
    done
    # (What a killed one leaves. This does not ask the driver.)
    for at in "${mounts[@]}"; do umount -l "$at" 2>/dev/null || true; done
    drivers=() mounts=()
}
up() { # <mountpoint> <command...>
    local at=$1 tries
    shift
    mkdir -p "$at"
    mounts+=("$at")
    "$@" &
    drivers+=($!)
    for ((tries = 0; tries < 200; tries++)); do
        if timeout -k 1 5 mountpoint -q "$at"; then return 0; fi
        is_running "${drivers[-1]}" || break
        sleep 0.05
    done
    echo "not mounted: $at" >&2
    return 1
}
serves() { # <port>: waits until the driver started last answers there.
    local tries
    for ((tries = 0; tries < 200; tries++)); do
        if timeout 5 bash -c ": </dev/tcp/127.0.0.1/$1" 2>/dev/null; then return 0; fi
        is_running "${drivers[-1]}" || break
        sleep 0.05
    done
    echo "nothing answers on port $1" >&2
    return 1
}
trap 'down; rm -rf --one-file-system "$dir"' EXIT
trap 'exit 1' INT TERM HUP

read -ra fuse < <(pkg-config --cflags --libs fuse3)
cc -O1 -Wall -Wextra -o "$dir/driver" crates/duet-ops/tests/fuse/odd_numbers.c "${fuse[@]}"
cargo test -p duet-ops --test data_safety --no-run
bad=()

limited() { # <variable=value...> <command...>: ends with what it started.
    timeout -k 5 300 env "$@"
}
given_mounts() { # <variable=value...>
    limited "$@" cargo test -p duet-ops --test data_safety -- --ignored \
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

# The store as an S3 server's only bucket. Not the folder of the case: the server
# would look at the mount points in it too, and wait for a mount that waits for
# the server.
serve_store() { # <folder of the case> <port> [option...]
    local at=$1 port=$2
    shift 2
    mkdir -p "$at/served/store"
    mount --bind "$at/store" "$at/served/store"
    mounts+=("$at/served/store")
    rclone --config /dev/null --quiet serve s3 --addr "127.0.0.1:$port" "$@" "$at/served" \
        2>/dev/null &
    drivers+=($!) # Ended by `down`, too.
    serves "$port"
}

rclone_mounts() {
    local at n=0 name a b two option from to policy sides
    [ -x "$(command -v rclone)" ] || { echo "rclone: not installed"; return 0; }
    # name | first remote | second remote or "-" for the local folder | two?
    # | option of the first mount
    # (@store: the folder, @other: another one.)
    while IFS='|' read -r name a b two option; do
        at=$dir/rclone/$((n += 1))
        filled "$at"
        name="rclone, $name"
        # (Quoted: a "&" in a replacement stands for what was found.)
        a=${a/@/"$at/"} b=${b/@/"$at/"}
        local size=()
        # Says how big it is, as a real account does.
        [ "$two" != alike ] || size=(--vfs-disk-space-total-size 15G)
        from=$at/one to=$at/two
        if [ "$a" = - ]; then from=$at/store; else
            rclone_up "$at" one "$a" "${size[@]}" ${option:+"$option"}
        fi
        if [ "$b" = - ]; then to=$at/store; else rclone_up "$at" two "$b" "${size[@]}"; fi
        # As a panel can have it.
        ln -s "$from" "$at/link"
        twice "$name" "$at/store" "$at/link" "$to" "$two" || bad+=("$name")
        nothing_in_the_cloud "$name" "$at" || bad+=("$name (marks)")
        down
    done <<-END
	one name|cloud:@store|cloud:@store|
	one name with options|cloud,links=false:@store|cloud,links=false:@store|
	no name|:local:@store|:local:@store|
	two names|cloud:@store|:local:@store|
	two names, one without times|cloud:@store|:local:@store||--no-modtime
	without times, to the local folder|cloud:@store|-||--no-modtime
	two folders, one without times|cloud:@store|:local:@other|empty|--no-modtime
	name and name with options|cloud:@store|cloud,links=false:@store|
	name and path|cloud:@store|@store|
	local folder to itself|-|cloud:@store|
	itself to local folder|cloud:@store|-|
	two folders|cloud:@store|cloud:@other|empty
	local folder to another|-|cloud:@other|empty
	local folder to a cloud with the same files|-|cloud:@other|alike
	END

    # Files that show their folder's time, which every write of the job
    # changes; more of them than are compared before it, and it asks.
    at=$dir/rclone/many
    DUET_TEST_MANY=70 filled "$at"
    rm -r "$at/store/d/empty" # (Would stop the job.)
    rclone_up "$at" one "cloud:$at/store"
    rclone_up "$at" two ":local:$at/store" --no-modtime --vfs-write-back 0
    for sides in "one two" "store two" "two one"; do
        read -r from to <<<"$sides"
        name="rclone, 70 files without times, $from to $to, asks"
        DUET_TEST_POLICY=ask twice "$name" "$at/store" "$at/$from" "$at/$to" || bad+=("$name")
    done
    nothing_in_the_cloud "rclone, 70 files without times" "$at" || bad+=("many (marks)")
    down

    # Two accounts with files of the same names and sizes, but other content
    # and times.
    at=$dir/rclone/times
    DUET_TEST_MANY=20 filled "$at"
    cp -a "$at/store/d" "$at/other"
    find "$at/other/d" -type f -exec sh -c '
        printf X | dd of="$1" conv=notrunc status=none; touch -r "$2/${1##*/other/}" -d "-90 days" "$1"
    ' - {} "$at/store" \;
    rclone_up "$at" one "cloud:$at/store"
    rclone_up "$at" two "cloud:$at/other"
    name="rclone, two folders whose files differ by content and times"
    twice "$name" "$at/store" "$at/one" "$at/two" two || bad+=("$name")
    down

    # One bucket (no empty folders) under two names. The server is rclone's
    # own, on this machine only.
    at=$dir/rclone/bucket
    filled "$at"
    rm -r "$at/store/d/empty"
    for name in one two; do
        printf '[%s]\ntype = s3\nprovider = Rclone\nendpoint = http://127.0.0.1:18099\n' "$name"
        printf 'access_key_id = none\nsecret_access_key = none\n'
    done >"$at/conf"
    serve_store "$at" 18099
    for name in one two; do rclone_up "$at" $name $name:store; done
    name="rclone, one bucket under two names"
    twice "$name" "$at/store" "$at/one" "$at/two" || bad+=("$name")
    nothing_in_the_cloud "$name" "$at" || bad+=("$name (marks)")
    down

    # A server that gives times in whole seconds (rclone's own again), and the
    # folder it shows.
    at=$dir/rclone/seconds
    filled "$at"
    printf '[web]\ntype = webdav\nurl = http://127.0.0.1:18098\nvendor = other\n' >>"$at/conf"
    rclone --config /dev/null --quiet serve webdav --addr 127.0.0.1:18098 --dir-cache-time 0 \
        "$at/store" 2>/dev/null &
    drivers+=($!)
    serves 18098
    rclone_up "$at" one web:
    for policy in overwrite older; do
        for sides in "one store" "store one"; do
            read -r from to <<<"$sides"
            name="rclone, times in whole seconds, $from to $to, $policy"
            DUET_TEST_POLICY=$policy twice "$name" "$at/store" "$at/$from" "$at/$to" ||
                bad+=("$name")
        done
    done
    nothing_in_the_cloud "rclone, times in whole seconds" "$at" || bad+=("seconds (marks)")
    down

    # One bucket, seen with the times that rclone gave the files and with the
    # server's own, which are those of the uploads.
    if ! [ -x "$(command -v python3)" ]; then echo "python3: not installed"; return 0; fi
    at=$dir/rclone/server_times
    DUET_TEST_MANY=20 filled "$at"
    rm -r "$at/store/d/empty"
    for name in one two; do
        printf '[%s]\ntype = s3\nprovider = Rclone\nendpoint = http://127.0.0.1:18096\n' "$name"
        printf 'access_key_id = none\nsecret_access_key = none\n'
    done >"$at/conf"
    serve_store "$at" 18097 --dir-cache-time 0
    python3 -I crates/duet-ops/tests/fuse/s3_two_times.py 18096 18097 &
    drivers+=($!)
    serves 18096
    rclone_up "$at" one one:store
    rclone_up "$at" two two:store --use-server-modtime
    [ "$(timeout 60 stat -c %Y "$at/one/d/g")" = \
        "$(($(timeout 60 stat -c %Y "$at/two/d/g") + 3 * 86400))" ] ||
        { echo "not the two times"; bad+=("two times (setup)"); }
    for sides in "one two" "two one"; do
        read -r from to <<<"$sides"
        for policy in overwrite older ask; do
            name="rclone, two times for each file, $from to $to, $policy"
            DUET_TEST_POLICY=$policy twice "$name" "$at/store" "$at/$from" "$at/$to" ||
                bad+=("$name")
        done
    done
    nothing_in_the_cloud "rclone, two times for each file" "$at" || bad+=("two times (marks)")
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
    export -f twice given_mounts limited
    unshare --mount bash -euc 'o=lowerdir=$at/lower,upperdir=$at/upper,workdir=$at/work,userxattr
        mount -t overlay overlay -o "$o" "$at/merged"
        twice "overlayfs, upper layer to merged" "$at/upper" "$at/upper" "$at/merged"
        twice "overlayfs, merged to upper layer" "$at/upper" "$at/merged" "$at/upper"
    ' || bad+=(overlayfs)
}

for mode in "$@"; do
    if [ "$mode" = dead ]; then
        if limited DUET_TEST_FUSE_DRIVER="$dir/driver" cargo test -p duet-ops --test data_safety -- \
            --ignored --nocapture --exact drives::a_dead_fuse_drive_puts_no_other_in_question \
            >"$dir/log" 2>&1 && grep -qF 'the dead driver was tried twice' "$dir/log"; then
            echo "$mode: as expected"
        else
            cat "$dir/log"; bad+=("$mode")
        fi
        continue
    fi
    [ "$mode" != twice ] || { second_mounts; continue; }
    if [[ $mode == late || $mode == late-* ]]; then
        mkdir -p "$dir/$mode/folder"
        up "$dir/$mode/drive" "$dir/driver" "$mode" "$dir/$mode/folder" -f "$dir/$mode/drive"
        on_it=(DUET_TEST_DRIVE="$dir/$mode/drive" DUET_TEST_STORE="$dir/$mode/folder")
        if limited "${on_it[@]}" cargo test -p duet-ops --test data_safety -- --ignored \
            --nocapture --exact late_errors::on_the_given_drive >"$dir/log" 2>&1 &&
            grep -qF 'every case was run on the given drive' "$dir/log" &&
            limited "${on_it[@]}" cargo test -p duet-config --lib -- --ignored --nocapture \
                --exact io::tests::a_file_the_drive_did_not_keep_replaces_nothing \
                >"$dir/log" 2>&1 &&
            grep -qF 'the settings were run on the given drive' "$dir/log" &&
            # (Asked by a close, where such a driver says that all is well.)
            { [ "$mode" = late-fsync ] || {
                limited "${on_it[@]}" cargo test -p duet-vfs --lib -- --ignored --nocapture \
                    --exact local::close::tests::a_drive_is_asked_about_a_file_that_stays_open \
                    >"$dir/log" 2>&1 &&
                grep -qF 'open files were asked about on the given drive' "$dir/log"; }; } &&
            { [ "$mode" != late-once ] || {
                limited "${on_it[@]}" cargo test -p duet-ops --test data_safety -- --ignored \
                    --nocapture --exact late_errors::a_program_started_meanwhile_is_told_instead \
                    >"$dir/log" 2>&1 && grep -qF 'the program was told' "$dir/log"; }; }; then
            echo "$mode: as expected"
        else
            cat "$dir/log"; bad+=("$mode")
        fi
        down
        continue
    fi
    # The cases that Duet refuses there, losing nothing (known_issues.md).
    case $mode in
        one) expected='failed cases: ["overwrite", "conflicts", "rename"]' ;;
        later) expected='failed cases: ["move"]' ;;
        *) expected='test result: ok. 1 passed' ;;
    esac
    mkdir -p "$dir/$mode/folder"
    up "$dir/$mode/drive" "$dir/driver" "$mode" "$dir/$mode/folder" -f "$dir/$mode/drive"
    limited DUET_TEST_DRIVE="$dir/$mode/drive" cargo test -p duet-ops --test data_safety -- --ignored \
        --exact no_rename_flags::every_job_works_on_the_given_drive >"$dir/log" 2>&1 || true
    down
    if grep -qF "$expected" "$dir/log"; then echo "$mode: as expected"; else
        cat "$dir/log"; bad+=("$mode")
    fi
done
[ ${#bad[@]} -eq 0 ] || { echo "not as expected: ${bad[*]}" >&2; exit 1; }
