An agent's chat now leaves `query_active_work` after a later answer when the sender was told the earlier message failed. A failure the sender was not told about stays visible, and a withdrawn request no longer counts as waiting. These outcomes survive a restart.

`query_active_work` now lists the agent's own and Family follow-ups, with when each is due. Follow-ups promised to anyone below Family stay out of this whole-self view for privacy.
