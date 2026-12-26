#!/usr/bin/env bash
# The path guard (design.md section 9.1, T-6.1.1): a `VPath` becomes an OS
# path only through `duet_vfs::local::local_path`, which refuses a path that
# is not in the `file:` mount.
#
# The inner path of `zip:file:///a.zip!/etc/hosts` is `/etc/hosts`. Code that
# hands `p.inner().as_str()` to a system call acts on that real file; code
# that goes through `local_path` gets an error.
#
# So, outside test code (`#[cfg(test)]` items, `src/**/tests/`) and comments,
# this forbids:
#   1. `.inner()` and `VPath::inner` (called or passed as a function), unless
#      `.file_name()` follows: one name, never a path. What is done with it
#      does not matter: every use is looked at once and named below;
#   2. taking the text of a `VPath` apart by hand: `strip_prefix("file:...`,
#      `split_once('!')` and the like.
# A use that is no conversion (it is compared, or shown) is listed in ALLOWED
# with the function it is in; one more use in that function needs the number
# raised, that is, a look. Fewer uses than listed is only a note: removing
# one must not fail the build, but the number should follow.
#
# Textual, so it can be fooled (a helper returning the text is only caught
# where it is written). The refusal inside `LocalFs` is the real guard; this
# is for the code that does not go through `LocalFs`.
#
# Usage: ./scripts/check-local-path.sh              check the workspace
#        ./scripts/check-local-path.sh --self-test  check this script
#        ./scripts/check-local-path.sh --list       print every use
# Exits non-zero with a clear message on a violation. Needs perl.

set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

# file | function | number of uses in it | why they are not conversions
ALLOWED='
crates/duet-archive/src/fs.rs | lookup | 1 | looked up in the archive index
crates/duet-archive/src/fs.rs | caps_for | 1 | looked up in the archive index
crates/duet-archive/src/fs.rs | content_traits | 1 | looked up in the archive index
crates/duet-archive/src/fs.rs | read_locality | 1 | looked up in the archive index
crates/duet-ops/src/anchor.rs | new | 1 | map key; anchor_of compares the mount too
crates/duet-ops/src/anchor.rs | anchor_of | 1 | map key, looked up together with the mount
crates/duet-ops/src/anchor.rs | verify | 1 | shown
crates/duet-ops/src/anchor.rs | halt | 1 | shown
crates/duet-ops/src/durability.rs | settle | 1 | shown in the message
crates/duet-ops/src/executor.rs | own_key | 1 | hashed together with the mount
crates/duet-ops/src/executor/one_folder.rs | relative | 2 | names below a folder, joined to another VPath; is_within compares the mounts
crates/duet-ops/src/executor/one_folder.rs | moved_folders_around | 1 | names, joined to another VPath and compared
crates/duet-ops/src/plan.rs | is_within | 2 | compared; the mounts are compared too
crates/duet-ops/src/recovery.rs | roots_are_there | 1 | shown in the message
crates/duet-ops/src/recovery.rs | why_untouchable | 1 | compared: the deepest root above a path (is_within compares the mounts)
crates/duet-platform/src/clipboard.rs | path_from_file_uri | 1 | a file: URI another program put on the clipboard, no VPath
crates/duet-search/src/archives.rs | archive | 1 | only its length
crates/duet-search/src/walk.rs | bytes | 1 | only its length
crates/duet-search/src/walk.rs | shown | 2 | shown; actions go by SearchHit::place
crates/duet-ui/src/copy_move_dialog.rs | describe_planner_error | 1 | shown
crates/duet-ui/src/delete_dialog.rs | write_protected_question | 1 | shown: the last component
crates/duet-ui/src/job_report_dialog.rs | error_path | 1 | shown
crates/duet-ui/src/job_report_dialog.rs | skip_path | 1 | shown
crates/duet-ui/src/link_dialog.rs | render | 2 | shown
crates/duet-ui/src/location.rs | virtual_text | 3 | shown, or text for the path bar
crates/duet-ui/src/own_removals.rs | below | 1 | compared with names in a local panel; the mount is checked first
crates/duet-ui/src/plain_errors.rs | plain | 1 | shown in the message
crates/duet-ui/src/recovery_dialog.rs | path_str | 1 | shown
crates/duet-vfs/src/local/beneath.rs | new | 1 | of local roots only (filtered on the mount)
crates/duet-vfs/src/local/beneath.rs | resolve | 2 | after check_local, compared
crates/duet-vfs/src/local/pathutil.rs | local_path | 1 | local_path itself, after the check
crates/duet-vfs/src/memfs.rs | key | 2 | key of the in-memory test backend
crates/duet-vfs/src/mount/canon.rs | canonical_mount | 2 | ".." resolution within a mount
crates/duet-vfs/src/mount/canon.rs | canonical_path | 3 | ".." resolution within a mount
'

# Files with `.inner()`s that are no `VPath`'s.
EXEMPT='
crates/duet-platform/src/mounts/udisks.rs | D-Bus values
'

# The source files under the given folders, NUL-terminated. Not those in a
# `tests` folder under `src`: they are the bodies of `#[cfg(test)] mod`s.
sources() {
    find "$@" -path '*/src/*' -name '*.rs' ! -path '*/src/*/tests/*' ! -path '*/src/tests/*' \
        -print0 2>/dev/null || true
}

# Prints "<file> | <function> | <line> | <text>" for every use in the given
# files.
scan() {
    perl -e '
        use strict; use warnings;
        for my $file (@ARGV) {
            open my $fh, "<", $file or die "$file: $!";
            local $/; my $s = <$fh>; close $fh;
            my $blank = sub { my $t = shift; $t =~ s/[^\n]//g; $t };
            # Comments, also at the end of a line; not those in a string.
            $s =~ s{
                    ( \br(\#*)".*?"\2 | "(?:[^"\\]|\\.)*"
                    | \x27(?:[^\x27\\\n]|\\[^\n]{1,9}?)\x27 )
                  | //[^\n]* | /\*.*?\*/
                }{ defined $1 ? $1 : $blank->($&) }gsex;
            my @lines = split /\n/, $s, -1;
            # Test items: `#[cfg(test)]`, or `all(...)` with a bare `test` in
            # it, to the end of the item: a line at the indentation of the
            # attribute (rustfmt puts it there) that closes a brace, or ends
            # in a semicolon before any brace.
            for (my $i = 0; $i < @lines; $i++) {
                next unless $lines[$i] =~ /^([ \t]*)\#\[cfg\((?:test|all\((?:[^()]*,)?\s*test\s*(?:,.*)?\))\)\]\s*$/;
                my $in = $1;
                my ($open, $end) = (0, $i + 1);
                for (; $end < $#lines; $end++) {
                    my $l = $lines[$end];
                    next if !$open && $l =~ /^\s*(?:\#\[.*)?$/;
                    if ($l =~ /^\Q$in\E\S/) {
                        last if $open && $l =~ /^\s*\}/;
                        last if $l =~ /;\s*$/ || $l =~ /\{.*\}\s*,?\s*$/;
                    }
                    $open = 1 if $l =~ /\{\s*$/;
                }
                $lines[$_] = "" for $i .. $end;
                $i = $end;
            }
            $s = join "\n", @lines;
            while ($s =~ /
                    \.\s*inner\s*\(\s*\)(?!\s*\.\s*file_name\s*\()
                  | \bVPath\s*>?\s*::\s*inner\b
                  | (?:strip_prefix|trim_start_matches)\s*\(\s*"file:
                  | \br?split(?:_once|n|_terminator|_inclusive)?\s*\(\s*(?:\d+\s*,\s*)?["\x27]!
                /gx) {
                my $n = substr($s, 0, $-[0]) =~ tr/\n//;
                my $text = $lines[$n]; $text =~ s/^\s+|\s+$//g;
                my $fn = "-";
                for (my $i = $n; $i >= 0; $i--) {
                    if ($lines[$i] =~ /^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const\s+|async\s+|unsafe\s+|extern\s+"[^"]*"\s+)*fn\s+(\w+)/) {
                        $fn = $1; last;
                    }
                }
                printf "%s | %s | %d | %s\n", $file, $fn, $n + 1, $text;
            }
        }' "$@"
}

# Compares the uses on stdin with the allowlist in $1: fails on more uses in
# a function than it allows, and notes fewer.
compare() {
    perl -e '
        use strict; use warnings;
        my (%allowed, %found, $bad);
        for (split /\n/, shift) {
            next unless /\S/;
            my ($file, $fn, $n, $why) = split /\s*\|\s*/, $_, 4;
            die "ALLOWED: not \"file | function | number | reason\": $_\n"
                unless defined $why && $why =~ /\S/ && $n =~ /^[1-9]\d*$/;
            die "ALLOWED: twice: $file | $fn\n" if $allowed{"$file | $fn"};
            $allowed{"$file | $fn"} = $n;
        }
        while (<STDIN>) {
            next unless /\S/;
            my ($file, $fn, $line, $text) = split / \| /, $_, 4;
            push @{ $found{"$file | $fn"} }, "    $line: $text";
        }
        for (sort keys %found) {
            my ($have, $may) = (scalar @{ $found{$_} }, $allowed{$_} // 0);
            next if $have <= $may;
            print "VIOLATION: $_: $have use(s), $may allowed:\n", @{ $found{$_} };
            $bad = 1;
        }
        for (sort keys %allowed) {
            my $have = @{ $found{$_} // [] };
            print "NOTE: $_: $allowed{$_} allowed, only $have there; lower the number.\n"
                if $have < $allowed{$_};
        }
        exit($bad ? 1 : 0);
    ' "$1"
}

self_test() {
    local dir
    dir=$(mktemp -d)
    # Expanded now: `dir` is gone when the trap runs.
    # shellcheck disable=SC2064
    trap "rm -rf '$dir'" EXIT
    # Every line with BAD must be found, and no other.
    cat >"$dir/bad.rs" <<'RS'
fn a(p: &VPath) { std::fs::remove_file(p.inner().as_str()); } // BAD
fn b(p: &VPath) -> PathBuf {
    PathBuf::from(
        p.inner() // BAD
            .as_str(),
    )
}
fn c(p: &VPath) { let i = p.inner(); std::fs::read(i.as_str()); } // BAD
fn d(p: &VPath) { Path::new(&format!("{}", p.inner())); } // BAD
fn e(p: &VPath) { let s = p.to_string(); s.strip_prefix("file://"); } // BAD
#[cfg(test)]
mod tests {
    fn t(p: &VPath) { p.inner().as_str(); }
}
fn f(p: &VPath) { p.inner().to_string(); } // BAD
fn g(p: &VPath) { p.inner().parent(); } // BAD
fn h(p: &VPath) { p.inner().join("x"); } // BAD
fn i(p: &VPath) { LocalFs.stat(&VPath::local(p.inner().to_owned()), true); } // BAD
fn j(p: &VPath) -> &UnixPathBuf { p.inner() } // BAD
fn k(p: &VPath) -> &UnixPathBuf {
    p.inner() // BAD
}
fn l(p: &VPath) {
    match p.inner() { // BAD
        i => std::fs::read(i.as_str()),
    }
}
fn m(p: &VPath) { VPath::inner(p).as_str(); } // BAD
fn n(p: &VPath) { duet_types::VPath::inner(&p); } // BAD
fn o(ps: &[VPath]) { ps.iter().map(VPath::inner).for_each(open); } // BAD
fn q(p: &VPath) { <VPath>::inner(p); } // BAD
fn r(p: &VPath) { p.to_string().split_once('!').unwrap().1; } // BAD
fn s(p: &VPath) { p.to_string().rsplit_once("!/"); } // BAD
fn t(p: &VPath) { p.to_string().split('!').next_back(); } // BAD
fn u(p: &VPath) { p.to_string().rsplitn(2, '!').next(); } // BAD
fn w(p: &VPath) { f(r#"a " // "#, '"', "\" // x", p.inner()); } // BAD
fn x(p: &VPath) { f("https://x", 'a', p.inner()) } // BAD // twice
#[cfg(test)]
fn one_line_test(p: &VPath) { p.inner(); }
fn y(p: &VPath) { p.inner(); } // BAD
#[cfg(test)]
use std::path::Path;
fn z(p: &VPath) { p.inner(); } // BAD
#[cfg(any(test, feature = "x"))]
fn aa(p: &VPath) { p.inner(); } // BAD
#[cfg(not(test))]
fn ab(p: &VPath) { p.inner(); } // BAD
#[cfg(all(feature = "x", not(test)))]
fn ac(p: &VPath) { p.inner(); } // BAD
#[cfg(all(test, feature = "x"))]
mod more {
    fn t(p: &VPath) { p.inner(); }
}
fn v(p: &VPath) {
    let x = p
        .inner() // BAD
        .components();
}
RS
    cat >"$dir/good.rs" <<'RS'
/// `p.inner().as_str()` in a comment.
fn a(p: &VPath) { local_path(p); p.inner().file_name(); m.into_inner(); }
fn b(p: &VPath) {
    p.inner()
        .file_name();
    s.split_once('=');
    self.inner.open(p);
    f(p); // not p.inner()
    /* nor p.inner()
       p.inner() */
}
#[cfg(test)]
fn signature_over_lines(
    p: &VPath,
    q: &VPath,
) -> bool
where
    A: B,
{
    p.inner() == q.inner()
}
impl X {
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) async fn indented(
        &self,
        p: &VPath,
    ) {
        if p.inner() {
        }
        p.inner();
    }
}
#[cfg(all(test, target_os = "linux"))]
mod linux {
    fn t(p: &VPath) { p.inner(); }
}
#[cfg(all(unix, test))]
fn t(p: &VPath) {
    p.inner();
}
#[cfg(test)]
const T: &[fn(&VPath)] = &[
    VPath::inner,
];
#[cfg(test)]
pub fn only_in_tests(p: &VPath) {
    p.inner().as_str();
}
RS
    local got want
    got=$(scan "$dir/bad.rs" | awk -F' [|] ' '{ print $3 }' | tr '\n' ' ')
    want=$(grep -n '// BAD' "$dir/bad.rs" | cut -d: -f1 | tr '\n' ' ')
    if [[ "$got" != "$want" ]]; then
        echo "SELF-TEST FAILED: found lines '$got' in bad.rs, expected '$want'."
        exit 1
    fi
    got=$(scan "$dir/good.rs")
    if [[ -n "$got" ]]; then
        echo "SELF-TEST FAILED: good.rs flagged: $got"
        exit 1
    fi

    # Which files are looked at.
    local tree="$dir/crates/x"
    mkdir -p "$tree/src/a/tests/deep" "$tree/src/tests" "$tree/src/contests" "$tree/tests"
    touch "$tree/src/"{lib,tests}.rs "$tree/src/a/tests/"{t,deep/u}.rs "$tree/src/tests/v.rs" \
        "$tree/src/contests/w.rs" "$tree/tests/x.rs"
    got=$(sources "$tree" | tr '\0' '\n' | sed "s|^$tree/||" | LC_ALL=C sort | tr '\n' ' ')
    want='src/contests/w.rs src/lib.rs src/tests.rs '
    if [[ "$got" != "$want" ]]; then
        echo "SELF-TEST FAILED: looks at '$got', expected '$want'."
        exit 1
    fi

    # The allowlist: so many uses in a function pass, whatever their text
    # and place; more, or one in another function, do not. Fewer do, with a
    # note.
    local allow="$dir/x.rs | a | 2 | shown"
    check() {
        printf '%s\n' "$2" >"$dir/x.rs"
        local out status=0
        out=$(scan "$dir/x.rs" | compare "$allow") || status=$?
        if [[ "$status" != "$1" || "$out" != *"$3"* ]]; then
            echo "SELF-TEST FAILED: status $status, expected $1 and '$3', for:"
            printf '%s\n%s\n' "$2" "$out"
            exit 1
        fi
    }
    check 0 $'fn a() {\n    p.inner().as_str();\n    q.inner();\n}' ''
    check 0 $'fn b() {}\npub(crate) async fn a(\n    p: &VPath,\n    q: &VPath,\n) -> bool {\n    q.inner() == p\n        .inner()\n}' ''
    check 1 $'fn a() {\n    p.inner();\n    p.inner();\n    p.inner();\n}' '3 use(s), 2 allowed'
    check 1 $'fn a() {\n    p.inner() == p.inner();\n}\nfn b() {\n    p.inner();\n}' 'x.rs | b: 1 use(s), 0 allowed'
    check 0 $'fn a() {\n    p.inner();\n}' 'NOTE: '
    check 0 'fn a() {}' 'only 0 there'
    for allow in 'x.rs | a | 1' 'x.rs | a | many | shown' $'x | a | 1 | b\nx | a | 1 | c'; do
        if compare "$allow" </dev/null >/dev/null 2>&1; then
            echo "SELF-TEST FAILED: accepted as an allowlist: $allow"
            exit 1
        fi
    done
    echo "OK: self-test passed."
}

if [[ "${1:-}" == "--self-test" ]]; then
    self_test
    exit 0
fi

mapfile -d '' files < <(sources crates helpers plugins-sdk |
    grep -zvxF "$(awk -F' [|] ' 'NF { print $1 }' <<<"$EXEMPT")" | sort -z)
found=$(scan "${files[@]}")

if [[ "${1:-}" == "--list" ]]; then
    echo "$found"
    exit 0
fi

if ! compare "$ALLOWED" <<<"$found"; then
    echo ""
    echo "Use duet_vfs::local::local_path(&vpath)? to get an OS path: it refuses a path inside"
    echo "an archive or on a remote, whose inner path may name an unrelated local file. If the"
    echo "text is only compared or shown, raise the number for its function in ALLOWED in"
    echo "scripts/check-local-path.sh, or add the function there."
    exit 1
fi

echo "OK: VPaths become OS paths only through duet_vfs::local::local_path."
