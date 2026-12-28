import json,sys; O=sys.argv[1]; t0,t1=(float(open(f'{O}/{x}').read()) for x in('t0','t1'))
g=[tuple(map(float,l.split())) for l in open(O+'/looks.txt')]; g=[x for x in g if t0<=x[0]<=t1]; r=[json.loads(l) for l in open(O+'/procs.txt')]; r=[x for x in r if t0-1<=x['t']<=t1]
print('longest gap between looks %.1f s'%max(x[1] for x in g),'| gaps over 5 s:',[(round(x[0]-t0),x[1]) for x in g if x[1]>5])
print('files read back in: %d MB'%((r[-1]['refault']-r[0]['refault'])*4//1024)); seen={}; peak=max(r,key=lambda x:x['anon'])
for x in r:
    for p,(n,m,pp) in x['p'].items(): s=seen.setdefault(p,[n,x['t']-t0,0,0,pp]); s[2]=x['t']-t0; s[3]=max(s[3],m)
for p,(n,a,b,m,pp) in sorted(seen.items(),key=lambda k:k[1][1]): print(f'  {a:6.1f}-{b:6.1f} s  {m:4} MB  parent {pp:>5}  {n}')
print('fullest moment %.1f s: %d MB held, %d MB of files, %d Node processes'%(peak['t']-t0,peak['anon'],peak['file'],len(peak['p'])))

print('memory kills: %d'%(r[-1]['kills']-r[0]['kills']),'| available: %d MB when sent, lowest %d MB'%(r[0]['avail'],min(x['avail'] for x in r)),'| longest hole in the recorder %.1f s'%max(b['t']-a['t'] for a,b in zip(r,r[1:])),'| recorder lasted to %.0f s'%(r[-1]['t']-t0)); print(open(O+'/hold.txt').read())
print('what each program holds of its own / of files (MB), every 10 s'); nxt=-1
for x in r:
    if x['t']-t0<nxt: continue
    nxt=x['t']-t0+10; y=x['sys']
    print(f"  {x['t']-t0:6.1f} s", ' | '.join(f"{x['p'][p][0].split()[0][:18]} {a}/{f}" for p,(a,f) in x['mem'].items()), '|| all in the job',x['anon'],'| system', ' '.join(f'{k} {v}' for k,v in y.items()))
