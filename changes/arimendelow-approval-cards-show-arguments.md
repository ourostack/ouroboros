An approval card now shows what will run: the tool's arguments, with secrets removed, not only the tool's name. If something was hidden or cut, the card says so. In Teams and iMessage a command keeps its `*` and `_` instead of losing them to formatting. On a call, voice says there's code instead of reading it aloud.

`ouro-v2 approvals` lists every pending approval with its arguments, secrets removed, and its digest, where it used to print only how many there were. `--json` still includes the arguments as they are, secrets too. In the card and the list, a character that hides or reorders text is written as its code.

Hiding a secret in a URL no longer hides the command after it, and a vault secret that contains a quote or a line break is now found in a tool call's arguments.
