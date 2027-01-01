`ouro` and `ouro-v2` commands no longer crash when whatever reads their output stops early, as in `ouro status | head -1`. The command finishes its work and keeps its own exit code.
