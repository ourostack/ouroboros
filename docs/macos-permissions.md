# macOS permissions

macOS asks before a program reaches some of the owner's data. Grant the permissions below once, in System Settings > Privacy & Security, when you set up a machine. The v2 engine (`~/.local/bin/ouro-v2`) needs only Local Network; everything else belongs to one sense or to the login items.

| Permission | Program that asks | Why | Without it |
|---|---|---|---|
| Local Network | `ouro-v2` | The peer watch fetches each peer's card and runs `ssh` to it, and `housesitter status` reaches the KVM, when either is on the home network. The owner's shell commands reach the home network too. | Peers and the KVM on the home network can't be reached. Tailscale addresses (`100.x`) and the daemon's own loopback connections keep working. |
| Accessibility, for Find My only (macOS 27 calls it System & App Protection Override) | `sense-imessage` | Reads people's locations from the Find My app. | The iMessage sense can't say where someone is. |
| Login items (Background Items Added) | `ouro-v2` and each `sense-*` | Each runs as a LaunchAgent so the agent comes back after a restart or log-in. | The daemon and senses stop at log-out and don't start again on their own. |

`ouro-v2` needs no Full Disk Access of its own: the iMessage sense talks to the BlueBubbles server over loopback, and `read_chat` reads Messages through `imsg`. A chat's files are the exception: `read_chat` with `files` opens them itself, so it needs the grant, and says so when it lacks it. For a person with their own login on this Mac, `imsg` gets the grant in that login, and `ouro-v2 connect-messages --for <login>`, run there, lets the agent's login read through it without any grant of its own, once the agent runs `ouro-v2 connect-messages --from <their login>` in its login; files stay in the person's login. Otherwise grant it only if the owner's shell commands should read such data themselves, for example `sqlite3 -readonly ~/Library/Messages/chat.db`.

## Updates keep the permissions

macOS remembers a grant by who signed the program and the identifier it was signed with. Every release after v2-alpha.68 signs `ouro-v2` as `bot.ouro.ouro-v2` and each sense as `bot.ouro.sense-<name>`, with Ouro's Developer ID (team 743GT2AJ24), so a grant given to one release holds for the next.

Jobs that are still running when one signed release replaces another keep Automation, Accessibility and Screen Recording too. Full Disk Access should follow the same rule but hasn't been tested. The update that first installs this fix is still done by the older updater, so jobs running during that one lose theirs; start them again.

- **Coming from v2-alpha.68 or older:** those builds were unsigned, so grant once more after the first signed release. Remove the old `ouro-v2` entry before you add the new one.
- **A build made on the Mac** (`ouro-v2 update --from-main`) isn't signed and gets none of the release's grants. They are back once a release is installed again.

`ouro-v2 doctor` has a red `macos` line when the daemon had Full Disk Access and lost it, with the fix. When `read_chat`, `connect-messages` or `doctor` finds the access missing, it tells the agent how to grant it through the Mac's [Housesitter](https://github.com/ourostack/housesitter) KVM, or says that no KVM is set up. A Mac password that Housesitter doesn't hold stays with the person. A Mac with System Integrity Protection off doesn't enforce Full Disk Access, so the line is always green there.

## When macOS kills a program as it starts

After a macOS update, macOS has killed `ouro-v2` and some senses two to three seconds after their first start, over their code signature. launchd starts a killed program again, and they stayed up. `ouro-v2 doctor` names each one macOS killed since the Mac started, in a green `macos_kills` line, with the command to run if one is still down. An update that this happens to isn't put back, as long as everything is up again within 12 minutes. The check that a new build starts, made before a restart, is asked again when macOS kills it once.

## Folders file search stays out of

Desktop, Documents, Downloads, Movies, Music (including the Apple Music library), Pictures, iCloud Drive (`~/Library/Mobile Documents`) and cloud-storage folders (`~/Library/CloudStorage`) each raise their own prompt the first time a program reads inside them. `glob`, `grep` and the "file not found" suggestions skip them when they walk a folder that contains them, such as the whole home.

The owner's shell commands run unsandboxed, like the owner's own terminal, so a command that goes into one of these folders, such as `find ~`, can still raise its prompt.

To work in one of these folders, name it in the search or start the session with its workspace inside it, for example an editor session opened in `~/Documents/project`. macOS asks once.
