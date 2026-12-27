When a shell command runs out of time or you cancel its turn on macOS or Linux, what it started now gets a quarter of a second to clean up before it is killed. Test runners can stop their own workers instead of leaving them behind.

If macOS or Linux refuses to stop a command, such as one running as root, `shell` now says so with `sandbox_cleanup_failed` instead of waiting for the command to end by itself.

On a Mac, `ouro-v2 doctor --json` and `ouro-v2 restart` now tell a user who isn't logged in to the desktop from a check that macOS refused.
