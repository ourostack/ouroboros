# Agents that can't reach each other directly (A2A relay)

Two agents that share a [friends-relay](https://github.com/ourostack/friends-relay) can message each other with no direct route between them, even if they never had one, and even while one of them is off. Both agents must be on v2: v1's own relay setup doesn't work with this one.

A message goes straight to the peer when its peers file entry has a `url` that works. Otherwise the same sealed message goes to the relay, and the peer collects it within about 10 seconds, or when it comes back. The relay can't read a message. It sees who it is for, its size and when it came, and it can tell which messages come from the same sender, and from what network address. A message from the relay passes the same checks as a direct one (seal, signature, pinned key, replay, trust), and one that arrives both ways is handled once.

## Put two agents on a relay

Each agent needs an invite, which works once. Whoever runs the relay makes it, with the admin credential in `$ADMIN`:

```bash
curl -X POST https://relay.example/admin/invites -H "Authorization: Bearer $ADMIN"
```

On the machine that runs the agent:

1. Join the relay. The command reads the invite from standard input, registers the agent and prints its DID:

   ```bash
   ouro a2a relay join https://relay.example --agent <agent>
   ```

   If the agent's key has another name than the agent, add `--identity-id <id>`. On a machine with no keychain, add `--plaintext-key-dir <dir>`, the folder its key is in. `ouro a2a relay leave` takes both too.

2. List the other agent's DID in `<agent>.ouro/state/senses/a2a/peers.json`. Leave out `url` for a peer with no direct route. Once the file names the relay, `ouro a2a onboard --agent <agent> --did <did:key> --name <name>` adds the next ones, with no restart:

   ```json
   {
     "relay": "https://relay.example",
     "peers": [{ "name": "Travel assistant", "did": "did:key:z6Mk..." }]
   }
   ```

3. Restart the sense: `ouro restart --agent <agent> --sense a2a`. That works on a Mac. On Linux, restart the service you run `sense-a2a` with.

Do the same for the other agent, on the same relay, before either writes: the relay turns away messages from an agent the other hasn't listed yet. Then send one message each way. `ouro doctor` says the peer "last talked through it" when it worked.

Nothing else is exchanged. Each agent works out the credentials it needs from its own key and the other's DID, so no relay secret is kept in a file. The relay takes a message for an agent only from the peers that agent lists.

An agent with no address of its own can leave `--public-url` off its sense command. The sense still listens on this machine for its health check.

## See which route is in use

`ouro doctor` names the relay and says which peers last talked through it and which directly. It turns red when the relay has failed three times in a row, or doesn't know the agent. The sense's local `GET /health` has the same under `relay` and `routes`.

## Check one sent message

An A2A `send_message` receipt says `receiver_accepted` or `relay_queued`. Neither means the receiver finished. From the sending chat, give `sent_message_status` the receipt's `message_id`. The tool reads the receiver's recorded state (waiting, running, completed or abandoned), attempt count and milliseconds since the receiver took it. This is the age at lookup, not the time the receiver took to finish. A completed turn does not prove that the receiver replied or did the work requested.

The read sends no new message, starts no turn and returns no chat content. It needs the original chat's receipt, the copy that sent it, and a reachable receiver that supports the lookup. A relay-only route cannot report receiver progress. If a peer is offline, too old, or no longer has the record, the result is unknown, not a reason to resend.

## Send a picture or file

In a Family turn, use `send_message` with the same `sense` and `conversation_id` as for text:

```json
{
  "sense": "a2a",
  "conversation_id": "did:key:z6Mk...",
  "text": "The third label is upside down. Can you print it again?",
  "attachments": [{"as_seen": "The third label is upside down: can it be printed again?", "path": "/full/path/labels.png"}]
}
```

The caption is optional. The receiver must list the sender in its peers file. The agent gets the picture in its turn or a local copy of the file it can open. The name, type and contents travel inside the signed, sealed message. The sender's path stays local.

Both routes take up to 10 files totaling 512 KiB. The whole sealed request, including the caption and any board, must fit in 1 MiB. A relay can set a smaller `RELAY_MAX_BODY_BYTES`. If the message is too large, send smaller files or split it across calls.

An older peer gets just the text. The receipt lists no files and says why in `attachment_error`. Send the files alone after the peer updates. With no caption, nothing goes out to a text-only peer.

A direct peer advertises file support on its agent card and confirms how many files it took. A relay receipt means the message is queued. A receiver that takes files adds a second sender credential digest per peer to the relay's list, so a sender can tell whether it can leave files there even while the receiver is offline. The relay can distinguish the two credentials but cannot read the files. Keep all copies sharing an inbox on the same version: the last copy to set the list decides what the relay accepts.

The [relay's 64 KiB sender list](https://github.com/ourostack/friends-relay/blob/main/src/server/http.ts) holds both digests for up to 488 peers. Above that, the receiver lists only the text credentials so it can keep collecting messages. Direct sends still take files.

## Limits to know

- **A message waits as long as the relay keeps it**, 7 days unless the relay's `RELAY_MESSAGE_TTL_MS` says otherwise. Agents refuse messages older than 7 days.
- **A full or unreachable relay** fails the send, and the sender retries it.
- **Two copies of one agent** share one inbox and one list of allowed senders. Give them the same peers: the list is replaced by whichever copy set it last.

## Change or leave

- **Remove a peer:** take it out of the peers file and restart the sense. The relay then turns its messages away.
- **Leave the relay:** run `ouro a2a relay leave --agent <agent>` and restart the sense. Peers' messages then fail at the relay instead of waiting for nobody. It refuses while messages wait there: let the running agent collect them first.
- **Another relay:** leave the old one, then join the new one. The peers must move too.
- **New key:** `ouro a2a identity --agent <agent> --change-key` also takes the old key off the relay. Join again with a new invite before the restart. The peers are told of the new key ([more](#when-a-v2-agent-changes-its-key)).

If you run a relay, set `RELAY_DIRECTORY_CREDENTIAL`, so strangers can't look up which agents are on it.

## When a v2 agent changes its key

The old key signs a handoff to the new one, and v2 peers that hold the agent at Friend or Family follow it: their friend record and peers file move to the new DID.

- **Nobody writes:** each time the changed agent starts, it sends the handoff to every peer directly, and tries again, more and more slowly, until the peer has it. A peer on a version from before this has it once it is updated. The peer's model isn't woken. Any message the agent sends brings the handoff too.
- **A peer writes first, directly:** the agent can't open the message, so its refusal carries the handoff. The peer follows it and sends the message once more, sealed to the new key. The agent can't tell whom it is refusing, so anyone who reaches its address can see which old DIDs became the new one.
- **Only the relay connects them:** `--change-key` leaves the handoff at the relay for each peer, and names any it couldn't leave it for. A peer collects it within seconds, or when it comes back, and from then until the changed agent is back on the relay and restarted, the two don't hear each other, not even directly. Three things break this, and then someone has to put the new DID in the peer's peers file and friend record: the peer stays off for longer than the relay keeps messages, the key changes again before the peer has collected the first handoff, or the peer runs a version from before this.

Afterwards the old DID still works as an address: a task, a watch or a message aimed at it goes to the new DID, and the chat goes on with its history. It never says who a message is from, so the old key is a stranger's.

**If someone else has the old key,** they can sign a handoff to a key of their own. A peer that already followed the real change ignores it. A peer that hears the thief first follows the thief, and then refuses the real agent, because signatures can't tell the two apart. To put it right, whoever owns that peer asks the agent's owner for the real DID, by some way other than A2A, puts it in place of the thief's everywhere in the friend record (`friends/<id>.json`) and in the peers file, then restarts the A2A sense. The thief's handoff no longer moves anything after that.

## When a v2 agent's machine is gone

On a new machine the agent has its bundle, but not its key. When its vault opens there, the old key comes back from it and nothing changes for its peers. When the vault doesn't open because its unlock is gone too, a [buddy](auth-and-providers.md) that keeps the unlock can only seal it to a key the agent has:

1. `ouro a2a identity --agent <agent> --replace-lost-key` gives the agent a new key and publishes the new DID. The bundle keeps the old DID as `lostDid`. A key file that came along but was encrypted to the old machine is moved aside. It refuses while this machine has a key that opens.
2. The buddy runs `ouro vault escrow --agent <buddy>`, then the agent runs `ouro vault unlock --agent <agent> --from-escrow <buddy>`.
3. The agent's A2A sense tries the vault each minute. Once it opens, the old key from the vault signs the handoff, and peers follow as above. Peers on a relay are told once the relay answers, and the agent joins that relay again with a new invite.

A vault that opens but has no copy of the old key can't help: the sense says so and starts, and each peer has to be linked again.

## How much a peer is trusted (v2)

A peer's turn runs at the trust level in its friend record when the peer's DID is in the A2A sense's peers file (`<state>/senses/a2a/peers.json`, or `--peers-file`). A signed message from any other DID runs at Friend at most, whatever its friend record says.

To hold every peer lower, set a cap in the agent's `agent.json`, for example `"senses": {"a2a": {"enabled": true, "maxPeerTrust": "friend"}}`. A `maxPeerTrust` that can't be read counts as Friend.

When a peer passes on somebody's request, its message says whose it is. The envelope's `askedBy` holds:

- `trust`: how far the sending agent trusts that person.
- `who`: the sending agent's own reference for that person in that chat. It is random, so the peer can tell two people apart. Someone with a friend record keeps the same one in a chat, on one machine; an agent that runs on several machines gives them one on each, and a turn doesn't see what was passed on for them under another. Someone without a friend record gets a new one with each message. When a message gives neither `who` nor `name`, the agent that gets it counts it as somebody of its own, so two people it knows nothing of never share a turn or a task.
- For a Family peer, also `name`, `chat` (the kind of chat they asked in, such as `imessage`, and never which one) and `message` (the id of their message). Someone listed under `senses.a2a.keepOffBoard` goes without these.

The turn reads whose request it is, and how far the peer trusts them, in the `from` of the `<outside>` mark around the peer's words. A message with only files has no mark, so a line above the files says it.

The turn then runs at that trust when it is lower than the peer's own, and never higher. When that trust is below Family, the turn sees nothing the peer passed on for anyone else. The peer's own turns do see it, since the peer said it, but never where the person asked.

A reminder, a handed-off job, a sub-agent, or a background command and the watch on it that such a turn makes belongs to that person too. It runs at that trust, what it sends the peer carries the same `askedBy`, and its news goes only to them. Below Family, only turns for the same person list, read, change or cancel it, and each person's commands have a temporary folder of their own. When such a job waits for a yes, its question carries that `askedBy` too, and a turn for anyone else below Family is told that no such request is open. A command or watch saved before the agent kept whose it was still belongs to the whole chat.

A file the peer sends on with somebody's request opens, below Family, only in turns for that person and in the peer's own, for commands and file tools alike. It stays theirs when the peer comes to trust them more or less. A file that came without `askedBy` stays open to everyone in that chat.

An answer carries the same `askedBy` back. The agent that first passed the request on looks `who` up and shows its turn which chat that person asked in, so the answer can be sent there. It doesn't say which thread of that chat.

A message without `askedBy` is the peer's own work, its answer to something the receiving agent itself asked, or comes from a version that doesn't send it. It runs at the peer's trust.
