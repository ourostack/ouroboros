A v2 agent can read the logins its people share with it in Bitwarden: its `shared_login` tool lists them, says who belongs to the shared organization, and returns one with its password. Family only, read-only.

`ouro vault shared-login` does the same from a shell, so a shared password can be piped into a command that signs in without entering a conversation or transcript.

Two shared logins with the same name can be told apart by username, as in `GitHub (octo-person)`.
