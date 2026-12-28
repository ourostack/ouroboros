"""patch.py <program>...: swap the public key of one built-in certificate authority for this machine's own, so the released program will talk to the stand-ins. Nothing else in it changes."""
import subprocess, sys, os
c = os.environ["CA"]; O = "/opt/homebrew/opt/openssl@3/bin/openssl"; O = O if os.path.exists(O) else "openssl"
def mod(f): return bytes.fromhex(subprocess.check_output([O, "x509", "-in", f, "-noout", "-modulus"], text=True).strip().split("=")[1])
a, b = mod(c + "/real.pem"), mod(c + "/ca.pem"); assert len(a) == len(b) == 512
for p in sys.argv[1:]:
    d = open(p, "rb").read(); n = d.count(a); os.chmod(p, 0o755)
    if n: open(p + ".n", "wb").write(d.replace(a, b)); os.chmod(p + ".n", 0o755); os.replace(p + ".n", p)
    if sys.platform == "darwin" and n: subprocess.run(["codesign", "-f", "-s", "-", p], check=True, capture_output=True)
    print("patched", os.path.basename(p), n)
