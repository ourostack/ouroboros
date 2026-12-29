#!/usr/bin/perl
# The macOS pkill and pgrep read an option after the pattern as one more pattern, so
# `pkill -f mine -g 0` ends every process with a 0 in its command line. Put options first.
use strict;
use Config;

my ($name) = $0 =~ m{([^/]+)$};
my $signals = join "|", split " ", $Config{sig_name};
my (@signal, @options, @patterns);
# First, a signal may be in any case, or empty, which is 0 and ends nothing.
if ($name eq "pkill" && @ARGV && $ARGV[0] =~ /^-(?:\d*|(?:SIG)?(?:$signals))$/i) {
    @signal = shift;
}
while (@ARGV) {
    my $arg = shift;
    if ($arg eq "--") {
        push @patterns, splice @ARGV;
    } elsif ($name eq "pkill" && $arg =~ /^-(?:\d+|(?:SIG)?(?:$signals))$/) {
        @signal = $arg;
    } elsif ($arg =~ /^-./) {
        push @options, $arg;
        # An option that takes a value may have it in the next word.
        push @options, shift if @ARGV && $arg =~ /^-[^dFGPUgtu]*[dFGPUgtu]$/;
    } else {
        push @patterns, $arg;
    }
}
my @command = ("/usr/bin/$name", @signal, @options, @patterns ? ("--", @patterns) : ());
exec { $command[0] } @command;
die "$name: $!\n";
