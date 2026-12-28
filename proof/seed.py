"""A made-up agent whose cares.md is current and whose old care records are closed."""
import json, pathlib, sys, urllib.request
root = pathlib.Path.home() / "AgentBundles" / "companion.ouro"
cmd = sys.argv[1]
def put(rel, text):
    p = root / rel; p.parent.mkdir(parents=True, exist_ok=True)
    p.write_bytes(text if isinstance(text, bytes) else text.encode())
if cmd == "seed":
    lane = {"provider": "synthetic", "model": "synthetic-1"}
    put(".gitignore", "state/\n")
    put("agent.json", json.dumps({"name": "companion", "outward": lane, "inner": lane, "senses": {"cli": {"enabled": True}}}))
    put("psyche/SOUL.md", "Helpful, truthful, reversible.")
    for i in (1, 2, 3):
        put(f"arc/cares/old-{i}.json", json.dumps({"id": f"old-{i}", "title": f"OLD CARE RECORD {i}", "status": "active" if i == 3 else "resolved"}))
    put("arc/episodes/ep-1.json", json.dumps({"id": "ep-1", "summary": "an episode"}))
    put("cares.md", "---\nown_beat_every: 2\n---\n\n# Things I care about\n\n- **Bees.** Which flowers are open in December?\n- The blue bike's brakes, before the rain.\n\n## This week\n\nA short poem about the harbour.\n")
elif cmd == "summary":
    text = (root / "arc/SUMMARY.md").read_text(); print(text)
    assert "care" not in text.lower(), "SUMMARY.md still lists cares"
elif cmd == "empty": put("cares.md", "---\nown_beat_every: 2\n---\n")
elif cmd == "unreadable": put("cares.md", b"\xff\xfe")
elif cmd == "check":
    d = json.loads((root / "state/daemon.json").read_text())
    def get(path):
        return json.load(urllib.request.urlopen(urllib.request.Request(f"http://{d['addr']}{path}", headers={"Authorization": f"Bearer {d['token']}"})))
    print("records:", json.dumps(get("/v1/status")["state"]["records"]))
    print("cares_page:", json.dumps(get("/v1/obligations").get("cares_page")))
