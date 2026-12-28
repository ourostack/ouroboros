"""A made-up model on this machine. `CALL <tool> <json>` in the last user message makes it call that tool; then it repeats what the tool said. `SLOW <s>` waits first. Requests go to a log."""
import json, os, re, sys, threading, time
sys.path.insert(0, os.path.dirname(__file__))
import lived
port, logf = int(sys.argv[1]), sys.argv[2]
class M(lived.ModelMock):
    def _pick(self, r):
        t = r.final_text()
        with open(logf, "a") as f:
            f.write(json.dumps({"at": time.time(), "role": r.final_role(), "text": t[-3000:], "system": r.system_text(), "tools": [x.get("function", {}).get("name") for x in r.body.get("tools") or []]}) + "\n")
        open(logf + ".tools", "w").write(json.dumps(r.body.get("tools") or []))
        if r.final_role() == "tool": return lived.Reply(text="TOOL SAID: " + t[:6000])
        m = re.findall(r"SLOW (\d+)", t)
        if m: time.sleep(int(m[-1]))
        m = list(re.finditer(r"CALL (\w+) (\{.*\})", t))
        if m: return lived.Reply(tool_name=m[-1][1], tool_args=json.loads(m[-1][2]))
        return lived.Reply(text="HEARD: " + t.strip()[-120:])
import http.server
orig = lived._Server.__init__
def init(self, addr, *a, **k): orig(self, ("127.0.0.1", port), *a, **k)
lived._Server.__init__ = init
M().start(); print("model up", flush=True); threading.Event().wait()
