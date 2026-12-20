`ouro-v2 update --from-main --install-dir <directory>` builds a verified checkout of the current main tip before replacing a shared binary. `status` and `doctor` compare the running daemon with the file now at its launch path. Doctor names the missing commits it can verify and flags uncertain comparisons.

Release updates check the selected directory, offer a first install when it is empty and leave newer or unverified builds alone unless you choose a tag.
