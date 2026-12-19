# Context management: keep the newest, delete the rest

Status: proposal for Ari to decide. Nothing here is implemented.

## tl;dr

1. One rule: a conversation keeps its newest messages up to a fixed size. When it fills up, the oldest half is deleted at once, with no copy kept.
2. No summaries, flush turn, archive or extra search. The agent keeps what matters by writing it down as it works, which slugger already does about 60 times a day.
3. Replayed over slugger's real iMessage thread with Ari, the rule cut 6 times in 4½ days, where today's code summarized the thread 14 times. On 12-19 it would have kept every word of the day's ten topics, Ari's unanswered message included.
4. Everything the harness stores is bounded. A conversation holds at most one window, its images go with its messages, one idle for 30 days is deleted, and the 53 MB of transcripts archived over ten days goes away.
5. Estimated at about 2,900 lines deleted and 350 written, tests included.

## The rule

> Before each model call, if the session plus the prompt is over the budget, delete the oldest messages until it is at half the budget. A tool call goes with its result, and the message that started the current turn stays.

- **The budget** is the one setting there is: today's `context.maxTokens` (200,000 for slugger) minus room for the reply.
- **"Half"** is a constant, not a mechanism. Cutting deep means cutting rarely, which keeps the prompt cache (below).
- **Oldest first means whole exchanges first** (a person's message and everything the agent did with it). Only when the current exchange alone is too big does the cut reach into it, taking its oldest tool calls.
- **The message that started the turn** is known by position. The harness does not guess what is answered or important.
- **Two housekeeping details** keep storage bounded. A session untouched for 30 days is deleted, and a stored image goes when no message refers to it any more. A count of deleted turns keeps turn numbers stable.
- **Deleted means deleted.** Nothing is copied anywhere first, and nothing is reflected on first (below).

Every other part of today's context management goes. That covers the `beforeTrim` flush turn, the LLM summary, the "Files also referenced" list, the active work frame in summaries, the soft and hard thresholds, tool-output truncation in compaction, the stored compaction transcripts and the manual compact command.

## What the window is for, and what memory is for

The window is working memory for the live conversation: what was just said and done. Durable memory (the diary, friend notes, obligations and desk cards) is what the agent chose to keep, and the agent curates it.

Nothing needs to connect them beyond the agent doing its job as it goes:

- **The agent already writes as it goes.** Slugger wrote 50–71 diary entries a day from 12-15 to 12-19. All four open asks that summaries dropped (Spoonjoy 1.3.1, ghcr visibility, HEY, npm trusted publishing) appear in over 200 diary lines, and only one of those came from a flush turn.
- **The flush turn adds almost nothing.** It wrote about 6 of roughly 300 diary entries in those five days ("pre-trim flush", "memory flush" and "flush notes" lines in `desk/_record/diary/2026-12-15.md` to `12-19.md`).
- **What the agent owes comes back every turn.** Each turn's `turn_context` carries the time, the sender and the open obligations, read fresh from durable state. It does not depend on what is in the window.
- **None of this relied on automatic reflection.** The daemon's reflection (episodes and promise-tracking from finished turns, `reflection.auto` in `agent.json`) is off unless turned on, and slugger has it off. Today, for agents that turn it on, it also runs on the span about to be compacted (`reflect_before_compaction`). The proposal drops that hook. An agent with reflection on still reflects when a session goes quiet, but turns cut in the middle of a burst are never reflected on. If such an agent misses them, keeping the hook is a one-line change.

## What deleting costs

Measured on slugger's bundle, 12-10 to 12-19:

- **The archive is almost never read.** 146 compaction transcripts (53 MB) drew 8 tool calls in ten days. Three were harness debugging (counting conversation ids, grepping a heartbeat span). Five were one attempt, on 12-16, to reorient after five compactions in 17 minutes had replaced recent turns with summaries. Under the rule, those turns would still have been in the window. `recall_memory` cannot reach the archive at all.
- **The channel already keeps the conversation, for the person.** iMessage, Teams and mail hold the thread. I found no tool in the v2 engine that lets slugger read iMessage history back, so for the agent a deleted message is gone. "What did I say about X last week?" works only if it is still in the window (about a day of this thread) or the agent wrote it down.
- **What is truly lost** is the exact wording of old messages the agent did not write down. Work is covered well (above). Casual details are covered unevenly: the trip's stops are in the diary, but a one-off word-origin question appears once. A correction ("no, I meant Y") that was never written down is lost the same way once it leaves the window, and the agent may act on the old version. That is the trade a human assistant makes too: what you didn't note, you don't have.
- **Notes can be wrong**, and with no archive there is nothing to check them against. On 12-19 the summary called #2458 "the npm publish fix" because the diary said so, and #2458 is an issue. The fix is to check the live source (`gh issue view`), which the agent can always do. Keeping a transcript does not fix it.

## One real thread, replayed

I replayed the raw messages of slugger's iMessage thread with Ari from 12-15 to 12-19 under the rule: 970 messages in 86 exchanges, about 850,000 tokens. The budget was 180,000 and the cut went to 90,000. Token counts are estimated from JSON size, so they run high.

| Cut | Minutes since the previous message | Cache already expired (so the cut costs nothing extra)? | Window after the cut reaches back to |
| :- | -: | :- | :- |
| 12-16 18:08 | 47 | yes | 12-16 05:34 |
| 12-16 18:13 | 4 | no | current exchange only |
| 12-16 20:13 | 9 | yes | current exchange only |
| 12-16 20:32 | 19 | yes | current exchange only |
| 12-18 11:15 | 3 | no | 12-18 09:53 |
| 12-19 11:34 | 25 | yes | 12-18 13:19 |

- **On 12-19, nothing is lost.** When Ari wrote at 11:10Z ("why parked? … where does icelandic come from"), the window still reached back to 12-18 09:53. The 11:34 cut kept everything from 12-18 13:19 on, which is exactly the span today's compaction squeezed into a 4.4 KB summary at 13:31. So all ten topics, Ari's message and slugger's first step on it stay word for word.
- **Six cuts against 14 compactions,** and four of the six land when the cache is already cold (gaps over 5 minutes), so they cost no extra cache writes.
- **12-16 is the hard case.** Debugging exchanges of an estimated 128,000–169,000 tokens filled the window by themselves, so three cuts left only the current exchange. Today's code did no better that day: it compacted five times in 17 minutes. The rule's answer is the agent's own notes plus a fresh `turn_context`. If that proves too thin, the smallest addition would be to delete old tool results before old conversation. I recommend shipping without it and measuring first: telemetry counts how many exchanges are left after each cut.

## The prompt cache: per-turn sliding or one cut

Any change at the oldest end of the history means every cached token after it is written again. On Anthropic, a cache write costs 1.25× base input (5-minute lifetime) and a read 0.05× on Opus 5.5 ([pricing](https://platform.claude.com/docs/en/about-claude/pricing.md)).

- **Sliding every call** changes the oldest message on every model call once the window is full. On slugger's numbers (about 180,000 tokens of history, about 3 model calls per message from Ari) each warm call pays a 1.25× write where it would have paid a 0.05× read. That makes history about 25× more expensive on every call inside a burst, and 19 of the 26 gaps between Ari's messages on 12-18/19 were under 5 minutes.
- **One deep cut** rewrites once per cut: six times in 4½ days in the replay, four of them already cold.
- **The difference costs no code.** It is the target number in the same rule, so it is worth having.
- **For slugger, the money is unmeasured.** Its outward lane reaches Opus through GitHub Copilot, which counts premium requests per prompt with a model multiplier ([GitHub docs](https://docs.github.com/en/copilot/concepts/billing/copilot-requests)). The docs say nothing on caching, and slugger's stored turns record no cache-token counts. The latency of a cache write against a read is also unmeasured. For an agent billed by Anthropic directly, the pricing above applies.

## Everything bounded

| What | Today | Under the rule |
| :- | :- | :- |
| A live session | grows until compaction, plus summaries | at most one budget (about 1 MB of JSON at 200,000 tokens) |
| Compaction transcripts | 146 files, 53 MB in ten days (0.8–12 MB a day) | none: deleted at rollout, never written again |
| Number of sessions | 67, never deleted; a new MCP or A2A conversation adds one | a session untouched for 30 days is deleted (all 67 today are younger) |
| Stored images (`state/session-media`) | 36 files, 10 MB, never pruned | an image goes when no message refers to it |
| v1 session folders | 617 MB, nothing modified in the last 7 days | deleted at rollout, with Ari's OK |

Still unbounded: durable memory. It is the agent's to keep and curate, and this rule does not bound it. Slugger's diary days are 16–50 KB each (about 15 MB a year), and one v1 file, `diary/facts.jsonl`, is 24 MB. Bounding it is a separate decision about consolidation ("raw events should fade, patterns should sharpen"), and I'd take it next.

## Lines removed and added

These are estimates from function sizes in the current source. The exact count will come with the implementing PR.

| Where | Removed | Added |
| :- | -: | :- |
| `ouro-mind/src/compaction.rs` (1,212 lines, 137 of them tests) | ~910 code, ~110 tests: everything except reading turn numbers in old sessions | — |
| `ouro-mind/src/extract.rs` (1,091 lines) | ~180: path lists, span facts, mechanical summary, span rendering, truncation; the ~700 lines of labeled-line parsing reflection uses stay | — |
| `ouro-daemon/src/lib.rs` | ~260: compaction wiring, mid-loop compaction, manual compact, the reflection hook | ~40: the rule before each model call |
| `budget.rs`, settings, control API | ~80: soft/hard/reserve ratios, compact endpoint | ~40: idle session expiry, unreferenced images |
| Turn numbering | — | ~15: a count of deleted turns, so turn numbers never change |
| Tests and evals | ~1,400: `tests/compaction.rs` (824), the compaction parts of the daemon cache test, the two summary evals; the work-frame tests stay with reflection | ~250 |
| **Total** | **~2,940** | **~345** |

## Why not summaries

Summaries fit sessions that end, and the data on slugger's endless thread backs Ari's earlier hypothesis:

- **Summaries of summaries lose open asks.** The thread's chain of seven summaries (12-15 to 12-19) lost every open ask from the first one in the next pass.
- **One summary was cut off mid-sentence,** and a summary written without a model replaced the summary before it with a list of file paths.
- **Today's summary was wrong and mostly noise.** On 12-19 it kept 4.4 KB of the 418 KB span, padded it with 6.9 KB of unrelated file paths, got #2458 wrong and swallowed Ari's latest message.

The literature agrees, though no study measures loss per re-summarization pass directly ([Colaco & Lahjouji](https://arxiv.org/abs/2607.08032)). Repeated LLM rewriting drifts ([Perez et al.](https://arxiv.org/abs/2407.04503)), and 26.8% of dialogue summaries are factually inconsistent ([She et al.](https://arxiv.org/abs/2311.07194)). A bigger or fuller window does not rescue recall either: most models fall below half their short-context score by 32,000 tokens ([NoLiMa](https://arxiv.org/abs/2502.05167); [Context Rot](https://www.trychroma.com/research/context-rot)).

Every coding harness summarizes in place: Claude Code, Codex, Copilot CLI, pi, Goose and Amp. Amp removed compaction in Oct 2025 because summaries stack, then restored it in May 2026 for coding threads ([handoff](https://ampcode.com/news/handoff), [neo](https://ampcode.com/news/neo)). Coding agents run inside those hosts, so their context is not ours to design.

## How we know it works

Use synthetic data shaped like the real thread, never real messages.

- **Deterministic (`ouro-sim`, scripted model).** These are five checks:
  - The session never exceeds the budget.
  - No stored image outlives every message that refers to it.
  - The message that started the turn is never deleted.
  - The cached prefix is unchanged between cuts.
  - A session idle for 30 days is gone.
- **Orientation (live model).** This is a 7-day synthetic thread with about 10 interleaved topics a day, planted open asks, corrected facts, topics resumed after 2+ days, and easily garbled ids. A small script feeds it to a scratch agent through `ouro-v2 mcp-serve`'s `send_message`, so it needs no new eval runner. After cuts 1, 2 and 3, grade whether the next reply knows what is going on, what is owed and what the person last said. The rule ships if it matches or beats today's compaction on all three.
- **In real use.** Counts-only telemetry records cuts per day, exchanges left after each cut and lookups right after a cut. Ari judges slugger in his real thread.

## Decision for Ari

- **Recommended: the one rule.** Newest messages up to the budget, deep cut, delete the rest; no summary, flush, archive or reflection hook.
- **If 12-16-style days hurt in practice:** add one step that deletes old tool results before old conversation.
- **Not recommended:** keeping summaries in any form for personal agents.
