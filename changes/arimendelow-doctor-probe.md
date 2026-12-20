`ouro-v2 doctor --probe` also tries each thing live, messaging no person:

- Each model in each lane's chain gets one request: the lane's own model and each `providerFallback` entry, one line and 16 tokens, one call per distinct model. A model that doesn't answer is a red `lanes` line naming the lane, the model and why, with its fix. When all answer, the `lanes` line says so.
- Each green sense runs its own round trip (the new `sense.probe` request), and what it proved joins its line. Teams fetches a fresh bot token past its cache, so its line says "bot credential refreshed OK" or turns red with the reason. A sense with no round trip keeps its line as it was.
- `--probe` works with `--all` too, and each machine runs its own probe.
