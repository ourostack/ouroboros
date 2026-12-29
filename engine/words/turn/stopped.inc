concat!(
    /* stopped */ "Your turn in session `{session}` (from {transport}) was stopped. ",
    /* stopped */ "The client that asked for it had gone, and it made no tool call or model step for {minutes} minutes. ",
    /* stopped */ "It ran for {ran} minutes, took {steps} model step{s}{last}. ",
    /* stopped */ "The steps it finished are saved in that session's history, so check what they changed before you repeat any. ",
    /* stopped */ "Finish what still matters, or tell whoever asked that it stopped.",
)
