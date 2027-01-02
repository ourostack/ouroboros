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

## Fictional log comparison, reviewed 2027-01-02

The custom framing work has since shipped separately in
`ourostack/bluebubbles-helper`; #4788 has merged. Neither is rebuilt here.
The remaining comparison starts at
[#4773, comment 8239953847](https://github.com/ourostack/ouroboros/issues/4773#issuecomment-8239953847).

At the immutable stock helper revision
`2163c5aa39e56077d2f3e510808ac20b0703843b`,
[`NetworkController.m:97-104`](https://github.com/BlueBubblesApp/bluebubbles-helper/blob/2163c5aa39e56077d2f3e510808ac20b0703843b/Messages/MacOS-11%2B/BlueBubblesHelper/NetworkController.m#L97-L104)
logs the decoded read before dispatch.
[`BlueBubblesHelper.m:166-185`](https://github.com/BlueBubblesApp/bluebubbles-helper/blob/2163c5aa39e56077d2f3e510808ac20b0703843b/Messages/MacOS-11%2B/BlueBubblesHelper/BlueBubblesHelper.m#L166-L185)
cuts at the first `}\n{`, logs the retained prefix, and then parses it.
The second log is **not** an execution or delivery acknowledgement.

The test-only `stock_helper::captured_reads` comparison models these two
operations with fictional bytes and a recording-only sink. With complete,
correctly paired captures of the known source, a unique exact transaction and
payload after the retained command is distinguishable from a standalone send
that is parsed but whose completion is held. Only the first command in a combined
read reaches the sink. The standalone send completes once when explicitly
released; comparison never executes a command.

Missing records, truncation, unknown capture completeness or source, unpaired
parser records, repeated captures, duplicate/conflicting transactions, text-only
matches and incomplete/split UTF-8 reads all remain unknown. These are independent
controls with undamaged positive twins, not evidence from real logs. The existing
REST comparison still proves that timeout, later success and empty history alone
cannot distinguish the two executions.

**Boundary:** this is a Rust source model, not execution of the Objective-C
receive path or an installed helper. Completeness, source identity and record
pairing are supplied by the fictional harness, not certified by stock log lines.
There is no live capture or attribution mechanism here. A drop in one captured
read does not prove that the exact intent was never written on another connection
or executed elsewhere; parsed input does not prove acceptance or delivery.
No production behavior, automatic resend or recipient trial is added.

**Separate hold, reviewed 2027-01-02; look again by 2027-01-03T12:30Z:**
the installed stock-helper and authorized test-recipient comparison remains
unstarted. The issue identifies `v2-2.0.50` and `v2-2.0.51` as the release pair;
neither was installed or tried in this comparison. Next, establish a trustworthy
complete capture with exact per-send attribution across all writes/connections,
or final non-acceptance/durable deduplication, before proposing any retry. The
separate installed trial still requires its authorized disposable setup and
recipient; it is not staged by this work. #4773 remains open.
