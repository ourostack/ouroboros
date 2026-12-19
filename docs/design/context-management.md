# Context management for long, many-topic threads

Status: proposal for Ari to decide. Nothing here is implemented.

## tl;dr

1. When a chat gets too long, a model now squashes the old part into one summary. On slugger's real iMessage thread with Ari, that summary kept about 1% of what it replaced, more than half of it was a list of unrelated file paths, it got one fact wrong, and it swallowed Ari's unanswered question.
2. Most of what fills the window is not conversation: tool output, the model's thinking and the background notes the system attaches to every message are 80% of it; the words Ari and slugger actually exchanged are 7%.
3. Better: clear the tool output first (slugger can always reopen it), keep every real message word for word for as long as it fits, and keep one updated line per topic, so ten topics stay ten lines.
4. Whatever leaves the window stays searchable, so slugger looks up the exact old messages instead of trusting a summary. A summary is the last resort and is never summarized again.
5. Recommendation: build this in small steps, the two fixes for Ari's daily pain (lost question, noisy summary) first, each step proven by a test where a fresh agent picks up a synthetic many-topic thread. The alternative is today's summary with those fixes only.

## The jobs

In Ari's words, what a many-topic thread has to do:

- "I ask something, slugger goes off to work, and it still answers what I asked."
- "I come back to the trip two days later and slugger picks up where we left off."
- "When something changed (a date, a plan), slugger uses the new version."
- "What did we decide on Tuesday?" gets the real answer, with who said it.
- "slugger doesn't garble the details": issue vs PR numbers, ids, names.
- "I never have to say 'compact' or 'write that down'."

And for slugger: after any compaction, know what is open in each topic, and be able to get the exact earlier words when they matter.

## What we have today

- **v1** (`src/mind/context.ts`) drops the oldest tool-coherent blocks with no summary. The `beforeTrim` hook it exposes has no production caller, so nothing is saved first ([harness audit, risks 1 and 2](../audits/2026-12-07-harness-core-audit.md)).
- **v2** (`engine/crates/ouro-mind/src/compaction.rs`, [RFC 0001 §4.3](../rfc/0001-ouroboros-v2-rust-engine.md)) runs when the session reaches the soft threshold (0.72 of the window by default), before a turn and between steps inside a turn:
  1. Stores the raw span in `state/sessions/<session>-compaction-<id>.jsonl`.
  2. Runs a silent `beforeTrim` turn allowed only `desk_record_write`, `arc_upsert` and `friend_note_write`.
  3. Asks the model for a summary of the span (Goals, Decisions, Files, Obligations, Unresolved questions), capped at `summary_max_tokens` (2,048).
  4. Appends any file path or obligation id the summary missed ("Files also referenced"), the raw transcript pointer, and the active work frame (`ActiveWorkFrame` in `extract.rs`: objective, latest request, decisions by topic, open questions, promises, next action, and "last verified state", which is the latest tool result of any kind).
  5. Replaces the span with that one message. When two summaries exist, the next pass folds both into one, so slugger mostly reads summaries of summaries.
  6. Above the hard threshold (0.92), shortens oversized tool outputs after storing the originals.

The audit ranked "no summarizing compaction" as risk 1 because every harness it compared shipped one. That drove v2's design. Nobody tested it against a thread like slugger's before it shipped.

## What happened to a real thread

Slugger's iMessage thread with Ari mixes about ten topics a day. It was compacted on 2026-12-19 at 13:31Z: 169 messages, turns 0–798, 418 KB of raw span replaced by one 11.9 KB message. That span held ten topics: word origins, a history question, the broken web search tool, an iMessage threading bug, a vault outage, partial Teams replies, a research paper Ari shared, Butler unable to reach slugger, travel questions, and the npm publishing blocker. This thread has 14 compaction transcripts from 2026-12-15 to 2026-12-19.

What filled the window (bytes of the replaced span, by content block):

| Content | Share |
| :- | -: |
| Tool results | 43.8% |
| Model thinking | 21.6% |
| Per-turn harness context (`turn_context`) | 14.5% |
| Tool calls | 8.5% |
| Slugger's words | 6.0% |
| Two earlier summaries | 4.4% |
| Ari's words | 1.0% |

What the new summary did:

- **Kept little.** The model-written part is 4.4 KB, about 1% of the span. The other 6.9 KB (58% of the message) is the mechanical "Files also referenced" list: about 490 paths, almost all desk cards that appeared in `grep` output and had nothing to do with the thread, including private ones. The model's own "Files" line was cut mid-path.
- **Lost what the earlier summaries had.** The span began with two summaries. The new one dropped from them where Ari was that day, which plans were still undecided, which places not to suggest again, a standing rule about sending source images instead of redrawing them, and the A2A setup details. It reduced the trip to "keep chatting casually about his trip."
- **Got a fact wrong.** It called #2458 "the npm publish fix". #2458 is an issue. Slugger's first act after compaction was `gh pr view 2458`, which failed. The summary copied the wording from slugger's diary, so a summary is only as accurate as the notes it reads.
- **Took the unanswered question with it.** Ari's latest message (11:10Z, "why parked? … where does icelandic come from") and slugger's first step on it (a `desk_search` and its result) were the last three messages of the replaced span. They survived only as a quote in the work frame. The current source protects both the current user turn and the latest step (`select_span`, `compact_mid_loop`). I did not trace why they were removed here: the running daemon may predate that protection, or another path ran. I found no compaction event for it in slugger's daemon logs, although the code emits one for compactions inside a turn.
- **Reported an unrelated "last verified state".** The work frame takes the latest tool result of any kind, which here was a truncated `desk_search` hit about closing three desk cards on 12-13.
- **Got the corrected fact right.** The history answer was corrected mid-thread (1855, not 1874), and the summary kept the corrected date.

This matches the research below: summaries flatten, mix up who said what, and lose more with each pass.

## What other harnesses do

Almost every harness now summarizes in place, and almost all of them have added something around the summary to make up for its loss.

| Harness | When | What it does | Safety net for what leaves |
| :- | :- | :- | :- |
| Claude Code | auto-compact window (400K default on 1M models); also when idle past the cache lifetime | structured summary; rereads CLAUDE.md, memory and plan from disk; clears old tool results | files on disk ([context window](https://code.claude.com/docs/en/context-window.md), [prompt caching](https://code.claude.com/docs/en/prompt-caching.md)) |
| Anthropic API | `clear_tool_uses` at 100K by default; server-side `compact` at 150K | clears oldest tool results to placeholders; summary block | memory tool; API warns the model to save before clearing ([context editing](https://platform.claude.com/docs/en/build-with-claude/context-editing.md), [compaction](https://platform.claude.com/docs/en/build-with-claude/compaction-threshold), [memory tool](https://platform.claude.com/docs/en/agents-and-tools/tool-use/memory-tool.md)) |
| Codex CLI | 90% of window | "handoff summary" plus recent user messages up to 20K tokens kept word for word | none; users report loss compounding over 2–3 compactions ([compact.rs](https://github.com/openai/codex/blob/8aedba0c4f5e0f52abb8e49388d9cc8b1f84ec1e/codex-rs/core/src/compact.rs), [#14347](https://github.com/openai/codex/issues/14347)) |
| Copilot CLI | background at 80%, blocks at 95% | structured summary; keeps original instructions and plan | numbered checkpoints; big tool output goes to a file ([docs](https://docs.github.com/en/copilot/concepts/agents/copilot-cli/context-management)) |
| pi | window minus 16K reserve | keeps last 20K tokens verbatim; summary updated from the previous one | full session tree on disk ([compaction.md](https://github.com/badlogic/pi-mono/blob/ab8c4924274829eadad7d0187ba53a4b66b47bac/packages/coding-agent/docs/compaction.md)) |
| OpenClaw | min(85%, window − reserve); also first request after cache expiry | keeps user messages and last 20K verbatim; checkpoint ≤6K tokens with "Pending asks"; prunes old tool results after the cache expires | silent `memoryFlush` turn 4K tokens early; `memory_search` over daily notes ([compaction](https://docs.openclaw.ai/concepts/compaction), [pruning](https://docs.openclaw.ai/concepts/session-pruning)) |
| Letta / MemGPT | warning at ~70%, evict at 100% | evicts ~30–50% into a recursive summary; pinned memory blocks the agent edits | every evicted message stays searchable ([paper](https://arxiv.org/abs/2310.08560), [docs](https://docs.letta.com/guides/core-concepts/messages/compaction)) |
| Cursor | near the limit | summary into a fresh window | chat history saved as files the agent searches ([dynamic context discovery](https://cursor.com/blog/dynamic-context-discovery)) |
| Amp | 90% | dropped compaction in Oct 2025 because summaries stack, brought it back May 2026 | thread references to read old threads ([handoff](https://ampcode.com/news/handoff), [neo](https://ampcode.com/news/neo)) |
| Goose | 80%, capped at 225K | summarizes old tool output first, then the conversation | none beyond the session ([docs](https://github.com/aaif-goose/goose/blob/d7dcf763dfddd8e2fe123320fcee593c555406e6/documentation/docs/guides/sessions/smart-context-management.md)) |

What recurs: clear tool output before touching the conversation; keep recent turns (and often all user messages) word for word; save to memory before dropping; keep what left the window searchable. Anthropic calls tool-result clearing "one of the safest lightest touch forms of compaction" ([context engineering](https://www.anthropic.com/engineering/effective-context-engineering-for-ai-agents)), and Manus drops page content but keeps the URL so it can be fetched again ([Manus](https://manus.im/blog/Context-Engineering-for-AI-Agents-Lessons-from-Building-Manus)). All of these are coding or task harnesses with one goal per session. None is built for one endless chat with ten topics a day, so that part is ours to design.

## What the research says

- **Summaries are the worst way to keep dialogue.** In LoCoMo, retrieving session summaries scored 29.9–32.5 F1, below raw turns (31.7–34.8) and extracted observations (41.4) ([Maharana et al. 2024](https://arxiv.org/abs/2402.17753)). LongMemEval found that storing summaries or facts in place of the raw text generally hurts answers, while using facts as search keys over raw text adds 9.4% recall and 5.4% accuracy ([Wu et al., ICLR 2025](https://arxiv.org/abs/2410.10813)).
- **Topic segments beat turns, sessions and running summaries.** SeCom, on LoCoMo at a 4K budget: topic segments 71.6, turns 65.6, sessions 63.2, recursive summary 56.3, full history 54.2. Better segmentation gave better answers (69.3 with a GPT-4 segmenter, 61.8 with RoBERTa) ([Pan et al., ICLR 2025](https://arxiv.org/abs/2502.05589)).
- **Guessing threads from adjacency fails.** In a widely used chat corpus whose threads were split apart by heuristics, about 80% of the conversations were missing messages or had extra ones ([Kummerfeld et al., ACL 2019](https://arxiv.org/abs/1810.11118)). I found no segmenter that links a topic resumed hours later to its earlier part, so resumed topics need an explicit link.
- **Dialogue summaries are often wrong.** On average 26.8% of LLM dialogue summaries were factually inconsistent (16% for ChatGPT), and a key difficulty was who did what to whom ([She et al., NAACL 2024](https://arxiv.org/abs/2311.07194)). GPT-4 states plausible inferences as fact ([Ramprasad et al., ACL 2024](https://arxiv.org/abs/2406.03487)). Text passed repeatedly through LLMs drifts toward "attractor" states ([Perez et al., ICLR 2025](https://arxiv.org/abs/2407.04503)). I found no measurement of fact loss per re-summarization pass; one 2026 paper says it is "almost never measured" ([Colaco & Lahjouji](https://arxiv.org/abs/2607.08032)).
- **Stale facts get reused.** Agents frequently reuse memories that are no longer valid ([Memora, 2026](https://arxiv.org/abs/2604.20006)). Time-aware retrieval adds 11.3% recall on time questions (LongMemEval).
- **A bigger window does not fix it.** Most models fall below half their short-context score by 32K tokens when the question shares no words with the answer ([NoLiMa](https://arxiv.org/abs/2502.05167)). Every model Chroma tested did better on a focused ~300-token prompt than on the full ~113K one ([Context Rot](https://www.trychroma.com/research/context-rot)).
- **Self-written memory helps, but is unproven head to head.** MemGPT's warn-then-save design lifted deep memory retrieval from 32.1% to 92.5% on GPT-4 ([Packer et al.](https://arxiv.org/abs/2310.08560)). Anthropic reports +39% for memory tool plus context editing on an internal eval with no stated metric ([blog](https://claude.com/blog/context-management)). No study compares agent-written notes against automatic summaries directly.

## Cost and the prompt cache

v2 lays the prompt out so the system prompt, tools and history are a stable prefix the provider caches ([prompt.rs](../../engine/crates/ouro-mind/src/prompt.rs)). On Anthropic, a cache write costs 1.25× base input (5-minute lifetime) or 2× (1 hour), and a read costs 0.05× on Opus 5.5 ([pricing](https://platform.claude.com/docs/en/about-claude/pricing.md)). Any edit to history means the provider writes everything after the edit again.

- **Appending** writes only the new turn. It is the cheapest per turn, but the window fills.
- **Dropping or summarizing the oldest part** changes the start of history, so all history after the system prompt is written again once. It pays for itself because every later turn is shorter.
- **Clearing tool results** writes again from the first cleared result. Clear many at once (Anthropic's `clear_at_least` exists for this), never a few per turn.
- **Any edit costs no extra cache write when the cache is already cold.** A chat thread goes quiet for hours, longer than any cache lifetime. Claude Code compacts idle sessions, and OpenClaw compacts and prunes on the first request after the cache expires, for this reason ([Claude Code](https://code.claude.com/docs/en/prompt-caching.md), [OpenClaw](https://docs.openclaw.ai/concepts/session-pruning)). v2 has no such trigger today.
- **The compaction calls themselves** read from cache only if they send the session's messages as they are, with slugger's own system prompt and tools, plus an instruction at the end. v2's flush and summary calls each send the span re-rendered as text under their own system prompt, so each pays full input price for the whole span.

## Three options

Criteria for all three: the jobs above; Ari never manages context; facts stay true; cost.

### A. Sliding window, and write it down before it drops

Drop the oldest messages; before each drop, slugger writes anything that matters to the diary, notes or desk.

- Never manage it: fails for slugger. Everything depends on slugger remembering to write, and the audit found that when nobody wired the save step, nothing was saved.
- Many topics: weak. Whatever was not written is gone, with no way back. Topics are not tracked.
- Truth: good for what was written, since it is slugger's own words, checked at the time.
- Cost: cheapest. One cache write per drop, no model call.

### B. Summarize in place (today's v2)

- Never manage it: passes. It is automatic.
- Many topics: fails, as the real thread shows. Ten topics squeezed into one 4 KB summary, then summarized again; the trip shrank to one line, and the pending question went with it.
- Truth: weak. One wrong fact in one pass on real data, consistent with the 16–27% inconsistency rates above.
- Cost: two extra calls per compaction (flush and summary), each paying full price over the whole span, plus the cache write.

### C. Topic-aware layers (recommended)

The harness frees space in a fixed order, from least to most lossy, and stops as soon as the window is back under target:

1. **Clear what can be fetched again.** Old tool results become a one-line stub with the tool, its arguments and a pointer to the stored original. Thinking from finished turns and old `turn_context` blocks go too. In the real span these were 80% of the bytes, and none of it is conversation. It runs in one batch, preferably when the cache is already cold, and never touches the current turn. Job: room without losing anything said.
2. **Keep the conversation word for word.** Every human message and every reply slugger sent stays verbatim. In the real span that was 7%, about 29 KB (roughly 8K tokens) for about a day of chat, so a 200K window holds a few weeks of days like that one (an estimate from this one span). When even that no longer fits, the oldest exchanges leave the window but stay searchable (step 4). Jobs: "what did we decide on Tuesday", no garbled details.
3. **Regroup the work frame by topic.** The active work frame becomes a **thread map**: one entry per topic with a name, a one-line state in slugger's words ("waiting on Ari for the npm code"), the open ask if any, when it was last touched, the turn ranges it covers, and a link to the topic's durable home (a desk card, friend note or obligation) when it has one. It replaces the flat frame and the LLM summary; it is not a third object beside them. On each pass the harness rewrites only the entries for topics in the span and copies the rest unchanged, so nothing is summarized twice and ten topics stay ten entries. Topics untouched for a set time leave the map, stay searchable, and come back when mentioned. Desk cards, friend notes and obligations stay the source of truth; the map points at them. One model call does this, and the same call may write durable notes (today's `beforeTrim` flush folds into it), so compaction costs one call instead of two. Jobs: pick up the trip two days later; answer what was asked.
4. **Search the old conversation.** Add stored session transcripts as a new kind in the existing `recall_memory` tool (it already searches the diary, friend notes, obligations and episodes, with dates), with turn numbers on each hit. The thread map's turn ranges point straight at them. Today the only way back to raw turns is `shell` plus `grep` on the jsonl, and only if slugger knows to try. Jobs: the new version of a changed fact, who said what.
5. **Summarize only what is left.** If one topic's verbatim history alone is still too big, summarize that topic alone, from raw text (never from an earlier summary), keeping who said what ("Ari said …", "slugger told Ari …").

Four fixes that hold under any option, and come first because they are Ari's daily pain:

1. Never remove the latest human message slugger has not answered yet, or the step slugger is in the middle of. Define this as "unanswered human message", not "last message with the user role", which a tool result or harness message can displace.
2. Drop the "Files also referenced" list. The paths are in the raw transcript, and search finds them.
3. Take "last verified state" only from a tool result that verified something, or leave it out.
4. Record every compaction, before a turn or inside one, as a counts-only event: what each step freed, and whether the pending message was kept.

How C does on the criteria:

- Never manage it: passes. The harness does every step. Slugger can edit the thread map or write notes any time, which helps but is not required.
- Many topics: built for it. Topics get their own entries, resumed topics are linked explicitly through the map instead of guessed, and old detail comes back from raw text, which the research favors (SeCom, LongMemEval, LoCoMo).
- Truth: better. Raw text is the source, summaries are per topic and from raw text only, and a wrong map line can be checked against the turns it points to.
- Cost: step 1 needs no model call and one cache write per batch. Step 3 is one model call over the span's conversation (7% of today's span), down from two over the whole span; it reads from cache only if built as described in the cost section. Search adds a tool call when used.

### Why C

- On real data, B lost what makes a many-topic chat work: per-topic state, the pending question and an accurate fact. A loses them unless slugger remembers to write.
- 80% of the window is content that can be cleared and fetched again, so most compactions never need to touch the conversation.
- It matches what the research measures as best (topic segments, raw text with search keys) and what other harnesses converged on (clear tool output first, keep user messages verbatim, keep a searchable store).
- It reuses v2's parts: stored raw transcripts, the work frame, turn numbering, the thresholds and `recall_memory`.

Risks: topics can be assigned wrongly (the map links back to raw turns, and slugger can fix entries); search slugger never uses is a store nobody reads (the map's turn ranges and the tool description must make it the obvious move); a tool result can be cleared before slugger has used it (the current turn is never cleared).

## Build order

Each step is its own small PR, measured by the eval below:

1. The four fixes.
2. Clearing tool output, thinking and old `turn_context`, in batches.
3. A compaction trigger when the thread is idle and the cache has gone cold.
4. Session transcripts in `recall_memory`.
5. The thread map, replacing the work frame and the LLM summary, with the flush folded in.
6. Per-topic summary as the last resort.

## Eval plan

On synthetic data shaped like the real thread, never real messages.

**Scenario:** 7 simulated days, about 10 topics a day from a pool of 15, interleaved message by message, with tool-heavy work turns (most bytes in tool output, as in the real thread) and quiet gaps of hours. The window is set small so compaction runs at least 3 times. Planted in the thread:

- facts stated once and needed days later;
- facts corrected later (the newest value must win);
- open asks left pending across a compaction, including one that arrives while a turn is running;
- topics dropped and resumed after 2+ days;
- ids that are easy to garble (issue vs PR numbers, hashes);
- statements by the human versus by the agent.

**The main measure is a fresh agent doing the real job.** After compactions 1, 2 and 3, a fresh slugger instance gets the next message in the thread, shaped like a real one ("so did butler get the fix?", "back to the trip, what were we going to do tomorrow?"). Grade its reply and its first actions: did it answer the right thing, with the current facts and correct attribution, and how many failed lookups did it make first. Secondary probes, in LongMemEval's categories, cover recall, updates, time, attribution and abstention (asked about something never said).

**Where it runs:** `ouro-eval`'s models are scripted fakes, so the agent-level eval needs a new runner against a live model: the same model as slugger's outward lane, a fixed seed of the scenario, 3 repeats per option, with its token spend reported. `ouro-eval` and `ouro-sim` cover what a scripted model can check: what each step clears, that the pending message and current step stay, that the cached prefix is unchanged between compactions, and that nothing is lost without a stored original. The existing `eval_compaction_before_trim_vs_trim_only` and `eval_compaction_fidelity_and_continuity_retention` check B's contract (an LLM summary, the flush's system prompt, paths in the summary). They will be rewritten for C, keeping the assertions that still apply: raw transcript stored first, history never empty, nothing silently dropped.

**Measures,** for A, B and C on the same model and seed: grade of the fresh agent's reply after compactions 1, 2 and 3 (the decay curve); probe accuracy per category; tokens per turn split into cache read, cache write and uncached; model calls spent on compaction; the share of each compaction freed by step 1 alone.

**Bar to ship C:** at least as good as B on every measure after the first compaction; better than B on resumed topics, changed facts and pending asks; no decline across compactions 2 and 3; cost per turn no higher than B's.

**Then the human check:** turn it on for slugger behind a setting, and Ari reads the thread map on his real thread: does each line say where that topic stands? Counts-only telemetry tracks compactions per day, failed lookups right after a compaction, and how often slugger searches old turns.

## Decision for Ari

Pick one:

- **C, recommended.** Clear tool output first, keep the conversation word for word, keep one line per topic, search old messages instead of trusting a summary. Built in the six steps above, the four fixes first.
- **B with the four fixes.** Keep today's single summary, but stop losing the pending question and drop the file-path noise. Topics still blur together and summaries still stack.
- **A.** Go back to dropping old messages and relying on slugger to write things down first. This needs slugger to remember every time, which "never have to think about it" rules out.
