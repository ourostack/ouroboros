# Obligations

**Rule:** a promise has something keeping it, or it is on the now board, until the agent says how it ended: `kept`, `not_kept`, `moot` or `unknown`. Time never closes one. The agent opens a promise on purpose with `track_promise`, and one that names the work keeping it closes by itself once that work is done. A closed promise is deleted 30 days after it closed.

- `track_promise` is the one way to make a promise. Nothing reads promises said in passing ("I'll text ya when it lands") out of a conversation; automatic reflection, which did, was removed.
- `open` without `due` stores `dueAt` 14 days from now. An older record with no due date is due 14 days after it last changed, and one with no time at all shows as `with no date`.
- The now board lists every open promise that nothing is keeping, however old and whenever it is due, with `nothing is set to keep it` and one line on what to do. One that a card or task is keeping shows once it is overdue or due within two days, and shows as unkept again if that card is cancelled or that task is gone. The list is not capped; each title is cut to one short line. It is on every turn in a chat only Family reads. Elsewhere only a promise to the friend in that chat shows, because one friend's promises are not another's to read.
- When a person asks for something that will outlast the turn, `open` takes their exact `words` and its `steps`. The words must be in a message that person sent; an agent's report of what they said is refused. Such a promise is stored as `asked`. The now board shows it on every turn where only Family reads (elsewhere, only to the person who asked) until each `step` is done, which closes it as `kept`. It has a due date only when one is given.
- `kept_by` names what keeps a promise: a desk card as `track/slug`, or the id of a one-time scheduled task that sends to a chat. Give it to `open`, or `link` it to an open promise. A name that can't keep one is refused with the reason: no such card, a cancelled one, a repeating task, a job monitor, or a task with no chat to send to, whose run would prove nothing. The hourly sweep closes the promise once the card's `status` is `done` or the task has delivered its message, with that as its note and in one diary line. Cards are read from the bundle's own `desk/` and each folder `agent.json` lists under `desks`, archived or not. Nothing guesses a match from a promise's words, for the reasons under [Why](#why).
- The heartbeat (any habit, while no heartbeat is active) flags a promise when it comes within six hours of its deadline and again when it becomes overdue, and once more if the work keeping it falls through. It says when nothing is set to keep it. A steady heartbeat still points to outstanding promises and unanswered chats. Choosing `rest` leaves them open.
- The daemon's hourly upkeep sweep (`ouro_daemon::obligations::sweep`, run by the scheduler) closes the promises whose work is done, moves old intentions and commitments in with the promises, and deletes promises closed more than 30 days ago, timed from the latest of their close and change times.
- `close` takes the `outcome`, stored as the record's `status`: `kept`, `not_kept`, `moot` (it stopped mattering) or `unknown` (the agent cannot tell). Any outcome but `kept` needs a `note` on why, and the reply says to tell the friend. Closing a closed promise corrects its outcome, and the reply says what it replaced. v1 reads all four as closed. A promise closed by its `kept_by` work is `kept`.
- Until 2026-12-22 every close was stored as `fulfilled`, so a cancelled or lapsed promise read as kept. The sweep rewrites those records (the ones with a `cancelledAt`): `moot` or `not_kept` when the note starts with that word or says it lapsed, else `unknown`.
- To push a date back, close the promise as `moot` and open it again with the new `due`.

The numbers live in `engine/crates/ouro-daemon/src/heart/obligations.rs`.

## Why

In April 2026 slugger meant to write an article for the Ouroboros site and kept that as an intention. On 2026-12-19 the sweep closed it as `lapsed`, with no outcome and nobody told, and a search for dropped work found it three days later, eight months after it was made. The same sweep closed 45 intentions that way and about 40 promises a week past due as `not_kept`. So nothing closes on a clock now, `lapsed` is not an ending (a record that has it is open), and an intention or a commitment is a promise like any other.

The rest of this section is why promises are opened on purpose, from 2026-12-19.

On 2026-12-19 slugger's `obligations` table held 66 open promises. 52 were opened on purpose, some in April and May and long dead (a May end-to-end probe, a dozen "think about penguins" test prompts from April). 14 were opened by reflection from "I'll ..." lines in its own messages since 2026-12-16. Those repeated promises it had already tracked ("I'll text ya once the name's ours" beside "Tell Ari when the Anyhoo name is claimed"), and one turned Ari's own words into slugger's promise. Nothing closed a promise unless slugger remembered to, and the newest eight went into every turn with that friend, so each turn started on clutter.

History, checked before this change:

- v1 never opened promises from what the agent said. Its obligations came from explicit tool calls. In May 2026 it stopped showing held items older than 14 days because slugger kept seeing April test prompts three weeks later ([#725](https://github.com/ourostack/ouroboros/pull/725)).
- v2 added reflection-opened obligations on 2026-12-13 (`d52ee7e23`). The duplicates followed, and on 2026-12-19 `7e8192173` added matching to close repeats. Matching text against text is the weak point, as the research below shows, so this design removes the source of the duplicates instead.

What others found:

- **Detecting promises automatically is unreliable.** People labelling the same emails barely agree on what counts as a commitment ([Lampert et al. 2008](https://aclanthology.org/U08-1009/)). The best detectors reach about 86% precision ([Microsoft Smart To-Do](https://arxiv.org/pdf/2005.06282v1.pdf)) and get worse on new text ([Azarbonyad et al.](https://www.microsoft.com/en-us/research/?p=564174)). Spotting that a promise was cancelled scored 0% in email and 16% in chat ([Kalia et al.](https://www.csc2.ncsu.edu/faculty/mpsingh/papers/societal/SCC-13-people.pdf)), which is the failure behind our duplicates.
- **Products that detect promises only suggest a reminder.** Cortana's "I'll send it tomorrow" feature offered a reminder for the person to accept ([Windows blog](https://blogs.windows.com/windowsexperience/2017/02/09/cortana-reminds-important-stuff-even-forget-ask/)). Viva creates a task only when the person clicks "Remind me" ([Microsoft Learn](https://learn.microsoft.com/en-ca/viva/insights/personal/briefing/be-tasks)). ChatGPT and Gemini create reminders only when asked ([OpenAI](https://help.openai.com/en/articles/10291617-scheduled-tasks-in-chatgpt), [Google](https://support.google.com/gemini/answer/15230285)).
- **A date is what lets an open loop rest.** Making a specific plan for an unfinished goal stopped it intruding on other work ([Masicampo & Baumeister 2011](https://pubmed.ncbi.nlm.nih.gov/21688924/)). GTD keeps a commitment trusted by renegotiating it at a weekly review ([GTD](https://gettingthingsdone.com/2020/05/renegotiate-your-commitments/)).
- **Closing by itself needs a warning, and even that loses things.** GitHub's stale bot warns a median 7 days before it closes an issue, and skips items waiting on someone ([Wessel et al. 2019](https://users.ime.usp.br/~gerosa/papers/BotSE2019.pdf)). Linear does not auto-close an issue that has a future due date ([Linear](https://linear.app/docs/archive-issues)). Until 2026-12-22 a promise closed itself a week past due with a diary line as the notice, and nobody read the notice.
- **Show only what is due.** OpenClaw's heartbeat includes only tasks that are due ([docs](https://docs.openclaw.ai/heartbeat)). Claude Code loads a bounded slice of its memory each session ([docs](https://code.claude.com/docs/en/memory)).

Ari's principles decide the rest: the fewest moving parts (one way in, one sweep), net fewer lines, prompting instead of gates (the turn shows what is due or unkept; nothing blocks), closed promises do not pile up, and the agent never has to think about the mechanism (dates default, closing happens on its own).

The 14, 2 and 30 day numbers are judgement. Viva also uses a 14-day window. Change them if a real promise is lost or clutter comes back.

## Left out

- No tool writes cares or episodes any more (`arc_upsert` and `record_episode` are gone). Existing ones stay readable through `recall_memory` and `arc_query`.
- A check before sending ("you said 'I'll ...', track it?") would catch promises the agent forgets to track. Add it only if forgotten promises show up in practice.
