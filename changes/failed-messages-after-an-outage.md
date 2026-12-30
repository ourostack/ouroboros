After an outage, your agent hears about messages that failed within about five minutes of its model answering again, instead of at the next restart. If the same sender has written again by then, the agent usually sees the failed messages together with the new one instead.

When a retry has saved its reply, a restart also settles the failed messages it carried, without another model call or a stale wake.
