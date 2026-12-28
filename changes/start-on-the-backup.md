An agent whose main provider is out of credit now starts, as long as one of its `providerFallback` entries answers. Before, only an agent that was already running moved to its fallback: the next restart asked the main provider alone, failed and looped. Its status names the provider that failed, why, and the backup that is answering. If nothing answers, it stays up, reports itself unhealthy and keeps asking, so its owner can still be told.

`ouro chat` opens on the fallback too, and says so.
