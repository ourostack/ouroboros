When a chat's model request has sent nothing for 30 seconds, the same request goes out again beside it. Whichever answers first is the reply, and the other is dropped. A slow request is never cut off, and background jobs ask once, as before.

`ouro-v2 ax usage` shows what the dropped requests used as `dropped_model_requests`.
