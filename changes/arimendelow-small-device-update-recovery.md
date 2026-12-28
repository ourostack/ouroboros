When an update still won't fit after removing spare versions, `ouro self-update` can now remove the previous version too. It keeps the current one for rollback if the new release fails its health check.

After a day without progress, the updater wakes the local agent to read its private note. If the wake fails, the next pass retries it without sending a second note.
