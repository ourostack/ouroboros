A sense or agent that keeps exiting (a vault outage, a bad config) is now retried every 5 minutes until it stays up. Before, it was given up on after 3 exits within 5 seconds of starting, or after 3 cooldowns, and stayed down until the daemon restarted, even once the cause had cleared.

A sense whose process has crashed now fails the daemon's health check, with the reason.
