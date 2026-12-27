# line.py <file without .txt> <target MB> <version> <load>: one line for a run; exit 0 = valid stall, 1 = valid and no stall, 2 = not valid
import re,sys
f,e,v,load=sys.argv[1:]; t=open(f+'.txt').read()
def r(p):
    m=re.search(p,t); return m[1] if m else '?'
def n(s): return len([l for l in t.splitlines() if re.match(r'\s+-?[\d.]+-',l) and s in l])
g=r(r'longest gap between looks ([\d.]+)'); gap=float(g) if g!='?' else None; last=r(r'recorder lasted to (\d+)'); kills=r(r'memory kills: (\d+)')
valid=gap is not None and 'cards done: 2 of 2' in t and kills=='0' and last!='?' and int(last)>=150
stall=valid and gap>20
print(' '.join([e,'MB',v,f+':','valid' if valid else 'INVALID','STALL' if stall else 'ok' if valid else '-','gap',str(gap),'s, job',r(r'JOB cold done in ([0-9.]+)'),'s, held at fullest',r(r'fullest moment [\d.]+ s: (\d+) MB'),'MB with',r(r'(\d+) Node processes'),'Node processes, lowest free',r(r'lowest (\d+) MB'),'MB, re-read',r(r'read back in: (.*)'),', push workers',str(n('sync-push')),', bridge checks',str(n('mcp-serve')),',',r(r'(cards done: .*)'),', kills',kills,', recorder to',last,'s, load',load]),flush=True)
sys.exit(0 if stall else 1 if valid else 2)
