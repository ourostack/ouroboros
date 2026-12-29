"""Freezes one launchd daemon twice in ten minutes, on a release that was installed over an older one."""
from pathlib import Path

# The agent and the checks are freeze.py's, which starts its own trial below this line.
exec(Path(__file__).with_name("freeze.py").read_text().split("\nAGENTS.mkdir(")[0])

AGENTS.mkdir(parents=True, exist_ok=True)
older, newer = sys.argv[2], sys.argv[3]
agent = Agent("twice", sys.argv[1])
say("installed at first:", agent.version())
check("it starts as the older release", older in agent.version())
# No agent runs from the folder yet, so the update restarts nothing.
done = subprocess.run([agent.exe, "update", "--version", newer], capture_output=True, text=True)
say("update:", done.returncode, (done.stdout + done.stderr).strip())
check("the newer release is installed over it", newer in agent.version())
agent.load()
check("the service answers", until(90, agent.running))
check("it has a minder", until(60, agent.minder))

for time_no in (1, 2):
    frozen = agent.pid()
    os.kill(frozen, signal.SIGSTOP)
    froze = time.time()
    say(f"freeze {time_no}: process {frozen} on {agent.version()}")
    check(f"freeze {time_no}: it stops answering", not agent.running())
    back = until(500, lambda: agent.pid() != frozen and agent.running())
    check(f"freeze {time_no}: it comes back as a new process, after {time.time() - froze:.0f} s", back)
    say("installed now:", agent.version())
    if time_no == 1:
        check("one freeze keeps the release", newer in agent.version())
        # A look of the minder that finds it well comes between the two, as it would in life.
        time.sleep(70)
check("two freezes put the older release back", older in agent.version())
job = subprocess.run(["launchctl", "print", f"{DOMAIN}/{agent.label}"], capture_output=True, text=True).stdout
check("launchd runs the new process", f"pid = {agent.pid()}" in job)
ran = subprocess.run(["lsof", "-a", "-p", str(agent.pid()), "-d", "txt", "-Fn"], capture_output=True, text=True).stdout
check("and it runs from the folder that was put back", str(Path(agent.exe).resolve()) in ran)
stays = agent.pid()
answered = 0
for _ in range(20):
    answered += agent.running()
    time.sleep(6)
check(f"it stayed back: {answered} of 20 looks, same process", answered == 20 and agent.pid() == stays)
log = agent.root / "state/minder.log"
print(log.read_text() if log.exists() else "no minder.log")
sys.exit(0 if all(results) else 1)
