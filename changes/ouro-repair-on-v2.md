`ouro repair` now repairs an agent on ouro-v2 instead of naming another command. It makes the safe repairs, tries each model and sense, and prints the command for each thing left, such as the `ouro auth` line for a missing sign-in. With no `--agent` it does this for every agent that runs on this machine. Needs the `ouro-v2` release that comes with this change for the new fix lines.

`ouro doctor --fix` used to check and quietly ignore `--fix`. It now changes nothing and names `ouro repair`.

`ouro-v2 doctor --probe` no longer reports one missing sign-in twice.
