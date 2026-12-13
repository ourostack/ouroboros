On the v2 engine, reflection turns a finished stretch of conversation into an episode without a model call: a short summary, the decisions made, outcomes backed by a successful tool result or a `Verified:` line, the people involved, the promises still open, a salience score, and the session, turns and times it came from. Small talk produces no episode. With a model on the inner lane, reflection asks it for the summary and further claims, keeps only the claims that quote or cite a turn of that stretch, and lists the others with the reason each was rejected; if the provider is down or the reply is unusable, the episode keeps its model-free draft.

Reflection lists every promise in the stretch, whoever owes it, with the words and turn it came from, its due date when one was given, and whether a later `Promise kept:` line closed it.

Episodes are stored in v1's episode shape and linked to friends by friend id, so `recall_memory` and friend context find them. Each memory is stored once: reflecting the same turns again, or the same content under other turn numbers or ids, stores nothing new.

Reflection can propose a one-line addition to TACIT.md for a lesson family-trust people corrected the agent on in at least two episodes, and to LORE.md for a turning point a model judged critical in a family conversation, which only the owner may approve. Each proposal is a diff in the file's own style that lists the episodes behind it. A lesson the files already hold, or a line that would push a file past its size limit, is held back with the reason. Reflection never writes either file itself.

Nothing calls reflection yet: running it when a session ends and storing its episodes comes in a follow-up change.
