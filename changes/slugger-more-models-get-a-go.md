When a model provider's safety check blocks a turn, more models get a go at the same request before the turn ends: Claude Opus 5.5 and Opus 5, then the strongest GPT Astra and Sol, then a few older Claude models, then the strongest model of each other maker. Only what the agent's sign-in lists is asked. The answer still says which model wrote it.

`"neverStandIn": ["gpt-6.1-sol"]` in `agent.json` names models that should never take over. It is empty unless you set it.

Each blocked turn now leaves a lasting record: when, the category, which models were asked and which one answered, with nothing of what was said.
