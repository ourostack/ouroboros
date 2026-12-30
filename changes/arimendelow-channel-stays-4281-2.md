`ouro-v2 senses --bring` no longer takes a channel from a computer that is only asleep or out of reach. A channel stays with its last computer until that computer says the agent stopped there, or you tell the agent that the machine is lost, so two computers never both answer the same person because one was quiet. It says which computer has the channel and what to do next.

A channel saved in the vault now says which computer it came from. After bringing one, `ouro-v2` names a file to delete on the old computer, because without that the channel starts there again at the next login.

An agent that stopped no longer collects Telegram messages meant for the computer that has the channel now.

A machine you declared lost that turns up again counts as running, and you can declare it lost once more.
