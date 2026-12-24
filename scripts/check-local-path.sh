#!/usr/bin/env bash
# The path guard (design.md section 9.1, T-6.1.1): a `VPath` becomes an OS
# path only through `duet_vfs::local::local_path`, which refuses a path that
# is not in the `file:` mount.
#
# The inner path of `zip:file:///a.zip!/etc/hosts` is `/etc/hosts`. Code that
# hands `p.inner().as_str()` to a system call acts on that real file; code
# that goes through `local_path` gets an error.
#
# So, outside test code and comments, this forbids taking the *text* of a
# `VPath`'s inner path at all:
#   1. `.inner()` followed by `.as_str()`, `.to_string()`, `.clone()` or
#      `.components()`, over a line break too, or bound to a name or passed
#      on as it is; `.file_name()` (one name, never a path) is fine;
#   2. undoing a `file:` URI by hand (`strip_prefix("file:...`).
# Where the text really is only compared or shown, the file is listed below
# with how many such uses it has and why. A new use there needs the number
# raised, that is, a look.
#
# Textual, so it can be fooled (a helper returning the text is only caught
# where it is written). The refusal inside `LocalFs` is the real guard; this
# is for the code that does not go through `LocalFs`.
#
# Usage: ./scripts/check-local-path.sh              check the workspace
#        ./scripts/check-local-path.sh --self-test  check this script
# Exits non-zero with a clear message on a violation. Needs perl.

set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

# file | uses | why they are not conversions to an OS path
ALLOWED='
crates/duet-vfs/src/local/pathutil.rs|1|local_path itself, after the check
crates/duet-vfs/src/local/beneath.rs|3|roots and components, for local paths only (checked first)
crates/duet-vfs/src/mount/canon.rs|3|".." resolution within a mount
crates/duet-vfs/src/memfs.rs|2|keys of the in-memory test backend
crates/duet-archive/src/fs.rs|3|lookups in the archive index
crates/duet-ops/src/anchor.rs|4|map keys (the mount is compared too) and messages
crates/duet-ops/src/executor.rs|1|hashed together with the mount
crates/duet-ops/src/plan.rs|2|component comparison (the mount is compared too)
crates/duet-ui/src/delete_dialog.rs|1|shown: the last component
crates/duet-ui/src/job_report_dialog.rs|2|shown
crates/duet-ui/src/link_dialog.rs|2|shown
crates/duet-ui/src/location.rs|2|shown, or typed back into the path bar: the whole path through the archive
crates/duet-ui/src/recovery_dialog.rs|1|shown
crates/duet-platform/src/clipboard.rs|1|file: URIs other programs put on the clipboard
'

# Prints "<file>:<line>: <source line>" for every use in the given files.
scan() {
    perl -e '
        use strict; use warnings;
        for my $file (@ARGV) {
            open my $fh, "<", $file or die "$file: $!";
            local $/; my $s = <$fh>; close $fh;
            my @lines = split /\n/, $s, -1;
            my $blank = sub { my $t = shift; $t =~ s/[^\n]//g; $t };
            # Test items: from the attribute to the closing brace at the
            # same indentation (rustfmt puts it there).
            $s =~ s/^([ \t]*)#\[cfg\(test\)\]\n(?:\1[#\/][^\n]*\n)*\1[^\n]*\{\n.*?^\1\}/$blank->($&)/gmse;
            # Whole-line comments.
            $s =~ s/^[ \t]*\/\/[^\n]*//gm;
            while ($s =~ /
                    \.inner\(\)\s*(?:
                        \.(?:as_str|to_string|clone|components)\(
                      | [;,)]
                    )
                  | (?:strip_prefix|trim_start_matches)\(\s*"file:
                /gx) {
                my $n = 1 + (substr($s, 0, $-[0]) =~ tr/\n//);
                my $text = $lines[$n - 1]; $text =~ s/^\s+//;
                print "$file:$n: $text\n";
            }
        }' "$@"
}

self_test() {
    local dir
    dir=$(mktemp -d)
    # Expanded now: `dir` is gone when the trap runs.
    # shellcheck disable=SC2064
    trap "rm -rf '$dir'" EXIT
    cat >"$dir/bad.rs" <<'RS'
fn a(p: &VPath) { std::fs::remove_file(p.inner().as_str()); }
fn b(p: &VPath) -> PathBuf {
    PathBuf::from(
        p.inner()
            .as_str(),
    )
}
fn c(p: &VPath) { let i = p.inner(); std::fs::read(i.as_str()); }
fn d(p: &VPath) { Path::new(&format!("{}", p.inner())); }
fn e(p: &VPath) { let s = p.to_string(); s.strip_prefix("file://"); }
#[cfg(test)]
mod tests {
    fn t(p: &VPath) { p.inner().as_str(); }
}
fn f(p: &VPath) { p.inner().to_string(); }
RS
    cat >"$dir/good.rs" <<'RS'
/// `p.inner().as_str()` in a comment.
fn a(p: &VPath) { local_path(p); p.inner().file_name(); m.into_inner(); }
#[cfg(test)]
pub fn only_in_tests(p: &VPath) {
    p.inner().as_str();
}
RS
    local got
    got=$(scan "$dir/bad.rs" | sed -E 's/^.*bad\.rs:([0-9]+):.*/\1/' | tr '\n' ' ')
    if [[ "$got" != "1 4 8 9 10 15 " ]]; then
        echo "SELF-TEST FAILED: found lines '$got' in bad.rs, expected '1 4 8 9 10 15 '."
        exit 1
    fi
    got=$(scan "$dir/good.rs")
    if [[ -n "$got" ]]; then
        echo "SELF-TEST FAILED: good.rs flagged: $got"
        exit 1
    fi
    echo "OK: self-test passed."
}

if [[ "${1:-}" == "--self-test" ]]; then
    self_test
    exit 0
fi

mapfile -d '' files < <(find crates helpers plugins-sdk -path '*/src/*' -name '*.rs' -print0 2>/dev/null)
found=$(scan "${files[@]}")

violations=0
while IFS= read -r file; do
    [[ -n "$file" ]] || continue
    uses=$(grep -c "^$file:" <<<"$found")
    allowed=$(awk -F'|' -v f="$file" '$1 == f { print $2 }' <<<"$ALLOWED")
    if ((uses > ${allowed:-0})); then
        echo "VIOLATION: $file takes the text of a VPath's inner path $uses time(s), ${allowed:-0} allowed:"
        grep "^$file:" <<<"$found" | sed 's/^/    /'
        violations=$((violations + 1))
    fi
done < <(cut -d: -f1 <<<"$found" | sort -u)

if ((violations > 0)); then
    echo ""
    echo "Use duet_vfs::local::local_path(&vpath)? to get an OS path: it refuses a path inside"
    echo "an archive or on a remote, whose inner path may name an unrelated local file. If the"
    echo "text is only compared or shown, say so in ALLOWED in scripts/check-local-path.sh."
    exit 1
fi

echo "OK: VPaths become OS paths only through duet_vfs::local::local_path."
