# Context

**Rule:** when a conversation outgrows the model's window, old tool output leaves first, then the oldest messages. Nothing is summarized.

- The limit is `context.maxTokens` in `agent.json`, defaulting to the model's context window.
- The size is an estimate of what the next request will carry: the instructions, the tool descriptions, the chat and the new message, without thinking from earlier turns or messages taken out of the chat. The estimate is put in the provider's own tokens: the size it reported for the session's last request that held the whole chat and no thinking (cached part included), against what that request was estimated at. So a chat that has grown or been cut since is sized as it is now. Until a provider has reported one, the bare estimate decides.
- Past it, what old tool calls returned leaves first, oldest first: people's words matter more than a file listing that can be read again. If that isn't enough, the oldest messages are dropped. Both stop once the chat is `contextMargin` percent under the room it has (`contextMargin` defaults to 50). The room is what the instructions and tool descriptions leave of `maxTokens`, since no trim can shorten those. The margin means trimming happens now and then, not on every message, so the cached prompt stays put between trims.
- When `maxTokens` is the model's whole window, trimming starts earlier by the longest answer the turn may ask for, so the model has room to answer.
- When the instructions and tool descriptions nearly fill `maxTokens` or pass it, the chat still gets a quarter of `maxTokens`, or half of what the model's window has left when that is less. Without it every turn would wipe the chat.
- When an output leaves, its call stays with a line in place of the output (`OUTPUT_LEFT` in `engine/crates/ouro-mind/src/context.rs`). The line says how to see it again, with the path of a saved image or a shell call's saved full output, and the id of a job or watch. The harness doesn't repeat the call: only the agent knows whether that is safe. An output no longer than the line stays, and so does what `send_message` returned, because it records what the agent said and to whom.
- Each output and message counts as its estimated share of what the chat measures, and output a guest's request leaves out counts for nothing. The output of the turn being answered stays. The one exception is a turn that goes on after a restart or an approval: if the provider says it is too long and it still is once older output and messages have been trimmed, output it got before then can go. Its messages stay.
- When messages go, a tool call is always dropped together with its result, and nothing past the target goes: the kept history may start at the agent's own message, which providers take (the daily provider contract check sends them that shape). The message being answered is never dropped. What the current turn takes counts with the instructions, so older messages are cut to the room beside it: one long message doesn't push out all of them.
- Each cut is one line in the daemon's log: `context_trimmed` with the measure, the target, the part that can't leave (`fixed_tokens`), how many messages there were, how many went, and how many outputs left (`context_overflow_retry` when the provider asked for it).
- The first turn after messages are cut tells the agent which older turns left context, using the recorded turn times or saying when none are known. Each of that turn's requests has the one line, and a further cut widens it. Only a Family turn with `peek_session` gets a hint to check the timeline. The notice rides on the request's last message, not in the cached prefix or saved chat text. A turn that goes on after an approval or a failure, once the model has answered any request with the line, doesn't get it again. If the turn is saved but ends before the model answers, the session's next turn tells it, whether that is a retry or a new message. An output that leaves has its own line instead.
- When a request is too big to send, images give way before messages. A request carries at most `MAX_REQUEST_IMAGE_BYTES` of them (`engine/crates/ouro-daemon/src/lib.rs`), the newest ones, and fewer images when the provider refuses its size (`request_images_refused` in telemetry). Each image left out becomes a note with the path `view_image` opens it from. The stored session keeps them all.
- If the provider still says the conversation is too long, the same is done once more to what came before the current turn, old output first, and the step is sent again. How far over it was isn't read from the refusal: the chat is taken to fill its room twice, as in v1. At the default margin about a quarter of it stays, less when the current turn is long, and nothing older when the current turn leaves no room.
- The stored session is trimmed the same way, so it stays bounded.

The message part is v1's `trimMessages` (`src/mind/context.ts`), ported to the v2 engine as `ouro_mind::context::trim_report` with the same keys. In v2 the margin is of the chat's room, trimming starts at `maxTokens` instead of at the target, and messages count by their length instead of all alike. Old output leaving first is new in v2.

## Why

Ari set two goals: nobody (agent or person) should ever have to think about the context window, and one thread should carry many topics at once. A summary fails both. It quietly rewrites what was said, loses most of it, and summaries of summaries drift further each time; slugger's long thread showed all three on 2026-12-19. Dropping the oldest messages is predictable: what is in the window is exactly what was said, and a line marks each output that left.

What matters past the window, the agent writes down as it goes: desk cards, friend notes, obligations and the diary. Those last and the agent can search them.

## Changing it

What leaves, in what order, and that nothing is summarized is Ari's decision. Changing it, or adding keys, needs Ari's say-so first.

`maxTokens` and `contextMargin` are settings: an agent can change its own when its log shows a better number. In the `context_trimmed` lines, a chat cut on most of its turns needs a larger `contextMargin`, a larger `maxTokens` or a smaller fixed part, and a chat that loses too much at each cut needs a smaller `contextMargin`.

The decision test `context_trim_oldest_to_max_tokens_less_margin_never_summarize` (`engine/crates/ouro-mind/tests/context.rs`) and the daemon's pre-turn trim test fail when the behavior changes, and their messages point here.
