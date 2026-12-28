"""pty.py <seconds> <command...>: run a command in a pretend terminal, then close the terminal."""
import os, pty, select, sys, time
pid, fd = pty.fork()
if pid == 0: os.execvp(sys.argv[2], sys.argv[2:])
end = time.time() + float(sys.argv[1]); out = b""
while time.time() < end:
    if select.select([fd], [], [], 0.5)[0]:
        try: d = os.read(fd, 65536)
        except OSError: break
        if not d: break
        out += d
    if b"@@DONE" in out: time.sleep(1); break
os.close(fd); print(out.decode(errors="replace")[-700:].replace("\r", "")); print("-- terminal closed")
