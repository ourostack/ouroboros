# Every function in the test programs: its name, file and lines.
import json,subprocess,sys,gzip,os
cov,prof,out=sys.argv[1:4]
seen=set()
with gzip.open(out,'wt') as f:
    for b in sys.argv[4:]:
        r=subprocess.run([cov,'export','--format=text','--skip-expansions','--instr-profile',prof,b],capture_output=True)
        if r.returncode: print(b,r.stderr[-300:],file=sys.stderr); continue
        d=json.loads(r.stdout); r=None
        for x in d['data'][0]['functions']:
            if x['name'] in seen: continue
            seen.add(x['name'])
            fn=x['filenames'][0]
            if '/engine/' not in fn: continue
            rs=[q for q in x['regions'] if q[5]==0]
            f.write('\t'.join([x['name'],fn.split('/engine/',1)[1],str(min(q[0] for q in rs)),str(max(q[2] for q in rs))])+'\n')
        d=None
print(len(seen))
