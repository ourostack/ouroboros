A promise said again in passing no longer becomes a second open item. When reflection finds a promise such as "I'll tell you when it's live", it first checks the open promises to the same friend. If one already says the same thing, the new one is stored as closed and points to that one. In the v2 engine's reflection result, `obligations_covered` lists these, along with the open promise each one repeats.

Closing a promise with `track_promise` (`done` or `cancel`) also closes the repeats reflection picked up for that friend. Each repeat gets the note "same promise as <id>", and the tool result lists them in `alsoClosed`. Calling `done` again on a promise that is already closed clears repeats left over from before this change.

A "Promise kept:" line now closes the matching promise to the same friend even when the promise was made in a different session.
