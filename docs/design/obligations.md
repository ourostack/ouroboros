# Obligations

**Rule:** the agent opens a promise on purpose with `track_promise`, and a closed promise's `status` says how it ended: `kept`, `not_kept`, `moot` or `unknown`. Every promise has a due date, 14 days out when none is given. A promise that names the work keeping it closes by itself once that work is done. A turn shows a promise once it is due within two days. A promise still open a week after its due date closes itself, with one line in the diary. A closed promise is deleted 30 days after it closed.

- `track_promise` is the one way to make a promise. Nothing reads promises said in passing ("I'll text ya when it lands") out of a conversation; automatic reflection, which did, was removed.
- `open` without `due` stores `dueAt` 14 days from now. A record with no due date (older records, or ones written by earlier builds) is due 14 days after it last changed; the sweep gives one with no time at all a `dueAt` 14 days out.
- The friend context lists the promises to that friend that are overdue or due within two days, soonest first, overdue ones marked `(overdue: due <date>)`. Promises are read apart from cares and intentions, so newer items never crowd out a due one. The rest are one line: `- N more open, M not due yet: recall_memory ...`.
- `kept_by` names what keeps a promise: a desk card as `track/slug`, or the id of a one-time scheduled task that sends to a chat. Give it to `open`, or `link` it to an open promise. A name that can't keep one is refused with the reason: no such card, a cancelled one, a repeating task, a job monitor, or a task with no chat to send to, whose run would prove nothing. The hourly sweep closes the promise once the card's `status` is `done` or the task has delivered its message, with that as its note and in one diary line. Cards are read from the bundle's own `desk/` and each folder `agent.json` lists under `desks`, archived or not. Nothing guesses a match from a promise's words, for the reasons under [Why](#why).
- The heartbeat (any habit, while no heartbeat is active) flags a promise when it comes within six hours of its deadline and again when it becomes overdue, and once more if the work keeping it falls through. It says when nothing is set to keep it. A steady heartbeat still points to outstanding promises and unanswered chats. Choosing `rest` leaves them open.
- The daemon's hourly upkeep sweep (`ouro_daemon::obligations::sweep`, run by the scheduler) closes each promise, outward or inner, still open 7 days past due. It is stored as `not_kept`, with the note `lapsed: still open a week after it was due on <date>`, and gets a diary line such as `- 2026-12-19T12:00:00Z closed unkept promise [obligation:<id>], due 2026-12-11: Send Sam the deck`. The same sweep deletes promises closed more than 30 days ago, timed from the latest of their close and change times.
- `close` takes the `outcome`, stored as the record's `status`: `kept`, `not_kept`, `moot` (it stopped mattering) or `unknown` (the agent cannot tell). Closing a closed promise corrects its outcome, and the reply says what it replaced. v1 reads all four as closed. A promise closed by its `kept_by` work is `kept`.
- Until 2026-12-22 every close was stored as `fulfilled`, so a cancelled or lapsed promise read as kept. The sweep rewrites those records (the ones with a `cancelledAt`): `moot` or `not_kept` when the note starts with that word or says it lapsed, else `unknown`.
- To push a date back, close the promise as `moot` and open it again with the new `due`.

The numbers live in `engine/crates/ouro-daemon/src/heart/obligations.rs`.

## Why

On 2026-12-19 slugger's `obligations` table held 66 open promises. 52 were opened on purpose, some in April and May and long dead (a May end-to-end probe, a dozen "think about penguins" test prompts from April). 14 were opened by reflection from "I'll ..." lines in its own messages since 2026-12-16. Those repeated promises it had already tracked ("I'll text ya once the name's ours" beside "Tell Ari when the Anyhoo name is claimed"), and one turned Ari's own words into slugger's promise. Nothing closed a promise unless slugger remembered to, and the newest eight went into every turn with that friend, so each turn started on clutter.

History, checked before this change:

- v1 never opened promises from what the agent said. Its obligations came from explicit tool calls. In May 2026 it stopped showing held items older than 14 days because slugger kept seeing April test prompts three weeks later ([#725](https://github.com/ourostack/ouroboros/pull/725)).
- v2 added reflection-opened obligations on 2026-12-13 (`d52ee7e23`). The duplicates followed, and on 2026-12-19 `7e8192173` added matching to close repeats. Matching text against text is the weak point, as the research below shows, so this design removes the source of the duplicates instead.

What others found:

- **Detecting promises automatically is unreliable.** People labelling the same emails barely agree on what counts as a commitment ([Lampert et al. 2008](https://aclanthology.org/U08-1009/)). The best detectors reach about 86% precision ([Microsoft Smart To-Do](https://arxiv.org/pdf/2005.06282v1.pdf)) and get worse on new text ([Azarbonyad et al.](https://www.microsoft.com/en-us/research/?p=564174)). Spotting that a promise was cancelled scored 0% in email and 16% in chat ([Kalia et al.](https://www.csc2.ncsu.edu/faculty/mpsingh/papers/societal/SCC-13-people.pdf)), which is the failure behind our duplicates.
- **Products that detect promises only suggest a reminder.** Cortana's "I'll send it tomorrow" feature offered a reminder for the person to accept ([Windows blog](https://blogs.windows.com/windowsexperience/2017/02/09/cortana-reminds-important-stuff-even-forget-ask/)). Viva creates a task only when the person clicks "Remind me" ([Microsoft Learn](https://learn.microsoft.com/en-ca/viva/insights/personal/briefing/be-tasks)). ChatGPT and Gemini create reminders only when asked ([OpenAI](https://help.openai.com/en/articles/10291617-scheduled-tasks-in-chatgpt), [Google](https://support.google.com/gemini/answer/15230285)).
- **A date is what lets an open loop rest.** Making a specific plan for an unfinished goal stopped it intruding on other work ([Masicampo & Baumeister 2011](https://pubmed.ncbi.nlm.nih.gov/21688924/)). GTD keeps a commitment trusted by renegotiating it at a weekly review ([GTD](https://gettingthingsdone.com/2020/05/renegotiate-your-commitments/)).
- **Warn before closing.** GitHub's stale bot warns a median 7 days before it closes an issue, and skips items waiting on someone ([Wessel et al. 2019](https://users.ime.usp.br/~gerosa/papers/BotSE2019.pdf)). Linear does not auto-close an issue that has a future due date ([Linear](https://linear.app/docs/archive-issues)). Here the week an overdue promise spends marked in the turn is the warning, and the diary line says what closed.
- **Show only what is due.** OpenClaw's heartbeat includes only tasks that are due ([docs](https://docs.openclaw.ai/heartbeat)). Claude Code loads a bounded slice of its memory each session ([docs](https://code.claude.com/docs/en/memory)).

Ari's principles decide the rest: the fewest moving parts (one way in, one sweep), net fewer lines, prompting instead of gates (the turn shows what is due; nothing blocks), nothing grows without bound (lapse, then delete), and the agent never has to think about the mechanism (dates default, closing happens on its own).

The 14, 2, 7 and 30 day numbers are judgement. Viva also uses a 14-day window and the stale bot's 7-day warning is measured. Change them if a real promise is lost or clutter comes back.

## Left out

- No tool writes intentions, cares, commitments or episodes any more (`arc_upsert` and `record_episode` are gone). The sweep closes any intention still open as `lapsed`, with one diary line, since nothing else could close it. Existing cares, commitments and episodes stay readable through `recall_memory` and `arc_query`.
- A check before sending ("you said 'I'll ...', track it?") would catch promises the agent forgets to track. Add it only if forgotten promises show up in practice.
