# Context management: keeping agents oriented

Status: proposal for Ari to decide. Nothing here is implemented.

## tl;dr

1. The goal is orientation: the agent always knows what is going on right now, what it owes, and what the person last said. Tokens saved don't count unless orientation holds.
2. Ari's hypothesis holds on our own data. A summary is fine when the session will be cleared soon, as with a coding agent. In slugger's endless iMessage thread, summaries of summaries lost every open ask within one pass, while slugger's own diary still had all of them.
3. For personal agents (slugger, ouroboros, Butler): stop summarizing the conversation. Clear tool output first, keep real messages word for word, have the harness make the agent write things down before anything drops, and let the agent search the old messages when it needs them.
4. For coding agents (short sessions with one task): their host (Claude Code, Codex) already compacts. The task card holds the brief, so a long task starts a fresh session from the card instead of stacking summaries.
5. Ari never has to think about it: the harness triggers every step, and a test with a synthetic many-topic thread proves orientation before anything ships.

## The goal: orientation

Ouroboros exists because "Slugger kept losing the thread": "I spent more time trying to get my agents back on track than we actually spent working" ([ouroboros.bot/lab/why](https://ouroboros.bot/lab/why)). That page names the cost: reorientation overhead, usually paid by the person. Context management matters only as far as it keeps the agent oriented:

- **What is going on right now**, including how long it has been since the last exchange.
- **What I owe**: open asks, promises and obligations.
- **What the person last said**, and whether it is answered.

The desk records how this failed before:

- **Session loss** (Jul–Aug 2026, slugger's own bug report). Slugger lost context between turns: it researched a weeks-old request for 20 minutes, treated a two-month-old date as recent, and kept repeating a trip detail Ari had corrected. Ari's thread was "ragged", with 11 unanswered messages. The fix that shipped was causal orientation: the current message and the verified previous one are kept as structural prompt evidence under any prompt pressure, and stale turns cannot send.
- **Reaction orientation incident** (Jul 2026). A recovered stale turn competed with a live reaction. It invented a person's involvement, repeated a cancellation, and sent "still working on this…" chatter.
- **The context-loss Sentinel** (Jun 2026 onward). It scores whether recovery anchors exist: Arc, the flight recorder, desk, provider, senses and bundle health. Most of its later changelog entries fix false alarms and lock problems (for example alpha.665, .690, .779 and .968). It checks the plumbing of recovery, and none of its checks ask whether the agent knows what the person last said.

Each of these is the same failure: what the agent has in front of it disagrees with what is true now. Context management is one more place where that can happen, and today's v2 compaction does it.

## The jobs

In Ari's words, what an oriented personal agent does in one long thread:

- "I ask something, slugger goes off to work, and it still answers what I asked."
- "I come back to the trip two days later and slugger picks up where we left off."
- "When something changed (a date, a plan), slugger uses the new version."
- "What did we decide on Tuesday?" gets the real answer, with who said it.
- "slugger doesn't garble the details": issue vs PR numbers, ids, names.
- "I never have to say 'compact' or 'write that down'."

## Two kinds of agent

| | Coding agent | Personal agent |
| :- | :- | :- |
| Examples | Orca lanes, `coding_spawn` | slugger, ouroboros, Butler |
| Runs in | Claude Code or Codex (`coding_spawn` starts `claude` or `codex`), so the host manages its context | Ouro's v2 engine, which manages its context |
| Session | Ends when the task ends | Never ends: one thread per person per sense, for months |
| What fills the window | Tool output: files, diffs, test runs | Tool output too, but the conversation and relationship are what matter |
| Where the truth lives | The task card, the branch, the PR | Diary, friend notes, obligations, desk cards |
| A summary has to last | Until the task ends | Forever, and it gets summarized again |

Same layers, different last step. Both should clear re-fetchable tool output first and keep the latest exchange. They differ when that is not enough. For a coding agent, one summary is acceptable because the session ends soon, and a long task is better off restarting fresh from its card. For a personal agent, a summary becomes the base for the next one, so the last step should be write down, drop and recall instead.

## Ari's hypothesis, tested

Hypothesis (Ari, 2026-12-19): summarizing in place fits sessions that get cleared, where a summary only has to last until the end. In a thread that never ends, summaries pile up and drift, so a sliding window with write-it-down-before-drop and recall on demand fits better.

**Our data backs it.** Slugger's iMessage thread with Ari has 14 compaction transcripts from 2026-12-15 to 2026-12-19. Each one starts with the summaries that came before it, so the chain can be traced:

| Summary covers | Model-written body | What happened |
| :- | -: | :- |
| turns 0–123 | 1,779 chars | Specific open asks: Spoonjoy 1.3.1 App Store sign-off, ghcr visibility, HEY mail items, npm trusted publishing |
| turns 0–247 | 118 chars | One line, cut off mid-sentence: "Support Ari during his Iceland trip (Dec 16–22, 2026" |
| turns 0–337 | 469 chars | Trip plus two explainer tasks |
| turns 0–346 | 722 chars | A summary of 2 messages, both summaries |
| turns 0–346 | none | A fallback summary with no model behind it replaced that one summary with a list of file paths: "Messages replaced: 1 … Tools used: none" |
| turns 0–443 | 4,442 chars | Rebuilt mostly from the latest work |
| turns 0–798 | 4,532 chars | Today's summary (case study below) |

- **Every open ask from the first summary was gone in the next one and never came back.** That covers the Spoonjoy sign-off, ghcr visibility, HEY mail and npm trusted publishing. ("2FA" reappears in today's summary only because Ari raised npm again.) Slugger checked them against its notes on 12-19: the Spoonjoy release had shipped, but ghcr visibility and the npm promise to Ari were still open, and HEY could not be confirmed. So the summaries dropped live obligations, not just finished ones.
- **All four are in slugger's own diary** (entries for 2026-12-16 to 12-19). What slugger wrote down survived; what was left to the summary did not.
- **Five compactions ran in 17 minutes** (12:38–12:55 on 12-16), three of them over one or two messages. Each pass summarized the summary before it.
- **Facts from one span live one pass.** The trip details (where Ari was, what not to suggest again, a standing rule about images) appear only in the summary for turns 444–631 and are gone in the next.
- **The heartbeat habit has the same pattern at higher volume:** 122 compaction transcripts from Dec 10 to Dec 19, up to 36 in one day (Dec 14).

**The literature agrees, but has no direct measurement.** I found no controlled study of how much is lost per re-summarization pass; one 2026 paper says it is "almost never measured" ([Colaco & Lahjouji](https://arxiv.org/abs/2607.08032)). The evidence is indirect:

- Text passed repeatedly through LLMs drifts toward "attractor" states ([Perez et al., ICLR 2025](https://arxiv.org/abs/2407.04503)).
- 26.8% of LLM dialogue summaries are factually inconsistent ([She et al., NAACL 2024](https://arxiv.org/abs/2311.07194)).
- Summaries are the weakest way to keep dialogue for later questions ([LoCoMo](https://arxiv.org/abs/2402.17753); [LongMemEval](https://arxiv.org/abs/2410.10813)).
- Codex users report loss compounding over 2–3 compactions ([#14347](https://github.com/openai/codex/issues/14347)).
- Amp removed compaction in Oct 2025 because summaries stack, then brought it back in May 2026 for its coding threads ([handoff](https://ampcode.com/news/handoff), [neo](https://ampcode.com/news/neo)).

**Two limits on the hypothesis, both from our own history:**

- **Writing down only works when the harness triggers it.** v1 had a write-down hook that nothing called, so nothing was saved ([harness audit](../audits/2026-12-07-harness-core-audit.md), risks 1–2). "The agent should remember to write" fails the "never think about it" job.
- **Durable notes can be wrong too.** Today's summary called #2458 "the npm publish fix" because slugger's diary said so; #2458 is an issue. Recall from the raw messages is the check on both.

## What happened to today's compaction

On 2026-12-19 at 13:31Z, 169 messages (turns 0–798, 418 KB) were replaced by one 11.9 KB message. The span held ten topics: word origins, a history question, broken web search, an iMessage threading bug, a vault outage, partial Teams replies, a research paper, Butler unable to reach slugger, travel questions and the npm publishing blocker.

What filled the window:

| Content | Share |
| :- | -: |
| Tool results | 43.8% |
| Model thinking | 21.6% |
| Per-turn harness context (`turn_context`) | 14.5% |
| Tool calls | 8.5% |
| Slugger's words | 6.0% |
| Two earlier summaries | 4.4% |
| Ari's words | 1.0% |

How it scored on orientation:

- **What the person last said: lost.** Ari's 11:10Z message ("why parked? … where does icelandic come from") and slugger's first step on it were the last three messages of the replaced span. They survived only as a quote in the work frame. The current source protects both the current user turn and the latest step (`select_span`, `compact_mid_loop`). I did not trace why they were removed: the running daemon may predate that protection, or another path ran. I found no compaction event for it in slugger's daemon logs.
- **What I owe: partly wrong.** It called #2458 "the npm publish fix" (see above), and slugger's first act after compaction was a failed `gh pr view 2458`.
- **What is going on: diluted.** The model-written part was 4.4 KB, about 1% of the span. The other 6.9 KB (58%) was the mechanical "Files also referenced" list: about 490 paths, almost all unrelated desk cards picked up from `grep` output, including private ones. The work frame's "last verified state" was an unrelated `desk_search` hit, because it takes the latest tool result of any kind.

What it got right: a fact corrected mid-thread (1855, not 1874) stayed corrected.

## What we have today

- **v1** (`src/mind/context.ts`) drops the oldest tool-coherent blocks with no summary. Its `beforeTrim` hook has no production caller.
- **v2** (`engine/crates/ouro-mind/src/compaction.rs`, [RFC 0001 §4.3](../rfc/0001-ouroboros-v2-rust-engine.md)) runs at the soft threshold (0.72 of the window), before a turn and between steps inside one:
  1. Stores the raw span in `state/sessions/<session>-compaction-<id>.jsonl`.
  2. Runs a silent `beforeTrim` turn allowed only `desk_record_write`, `arc_upsert` and `friend_note_write`.
  3. Has a model summarize the span (at most 2,048 tokens), or falls back to a summary with no model behind it.
  4. Appends missed paths and ids, the transcript pointer, and the active work frame (`ActiveWorkFrame`).
  5. Replaces the span. When two summaries exist, the next pass folds both into one.
  6. Above 0.92, shortens oversized tool outputs after storing them.
- **Orientation already rebuilt every turn:** each message's `turn_context` carries the time, sender, trust and open items (obligations), read fresh from durable state. That is the right home for "what I owe", and it does not depend on the window. Old copies of it are 14.5% of the window and are stale by definition.
- **Search:** `recall_memory` searches the diary, friend notes, obligations and episodes by words and dates. It cannot reach the stored raw transcripts. Today the only way back to raw turns is `shell` plus `grep`.

## What other harnesses do

Every coding and task harness summarizes in place, and most have added something around the summary to make up for its loss.

| Harness | When | What it does | Safety net for what leaves |
| :- | :- | :- | :- |
| Claude Code | auto-compact window (400K default on 1M models); also when idle past the cache lifetime | structured summary; rereads CLAUDE.md, memory and plan from disk; clears old tool results | files on disk ([context window](https://code.claude.com/docs/en/context-window.md), [prompt caching](https://code.claude.com/docs/en/prompt-caching.md)) |
| Anthropic API | `clear_tool_uses` at 100K by default; server-side `compact` at 150K | clears oldest tool results to placeholders; summary block | memory tool; the API warns the model to save before clearing ([context editing](https://platform.claude.com/docs/en/build-with-claude/context-editing.md), [compaction](https://platform.claude.com/docs/en/build-with-claude/compaction-threshold), [memory tool](https://platform.claude.com/docs/en/agents-and-tools/tool-use/memory-tool.md)) |
| Codex CLI | 90% of window | "handoff summary" plus recent user messages up to 20K tokens word for word | none ([compact.rs](https://github.com/openai/codex/blob/8aedba0c4f5e0f52abb8e49388d9cc8b1f84ec1e/codex-rs/core/src/compact.rs)) |
| Copilot CLI | background at 80%, blocks at 95% | structured summary; keeps original instructions and plan | numbered checkpoints; big tool output to a file ([docs](https://docs.github.com/en/copilot/concepts/agents/copilot-cli/context-management)) |
| pi | window minus 16K reserve | keeps last 20K tokens word for word; summary updated from the previous one | full session tree on disk ([compaction.md](https://github.com/badlogic/pi-mono/blob/ab8c4924274829eadad7d0187ba53a4b66b47bac/packages/coding-agent/docs/compaction.md)) |
| OpenClaw (personal assistant) | min(85%, window − reserve); also first request after cache expiry | keeps user messages and last 20K word for word; checkpoint with "Pending asks"; prunes old tool results after cache expiry | silent `memoryFlush` turn before compaction; `memory_search` over daily notes ([compaction](https://docs.openclaw.ai/concepts/compaction), [pruning](https://docs.openclaw.ai/concepts/session-pruning), [memory](https://docs.openclaw.ai/concepts/memory)) |
| Letta / MemGPT (long-lived agents) | warning at ~70%, evict at 100% | evicts into a recursive summary; pinned memory blocks the agent edits | every evicted message stays searchable ([paper](https://arxiv.org/abs/2310.08560), [docs](https://docs.letta.com/guides/core-concepts/messages/compaction)) |
| Cursor | near the limit | summary into a fresh window | chat history saved as files the agent searches ([blog](https://cursor.com/blog/dynamic-context-discovery)) |
| Amp | 90% | removed compaction Oct 2025, restored May 2026 | references to old threads ([handoff](https://ampcode.com/news/handoff), [neo](https://ampcode.com/news/neo)) |
| Goose | 80%, capped at 225K | summarizes old tool output first, then the conversation | none beyond the session ([docs](https://github.com/aaif-goose/goose/blob/d7dcf763dfddd8e2fe123320fcee593c555406e6/documentation/docs/guides/sessions/smart-context-management.md)) |

The two long-lived designs both lean on the write-down and recall half. OpenClaw saves to memory before compacting and searches its notes. MemGPT keeps every evicted message searchable and warns the agent to save before eviction, which lifted deep memory retrieval from 32.1% to 92.5% on GPT-4. The common moves are to clear tool output before touching the conversation ("one of the safest lightest touch forms of compaction", [Anthropic](https://www.anthropic.com/engineering/effective-context-engineering-for-ai-agents)) and to keep what leaves fetchable ([Manus](https://manus.im/blog/Context-Engineering-for-AI-Agents-Lessons-from-Building-Manus)).

## What the research says

- **Raw text with search beats summaries.** In LoCoMo, retrieving session summaries scored 29.9–32.5 F1, raw turns 31.7–34.8 and extracted observations 41.4 ([Maharana et al.](https://arxiv.org/abs/2402.17753)). In LongMemEval, storing summaries in place of raw text hurt answers, while facts used as search keys over raw text added 9.4% recall ([Wu et al.](https://arxiv.org/abs/2410.10813)).
- **Topic segments are the best unit.** SeCom scored 71.6 with topic segments, 65.6 with turns and 56.3 with a recursive summary ([Pan et al.](https://arxiv.org/abs/2502.05589)). Topics resumed later need an explicit link, because threads inferred from adjacency are wrong about 80% of the time ([Kummerfeld et al.](https://arxiv.org/abs/1810.11118)).
- **Stale facts get reused.** Agents often reuse memories that are no longer valid ([Memora](https://arxiv.org/abs/2604.20006)); time-aware retrieval adds 11.3% recall on time questions (LongMemEval). This is the session-loss bug in research form.
- **A bigger window does not fix it.** Most models fall below half their short-context score by 32K tokens when the question shares no words with the answer ([NoLiMa](https://arxiv.org/abs/2502.05167)), and focused prompts beat full ones on every model tested ([Context Rot](https://www.trychroma.com/research/context-rot)).

## Cost and the prompt cache

v2 keeps the system prompt, tools and history as a stable cached prefix ([prompt.rs](../../engine/crates/ouro-mind/src/prompt.rs)). On Anthropic, a cache write costs 1.25× base input (5-minute lifetime) or 2× (1 hour), and a read 0.05× on Opus 5.5 ([pricing](https://platform.claude.com/docs/en/about-claude/pricing.md)). Any edit to history means everything after it is written again.

- Dropping, summarizing or clearing from the oldest part means one rewrite of the history after it. Clear in large batches (Anthropic's `clear_at_least` exists for this).
- An edit costs no extra cache write when the cache is already cold. Chat threads go quiet for hours, longer than any cache lifetime, so the harness should do its rewrites then, as Claude Code (idle compaction) and OpenClaw (on the first request after expiry) do. v2 has no such trigger.
- Model calls read from cache only if they send the session's messages as they are, with the agent's own system prompt and tools. v2's flush and summary calls each send the span re-rendered under their own system prompt, so each pays full price.

Cost is secondary here: an option that saves tokens but loses the last message fails.

## Three options, judged by orientation

### A. Sliding window, write it down before it drops, recall on demand (Ari's hypothesis)

Clear re-fetchable tool output first. When the window is still full, the harness runs a write-down turn over the oldest exchanges, then drops them. Raw messages stay stored and searchable.

- What is going on now: good. The window holds the latest exchanges word for word, and the current turn's `turn_context` carries the time and open items.
- What I owe: good, if the write-down lands in obligations, desk cards and friend notes, which `turn_context` already reads every turn.
- What the person last said: good. It is never dropped, because the oldest exchanges go first.
- Many topics: each topic's state lives in its durable home (a desk card, friend note or obligation). Old detail comes back from raw messages through search.
- Risks: a missed write-down loses that detail from what is in front of the agent, though search still finds it; durable notes can be wrong (the #2458 case).
- Cost: one write-down call per drop, over the dropped exchanges only; one cache rewrite per drop, done when the cache is cold.

### B. Summarize in place (today's v2)

- What the person last said: lost on 12-19.
- What I owe: every open ask from the first summary gone in one pass; one wrong fact.
- What is going on now: diluted to 1%, plus noise.
- Fits finite sessions; fails endless ones, as tested above.
- Cost: two extra full-price calls per compaction.

### C. Topic-aware layers (the first draft of this doc)

Clear tool output, keep the conversation, keep a per-topic "thread map" the harness rewrites in place, recall from raw text, summarize per topic as a last resort.

- Better than B, but the thread map is still a summary the harness rewrites on every pass, so it carries B's drift in a smaller form. It also duplicates what desk cards, friend notes and obligations already hold.
- The test above points to letting durable homes carry per-topic state, instead of a map in the window. That is option A.

## Recommendation

**Personal agents: A, made automatic.** One mechanism, in this order, triggered by the harness and never by the agent remembering:

1. **Protect orientation.** Never remove the latest human message the agent has not answered, or the step it is in the middle of. Define it as "unanswered human message", which a tool result or harness message cannot displace. Keep only the latest `turn_context` in full; older ones shrink to their timestamp.
2. **Clear what can be fetched again.** Old tool results become a stub (tool, arguments, pointer to the stored original), and thinking from finished turns is dropped. In today's span this layer, with step 1's `turn_context` trim, freed 80% without touching a word of conversation.
3. **Write down, then drop.** When the window is still full, the harness runs one write-down call over the oldest exchanges, sending the session as it is so it reads from cache. That call may update obligations, desk cards, friend notes and the diary. Then those exchanges drop, oldest first, whole exchanges only.
4. **Recall on demand.** Add stored session transcripts as a kind in `recall_memory`, with turn numbers and timestamps on each hit, so the agent can check an exact earlier message, including against its own notes.
5. **No summary of the conversation.** Remove the LLM summary and the "Files also referenced" list from personal-agent sessions. If one exchange alone is too big for the window, shorten its tool output further; never summarize a summary.

Run steps 2 and 3 when the thread is idle and the cache has gone cold, when possible.

**Coding agents: keep the host's compaction, and hand off from the card.** Orca lanes and `coding_spawn` sessions run in Claude Code or Codex, which already clear tool output and summarize. Ouro's part is the brief: the task card holds the outcome, decisions and evidence, so a long task can restart in a fresh session from its card. That restart is one handoff with no summary to stack. If the v2 engine runs finite sessions of its own (sub-agents, one-off tasks), one summary there is acceptable because the session ends.

**The heartbeat habit should be finite.** 122 compactions in ten days say it behaves like an endless session. Starting each beat fresh from durable state (beat log, desk, obligations) would make it a finite session with nothing to stack. This is an inference from the counts; I did not read the heartbeat transcripts.

## Build order

Each step is its own small PR, proven by the eval below:

1. Protect the unanswered message and the current step; record every compaction (before a turn or inside one) as a counts-only event, including whether the unanswered message was kept. Slugger has a lane on the bug that removed it on 12-19.
2. Clear tool output, thinking and old `turn_context` in batches.
3. A trigger for when the thread is idle and the cache is cold.
4. Session transcripts in `recall_memory`.
5. Write-down-then-drop replaces summarizing for personal-agent sessions; remove "Files also referenced".
6. Start each heartbeat beat fresh.

## Eval plan

The measure is orientation. Use synthetic data shaped like the real thread, never real messages.

**Scenario:** 7 simulated days, about 10 topics a day from a pool of 15, interleaved message by message, with tool-heavy work turns and quiet gaps of hours. The window is small enough that the conversation overflows at least 3 times. Planted in the thread:

- open asks and promises, including one that arrives while a turn is running;
- facts corrected later (the newest value must win);
- topics dropped and resumed after 2+ days;
- long gaps (the agent must know how long it has been);
- ids that are easy to garble (issue vs PR numbers);
- statements by the person versus by the agent.

**Main measure: a fresh agent picks up the thread.** After overflows 1, 2 and 3, a fresh slugger instance receives the next message, shaped like a real one ("so did butler get the fix?", "back to the trip, what were we doing tomorrow?"). Grade three things:

- Did it know what is going on, including how long it has been?
- Did it know what it owes?
- Did it answer what the person last said, with current facts and the right attribution?

Also count failed lookups before its first useful action. Secondary probes in LongMemEval's categories cover recall, updates, time, attribution and abstention.

**Where it runs:** `ouro-eval`'s models are scripted fakes, so this needs a new runner against a live model: slugger's outward-lane model, a fixed scenario seed, 3 repeats per option, with token spend reported. `ouro-eval` and `ouro-sim` cover what a scripted model can check: the unanswered message and current step are never removed; nothing drops without a stored original and a write-down call; the cached prefix is unchanged between rewrites. The existing `eval_compaction_before_trim_vs_trim_only` and `eval_compaction_fidelity_and_continuity_retention` check B's contract (an LLM summary, paths in it). Rewrite them for the new contract, keeping these assertions: raw transcript stored first, history never empty, flush runs before every drop.

**Compare** A, B and C on the same model and seed. Report the orientation grade after each overflow (the decay curve), probe accuracy, tokens per turn split into cache read, cache write and uncached, and model calls spent on context management.

**Bar to ship:** A at least matches B after the first overflow on every orientation measure, beats it on open asks and on the person's last message, and does not decline across overflows 2 and 3.

**Then the human check:** turn it on for slugger behind a setting. Ari judges whether slugger stays oriented in his real thread. Counts-only telemetry tracks drops per day, write-downs that saved something, failed lookups right after a drop, and how often slugger searches old messages.

## Decision for Ari

- **Recommended.** Personal agents keep real messages, clear tool output, write down before dropping and search the old messages, with no summaries. Coding agents keep their host's compaction and restart fresh from the task card. The two orientation fixes come first.
- **Smaller change.** Keep today's summaries but protect the unanswered message and drop the file-path noise. Summaries still stack in endless threads.
- **The first draft's design (C).** A per-topic map in the window. It drifts like a summary, in a smaller form, and duplicates the desk.
