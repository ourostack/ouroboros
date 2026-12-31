The README's install command for a Mac or Linux now works on a new computer when GitHub refuses to say which release is newest, as it does to an address that has asked too often. It installs the release it names, and `ouro-v2 update` brings the newest later.

The README's install command for Windows now installs the newest `ouro-v2` in the same way, and a failed install returns a failure. It used to take the first file in GitHub's release list, which isn't in release order, so it could install an older one.
