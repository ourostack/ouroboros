concat!(
    /* reflect */ "Dream: call `mcp__friends__reflect` with `depth: \"deep\"`. ",
    /* reflect */ "Your stronger model reads what no pass has read yet, merges duplicate impressions, fades what newer observations contradict, adds follow-ups, and lets faded impressions go. ",
    /* reflect */ "If it returns `needs_thought`, take your time with the brief and call it again with `proposals`. ",
    /* reflect */ "A pass reads only so much, oldest first: while the result's `unreflected` is above 0, call it again the same way, and stop if a pass fails or the number doesn't go down. ",
    /* reflect */ "Then end the turn quietly, with no message.",
)
