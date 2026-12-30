A tool server that is slow to start now connects by itself. Ouro gives it up to 5 minutes, where it used to give up after 15 seconds and a busy Mac could keep it from ever connecting. Messages are still answered in the meantime, and `ouro-v2 doctor` says a server is still starting instead of calling it broken.

When an approved call can't run because its tool server didn't start, the agent is now told that server's own error.
