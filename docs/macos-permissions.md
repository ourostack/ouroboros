# macOS permissions

macOS asks before a program reaches some of the owner's data. Grant the permissions below once, in System Settings > Privacy & Security, when you set up a machine. The v2 engine (`~/.local/bin/ouro-v2`) needs only Local Network; everything else belongs to one sense or to the login items.

| Permission | Program that asks | Why | Without it |
|---|---|---|---|
| Local Network | `ouro-v2` | The peer watch fetches each peer's card and runs `ssh` to it, and `housesitter status` reaches the KVM, when either is on the home network. The owner's shell commands reach the home network too. | Peers and the KVM on the home network can't be reached. Tailscale addresses (`100.x`) and the daemon's own loopback connections keep working. |
| Screen Recording, Accessibility | `ouro-find-my` (installed by `engine/senses/sense-imessage/find-my/install.sh`) | Reads people's locations from the Find My app's window. | The iMessage sense can't say where someone is. |
| Login items (Background Items Added) | `ouro-v2` and each `sense-*` | Each runs as a LaunchAgent so the agent comes back after a restart or log-in. | The daemon and senses stop at log-out and don't start again on their own. |

`ouro-v2` needs no Full Disk Access: the iMessage sense talks to the BlueBubbles server over loopback and never opens the Messages database.

## Folders file search stays out of

Desktop, Documents, Downloads, Movies, Music (including the Apple Music library), Pictures, iCloud Drive (`~/Library/Mobile Documents`) and cloud-storage folders (`~/Library/CloudStorage`) each raise their own prompt the first time a program reads inside them. `glob`, `grep` and the "file not found" suggestions skip them when they walk a folder that contains them, such as the whole home.

The owner's shell commands run unsandboxed, like the owner's own terminal, so a command that goes into one of these folders, such as `find ~`, can still raise its prompt.

To work in one of these folders, name it in the search or start the session with its workspace inside it, for example an editor session opened in `~/Documents/project`. macOS asks once.
