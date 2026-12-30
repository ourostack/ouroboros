`ouro-v2 senses --bring` no longer takes a channel from a computer that is only asleep or out of reach. A channel stays with its last computer until that computer says the agent stopped there, or you tell the agent that the machine is lost, so two computers never both answer the same person because one was quiet. It says which computer has the channel and what to do next.

A channel saved in the vault now says which computer it came from. After bringing one, `ouro-v2` gives a line to paste in Terminal on the old computer, because without it the channel answers there too once the agent runs there again, such as after a login.

An agent that stopped no longer collects Telegram messages meant for the computer that has the channel now.

A machine you declared lost that turns up again counts as running, and you can declare it lost once more.
