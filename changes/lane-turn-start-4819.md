Turn startup now records content-free timings for bundle refresh, state, waiting, history, desk, board and hooks in the existing diagnostic store, so slow preparation can be investigated without recording messages or account details.

A newer message from the same person can make a side turn give way while it is still preparing. Startup hooks stop with that turn, and its replacement runs the hooks afresh; a model or tool already running is not cancelled by this change.

Scheduler checks that find a session busy no longer crowd actual startup timings and warnings out of the diagnostic store.
