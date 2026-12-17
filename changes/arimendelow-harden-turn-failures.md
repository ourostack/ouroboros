A turn that fails now says why, everywhere you would look. The v2 engine keeps the reason on the turn (scrubbed of secrets, one line, at most 500 characters), puts it in the `turn_failed` event, and writes warnings and errors from the sense host to stderr, so `daemon.stderr.log` shows them. Before, a failure that could not be retried (such as a model the provider refuses) left no reason anywhere.

`ouro-v2 doctor` and `ouro-v2 status` now report turns that failed in the last 24 hours, with the latest error, and `GET /v1/status` lists them under `recent_turn_failures`.

`ouro-v2 doctor` checks each lane's model, and each `providerFallback` model, against the provider's live `/models` list. A model the provider does not offer is an error that names the model, the endpoint and the models it does offer. `ouro-v2 up --foreground` logs the same finding at startup. The check skips a provider it has no credential for or cannot reach.

When a provider answers that it does not offer the model (HTTP 400 or 404, for example "The requested model is not supported" or `model_not_found`), a lane with `providerFallback` now moves to its next entry, as it already did for outages.
