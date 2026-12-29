"""A stand-in tool server. `auth_status` answers what the file named on its command line holds now."""
import json
import sys

for line in sys.stdin:
    ask = json.loads(line)
    if "id" not in ask:
        continue
    method, params = ask.get("method"), ask.get("params") or {}
    if method == "initialize":
        got = {"protocolVersion": params.get("protocolVersion"), "capabilities": {"tools": {}},
               "serverInfo": {"name": "recipes", "version": "1.0.0"}}
    elif method == "tools/list":
        got = {"tools": [{"name": "auth_status", "description": "Says whether you are signed in.",
                          "inputSchema": {"type": "object", "properties": {}},
                          "annotations": {"readOnlyHint": True}}]}
    elif method == "tools/call":
        got = {"content": [{"type": "text", "text": open(sys.argv[1]).read()}]}
    else:
        got = {}
    print(json.dumps({"jsonrpc": "2.0", "id": ask["id"], "result": got}), flush=True)
