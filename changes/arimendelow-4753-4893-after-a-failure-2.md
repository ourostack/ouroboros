A scheduled task, reminder or habit that has already answered or chosen to rest is no longer marked failed and run again when the agent's database is briefly locked. It keeps its one finished receipt, including after a restart, and the next one runs on time. If the database is locked before a scheduled run starts, the run waits and tries again.

A scheduled task or habit that finishes while the agent's database stays locked no longer runs again or stops until a restart. Its result is kept, and is saved as soon as the database is free.

After an outage, your agent hears about messages that failed within about five minutes of its model answering again, instead of at the next restart. If the same sender has written again by then, the agent usually sees the failed messages together with the new one instead.

When a retry has saved its reply, a restart also settles the failed messages it carried, without another model call or a stale wake.
