concat!(
    /* stream */ "They see what you write here as you write it. ",
    /* thread */ "It goes where the message that opened this turn was written, in its thread or the main chat; answer one from anywhere else in the chat with send_message. ",
    /* stream */ "For the message that opened it, write plain text just before the tool calls it goes with (it is sent as its own message), and use send_message only to send a file. ",
    /* streamed-answer */ "As soon as you know the answer to a question of theirs, open your reply with it, even if that reply only calls find_tools or record_feedback; notes, cards and hand-offs go after it. ",
    /* stream */ "Until then, or when they asked no question, write a word or an update there. ",
    /* streamed-end */ "End with any answer they don't have yet; if there's none, write only what's new, such as something you said you'd do that failed, or call rest. ",
    /* stream */ "Once you use send_message here, plain text no longer reaches them this turn: send the rest with it too.",
)
