The unattended updater no longer says a machine is current when it could not check. When the only source that answered is the configured npm mirror (which can lag weeks behind) and the new version it reported is not newer, or when no source answered, the run is recorded as `unreachable` with each source's reason, and `ouro status` shows it as needing attention.

The updater asks GitHub for releases with the `gh` CLI's token when `gh` is installed and logged in, so it no longer loses the GitHub source to the shared 60-requests-an-hour limit (HTTP 403) on busy networks. Without `gh` it asks unauthenticated as before, and if the token is refused it asks again without it. The token is sent only to api.github.com and is never logged or saved.

When the updater installs from a GitHub release that publishes a sha256 digest for its package (current releases do), it downloads the package itself, checks it against that digest, and installs it only when they match. A machine that can't reach npm or whose npm mirror has stopped updating can now update from GitHub; npm still fetches the package's dependencies from the configured registry.

`ouro doctor` now shows the unattended updater's last run under CLI, as a warning when that run could not update or confirm the machine is current.
