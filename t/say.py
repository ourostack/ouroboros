"""say.py <agent> <friend id> <text>...: speak as a friend through `ouro mcp-serve`."""
import json, subprocess, sys, threading
a,f,*ts=sys.argv[1:]; p=subprocess.Popen(["ouro","mcp-serve","--agent",a,"--friend",f],stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,text=True)
K=threading.Timer(240,p.kill); K.daemon=True; K.start(); n=0
def rpc(m,pr):
    global n; n+=1; p.stdin.write(json.dumps({"jsonrpc":"2.0","id":n,"method":m,"params":pr})+"\n"); p.stdin.flush()
    for l in p.stdout:
        try: d=json.loads(l)
        except Exception: print("  ?",l[:300].rstrip()); continue
        if d.get("id")==n: return d
    return {"closed":p.poll()}
d=rpc("initialize",{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"made-up","version":"1"}}); print("mcp:",json.dumps(d)[:200])
p.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n'); p.stdin.flush()
for t in ts:
    print("SAID:",t); d=rpc("tools/call",{"name":"send_message","arguments":{"message":t}})
    if "error" in d: print(json.dumps(d)[:600]); d=rpc("tools/call",{"name":"send_message","arguments":{"text":t}})
    r=d.get("result",d); print("BACK:","\n".join(x.get("text","") for x in r.get("content",[]))[:6000] if isinstance(r,dict) and "content" in r else json.dumps(d)[:800])
p.kill()
