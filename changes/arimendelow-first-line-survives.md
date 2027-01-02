In a one-to-one chat, writing a first line no longer holds up the answer. While that line is being written, the agent makes its look-ups and asks for its next step, and a line that never comes holds nothing back. A note, a hand-off or anything else that changes something still waits a moment for a line that has begun, since that line may be the whole answer.

A first line that is being written now goes out even when the agent's other reply turns out to be only a look-up, a note or a hand-off. Before, it was thrown away and the person waited for a second one. It is still dropped when an answer reaches them first.

A first line that the agent gave up on now leaves a `word_request` row in `daemon_events`, saying how long it ran.
