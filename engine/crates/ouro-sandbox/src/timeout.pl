#!/usr/bin/perl
# Unlike the macOS system `timeout`, this one watches the shell call that started it.
use strict;
use Getopt::Long qw(:config bundling require_order no_ignore_case);
use POSIX qw(WNOHANG);
use Time::HiRes qw(sleep time);

sub fail {
    print STDERR "timeout: $_[0]\nusage: timeout [-s SIGNAL] [-k DURATION] [--preserve-status] [--foreground] DURATION COMMAND [ARG]...\n";
    exit 125;
}

sub seconds {
    $_[0] =~ /^(\d+\.?\d*|\.\d+)([smhd]?)$/ or fail("invalid duration '$_[0]'; use a number and s, m, h or d");
    return $1 * { "" => 1, s => 1, m => 60, h => 3600, d => 86400 }->{$2};
}

my ($signal, $kill_after, $preserve, $foreground) = ("TERM", 0);
{
    local $SIG{__WARN__} = sub { chomp(my $why = shift); fail($why) };
    GetOptions("s|signal=s" => \$signal, "k|kill-after=s" => \$kill_after,
        "preserve-status" => \$preserve, "foreground" => \$foreground);
}
@ARGV > 1 or fail("a duration and a command are needed");
my $limit = seconds(shift);
$kill_after = seconds($kill_after);
($signal = uc $signal) =~ s/^SIG//;
eval { kill $signal, () ; 1 } or fail("unknown signal '$signal'");

# The leader of the group this was started in: once it is gone, so is whoever wanted the answer.
my $leader = getpgrp;
my $outer = $$;
if (!$foreground) {
    # The outer process stays in that group, so its owner can see that this still runs and tell it
    # to stop. The inner one leaves it, so it is still there to stop the command once they are gone.
    defined(my $inner = fork) or fail("fork: $!");
    if ($inner) {
        $SIG{$_} = sub { kill $_[0], $inner } for grep { ($SIG{$_} // "") ne "IGNORE" } qw(TERM INT HUP QUIT);
        waitpid($inner, 0);
        exit($? & 127 ? 128 + ($? & 127) : $? >> 8);
    }
    setpgrp;
}
my ($child, $timed_out);
my $deadline = $limit && time + $limit;

sub stop {
    my $name = shift;
    $SIG{$name} = "IGNORE" unless $name =~ /^(KILL|9)$/;
    kill $name, $child;
    kill $name, 0 unless $foreground;
    $signal = "KILL";
    $deadline = $kill_after && time + $kill_after;
}

defined($child = fork) or fail("fork: $!");
if (!$child) {
    exec { $ARGV[0] } @ARGV;
    print STDERR "timeout: $ARGV[0]: $!\n";
    exit($!{ENOENT} ? 127 : 126);
}
$SIG{$_} = \&stop for grep { ($SIG{$_} // "") ne "IGNORE" } qw(TERM INT HUP QUIT);
until (waitpid($child, WNOHANG) == $child) {
    stop("KILL") if !kill(0, $leader) && $!{ESRCH} || !$foreground && getppid != $outer;
    if ($deadline && time >= $deadline) {
        $timed_out = 1;
        stop($signal);
    }
    sleep 0.02;
}
exit 124 if $timed_out && !$preserve;
exit($? & 127 ? 128 + ($? & 127) : $? >> 8);
