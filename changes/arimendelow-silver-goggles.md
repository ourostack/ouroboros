When a foreground shell command times out or you cancel its turn on macOS or Linux, Ouro now gives its workers a chance to clean up before forcing them to stop.

On Mac, `ouro-v2 doctor --json` and `ouro-v2 restart` distinguish a missing graphical login from a failed check of the LaunchAgent's desktop.
