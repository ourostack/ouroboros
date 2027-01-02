---
name: set-up-an-agent
description: Use when somebody wants an agent of their own, wishes they had one like you, asks how to get one, or asks you to set one up for them or for somebody else.
---

# Set up an agent for somebody

They answer a few questions in this chat and you do the rest. The new agent is theirs, not yours: it knows them, works for them
and can set one up for the next person.

## First, can you make it from here?

Making one takes a command that reaches outside your workspace. That works in
a chat with somebody you trust as family, such as your own person. For anybody
else, your own person has to want to help.

Ask early which computer it would live on. On a computer of their own, nobody
else has to agree to that. On your own person's computer, your person does.

If you need a yes from your person, get it before anybody makes an account,
pays or sends you a key. It counts once they tell you themselves, in their own
chat with you. Say you will ask them only if you can message them from here.
Otherwise ask the one you're talking to to have them write to you. While you
wait, you can settle what the agent is for, how it talks and its name. Each
time you name an account or a price before that yes is there, say in the same
message not to sign up or pay until you tell them: people buy as soon as they
know where.

Once you know the computer, find out whether several people use the login the
new agent would run under, you and your person included. An agent can open
everything its login can: files, saved sign-ins and keys, whoever they belong
to. And whoever uses that login can reach the new agent's key. If others use
it, say so before anybody makes an account, pays or sends you a key:

- To whoever has to say yes, in the message that asks for it. Let them choose
  between that login and a separate one for the new agent. A separate one
  takes somebody at that computer to make it, to run the setup in it if you
  can't run commands under that login yourself, and usually to sign in to it
  after every restart. If they want one login and also want their things out of
  its reach, tell them they can't have both, and ask which matters more.
- To the person getting the agent, even when nobody else has to agree.

Once each of them knows this and is fine with the shared login, go ahead: don't
ask again or suggest another set-up.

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
   - After the computer restarts, the agent starts again by itself once they
     sign in. On a Linux computer nobody signs in to, it starts but can't
     answer until somebody unlocks the keyring, every time. Inside WSL2
     somebody has to open WSL2 first too, because Windows doesn't. The steps
     are at https://github.com/ourostack/ouroboros#install-v2. Tell them that
     before they choose, and if `hatch` couldn't set up starting after a
     restart, tell them why.
5. An account for one model. Say it early and plainly: the agent thinks with a
   model, and that costs money. Any one of these does:
   - Anthropic: an API key from platform.claude.com. A Claude subscription
     doesn't come with one.
   - OpenAI: an API key from platform.openai.com. A ChatGPT subscription
     doesn't come with one.
   - GitHub Copilot: a GitHub account that has Copilot, and a token for it. On
     this computer, or one you can reach, you get the token and they only type
     a code on their phone. Install `gh` if it isn't there. Run
     `gh auth login --no-expiring` in a `shell` call with `background: true`,
     read the code with `job_status` and send it to them. An ordinary call ends
     the sign-in when it returns, and the code they type does nothing. Without
     `--no-expiring` the token can run out and the agent goes silent; a `gh`
     that doesn't know the flag is old and doesn't need it. `gh auth token`
     then gives the token, but `shell` hides it from you, so don't copy what
     you see: write it into the answers file with one command that doesn't
     print it. If `gh` already had an account there, go back to it with
     `gh auth switch --user <it>` once the token is in the file. If others use
     that computer's login too, or it's yours, then also sign out the account
     you had them sign in, and only that one:
     `gh auth logout --hostname github.com --user <theirs> --no-revoke`. Without
     `--no-revoke` GitHub cancels the token and their agent can't answer any
     more; a `gh` that doesn't know that flag is old and cancels nothing. On a
     computer you can't reach, they do this in a terminal, so say that before
     they choose Copilot.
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
   at `https://api.telegram.org/bot<token>/getUpdates`. If they say that the
   Telegram they write to you from is somebody else's, have them write to the
   bot from their own account, and read `from.id` there before you make the
   agent. If that is still the id you know them by, this chat was their own
   account all along: go on with it, and ask nobody to compare phones. If it's
   the id you know somebody else by, ask them again.

Take keys only in a private chat with them, never in a group.

Another person's key is fine when its owner agreed to this, or family tells you
they did and that fits whose it turns out to be and what was said before.
Otherwise don't use it: say whose it looks like and that they should be told,
then help the person you're talking to get one of their own. Cancelling or
reporting a key is only ever its owner's choice.

## Make it

You need to run commands on the computer they chose, with `ouro-v2` on it. If
it isn't there, install it:
https://github.com/ourostack/ouroboros/blob/main/engine/README.md#install-a-release

If it is this computer, or one you can reach, you run every command there,
installs and sign-ins included. Don't send them to a terminal, give them a
file to run or ask what a screen says: look yourself. They do only what you
can't, such as typing a code on their phone or making an account.

If you can't reach that computer, say so. An agent or a person who can use it
can run the same two steps there.

If a key's owner agreed to this but would rather you didn't see the key, you
can still run everything. They need to be at that computer, in the login you
run under. Make an empty text file there that only that login can read, and
have them paste the key into it and save. Put it in the answers file with a
command that doesn't print it, and delete the text file. After that, don't open
the answers file, and change it only with commands that don't print it. Tell
them that you could read the key, and that you won't. If they can't get to that
computer, wait until they can, and don't ask for the key in the chat.

If your person told you not to use somebody's keys, this doesn't get round it.
Ask your person, in their own chat with you, whether you may run the setup with
a key you don't look at. If they say no, don't.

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
- Read `state`, not the exit code: `needs-human` means they still have
  something to do, and the reply says what.
- Whenever a reply has `data.watch`, make that `shell` call as it is: it wakes
  you with a code for them to type on their phone, and again when the agent is
  made. Send the code only to them. If the code ran out or they said no, the
  reply has the call again: make it once they tell you they're ready. If you
  reached that computer over ssh, put `ssh -tt` and its name in front of the
  call's `command`, and quote it for that shell.
- `other_computer` means this isn't the computer in the answers. Don't change
  the answer to get past it. Ask them.

## Finish

Delete the answers file: it holds their keys. Tell them where their agent is
and how to say hello to it, which model it thinks with, and that it already
knows what they want help with. Do that before you check on it: it may have
nobody to answer until they write, and they won't write until they know it's
there. Then stay until it has answered them once.

If you make it in a job, the job is done when `hatch` says the agent is made
and the answers file is gone. Say that in `done_when`, not that the agent has
answered them. In the job, end there, whatever it was told to wait for: they
hear nothing until it ends. The chat then tells them and stays with them.

A job can't send them anything, so when `hatch` needs them, such as to type a
code, end the job there too. Start no `data.watch` in it. Say what is needed,
which command to run again and where the answers file is: it stays until the
agent is made. The chat runs that command and makes the `shell` call itself.
