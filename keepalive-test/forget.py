"""Makes the peer forget our connections without this Mac's TCP knowing: sends it a reset in each connection's name, on a raw socket.
The Mac still believes the connections are open; the peer (or the router) answers whatever comes next with a reset.
usage: forget.py <my ip> <peer ip> <port>, with the capture as text on stdin"""
import re, socket, struct, sys
me, peer, port = sys.argv[1], sys.argv[2], int(sys.argv[3])
nxt = {}
for l in sys.stdin:
    m = re.search(rf"IP {re.escape(me)}\.(\d+) > {re.escape(peer)}\.{port}: Flags \[([^\]]*)\], (?:seq (\d+)(?::(\d+))?)?", l)
    if not m or not m[3]: continue
    end = int(m[4]) if m[4] else int(m[3]) + ("S" in m[2])
    if "S" in m[2] or m[4]: nxt[int(m[1])] = end & 0xffffffff
def csum(b):
    b += b"\0" * (len(b) % 2); s = sum(struct.unpack(f"!{len(b)//2}H", b))
    while s >> 16: s = (s & 0xffff) + (s >> 16)
    return ~s & 0xffff
s = socket.socket(socket.AF_INET, socket.SOCK_RAW, socket.IPPROTO_RAW); s.setsockopt(socket.IPPROTO_IP, socket.IP_HDRINCL, 1)
a, b = socket.inet_aton(me), socket.inet_aton(peer)
for lp, seq in nxt.items():
    t = struct.pack("!HHIIBBHHH", lp, port, seq, 0, 5 << 4, 4, 0, 0, 0)
    t = t[:16] + struct.pack("!H", csum(a + b + struct.pack("!BBH", 0, 6, 20) + t)) + t[18:]
    ip = struct.pack("!BB", 0x45, 0) + struct.pack("=H", 40) + struct.pack("!H", 0) + struct.pack("=H", 0) + struct.pack("!BBH", 64, 6, 0) + a + b  # macOS wants length and offset in host order
    s.sendto(ip + t, (peer, 0)); print("reset sent to the peer for local port", lp, "seq", seq)
