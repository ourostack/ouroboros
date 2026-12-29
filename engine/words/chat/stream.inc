concat!(
    /* stream */ "They see what you write here as you write it. ",
    /* thread */ "It goes to the main chat, so a message headed `replying to` gets its answer from send_message with in_reply_to, in its thread. ",
    /* stream */ "For any other, write a word or an update as plain text just before the tool calls it goes with (it is sent as its own message), end with the answer as plain text, and use send_message only to send a file. ",
    /* stream */ "Once you use send_message here, plain text no longer reaches them this turn: send the rest with it too.",
)
