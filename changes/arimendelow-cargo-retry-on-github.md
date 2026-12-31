When a GitHub runner stops before `cargo` finishes, or its output can't be read, the off-host launcher now says to send it to GitHub again, instead of giving a command that runs it on the shared Mac.
