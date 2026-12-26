# shellcheck shell=bash
# What the checks that read the Rust sources share: sourced by
# check-local-path.sh, whose --self-test covers it, and
# check-ops-backend-agnostic.sh. Needs perl. Textual: no more of the language
# is known than strings, comments and brackets. A block comment in a block
# comment is not known: what follows the inner one is read as code.

# The source files under the given folders, NUL-terminated. Not `tests.rs`, nor
# those in a `tests` folder under `src`: by convention these are the bodies of
# `#[cfg(test)] mod`s.
sources() {
    find "$@" -path '*/src/*' -name '*.rs' ! -path '*/src/*/tests/*' ! -path '*/src/tests/*' \
        ! -name tests.rs -print0 2>/dev/null || true
}

# Fails without any argument: a check that looks at no file finds nothing.
some_files() {
    if [[ $# == 0 ]]; then
        echo "NO SOURCE FILES FOUND: were the folders moved? Nothing was checked."
        exit 1
    fi
}

# Perl functions on Rust source text.
# shellcheck disable=SC2016
RUST_PERL='
    use strict; use warnings;
    my $string = qr{ \b[bc]?r(\#*)".*?"\g{-1} | "(?:[^"\\]|\\.)*"
                   | \x27(?:[^\x27\\\n]|\\[^\n]{1,9}?)\x27 }xs;
    # As many lines, with nothing on them.
    sub blank { my $t = shift; $t =~ s/[^\n]//g; $t }
    sub without_comments {
        my $s = shift;
        $s =~ s{ ($string) | //[^\n]* | /\*.*?\*/ }{ defined $1 ? $1 : blank($&) }gsex;
        $s
    }
    # "" for every string.
    sub without_strings {
        my $s = shift;
        $s =~ s{$string}{ "\"" . blank($&) . "\"" }gsex;
        $s
    }
    # Where the item, statement, field, argument or match arm at $at ends
    # (attributes may come first): after the ";", the "," or the block that
    # closes it, or before the bracket of what it is in. If in doubt it ends
    # early, so that too much is looked at rather than too little.
    sub end_of {
        my ($s, $at) = @_;
        pos($s) = $at;
        while ($s =~ /\G\s*\#\[/gc) {
            my $depth = 1;
            while ($depth && $s =~ /\G(?:$string|([\[\]])|.)/gcs) {
                $depth += $2 eq "[" ? 1 : -1 if defined $2;
            }
        }
        # In a declaration a "," is one of its generics or bounds. Some of the
        # words also begin a block, a closure or the type of a function.
        my $declares = $s =~ m{
            \G\s* (?:pub(?:\s*\([^)]*\))?\s+)?
            (?: (?:enum|impl|let|mod|static|struct|trait|type|use)\b
              | macro_rules\s*! | union\s+\w | extern\s+crate\b
              | const\s+\w+\s*:
              | (?:(?:async|const|unsafe|extern(?:\s*"[^"]*")?)\s+)* (?:fn\s+\w|(?:impl|trait|mod)\b)
              | (?:unsafe\s+)? extern\s*(?:"[^"]*"\s*)?\{ ) }gcx;
        my $depth = 0;
        while ($s =~ /\G(?:$string|([(\[{])|([)\]}])|([;,])|.)/gcs) {
            if (defined $2) {
                $depth++;
            } elsif (defined $3) {
                return pos($s) - 1 if --$depth < 0;
                return pos($s) if !$depth && $3 eq "}" && $s !~ /\G\s*(?:[;,.?)\]]|else\b)/;
            } elsif (defined $4 && !$depth) {
                return pos($s) if $4 eq ";" || !$declares;
            }
        }
        length $s
    }
'

# Prints "<file> | <function> | <line> | <text>" for every match of $PATTERN (a
# Perl regex, spaces in it ignored) in the given files, but for comments and
# what is only there in tests; with $STRINGS_ARE_TEXT, not in strings either.
scan() {
    PATTERN="${PATTERN:?}" STRINGS_ARE_TEXT="${STRINGS_ARE_TEXT:-}" perl -e "$RUST_PERL"'
        for my $file (@ARGV) {
            open my $fh, "<", $file or die "$file: $!";
            local $/; my $s = <$fh>; close $fh;
            $s = without_comments($s);
            # `#[cfg(test)]`, or `all(...)` with a bare `test` in it, and what
            # it is on.
            my ($out, $from) = ("", 0);
            while ($s =~ /(?:$string)(*SKIP)(*FAIL)|\#\[cfg\((?:test|all\((?:[^()\n]*,)?\s*test\s*(?:,[^\n]*)?\))\)\]/g) {
                my ($at, $end) = ($-[0], end_of($s, $+[0]));
                $out .= substr($s, $from, $at - $from) . blank(substr($s, $at, $end - $at));
                pos($s) = $from = $end;
            }
            $s = $out . substr($s, $from);
            my @lines = split /\n/, $s, -1;
            $s = without_strings($s) if $ENV{STRINGS_ARE_TEXT};
            while ($s =~ /$ENV{PATTERN}/gx) {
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
