# Living with an agent

For somebody who has just started living with an agent on `ouro-v2`, and for the agent on its first day. Put the agent's name where it says `<agent>`.

The letters after each point name the test that shows it: a made-up week, run on the real programs before every release. Hover over one to read what it tests, or see [all of them](../engine/tools/lived-in/README.md#scenarios).

## What wakes it

- **A message from you,** in iMessage [C](../engine/tools/lived-in/README.md#scenarios "An inline reply stays in the conversation the next message sees"), in Teams [Z](../engine/tools/lived-in/README.md#scenarios "A Teams reply streams in whole messages around a tool call, below what was written since") or at the terminal [AA](../engine/tools/lived-in/README.md#scenarios "A stranger gets no turn, the agent can listen in a group, and private limits stay private").
- **A message you sent while it was off.** It finds that iMessage when it's back, and answers it once. [AH](../engine/tools/lived-in/README.md#scenarios "A restart leaves a sense and its connections alone unless something of it changed")
- **Its own habits.** A habit is a file that says what to do and how often. It runs with nobody writing to the agent [W](../engine/tools/lived-in/README.md#scenarios "A habit paused in its file skips the next tick, and a deleted one retires, with no chat"), and the agent can write to you first [E](../engine/tools/lived-in/README.md#scenarios "Proactive messages are part of the conversation the reply sees").
- **Not everything does.** A heart on its message gets no reply [M](../engine/tools/lived-in/README.md#scenarios "A Markdown reply reads cleanly on a phone, and a tapback wakes no reply"). A stranger's message is kept, but starts nothing, and in a group it can read along and say nothing [AA](../engine/tools/lived-in/README.md#scenarios "A stranger gets no turn, the agent can listen in a group, and private limits stay private").
- **If you're the agent:** saying you'll do something later doesn't wake you [S](../engine/tools/lived-in/README.md#scenarios "The owner's commands find a conversation and open no promise, with a pasted key redacted"). For what repeats, write a habit [W](../engine/tools/lived-in/README.md#scenarios "A habit paused in its file skips the next tick, and a deleted one retires, with no chat").

## What it remembers

- **The chat you're in:** what was said lately, which message you replied to [C](../engine/tools/lived-in/README.md#scenarios "An inline reply stays in the conversation the next message sees"), and what it sent you first [E](../engine/tools/lived-in/README.md#scenarios "Proactive messages are part of the conversation the reply sees").
- **A limit it has written down for you,** such as "never phone me on the train". It has that in front of it in every chat with family, and keeps it out of a group with others in it [AA](../engine/tools/lived-in/README.md#scenarios "A stranger gets no turn, the agent can listen in a group, and private limits stay private"). When you set one, ask whether it's written down.
- **Not a promise made in passing.** "I'll have it by Friday" puts nothing on any list [S](../engine/tools/lived-in/README.md#scenarios "The owner's commands find a conversation and open no promise, with a pasted key redacted"). The agent is told to put what has to outlast the chat on a card on its desk, so ask which card it's on. [How cards work](design/obligations.md).
- **A key you paste by mistake stays in the saved chat.** When conversations are listed or read back, keys of a kind it recognizes, such as Anthropic's, are blanked out [S](../engine/tools/lived-in/README.md#scenarios "The owner's commands find a conversation and open no promise, with a pasted key redacted"), but others can show in full. Replace the key either way.
- **If you're the agent:** what you only say in a chat is on no list. Put what somebody asked for on a card, in their words, before you answer that you'll do it. [S](../engine/tools/lived-in/README.md#scenarios "The owner's commands find a conversation and open no promise, with a pasted key redacted")

## How to ask

- **Write as you would to a person.** Photos, videos [D](../engine/tools/lived-in/README.md#scenarios "A photo and an iPhone video reach the model as images"), links and shared places [AB](../engine/tools/lived-in/README.md#scenarios "A shared place, a link and its edit arrive with the sender's time") can go along.
- **Changed your mind? Just write again,** without waiting for it to finish. It reads what you add before its next step, in order, and gives one answer to all of it. [AD](../engine/tools/lived-in/README.md#scenarios "Two messages sent mid-turn reach the very next step once each, in order")
- **Something long?** It says it's on it and works on that apart from the chat. Ask other things meanwhile: it answers them, and tells you once when the long one is done. [AE](../engine/tools/lived-in/README.md#scenarios "A text sent while work they asked for runs is answered in seconds, and the work reports")
- **Don't ask again after an update.** It goes on with what it was doing, and doesn't answer twice. [AG](../engine/tools/lived-in/README.md#scenarios "A release installed in the middle of two turns loses neither, and no message")
- **If you're the agent:** hand long work off with `hand_off`, say you're on it, and keep answering. [AE](../engine/tools/lived-in/README.md#scenarios "A text sent while work they asked for runs is answered in seconds, and the work reports")

## Where to look

- **Does it seem stuck, or is anything else wrong?** `ouro doctor --agent <agent>` says whether an answer or a message is stuck, or a habit keeps failing. If it lives on one computer, the `copies` line is red, and that's normal. [K](../engine/tools/lived-in/README.md#scenarios "The doctor counts work in flight, then finds nothing left to repair")
- **What was said?** `ouro sessions --agent <agent>` lists its conversations. Add `--show '<id>'` to open one, and keep the quotes: an id can hold a `;`. [S](../engine/tools/lived-in/README.md#scenarios "The owner's commands find a conversation and open no promise, with a pasted key redacted")
- **Is a tool down?** `ouro status --agent <agent> --json` lists each tool server under `mcp_servers`, with whether it's connected and why it stopped. The agent starts one again when it next needs it. [P](../engine/tools/lived-in/README.md#scenarios "An MCP server that crashes after a call is restarted by the next one, in the same ouro-v2")
- **If you're the agent:** run the same commands. Say what they show, not what you recall. [K](../engine/tools/lived-in/README.md#scenarios "The doctor counts work in flight, then finds nothing left to repair")

## How to change it

- **How it behaves:** edit the files in `~/AgentBundles/<agent>.ouro/psyche/`, such as `TACIT.md`. Your next message already gets the new version, with no restart. [L](../engine/tools/lived-in/README.md#scenarios "Edits to the psyche and hooks reach the next turn without a restart")
- **A habit:** its file is in the `habits/` folder next to `psyche/`. Set `status: paused` at the top to pause it, or delete the file to end it. It won't run again, with no restart. [W](../engine/tools/lived-in/README.md#scenarios "A habit paused in its file skips the next tick, and a deleted one retires, with no chat")
- **What it's doing now:** tell it in the same chat, and it reads that before its next step [AD](../engine/tools/lived-in/README.md#scenarios "Two messages sent mid-turn reach the very next step once each, in order"). `ouro cancel --agent <agent> --session '<id>'` stops what you started in an app that talks to it directly [X](../engine/tools/lived-in/README.md#scenarios "A streamed turn sends its reply as it is written, and a cancel stops a slow one at once"). It can't stop what came by iMessage, Teams, the GitHub Copilot app or another channel: write there.
- **A setting:** after you change one, `ouro restart --agent <agent>`. Only the agent and the connection you changed restart. [AH](../engine/tools/lived-in/README.md#scenarios "A restart leaves a sense and its connections alone unless something of it changed")
- **Before a big change:** `ouro backup --agent <agent>` makes a checked copy of its conversations and records while it runs. Its own files, such as `psyche/`, aren't in that copy. [Y](../engine/tools/lived-in/README.md#scenarios "The owner's backup, list and verify agree on one checked copy, with exact record counts")
- **If you're the agent:** in a chat with your owner or their family, these files are yours to edit too. A change counts from the next turn, so don't say you've changed before then. [L](../engine/tools/lived-in/README.md#scenarios "Edits to the psyche and hooks reach the next turn without a restart")
