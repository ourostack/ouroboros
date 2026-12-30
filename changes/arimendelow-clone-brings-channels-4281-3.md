On a Mac, `ouro clone` now sets up the agent's Telegram, iMessage, mail, Teams and Voice from its vault, so they answer on the new computer without anyone connecting them again. It says which ones work and what any other still needs. A channel comes only once its old computer said that the agent stopped there, which `ouro-v2 down` makes it do; otherwise it stays, and the clone names that computer. `ouro-v2 senses --bring` now checks the same.

If the old computer is lost, `ouro-v2 senses --bring --stopped-there <its name>` takes the channels that came from it. After `ouro-v2 down`, a Mac starts the agent again at its next login, so remove the agent there, or both could answer the same person.

A Telegram channel whose agent was stopped no longer goes on collecting its messages, so they reach the computer the agent moved to.
