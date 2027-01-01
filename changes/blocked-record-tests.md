An agent that runs on Claude Opus 5 or an older Opus now gets the newest Opus models first when a safety check blocks a turn, as one on Opus 5.6 or 5.5 already did.

When a safety check blocks a memory search and none of the other models can be reached, the error says it was blocked instead of naming the last model's outage. A search that took too long no longer puts its turn's models in its own record.

A reason a model gives that is longer than 600 characters now ends in … where it was cut, so half an objection is not taken for all of it.
