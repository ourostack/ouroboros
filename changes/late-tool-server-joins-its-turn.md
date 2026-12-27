When a tool server is slow to start, your agent now knows, and gets that server's tools in the same turn once it's up. Before, the turn ran to its end without them and nothing said why: an agent asked to save a card saved none. If the server never comes up, the agent is told why and to say what it couldn't do.

A tool server that starts but never lists its tools is now started again, up to five times like any other. Before, it wasn't tried again. After the fifth, it stays down until Ouro restarts or the server's settings change.

`ouro mcp list` now says when a server isn't up, and why.
