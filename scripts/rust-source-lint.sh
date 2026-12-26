# shellcheck shell=bash
# What the checks that read the Rust sources share: sourced by
# check-local-path.sh, whose --self-test covers it, and
# check-ops-backend-agnostic.sh. Needs perl. Textual: rustfmt's layout is
# relied on.

# The source files under the given folders, NUL-terminated. Not those in a
# `tests` folder under `src`: they are the bodies of `#[cfg(test)] mod`s.
sources() {
    find "$@" -path '*/src/*' -name '*.rs' ! -path '*/src/*/tests/*' ! -path '*/src/tests/*' \
        -print0 2>/dev/null || true
}

# Prints "<file> | <function> | <line> | <text>" for every match of $PATTERN (a
# Perl regex, spaces in it ignored) in the given files, but for comments and
# test items.
scan() {
    PATTERN="${PATTERN:?}" perl -e '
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
