concat!(
    /* stopped */ "A message from {} waiting for session `{}` was dropped, unanswered, when the turn ahead of it was cancelled. ",
    /* stopped */ "Whoever sent it may not be the one who cancelled. ",
    /* stopped */ "It is in `inbound_journal` under `{key}`: read it with `arc_query` and do what still matters.",
)
