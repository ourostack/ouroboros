A watch or background job that is still running is no longer reported as vanished, or started a second time, when a Mac has no room to start another process. Ouro now asks macOS and Windows about a process directly instead of starting a program to look, and when it can't look, it leaves the job running and looks again.

A watch whose command really did stop, but can't be started again right now, keeps trying once a minute for about an hour before it tells the agent, instead of ending at the first failure.

Ouro asks macOS when the Mac last started without running a command, so checking on its background jobs after a restart can no longer wait on an unrelated process.
