concat!(
    /* owed */ "These messages failed and won't run again by themselves:\n",
    /* owed */ "{}\n\n",
    /* owed */ "Each is in `inbound_journal` under its key: read it with `arc_query`. ",
    /* owed */ "A turn may have acted before it failed, so check before you repeat anything. ",
    /* owed */ "Answer what still matters, leave what was replaced or is out of date, and tell a sender who still waits if you won't do what they asked.",
)
