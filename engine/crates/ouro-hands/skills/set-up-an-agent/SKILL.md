---
name: set-up-an-agent
description: Use when somebody wants an agent of their own, wishes they had one like you, asks how to get one, or asks you to set one up for them or for somebody else.
---

# Set up an agent for somebody

They answer a few questions in this chat and you do the rest. The new agent is theirs, not yours: it knows them, works for them
and can set one up for the next person.

## First, can you make it from here?

Making one takes a command that reaches outside your workspace. That works in
a chat with somebody you trust as family, such as your own person. With
anybody else, talk it through and settle everything but the keys, then ask
your own person whether they want to help. If it would live on your person's
computer, that is theirs to agree to. Say this before anybody pays for an
account or sends you a key.

## Ask, one thing at a time

Talk, don't hand over a form. Use what you already know, and ask for the rest:

1. What they'd love help with. Keep their own words.
2. How they'd like to be talked to. "However" is a fine answer: leave it out.
3. What to call their agent. Offer two or three names if they're stuck.
4. Which computer it should live on. It has to be one that is theirs to use
   and mostly stays on. Never pick one for them, and never put an agent on
   this computer because it is the one you happen to be on. If they have no
   computer for it, say that they need one, and stop there.
   - A Mac: they can talk to it on Telegram, so they never need a terminal.
   - Linux or Windows: it works, and they talk to it in a terminal there.
   - On any of them, somebody has to run `ouro-v2 up --agent <agent>` after
     the computer restarts. Tell them that before they choose.
5. An account for one model. Say it early and plainly: the agent thinks with a
   model, and that costs money. Any one of these does:
   - Anthropic: an API key from platform.claude.com. A Claude subscription
     doesn't come with one.
   - OpenAI: an API key from platform.openai.com. A ChatGPT subscription
     doesn't come with one.
   - GitHub Copilot: a GitHub account that has Copilot. `gh auth token` gives
     the token on a computer where they are signed in with `gh auth login`.
   - MiniMax: an API key from platform.minimax.io.

   Each sells several models, at very different prices. If you talk about what
   it will cost, settle on one model before you make the agent: say its name
   and what you expect it to cost, and get their yes to that one. "That sounds
   fine" to two prices isn't a yes to either. Ask again if they turn up with
   another company's account.

   If they ask where the key is kept: on that computer, for their login only,
   and not in the agent's own folder. A Mac keeps it in the keychain, Linux in
   the desktop's keyring, and Windows in an encrypted file under
   `%LOCALAPPDATA%\Ouro\credentials`.
6. If the computer is a Mac, whether they want to talk to it on Telegram. They
   message @BotFather, send `/newbot` and give you the token it answers with,
   then send their new bot any message. If they are talking to you on
   Telegram, their id is the one you know them by. Otherwise it is `from.id`
   at `https://api.telegram.org/bot<token>/getUpdates`.

Take keys only in a private chat with them, never in a group.

## Make it

You need to run commands on the computer they chose, with `ouro-v2` on it. If
it isn't there, install it:
https://github.com/ourostack/ouroboros/blob/main/engine/README.md#install-a-release

If you can't reach that computer, say so. An agent or a person who can use it
can run the same two steps there.

Write the answers to a file on that computer that only they can read:

```
{
  "agentName": "Juniper",
  "humanName": "Nora",
  "helpWith": "keeping up with school emails",
  "manner": "short and warm",
  "computer": "noras-mac",
  "provider": "anthropic",
  "credentials": {"apiKey": "..."},
  "talk": {"on": "telegram", "token": "...", "id": "..."}
}
```

`provider` is `anthropic`, `openai-codex`, `github-copilot` or `minimax`.
Copilot takes `"credentials": {"githubToken": "..."}`. Leave out `manner` and
`talk` when there is nothing to put in them. `model` is the one they said yes
to, or asked for, by its name in the provider's API. Without it, `hatch` picks
one, and it is seldom the cheapest.
`computer` is what `hostname` prints there.

Then run `ouro-v2 hatch --answers <file> --json`. It checks the answers before
it writes anything, tests the account, starts the agent and connects Telegram.

- It says what is wrong and what to do about it. Fix that and run the same
  command: it carries on from where it stopped.
- If their account can't use the model they agreed to, don't just try another.
  Tell them which you would use and what it costs, and get their yes.
- An agent that is already made keeps its model. If the reply says the answers
  name another one, do what it says once they've said yes to that model in
  this chat. Otherwise ask them: they may have changed it since.
- If the shell doesn't find `ouro-v2`, use `~/.local/bin/ouro-v2`.
- Read `state`, not the exit code: `needs-human` means they still have to get
  an account. Tell them which ones do, and pick up here when they have it.
- `other_computer` means this isn't the computer in the answers. Don't change
  the answer to get past it. Ask them.

## Finish

Delete the answers file: it holds their keys. Tell them where their agent is
and how to say hello to it, which model it thinks with, and that it already
knows what they want help with. Stay until it has answered them once.
