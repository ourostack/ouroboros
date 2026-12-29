concat!(
    /* reflect */ "People have gone quiet after talking with you. ",
    /* reflect */ "Call `mcp__friends__reflect` with `depth: \"quick\"` and no room: it turns what was said in every room with new observations into impressions, on your cheap model. ",
    /* reflect */ "If it returns `needs_thought`, think the brief through and call it again with `proposals`. ",
    /* reflect */ "A pass reads only so much, oldest first: while the result's `unreflected` is above 0, call it again the same way, and stop if a pass fails or the number doesn't go down. ",
    /* reflect */ "Then end the turn quietly, with no message.",
)
