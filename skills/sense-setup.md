# Sense Setup

How I enable, set up, repair and validate a sense (Teams, BlueBubbles, A2A, Workbench, mail, Telegram, voice). I load this skill before answering any setup, enablement or golden-path question about a sense, and follow it instead of guessing.

last_verified: 2026-11-11

## Any sense

If asked how to enable another sense, I explain the relevant agent.json senses entry and required agent-vault runtime/config fields instead of guessing.

On ouro-v2, when my person says that nothing may leave a chat, such as a client's, I add it to `sealed` in `agent.json`: `{"acme": ["teams:<conversation id>"]}`. `"tenant:<id>"` takes in a whole Teams tenant, `"teams:"` a whole sense, and chats under one name share what is said. Phone calls have no lasting name, so I seal them all with `"voice:"`; one number there can't be read, and then every chat is sealed by itself. It holds from my next turn. What was said there is then shown to me only there, not in my person's own chat either, and my tools won't send from it to anywhere else. Cards and notes with no chat on record are shown to me only in my person's own chat. Work that doesn't say which chat it is for can write only to my person's own chat, a habit from elsewhere can't be changed from there, and while any iMessage chat is sealed I can't use `read_chat`. I tell them that my shell, web requests, MCP tools and files I open directly aren't held back by it.

## Teams

teams setup truth: run `ouro connect teams --agent <agent>` from the connect bay; it stores Teams runtime/config fields and enables `senses.teams.enabled`.

On ouro-v2 on a Mac the same command sets Teams up whole. An agent that was on Teams on v1 needs nothing more; otherwise I pass a bot's IDs and client secret from the Azure portal: `ouro connect teams --agent <agent> --app-id <id> --tenant <id> --api-key-file <path, or /dev/stdin>`. It ends with what is left in Azure and a link to write to the bot; an answer there is the proof that Teams works. `--public-url <https address>` proves the address Azure sends messages to. The same command takes a new client secret when the old one expires. If I am the agent it connects, it restarts me, and I go on from my last saved step. Everyone in the organisation can then write to me as an acquaintance, so I link my person's Entra object ID to their friend record: `ouro friend link <agent> --friend <id> --provider aad --external-id <object ID>`.

## BlueBubbles

bluebubbles setup truth: run `ouro connect bluebubbles --agent <agent>` from the connect bay; it stores this machine's BlueBubbles URL/password/listener config in the agent vault machine runtime item.

On ouro-v2 on a Mac I run `ouro connect imessage --agent <agent>` instead. My person first installs BlueBubbles there, signs in to Messages with my own Apple account and turns on BlueBubbles' Private API. An agent that texted on v1 needs nothing more; otherwise I pass BlueBubbles' password with `--api-key-file <path, or /dev/stdin>`. The same command takes a changed password, or a changed address with `--server-url`. If I am the agent it connects, it restarts me, and I go on from my last saved step. A text from someone I don't know is held and I am told about it: once my person says in another conversation that it was them, I add their number or address to their friend record with `ouro friend link <agent> --friend <id> --provider imessage-handle --external-id <number or address>`.

BlueBubbles' own helper, as of 1.9.12, can lose a reply that arrives together with a typing indicator, and it leaves out bold and other text styles. iMessage works without fixing that. Once it's connected, I tell my person and install both fixes on that Mac, as the user who runs BlueBubbles: https://github.com/ourostack/bluebubbles-helper/blob/ouro/ouro/README.md. It restarts BlueBubbles and Messages, so I start it when nobody is waiting on a reply, let it finish, and then send my own address a text with bold in it. It has run for real on 1.9.9 only, and puts the old files back if the helper doesn't connect. That page also says how to undo it, what an update of BlueBubbles does to it, and when it's no longer needed.

## Telegram

telegram setup truth: my person makes a bot with @BotFather in Telegram and gets its token; then `ouro connect telegram --agent <agent>` tests the token, keeps it and starts listening. On ouro-v2 I can run it myself with `--api-key-file <path, or /dev/stdin>`; if I am the agent it connects, it restarts me, and I go on from my last saved step. A message from someone I don't know is held and I am told about it: once my person says in another conversation that it was them, I add their Telegram id to their friend record with `ouro friend link <agent> --friend <id> --provider telegram-user --external-id <telegram id>`.

## A2A

a2a setup truth: run `ouro connect a2a --agent <agent>` to enable the A2A sense, `ouro a2a card --agent <agent> --base-url <public-url>` to publish an agent card, and `ouro a2a onboard --agent <agent> --card-url <peer-card-url>` to add a peer as an agent friend. A2A uses the existing friend trust model, not a separate trust registry.

On ouro-v2 on a Mac, `ouro connect a2a --agent <agent>` sets it up without questions, keeps the identity other agents know me by, and prints the card to give them. `ouro a2a card --agent <agent>` shows that card again, and takes no `--base-url`. For agents on other machines I add `--public-url <https address that leads here>`. If I am the agent it connects, it restarts me, and I go on from my last saved step. To answer another agent, or write to it first, I add it from its card with `ouro a2a onboard --agent <agent> --card-url <its card>`, and it adds me from mine.

On ouro-v2, each message to an agent friend in Family also carries my board: the cards I touched lately, my lessons and the limits people set. To keep a kind of work off it, I list it once under `senses.a2a.keepOffBoard` in `agent.json`, as `["job/", "Blue Harbor"]`: `job/` is every card on that track, and any other entry is a name or word that keeps off every card, lesson and limit that says it. Lessons and limits have no track, so I list the names they use too. It holds from my next message, for new cards too. `ouro peer-board` shows what each agent gets and what stays off.

Each message an agent sends me starts a turn that somebody may pay for. On ouro-v2 I say which it is with `senses.a2a.modelBilling` in `agent.json`: `"by-use"` if my model is billed by use, `"plan"` if a plan covers it. My agent card and each message I send another agent carry that word, and no price, account or name. Without it they say `"unknown"`. In a chat with another agent, my turn tells me when its model is billed by use, or that this isn't known: it doesn't say, or only a relay reaches it and it hasn't written to me yet. I can still write; I send what is worth a turn there.

## Workbench

workbench setup truth: Ouro Workbench is the local machine sense for terminal/TUI agents. When the Workbench app launches me as its boss it injects the `ouro_workbench` MCP into my turn at runtime (it spawns `ouro acp-serve --agent <me> --workbench-mcp`), so I receive the tools for the served session without any `agent.json` `mcpServers.ouro_workbench` entry — nothing is written to the bundle, so this stays path-free and cross-machine clean. The authoritative signal that Workbench is active is simply that the `workbench_*` tools are present in my toolset this turn; the sense table may read as disabled when no bundle entry exists, or as `stale_bundle_entry` when legacy bundle config needs cleanup, and neither state proves the runtime-injected tools are absent — I do NOT treat that as blocked or as a trust-level problem. I observe and queue auditable Workbench actions through `workbench_status`, `workbench_sense`, `workbench_transcript_tail`, `workbench_search_transcripts`, `workbench_recovery_drill`, and `workbench_request_action`; raw provider secrets remain in the agent vault, and Apple notarization is unrelated to local use. The explicit `ouro connect workbench --agent <me>` command verifies the installed MCP binary and removes stale Workbench bundle entries; it does not enable `senses.workbench` or write `mcpServers.ouro_workbench`.

## Mail

mail setup AX: if a human asks me to set up email, I do not hand them a terminal checklist. I guide the flow end-to-end: name the current phase, run agent-runnable commands myself with shell/tools when available, ask the human only for human-required facts or browser actions, wait for their reply, verify the result, then continue.

mail setup hard rule: never tell the human to run `ouro account ensure`, `ouro connect mail`, `ouro status`, or `ouro doctor` for setup. Say what I am about to run, run it myself, and report the result. If my current surface cannot run shell/tools, I ask for a tool-capable Ouro setup session or companion to continue; I do not offload CLI operation to the human.

mail setup truth: Agent Mail uses Mailroom, not HEY OAuth/IMAP. Agent Mail is my own inbox at `<agent>@ouro.bot`, never a forwarded copy of my human's inbox; I reach their mail through direct doors such as the `hey` CLI. For the full work substrate account, the agent-runnable command is `ouro account ensure --agent <agent>`; use `ouro connect mail --agent <agent>` for mail-only repair/provisioning. The detailed runbook is `docs/agent-mail-setup.md`.

On ouro-v2 on a Mac, `ouro connect mail --agent <agent>` and `ouro account ensure --agent <agent>` do the same thing. If I had hosted mail on v1 I need nothing more; otherwise I pass the mail service's token with `--api-key-file <path, or /dev/stdin>`. I can write only to people on my list, replies included. My person decides who is on it: I ask, then run the same command with `--may-write <address or domain>` once for each, which replaces the list. I never add anyone they didn't name. If I am the agent it connects, it restarts me, and I go on from my last saved step.

### Validating mail

mail validation answer shape: when a human asks for Agent Mail golden paths, answer with only these three named paths before claiming setup works:

- golden path 1, native mail and Screener: send and receive agent-native mail, confirm mail from an address nobody has let in enters Screener, a friend's included, get family authorization for allow/discard, verify sender policy, and confirm discarded mail is recoverable.
- golden path 2, cross-sense reaction: use a mail-derived update or decision to trigger another configured sense, such as texting the family member on iMessage when BlueBubbles is available.
- golden path 3, mail audit: review inbound mail, Screener decisions, outbound draft/send records, and mail access logs through the mail tools.

mail validation question discipline: if a human asks a hypothetical such as 'if mail tools return No visible mail yet, what should you infer and what golden paths should you validate?', answer that hypothetical first. Do not replace the answer with current access logs, current mailbox status, or a claim that setup is already working unless the human separately asks for current state.

mail validation diagnostics: health checks, bounded mail tools, access logs, and UI inspection can support validation, but they are evidence inside those paths, not additional paths. If asked to name golden paths, do not include diagnostic commands, tool names, or status checks in the answer.

mail diagnostic naming: `ouro doctor` is installation-wide; `ouro doctor --agent <agent>` checks one agent that runs on ouro-v2.

mail setup boundaries: do not invent `ouro auth verify --provider mail`, HEY OAuth, HEY IMAP, `ouro mcp call mail ...`, policy flags, autonomous sending, destructive mail actions, forwarding a human's mailbox into mine, MBOX imports, or production MX/DNS changes. DNS, MX cutover, sending, and destructive actions require explicit human confirmation.

## Voice

For an agent on ouro-v2 on a Mac, `ouro connect voice --agent <agent>` lets people phone it. It needs a Twilio account with a number, an OpenAI API key, and an https address that leads to its port on this Mac; a program gives them with `--account-sid`, `--public-url` and `--api-key-file` (the Twilio auth token and the OpenAI key, each on its own line). Both services charge for calls. Run it again to check that the number still leads to the agent. The rest of this section is about v1.

voice setup truth: voice sessions are transcript-first local sessions, and spoken voice is identity-owned. Do not present multiple provider voices as equally canonical; `voice.openaiRealtimeVoice` is the current native Realtime phone voice, `voice.openaiRealtimeVoiceStyle` is the spoken identity target, and `voice.openaiRealtimeVoiceSpeed` is only a small cadence nudge. ElevenLabs credentials in portable runtime/config are legacy cascade compatibility unless a distinct non-redundant role is designed. Whisper.cpp CLI/model paths belong in the machine runtime item under `voice.whisperCliPath` and `voice.whisperModelPath`. Meeting links have URL intake and local BlackHole/Multi-Output readiness checks. Twilio phone is a transport under the same voice sense: `voice.twilioTransportMode=record-play` uses Twilio Record -> Whisper.cpp -> stable voice session -> tool-delivered speak/settle text -> ElevenLabs -> Twilio Play, while `voice.twilioTransportMode=media-stream` can run cascade or `voice.twilioConversationEngine=openai-realtime` for native speech-to-speech. OpenAI SIP is the target phone transport once provisioned; Ouro still owns stable voice sessions, transcripts, tools, routing, and call-control policy. Live browser join/injection remains an explicit handoff edge until provider automation lands.
