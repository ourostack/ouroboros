# Stock BlueBubbles helper: uncertain delivery

Relates to #4773. A person first notices a reply never arriving. The
`stock_helper::stock_drop_and_slow_accept_are_indistinguishable_without_a_resend`
test catches the misleading retryable result before that happens: synthetic
typing commands and a reply reach the stock parser as one read, and only its
first command executes.

Ouro reports unknown delivery for a text or attachment server failure without
affirmative refusal evidence. Its existing delivery journal retains the original
part and key. Checking that key reads the original chat; it does not repost a
part that might have been accepted. A uniquely matching sent row can recover the
original receipt, with one post and one reply. A delayed sent receipt, another
send's identical words, multiple matches, or a row outside the original send
window must not authorize a resend.

## What the stock protocol cannot prove

A dropped command and an accepted command awaiting database visibility can
produce the same transaction timeout, subsequent successful command and empty
history queries. None of these observations proves non-acceptance. HTTP request
ordering also does not serialize asynchronous work inside Messages. The synthetic
test preserves both indistinguishable executions: the accepted one eventually
recovers exactly one reply; the dropped one remains uncertain with zero replies,
not falsely reported as recovered.

Safe automatic retry needs a final, per-send non-acceptance acknowledgement that
guarantees the original cannot execute later, or a durable server/helper
idempotency key that deduplicates every execution across retries and restarts.
The REST `tempGuid` is correlation evidence, not a documented durable deduplication
contract. A timeout, a later response and a temporarily missing history row do not
supply the missing signal. This work does not satisfy the dropped-reply
exactly-once proof; #4773 stays open.

## Separate upstream framing contract

The server sends newline-delimited JSON commands over a byte stream. The receiver
must buffer an incomplete line across reads, including splits inside a UTF-8
character; parse and execute every complete line in order; and retain the
remaining partial line. One read may contain any number of commands. Repeated
identical commands are separate commands unless the protocol explicitly
deduplicates their transaction identity. A partial line must not execute, and EOF
must not silently turn it into a complete command.

Read-only source inspection on 2026-12-29 found that helper tag `0.0.21`,
`Messages/MacOS-11+/BlueBubblesHelper/BlueBubblesHelper.m`, truncates a read at
the first `}\n{`. The default-branch rewrite, commit
`1ee57f3fde63f8cc5769d60cfabfe9a06fcc1069`, parses the read as a single JSON
object instead. No framing fix was identified in the open upstream pull requests
or the inspected parser history; that is not proof that none exists elsewhere.
No upstream change, submission, fork, helper installation or Apple-service
execution was performed. The fixture models the stock parser, not a running
Objective-C helper.
