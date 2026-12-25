#!/usr/bin/env bash
# Runs the data-safety cases for drives without rename flags on a small libfuse
# driver, once for each way of numbering files. Not part of the ordinary tests:
# it needs a C compiler, libfuse 3 with headers and fusermount3, but no root.
#
# Usage: ./scripts/data-safety-fuse.sh [mode...]    (all of them by default;
#        see crates/duet-ops/tests/fuse/odd_numbers.c; "dead": the driver
#        is killed, in a mount namespace of its own)
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
[ $# -gt 0 ] || set -- file name zero some one changing later dead

dir=$(mktemp -d)
driver=
down() { # Ending the driver, which was started here, unmounts.
    [ -z "$driver" ] || { kill "$driver" && wait "$driver" || true; }
    driver=
}
trap 'down; rm -rf --one-file-system "$dir"' EXIT

read -ra fuse < <(pkg-config --cflags --libs fuse3)
cc -O1 -Wall -Wextra -o "$dir/driver" crates/duet-ops/tests/fuse/odd_numbers.c "${fuse[@]}"
cargo test -p duet-ops --test data_safety --no-run
bad=()
for mode in "$@"; do
    if [ "$mode" = dead ]; then
        if DUET_TEST_FUSE_DRIVER="$dir/driver" timeout 300 \
            unshare --user --map-root-user --mount --net --propagation private \
            cargo test --offline -p duet-ops --test data_safety -- --ignored --nocapture \
            --exact drives::a_dead_fuse_drive_puts_no_other_in_question >"$dir/log" 2>&1 &&
            grep -qF 'test result: ok. 1 passed' "$dir/log"; then echo "$mode: as expected"; else
            cat "$dir/log"; bad+=("$mode")
        fi
        continue
    fi
    # The cases that Duet refuses there, losing nothing (known_issues.md).
    case $mode in
        one) expected='failed cases: ["overwrite", "conflicts", "rename"]' ;;
        later) expected='failed cases: ["move"]' ;;
        *) expected='test result: ok. 1 passed' ;;
    esac
    mkdir -p "$dir/$mode/folder" "$dir/$mode/drive"
    "$dir/driver" "$mode" "$dir/$mode/folder" -f "$dir/$mode/drive" &
    driver=$!
    until mountpoint -q "$dir/$mode/drive"; do kill -0 "$driver"; sleep 0.05; done
    DUET_TEST_DRIVE="$dir/$mode/drive" cargo test -p duet-ops --test data_safety -- --ignored \
        --exact no_rename_flags::every_job_works_on_the_given_drive >"$dir/log" 2>&1 || true
    down
    if grep -qF "$expected" "$dir/log"; then echo "$mode: as expected"; else
        cat "$dir/log"; bad+=("$mode")
    fi
done
[ ${#bad[@]} -eq 0 ] || { echo "not as expected: ${bad[*]}" >&2; exit 1; }
