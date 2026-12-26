#!/usr/bin/env bash
# The operation engine works with any backend (design.md section 9.1,
# T-6.1.10): what it does with a path depends on what the backend serving
# that path can do, not on which one it is.
#
# 1. Outside test code and comments, `duet-ops` does not
#      - ask for `.caps()`: the router (`duet_vfs::mount::Vfs`) spans backends
#        that differ and answers with none; `.caps_for(path)` is the question;
#      - look at a `.scheme()`, a `Scheme` or `.is_local()`;
#      - name a backend (`LocalFs`, `ArchiveFs`, `duet_archive`, ...).
#    A use that decides nothing by it is listed in ALLOWED with the function it
#    is in, as in check-local-path.sh. (`local_path`, which refuses what is no
#    local path, is that script's.)
# 2. In every crate, tests included, a `FileSystem` that hands `caps` on to
#    another one hands `caps_for` on too, and, unless that one is `LocalFs` or
#    `MemFs` (where the provided answers are the right ones),
#    `content_traits` and `read_locality`: else it hides from the engine what
#    the backend inside it can do.
#
# Textual, so it can be fooled: by a type alias, or by a struct that is not in
# the file of its `impl`, which is then asked for all three.
#
# Usage: ./scripts/check-ops-backend-agnostic.sh              check
#        ./scripts/check-ops-backend-agnostic.sh --self-test  check this script
#        ./scripts/check-ops-backend-agnostic.sh --list       print every use
# Exits non-zero with a clear message on a violation. Needs perl.

set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

# file | function | number of uses in it | why nothing depends on the backend
ALLOWED='
crates/duet-ops/src/drives.rs | - | 1 | imported for mounted_now
crates/duet-ops/src/drives.rs | mounted_now | 1 | asks for the device of a place in the kernel table of mounts
crates/duet-ops/src/drives/place.rs | - | 1 | imported for mount_of
crates/duet-ops/src/drives/place.rs | mount_of | 1 | asks for the device of /proc/self/fd/N
crates/duet-ops/src/drives/watched.rs | scheme | 1 | a wrapper: handed on
crates/duet-ops/src/drives/watched.rs | caps | 1 | a wrapper: handed on
crates/duet-ops/src/durability.rs | whole_flush | 1 | a key: device numbers of two backends do not compare
crates/duet-ops/src/durability.rs | whole_flush_budget | 1 | a key: device numbers of two backends do not compare
crates/duet-ops/src/durability.rs | flush_drive | 1 | a key: device numbers of two backends do not compare
crates/duet-ops/src/recovery.rs | out_of_reach | 2 | a job of the local backend alone left nothing in another mount
'

# What is looked for (see `scan`).
# shellcheck disable=SC2034
PATTERN='
    \.\s*caps\s*\(\s*\)
  | \.\s*scheme\b
  | \.\s*is_local\s*\(\s*\)
  | \b(?:FileSystem|VPath|MountId)\s*>?\s*::\s*(?:caps|scheme|is_local)\b
  | \bScheme\b
  | \b(?:Local|Mem|Null|Archive|Spill)Fs\b
  | \bduet_archive\b
'

# shellcheck source=scripts/rust-source-lint.sh
source scripts/rust-source-lint.sh

# Prints "<file>:<line>: <type> hands caps on, but not: <methods>" for each
# wrapper in the given files that breaks rule 2.
wrappers() {
    perl -e '
        use strict; use warnings;
        for my $file (@ARGV) {
            open my $fh, "<", $file or die "$file: $!";
            local $/; my $s = <$fh>; close $fh;
            while ($s =~ /^([ \t]*)impl\b[^\n{;]*?\bFileSystem\s+for\s+(\w+)(.*?)^\1\}/gsm) {
                my ($name, $body, $at) = ($2, $3, $-[0]);
                next unless $body =~ /^([ \t]*)fn\s+caps\s*\(\s*&self\s*\)(.*?)^\1\}/sm;
                my $caps = $2;
                # `self.caps()`-like calls are its own answer.
                next unless $caps =~ /(\w+)\s*(?:\(\s*\)\s*)?\.\s*caps\s*\(\s*\)/ && $1 ne "self";
                my $inner = $1;
                my @wanted = "caps_for";
                # (`LocalFs` is itself the unconfined view.)
                my $plain = qr/\b(?:(?:Local|Mem)Fs|UNCONFINED)\b/;
                my $struct = $s =~ /\bstruct\s+\Q$name\E\b[^;{]*\{(.*?)\}/s ? $1 : "";
                push @wanted, "content_traits", "read_locality"
                    unless $inner =~ $plain
                        || $struct =~ /\b\Q$inner\E\s*:\s*(?:\w+::)*(?:Local|Mem)Fs\s*[,\n]/;
                my @missing = grep { $body !~ /\bfn\s+$_\s*\(/ } @wanted;
                next unless @missing;
                my $line = 1 + (substr($s, 0, $at) =~ tr/\n//);
                print "$file:$line: $name hands caps on, but not: @missing\n";
            }
        }' "$@"
}

self_test() {
    local dir got want
    dir=$(mktemp -d)
    # Expanded now: `dir` is gone when the trap runs.
    # shellcheck disable=SC2064
    trap "rm -rf '$dir'" EXIT
    # Every line with BAD must be found, and no other. (Comments, test items
    # and the allowlist: check-local-path.sh --self-test.)
    cat >"$dir/ops.rs" <<'RS'
use duet_vfs::{FileSystem, LocalFs}; // BAD
fn a(fs: &dyn FileSystem) { fs.caps().contains(Caps::RENAME); } // BAD
fn b(fs: &dyn FileSystem) {
    fs // the backend
        .caps_for(p)
        .contains(Caps::RENAME);
    self.fs
        .caps(); // BAD
}
fn c(fs: &dyn FileSystem) { if fs.scheme() == "zip" {} } // BAD
fn d(p: &VPath) { if p.mount().is_local() {} } // BAD
fn e(p: &VPath) { match &p.mount().scheme {} } // BAD
fn f(all: &[Arc<dyn FileSystem>]) { all.iter().map(FileSystem::caps); } // BAD
fn g() { <dyn FileSystem>::caps(fs); } // BAD
fn h() { duet_archive::open(); } // BAD
fn i(m: &Mount) { is_local(m); local_path(p); fs.content_traits(p); let caps = 1; }
fn j(scheme: &'static str) { map.insert((scheme, on)); }
#[cfg(test)]
mod tests {
    use duet_vfs::LocalFs;
}
RS
    got=$(scan "$dir/ops.rs" | awk -F' [|] ' '{ print $3 }' | uniq | tr '\n' ' ')
    want=$(grep -n '// BAD' "$dir/ops.rs" | cut -d: -f1 | tr '\n' ' ')
    if [[ "$got" != "$want" ]]; then
        echo "SELF-TEST FAILED: found lines '$got' in ops.rs, expected '$want'."
        exit 1
    fi

    cat >"$dir/wrap.rs" <<'RS'
struct Plain { inner: LocalFs, n: u8 }
impl FileSystem for Plain {
    fn caps(&self) -> Caps {
        self.inner.caps()
    }
}
mod tests {
    struct Named;
    #[async_trait]
    impl FileSystem for Named {
        fn caps(&self) -> Caps {
            LocalFs.caps()
        }
        fn caps_for(&self, p: &VPath) -> Caps {
            LocalFs.caps_for(p)
        }
    }
    struct Any<'a> {
        inner: Arc<dyn FileSystem>,
        of: LocalFs,
    }
    impl<'a> duet_vfs::FileSystem for Any<'a> {
        fn caps(&self) -> duet_types::Caps {
            self.inner.caps() - Caps::RENAME
        }
        fn caps_for(&self, p: &VPath) -> Caps {
            self.inner.caps_for(p) - Caps::RENAME
        }
        fn read_locality(&self, p: &VPath) -> Option<u64> {
            self.inner.read_locality(p)
        }
    }
}
impl FileSystem for Own {
    fn caps(&self) -> Caps {
        Caps::empty()
    }
}
impl<F> FileSystem for All<F>
where
    F: Deref,
{
    fn caps(&self) -> Caps {
        self.fs().caps()
    }
    fn caps_for(&self, p: &VPath) -> Caps { self.fs().caps_for(p) }
    fn content_traits(&self, p: &VPath) -> ContentTraits { self.fs().content_traits(p) }
    fn read_locality(&self, p: &VPath) -> Option<u64> { self.fs().read_locality(p) }
}
RS
    got=$(wrappers "$dir/wrap.rs" | sed "s|^$dir/||")
    want='wrap.rs:2: Plain hands caps on, but not: caps_for
wrap.rs:22: Any hands caps on, but not: content_traits'
    if [[ "$got" != "$want" ]]; then
        printf 'SELF-TEST FAILED: wrappers: found\n%s\nexpected\n%s\n' "$got" "$want"
        exit 1
    fi
    echo "OK: self-test passed."
}

if [[ "${1:-}" == "--self-test" ]]; then
    self_test
    exit 0
fi

mapfile -d '' files < <(sources crates/duet-ops | sort -z)
found=$(scan "${files[@]}")

if [[ "${1:-}" == "--list" ]]; then
    echo "$found"
    exit 0
fi

status=0
if ! compare "$ALLOWED" <<<"$found"; then
    status=1
    echo ""
    echo "duet-ops must not depend on which backend serves a path. Ask what it can do there:"
    echo "fs.caps_for(path), fs.content_traits(path), fs.read_locality(path). If nothing is"
    echo "decided by the use, add it to ALLOWED in scripts/check-ops-backend-agnostic.sh."
fi

mapfile -d '' files < <(find crates benches helpers plugins-sdk -name '*.rs' -print0 | sort -z)
hiding=$(wrappers "${files[@]}")
if [[ -n "$hiding" ]]; then
    status=1
    echo "$hiding"
    echo ""
    echo "A FileSystem that wraps another must hand these questions on, or it hides from"
    echo "duet-ops what the backend inside it can do."
fi
[[ $status == 0 ]] || exit 1

echo "OK: duet-ops asks what a backend can do, not which one it is."
