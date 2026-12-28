"""A made-up model on this machine. `CALL <tool> <json>` in the last user message makes it call that tool; then it repeats what the tool said. `SLOW <s>` waits first. Requests go to a log."""
import json, os, re, sys, threading, time
sys.path.insert(0, os.path.dirname(__file__))
import lived
port, logf = int(sys.argv[1]), sys.argv[2]
class M(lived.ModelMock):
    def _pick(self, r):
        t = r.final_text()
        with open(logf, "a") as f:
            f.write(json.dumps({"at": time.time(), "role": r.final_role(), "job": (re.findall(r"JOB[A-Z]+", json.dumps(([x for x in r.body["messages"] if x["role"] == "user"] or [{"content": ""}])[-1]["content"])) or [""])[-1], "text": t[-3000:], "system": r.system_text(), "tools": [x.get("function", {}).get("name") for x in r.body.get("tools") or []]}) + "\n")
        open(logf + ".tools", "w").write(json.dumps(r.body.get("tools") or []))
        if os.environ.get("V1"): # a v1 agent ends a turn with a tool
            n = [x.get("function", {}).get("name") for x in r.body.get("tools") or []]; last = [x for x in r.body["messages"] if x["role"] == "user"][-1]; q = json.dumps(last["content"]); done = r.final_role() == "tool"
            s = re.findall(r"SLOW (\d+)", q); c = list(re.finditer(r"CALL (\w+) (\{.*?\})", q.replace('\\"', '"')))
            j = (re.findall(r"JOB[A-Z]+", q) or [""])[-1]; mine = q[q.rfind("SLOW"):] if j and re.search(r"SLOW \d+ " + j, q) else ""; s = re.findall(r"SLOW (\d+)", mine); c = c if not j or re.search(j + r" CALL", q) else []
            if j == "JOBTWO": return lived.Reply(status=400, error={"error": {"message": "made-up refusal", "type": "invalid_request_error"}})
            if s and not done: time.sleep(int(s[-1]))
            u = max(i for i, x in enumerate(r.body["messages"]) if x["role"] == "user"); k = sum(x["role"] == "tool" for x in r.body["messages"][u:])
            if k < len(c): return lived.Reply(tool_name=c[k][1], tool_args=json.loads(c[k][2]))
            if "settle" in n: return lived.Reply(tool_name="settle", tool_args={"answer": "HEARD: " + t.strip()[-120:], "intent": "complete"})
            if "rest" in n: return lived.Reply(tool_name="rest", tool_args={})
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
