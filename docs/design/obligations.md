# What people ask for

**Rule:** what somebody asks for that outlasts the turn lives on a desk card and nowhere else: in their own words, with a step for each thing they asked. When it's asked again, the agent goes back to that card.

- The card goes in the desk in the asker's name if the agent has access to one, otherwise in the desk of whoever they're asking through.
- In a guest's chat the agent can't reach a desk, so it uses `schedule_task` to check on the ask.
- When a message is about an open card, the now board shows that card (`engine/crates/ouro-daemon/src/proprioception/related.rs`). In a chat only Family reads, the board also lists the open cards with no running session, scheduled task or watch: the four untouched longest, and how many more there are. If it can't read a desk or tell what is running, it says so.
- A session, scheduled task or watch counts for each card it names in full, as `track/slug`.

## Older records

Until December 2026 the agent kept a separate list of promises and asks with `track_promise`. Each ask was written there and on a card, and the two disagreed. Its records stay in the `obligations` table. Nothing adds to, changes, closes or deletes them, except that the daemon's hourly sweep still moves v1's `intentions` and `commitments` into that table when they're imported. `ouro-v2 obligations` and `recall_memory` read them as history.

A `Promise-Step:` line in an older hand-off, scheduled task or watch is ordinary text now. A note from another machine's older copy may still say which steps its watch covers. That part is ignored.

## Why nothing guesses at asks

The harness doesn't read asks or promises out of a conversation. It did for six days in December 2026, and the results repeated what the agent had already written down and once turned a person's words into the agent's promise. Others found the same: people labelling the same emails barely agree on what counts as a commitment ([Lampert et al. 2008](https://aclanthology.org/U08-1009/)), and spotting that a promise was cancelled scored 0% in email and 16% in chat ([Kalia et al.](https://www.csc2.ncsu.edu/faculty/mpsingh/papers/societal/SCC-13-people.pdf)).
