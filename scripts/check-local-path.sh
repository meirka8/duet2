#!/usr/bin/env bash
# The path guard (design.md section 9.1, T-6.1.1): a `VPath` becomes an OS
# path only through `duet_vfs::local::local_path`, which refuses a path that
# is not in the `file:` mount.
#
# The inner path of `zip:file:///a.zip!/etc/hosts` is `/etc/hosts`. Code that
# hands `p.inner().as_str()` to a system call acts on that real file; code
# that goes through `local_path` gets an error.
#
# So, outside test code and comments, this forbids:
#   1. `.inner()` and `VPath::inner` (called or passed as a function), unless
#      `.file_name()` follows: one name, never a path. What is done with it
#      does not matter: every use is looked at once and named below;
#   2. taking the text of a `VPath` apart by hand: `strip_prefix("file:...`,
#      `split_once('!')` and the like.
# A use that is no conversion (it is compared, or shown) is listed in ALLOWED
# with the function it is in and its text. Changed code, or another use next
# to it, needs a new line there, that is, a look. A line that no longer
# matches anything is reported too, so the list stays true.
#
# Textual, so it can be fooled (a helper returning the text is only caught
# where it is written). The refusal inside `LocalFs` is the real guard; this
# is for the code that does not go through `LocalFs`.
#
# Usage: ./scripts/check-local-path.sh              check the workspace
#        ./scripts/check-local-path.sh --self-test  check this script
#        ./scripts/check-local-path.sh --list       print every use, as in ALLOWED
# Exits non-zero with a clear message on a violation. Needs perl.

set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

# file ## function ## the expression, on one line ## why it is not a conversion
ALLOWED=$(
    cat <<'USES'
crates/duet-archive/src/fs.rs ## lookup ## self.index.lookup(p.inner(), follow).map_err(|e| self.err(e.kind(), e.message(), p)) ## looked up in the archive index
crates/duet-archive/src/fs.rs ## caps_for ## match self.index.lookup(p.inner(), true).ok().and_then(|id| self.index.file(id)) ## looked up in the archive index
crates/duet-archive/src/fs.rs ## read_locality ## let id = self.index.lookup(p.inner(), true).ok()?; ## looked up in the archive index
crates/duet-ops/src/anchor.rs ## new ## by_path.entry(anchor.path.inner().as_str().to_string()).or_default().push(guarded.len()); ## map key; anchor_of compares the mount too
crates/duet-ops/src/anchor.rs ## anchor_of ## let mut prefix = path.inner().as_str(); ## map key, looked up together with the mount
crates/duet-ops/src/anchor.rs ## verify ## path.inner().as_str() ## shown
crates/duet-ops/src/anchor.rs ## halt ## let path = anchor.path.inner().as_str(); ## shown
crates/duet-ops/src/executor.rs ## own_key ## for c in path.inner().as_str().chars().flat_map(char::to_lowercase) { ## hashed together with the mount
crates/duet-ops/src/plan.rs ## is_within ## let mut p = path.inner().components(); ## compared; the mounts are compared too
crates/duet-ops/src/plan.rs ## is_within ## folder.inner().components().all(|c| p.next() == Some(c)) ## compared; the mounts are compared too
crates/duet-platform/src/clipboard.rs ## path_from_file_uri ## let rest = uri.strip_prefix("file://")?; ## a file: URI another program put on the clipboard, no VPath
crates/duet-platform/src/mounts/udisks.rs ## bytes_of ## Variant::Array(a) if a.len() <= MAX_PATH_BYTES + 1 => a.inner().iter().map(|e| match e { ## a D-Bus value, no VPath
crates/duet-platform/src/mounts/udisks.rs ## get_paths ## Some(Variant::Array(a)) => a.inner().iter().filter_map(|e| path_from_bytes(bytes_of(e)?)).take(MAX_MOUNT_POINTS).collect(), ## a D-Bus value, no VPath
crates/duet-platform/src/mounts/udisks.rs ## drive_from ## Some(Variant::Array(a)) if a.inner().iter().any( ## a D-Bus value, no VPath
crates/duet-ui/src/delete_dialog.rs ## write_protected_question ## p.inner().as_str().rsplit('/').next().unwrap_or_default().to_string() ## shown: the last component
crates/duet-ui/src/job_report_dialog.rs ## error_path ## Some(path) => path.inner().as_str().to_string(), ## shown
crates/duet-ui/src/job_report_dialog.rs ## skip_path ## entry.path.inner().as_str().to_string() ## shown
crates/duet-ui/src/link_dialog.rs ## render ## LinkKind::Symlink => format!("Target: {}", self.source.inner().as_str()), ## shown
crates/duet-ui/src/link_dialog.rs ## render ## LinkKind::Hardlink => format!("Same inode as: {}", self.source.inner().as_str()), ## shown
crates/duet-ui/src/recovery_dialog.rs ## path_str ## p.inner().as_str() ## shown
crates/duet-vfs/src/local/beneath.rs ## new ## path: r.path.inner().clone(), ## of local roots only (filtered on the mount)
crates/duet-vfs/src/local/beneath.rs ## resolve ## if self.0.iter().any(|r| r.path == *p.inner()) { ## after check_local, compared
crates/duet-vfs/src/local/beneath.rs ## resolve ## let comps: Vec<&str> = p.inner().components().collect(); ## after check_local, compared
crates/duet-vfs/src/local/pathutil.rs ## local_path ## Ok(PathBuf::from(p.inner().as_str())) ## local_path itself, after the check
crates/duet-vfs/src/memfs.rs ## key ## if p.inner().components().any(|c| c == "..") { ## key of the in-memory test backend
crates/duet-vfs/src/memfs.rs ## key ## Ok(p.inner().as_str().to_string()) ## key of the in-memory test backend
crates/duet-vfs/src/mount/canon.rs ## canonical_mount ## let inner = normalize(parent.inner()).ok_or_else(|| escapes(parent))?; ## ".." resolution within a mount
crates/duet-vfs/src/mount/canon.rs ## canonical_mount ## if &mount == parent.mount() && &inner == parent.inner() { ## ".." resolution within a mount
crates/duet-vfs/src/mount/canon.rs ## canonical_path ## normalize(p.inner()).ok_or_else(|| escapes(p))? ## ".." resolution within a mount
crates/duet-vfs/src/mount/canon.rs ## canonical_path ## p.inner().clone() ## ".." resolution within a mount
crates/duet-vfs/src/mount/canon.rs ## canonical_path ## if &mount == p.mount() && &inner == p.inner() { ## ".." resolution within a mount
USES
)

# Prints "<file> ## <function> ## <expression> ## <line>" for every use in
# the given files.
scan() {
    perl -e '
        use strict; use warnings;
        for my $file (@ARGV) {
            open my $fh, "<", $file or die "$file: $!";
            local $/; my $s = <$fh>; close $fh;
            my $blank = sub { my $t = shift; $t =~ s/[^\n]//g; $t };
            # Test items: from the attribute to the closing brace at the
            # same indentation (rustfmt puts it there).
            $s =~ s/^([ \t]*)#\[cfg\(test\)\]\n(?:\1[#\/][^\n]*\n)*\1[^\n]*\{\n.*?^\1\}/$blank->($&)/gmse;
            # Whole-line comments.
            $s =~ s/^[ \t]*\/\/[^\n]*//gm;
            my @lines = split /\n/, $s, -1;
            while ($s =~ /
                    \.\s*inner\s*\(\s*\)(?!\s*\.\s*file_name\s*\()
                  | \bVPath\s*>?\s*::\s*inner\b
                  | (?:strip_prefix|trim_start_matches)\s*\(\s*"file:
                  | \br?split(?:_once|n|_terminator|_inclusive)?\s*\(\s*(?:\d+\s*,\s*)?["\x27]!
                /gx) {
                my $n = substr($s, 0, $-[0]) =~ tr/\n//;
                # The whole method chain, as rustfmt breaks it: back to the
                # line that does not start with a dot, on over those that do.
                my ($from, $to) = ($n, $n);
                $n-- while $lines[$n] =~ /^\s*$/;
                $from = $n;
                $from-- while $from > 0 && $lines[$from] =~ /^\s*\./;
                $to++ while $to < $#lines && $lines[$to + 1] =~ /^\s*\./;
                my $text = join "", map { s/^\s+|\s+$//gr } @lines[$from .. $to];
                my $fn = "-";
                for (my $i = $from; $i >= 0; $i--) {
                    if ($lines[$i] =~ /^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const\s+|async\s+|unsafe\s+)*fn\s+(\w+)/) {
                        $fn = $1; last;
                    }
                }
                printf "%s ## %s ## %s ## %d\n", $file, $fn, $text, $n + 1;
            }
        }' "$@"
}

# Compares the uses on stdin with the allowlist in $1: prints what is not in
# it, and what in it is no use any more.
compare() {
    perl -e '
        use strict; use warnings;
        my (%allowed, $bad);
        for (split /\n/, shift) {
            next unless /\S/;
            my @f = split / ## /;
            die "ALLOWED: not \"file ## function ## expression ## reason\": $_\n"
                unless @f == 4 && $f[3] =~ /\S/;
            $allowed{join " ## ", @f[0 .. 2]}++;
        }
        while (<STDIN>) {
            chomp;
            my ($key, $line) = /^(.*) ## (\d+)$/ or die "scan: $_\n";
            if ($allowed{$key}) { $allowed{$key}--; next }
            my ($file, $fn, $text) = split / ## /, $key, 3;
            print "VIOLATION: $file:$line, in $fn:\n    $text\n";
            $bad = 1;
        }
        for (sort keys %allowed) {
            next unless $allowed{$_} > 0;
            print "STALE: ALLOWED names a use that is not there:\n    $_\n";
            $bad = 1;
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
}
#[cfg(test)]
pub fn only_in_tests(p: &VPath) {
    p.inner().as_str();
}
RS
    local got want
    got=$(scan "$dir/bad.rs" | sed 's/.* ## //' | tr '\n' ' ')
    want=$(grep -n 'BAD' "$dir/bad.rs" | cut -d: -f1 | tr '\n' ' ')
    if [[ "$got" != "$want" ]]; then
        echo "SELF-TEST FAILED: found lines '$got' in bad.rs, expected '$want'."
        exit 1
    fi
    got=$(scan "$dir/good.rs")
    if [[ -n "$got" ]]; then
        echo "SELF-TEST FAILED: good.rs flagged: $got"
        exit 1
    fi

    # The allowlist: a named use passes; the same twice, another text or
    # another function does not; nor does a name for nothing.
    printf 'fn a() {\n    p.inner()\n        .as_str()\n}\n' >"$dir/one.rs"
    local one="$dir/one.rs ## a ## p.inner().as_str() ## shown"
    if ! scan "$dir/one.rs" | compare "$one" >/dev/null; then
        echo "SELF-TEST FAILED: a use named in the allowlist is refused."
        exit 1
    fi
    printf 'fn a() {\n    p.inner().as_str();\n    p.inner().as_str();\n}\n' >"$dir/two.rs"
    printf 'fn a() {\n    p.inner().clone()\n}\n' >"$dir/text.rs"
    printf 'fn b() {\n    p.inner().as_str()\n}\n' >"$dir/fn.rs"
    printf 'fn a() {}\n' >"$dir/none.rs"
    local case
    for case in two text fn none; do
        if scan "$dir/$case.rs" | compare "${one/one.rs/$case.rs}" >/dev/null; then
            echo "SELF-TEST FAILED: the allowlist accepts $case.rs."
            exit 1
        fi
    done
    echo "OK: self-test passed."
}

if [[ "${1:-}" == "--self-test" ]]; then
    self_test
    exit 0
fi

mapfile -d '' files < <(find crates helpers plugins-sdk -path '*/src/*' -name '*.rs' -print0 2>/dev/null | sort -z)
found=$(scan "${files[@]}")

if [[ "${1:-}" == "--list" ]]; then
    echo "$found"
    exit 0
fi

if ! compare "$ALLOWED" <<<"$found"; then
    echo ""
    echo "Use duet_vfs::local::local_path(&vpath)? to get an OS path: it refuses a path inside"
    echo "an archive or on a remote, whose inner path may name an unrelated local file. If the"
    echo "text is only compared or shown, name the use in ALLOWED in scripts/check-local-path.sh"
    echo "(--list prints it in that form)."
    exit 1
fi

echo "OK: VPaths become OS paths only through duet_vfs::local::local_path."
