On a small machine, a restart in the middle of an agent's background job leaves that job due instead of recording it as done, and starts no more of them. If a job ever takes the whole service down, background jobs get a process of their own until the service has been up for ten minutes, so they can't stop it for good.

An error that nothing catches inside a background job no longer leaves every later job waiting: the job is stopped, its messages go back, and a new worker takes the next one. If the job won't stop, the service restarts.
