# One made-up agent, two computers (two homes), one bare remote. A has only v1, B only ouro-v2.
import json, os, pathlib, subprocess as sp, time, threading, random
T=pathlib.Path(os.environ["RUNNER_TEMP"]); W=os.environ["GITHUB_WORKSPACE"]; N="pebble"
HA,HB=T/"home-a",T/"home-b"; R=T/"remote.git"
def run(c,home=None,quiet=False,cwd=None,t=300):
    e=dict(os.environ); e.pop("GH_TOKEN",None)
    if home: e["HOME"]=str(home); e["PATH"]=f"{home}/.local/bin:/usr/bin:/bin:"+os.path.dirname(NODE)
    p=sp.run(c,shell=True,env=e,cwd=cwd,capture_output=True,text=True,timeout=t,stdin=sp.DEVNULL)
    o=(p.stdout+p.stderr).strip()
    if not quiet: print(f"$ {c}\n  [{p.returncode}] "+o[-1500:].replace("\n","\n  "),flush=True)
    return p.returncode,o
NODE=sp.run("which node",shell=True,capture_output=True,text=True).stdout.strip()
A,B=HA/f"AgentBundles/{N}.ouro",HB/f"AgentBundles/{N}.ouro"
for h in (HA,HB): (h/".local/bin").mkdir(parents=True)
os.symlink(T/"v1/node_modules/.bin/ouro",HA/".local/bin/ouro")
run(f"cp {T}/v2/* {HB}/.local/bin/")
run(f"git init -q --bare -b main {R}"); run(f"bash {W}/bundle.sh {HA} {N} true")
(A/"diary/facts.md").write_text("".join(f"fact {i}\n" for i in range(1,21)))
G="git -c user.name=pebble -c user.email=pebble@example.com"
run(f"git init -q -b main && {G} add -A && {G} commit -qm first && git remote add origin {R} && git push -q origin main",HA,cwd=A)
run(f"git clone -q {R} {B}",HB)
def sa(q=False): return run(f"ouro sync --agent {N}",HA,q)
def sb(q=False):
    rec=B/"state/bundle-sync.json"
    try: was=json.loads(rec.read_text())["at_ms"]
    except Exception: was=0
    c,o=run(f"ouro-v2 up --bundle {B} --synthetic --json",HB,True)
    if c: print("v2 up FAILED",o[-1500:])
    now={}
    for _ in range(600):
        try:
            now=json.loads(rec.read_text())
            if now["at_ms"]>was and not now.get("maintenance"): break
        except Exception: pass
        time.sleep(.1)
    c2,o2=run(f"ouro-v2 down --bundle {B} --json",HB,True)
    if c2: print("v2 down FAILED",o2[-800:])
    ok=now.get("at_ms",0)>was and not now.get("problem")
    if not q: print("v2 sync:",json.dumps({k:now.get(k) for k in("problem","trying_again","left_out","pushed","unsaved")}),flush=True)
    return (0 if ok else 1), now.get("problem")
def files(b): return {str(p.relative_to(b)):(p.read_bytes() if not p.is_symlink() else os.readlink(p),os.access(p,os.X_OK)) for p in sorted(b.rglob("*")) if (p.is_file() or p.is_symlink()) and p.relative_to(b).parts[0] not in("state",".git")}
fails=[]
def check(name,tokens=(),gone=()):
    a,b=files(A),files(B); r=run(f"git --git-dir={R} ls-tree -r --name-only main",quiet=True)[1].split("\n")
    diff=[f for f in sorted(set(a)|set(b)) if a.get(f)!=b.get(f)]
    bad=[f"differs: {diff}"] if diff else []
    for side,t in(("v1",a),("v2",b)):
        text=b"\n".join(v[0] if isinstance(v[0],bytes) else v[0].encode() for v in t.values()).decode("utf8","replace")
        bad+=[f"{side} lost {k}" for k in tokens if k not in text]+[f"{side} still has {g}" for g in gone if g in t]
    print(("SAME  " if not bad else "FAULT ")+name,bad or "",flush=True)
    if bad: fails.append((name,bad))
def both(n=2):
    for _ in range(n): sa(); sb()
    sa()
def put(b,f,s): p=b/f; p.parent.mkdir(parents=True,exist_ok=True); p.write_text(s)
def sub(b,f,x,y): p=b/f; s=p.read_text(); assert x in s,(f,x); p.write_text(s.replace(x,y))
def head(t): print(f"\n######## {t}",flush=True)
head("first syncs: what each install itself writes"); both()
run("git log --oneline --stat -8",quiet=False,cwd=A); run("git status --short; cat agent.json bundle-meta.json",cwd=B); check("first syncs")
head("different files"); put(A,"diary/from-a.md","tok-a1\n"); put(B,"diary/from-b.md","tok-b1\n"); both(1); check("different files",["tok-a1","tok-b1"])
head("same file, different lines"); sub(A,"diary/facts.md","fact 2\n","fact 2 tok-a2\n"); sub(B,"diary/facts.md","fact 18\n","fact 18 tok-b2\n"); both(1); check("same file, different lines",["tok-a2","tok-b2"])
head("same, v2 syncs first"); sub(A,"diary/facts.md","fact 4\n","fact 4 tok-a3\n"); sub(B,"diary/facts.md","fact 15\n","fact 15 tok-b3\n"); sb(); sa(); sb(); check("same file, v2 first",["tok-a3","tok-b3"])
head("delete, rename, binary, link, odd names, a script")
(A/"diary/from-b.md").unlink(); (B/"diary/from-a.md").rename(B/"diary/renamed.md")
(A/"pics").mkdir(); (A/"pics/a b é.bin").write_bytes(bytes(range(256))*50); (B/"pics").mkdir(); (B/"pics/b.bin").write_bytes(os.urandom(5000))
put(A,"skills/go.sh","#!/bin/sh\necho tok-a4\n"); os.chmod(A/"skills/go.sh",0o755); put(B,"skills/run.sh","#!/bin/sh\necho tok-b4\n"); os.chmod(B/"skills/run.sh",0o755)
os.symlink("facts.md",B/"diary/link.md"); both(2); check("delete, rename, binary, link, script",["tok-a4","tok-b4"],["diary/from-a.md","diary/from-b.md"])
time.sleep(90); both(1); check("the same, a minute and a half later",["tok-a4","tok-b4"],["diary/from-a.md","diary/from-b.md"])
head("both at once, 8 rounds, same file and own files"); toks=[]
for r in range(8):
    ta,tb=f"tok-ra{r}",f"tok-rb{r}"; toks+=[ta,tb]
    put(A,f"diary/a{r}.md",ta); put(B,f"diary/b{r}.md",tb)
    (A/"diary/shared.md").exists() or None
    sub(A,"diary/facts.md","fact 1\n" if r==0 else f"fact 1 x{r-1}\n",f"fact 1 x{r}\n"); sub(B,"diary/facts.md","fact 20\n" if r==0 else f"fact 20 y{r-1}\n",f"fact 20 y{r}\n")
    res={}; th=[threading.Thread(target=lambda f=f,k=k:res.__setitem__(k,f(True))) for k,f in(("v1",sa),("v2",sb))]
    [t.start() for t in th]; [t.join() for t in th]; print(r,{k:(v[0],str(v[1])[-200:]) for k,v in res.items()},flush=True)
both(1); check("both at once",toks+["fact 1 x7","fact 20 y7"])
head("the same line of psyche/SOUL.md on both, v1 syncs first")
sub(A,"psyche/SOUL.md","A made-up agent for a test.","soul-from-a"); sub(B,"psyche/SOUL.md","A made-up agent for a test.","soul-from-b"); both(1)
run("git log --oneline -6; cat psyche/SOUL.md",cwd=A); run("git status --short; git log --oneline -6; cat psyche/SOUL.md",cwd=B); check("psyche clash, v1 first")
run(f"ouro-v2 doctor --bundle {B} 2>&1 | grep -i -A3 sync",HB)
head("v2's agent settles it"); run(f"git fetch -q; git merge origin/main; printf '# SOUL\\n\\nsoul-from-a\\nsoul-from-b\\n' > psyche/SOUL.md; {G} add -A; {G} commit -qm settled; git status --short",cwd=B); sb(); sa(); sb(); check("psyche clash settled",["soul-from-a","soul-from-b"])
head("the same line of psyche/SOUL.md, v2 syncs first")
sub(A,"psyche/SOUL.md","soul-from-a","soul2-from-a"); sub(B,"psyche/SOUL.md","soul-from-a","soul2-from-b"); sb(); sa(); sb()
run("git log --oneline -6; cat psyche/SOUL.md",cwd=A); check("psyche clash, v2 first")
run("git log --all -S soul2-from-a --oneline; cat state/pending-sync.json state/sync-conflict.json; ls state",cwd=A)
head("the same line of a diary file, v2 syncs first"); sub(A,"diary/facts.md","fact 10\n","fact 10 clash-a\n"); sub(B,"diary/facts.md","fact 10\n","fact 10 clash-b\n"); put(A,"diary/after-clash-a.md","tok-aca"); put(B,"diary/after-clash-b.md","tok-acb"); sb(); sa(); sa(); sb()
run(f"git --git-dir={R} branch -a; git --git-dir={R} for-each-ref"); run("git status --short; cat state/pending-sync.json state/sync-conflict.json",cwd=A); check("diary clash, v2 first")
head("v1's agent settles it"); run(f"git fetch -q; git merge origin/main; python3 - <<P\nimport re;p='diary/facts.md';s=open(p).read();s=re.sub(r'(?m)^(<<<<<<<|=======|>>>>>>>).*\\n','',s);open(p,'w').write(s)\nP\n{G} add -A; {G} commit -qm settled; git status --short",cwd=A); sa(); sb(); sa(); check("diary clash settled",["clash-a","clash-b","tok-aca","tok-acb"])
head("the same new file made on both"); put(A,"diary/new.md","new-a\n"); put(B,"diary/new.md","new-b\n"); sa(); sb(); sa(); check("same new file, v1 first")
run("git status --short; ls diary/new*; cat diary/new.md; git log --oneline -3",cwd=B)
run(f"git fetch -q; git merge origin/main; printf 'new-a\\nnew-b\\n' > diary/new.md; {G} add -A; {G} commit -qm settled",cwd=B); sb(); sa(); check("same new file settled",["new-a","new-b"])
head("edited on one, deleted on the other"); sub(A,"diary/renamed.md","tok-a1","tok-a1 edited-a"); (B/"diary/renamed.md").unlink(); sa(); sb(); sa(); check("edit against delete")
run("git status --short; git log --oneline -3; ls diary",cwd=B)
print("\n==== faults:"); [print(f) for f in fails]
