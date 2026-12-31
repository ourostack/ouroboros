A release that turns out bad can be marked on GitHub with `engine/tools/mark-release`. Every machine then skips it, and `ouro-v2 update` says why. A Mac already on it goes back to the newest good release at its next hourly check, and the agent is told. `ouro-v2 update --version <tag>` still installs a marked release.

Failed install-time checks remain visible in status, including when leaving a marked release. The marking tool shares its notes file correctly on Windows and distinguishes an accepted edit from an unverified readback instead of claiming nothing changed.
