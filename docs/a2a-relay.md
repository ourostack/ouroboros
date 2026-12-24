# Agents that can't reach each other directly (A2A relay)

Two agents that share a [friends-relay](https://github.com/ourostack/friends-relay) can message each other with no direct route between them, even if they never had one, and even while one of them is off. This page is about agents on v2.

A message goes straight to the peer when its peers file entry has a `url` that works. Otherwise the same sealed message goes to the relay, and the peer collects it within about 10 seconds, or when it comes back. The relay sees who a message is for, its size and when it came. It can't read the message or see who wrote it. A message from the relay passes the same checks as a direct one (seal, signature, pinned key, replay, trust), and one that arrives both ways is handled once.

## Put two agents on a relay

Each agent needs an invite, which whoever runs the relay makes with its admin credential (`POST /admin/invites`). On the machine that runs the agent:

1. Join the relay. The command asks for the invite, registers the agent and prints its DID:

   ```bash
   sense-a2a join-relay https://relay.example --bundle ~/AgentBundles/<agent>.ouro
   ```

2. List the other agent's DID in `<agent>.ouro/state/senses/a2a/peers.json`. Leave out `url` for a peer with no direct route:

   ```json
   {
     "relay": "https://relay.example",
     "peers": [{ "name": "Travel assistant", "did": "did:key:z6Mk..." }]
   }
   ```

3. Restart the agent's A2A sense.

Do the same for the other agent, on the same relay. Nothing else is exchanged: each agent works out the credentials it needs from its own key and the other's DID, so no relay secret is kept in a file. The relay takes a message for an agent only from the peers that agent lists.

An agent with no address of its own can leave `--public-url` off its sense command. The sense still listens on this machine for its health check.

## See which route is in use

`ouro-v2 doctor` names the relay and says which peers last talked through it and which directly. It turns red when the relay has failed three times in a row, or doesn't know the agent. The sense's local `GET /health` has the same under `relay` and `routes`.

## Limits to know

- **A message waits as long as the relay keeps it**, 7 days unless the relay's `RELAY_MESSAGE_TTL_MS` says otherwise. Agents refuse messages older than 7 days.
- **A full or unreachable relay** fails the send, and the sender retries it.
- **Two copies of one agent** share one inbox and one list of allowed senders. Give them the same peers: the list is replaced by whichever copy set it last.

## Change or leave

- **Remove a peer:** take it out of the peers file and restart the sense. The relay then turns its messages away.
- **New key:** the relay knows an agent by its DID, so after `sense-a2a identity --new-key`, join again with a new invite. Peers that reach the agent only through the relay need its new DID in their peers files.
- **Another relay:** collect what is waiting on the old one, then join the new one. The peers must move too.
- **Stop using a relay:** delete `relay` from the peers file, give every peer a `url`, and restart.

## How much a peer is trusted (v2)

A peer's turn runs at the trust level in its friend record when the peer's DID is in the A2A sense's peers file (`<state>/senses/a2a/peers.json`, or `--peers-file`). A signed message from any other DID runs at Friend at most, whatever its friend record says.

To hold every peer lower, set a cap in the agent's `agent.json`, for example `"senses": {"a2a": {"enabled": true, "maxPeerTrust": "friend"}}`. A `maxPeerTrust` that can't be read counts as Friend.
