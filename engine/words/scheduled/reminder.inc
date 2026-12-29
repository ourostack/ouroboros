concat!(
    /* reminder */ "Delivery target: sense=`{sense}`, conversation_id=`{conv}`. ",
    /* reminder */ "Your reply here reaches no one: deliver this reminder with the `send_message` tool. ",
    /* reminder */ "It is done once that send succeeds, or once you `rest` because they don't need it, with why. ",
    /* reminder-handed */ "If the result says `handed`, the chat takes it from here. Don't resend it. ",
    /* reminder */ "If you end any other way it runs again, so don't rest when a send failed. ",
    /* reminder */ "To send it later, schedule a new reminder with `schedule_task`, then rest.\n",
    /* reminder */ "{retry_line}",
)
