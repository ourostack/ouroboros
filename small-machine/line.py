# line.py <run folder's name> <target MB> <version>: one line for a run. The pass mark, set before the runs (2026-12-27):
#   a run fails when any look comes over 20 s after the one before (one still waiting at the end counts), when anything is killed for memory,
#   when a card is missing, or when a save has not reached the remote. Only a fault of the recorder or of its memory hold makes a run invalid.
#   With an app chat (set 2026-12-28, before these runs): the chat must be sent before the job's end, which is the later of its last turn's end and the
#   card's save reaching the remote, and on its own side of the card being done. Otherwise the run is invalid. It fails when the chat isn't answered, or when the
#   model is first asked for the answer only after the job's end: then the chat waited for the job.
#   The fixed version passes with at least 5 valid runs at 310 MB and no failed one.
import json,os,re,sys
f,e,v=sys.argv[1:]; O='out-'+f; t=open(f+'.txt').read() if os.path.exists(f+'.txt') else ''
def num(p,d=None):
    m=re.search(p,t); return float(m[1]) if m else d
def rd(x):
    try: return open(O+'/'+x).read()
    except OSError: return ''
rows=[]
for l in rd('procs.txt').splitlines():
    try: rows.append(json.loads(l))
    except ValueError: pass
bad=[]; t0=float(rd('t0') or 0); ended=float(rd('t1') or 0); rows=[r for r in rows if t0 and r['t']>=t0-1]
looks=[float(l.split()[0]) for l in rd('looks.txt').splitlines() if l.strip()]
if not t0 or len(rows)<2 or not looks: print(json.dumps({'run':f,'mb':e,'version':v,'result':'INVALID','why':['no recording']})); sys.exit(2)
end=ended or rows[-1]['t']; rows=[r for r in rows if r['t']<=end+1]
if end-rows[-1]['t']>5: bad.append('recorder ended %.0f s early'%(end-rows[-1]['t']))
if 'locked in memory: True' not in rd('hold.txt'): bad.append('recorder not locked')
if abs(rows[0]['avail']-int(e))>25: bad.append('%d MB available when sent'%rows[0]['avail'])
marks=[x for x in looks if x<t0][-1:]+[x for x in looks if t0<=x<=end]+[end]
def span(a,b):
    i=[r for r in rows if r['t']<=a][-1:] or rows[:1]; j=[r for r in rows if r['t']>=b][:1] or rows[-1:]; i,j=i[0],j[0]; d=max(.1,j['t']-i['t'])
    return {'at':round(a-t0),'s':round(b-a,1),'reread_MB':(j['vm']['workingset_refault_file']-i['vm']['workingset_refault_file'])*4//1024,'major':j['vm']['pgmajfault']-i['vm']['pgmajfault'],
      'low':min([r['avail'] for r in rows if a<=r['t']<=b] or [i['avail']]),**{'wait_'+k:'%d%%'%((j['psi'][k]-i['psi'][k])/d/1e4) for k in i['psi']}}
gaps=[(a,b) for a,b in zip(marks,marks[1:])]; longest=max(b-a for a,b in gaps); hole=max(b['t']-a['t'] for a,b in zip(rows,rows[1:]))
why=[]
if max(longest,hole)>20: why.append('stall %.0f s'%max(longest,hole))
k=rows[-1]['kills']-rows[0]['kills']
if k: why.append('%d killed for memory'%k)
m=re.search(r'cards done: (\d)',t)
if not m or m[1]!='2': why.append('cards done %s of 2'%(m[1] if m else '?'))
m=re.search(r'commits (\d+) pushed (\d+)',t)
if not m or m[1]!=m[2]: why.append('saves pushed %s of %s'%((m[2],m[1]) if m else ('?','?')))
c=json.loads(rd('chat.json') or '{}'); T=c.get('times',{}); C=c.get('chats',{}).get('during'); A=c.get('chats',{}).get('alone',{}); fin=max(T.get('rest',0),T.get('saved') or 0); at=lambda x: round(x-t0,1) if x else None
if not C: bad.append('no chat was sent')
elif 'step2' in T and T.get('saved'):
    if C['sent']>=fin: bad.append('the job ended before the chat was sent')
    if (C['sent']<T['step2'])!=(c['when']=='writing'): bad.append('the chat was sent on the wrong side of the card being done')
if C and (C.get('how')!='turn_completed' or not C.get('shown')): why.append('chat not answered: %s'%C.get('how'))
elif C and T.get('saved') and C.get('model',9e99)>fin: why.append('the chat waited for the job')
talk={'when':c.get('when'),'card_started':at(T.get('step1')),'card_done':at(T.get('step2')),'job_turn_ended':at(T.get('rest')),'card_pushed':at(T.get('saved')),'chat_alone_s':round(A['finished']-A['sent'],1) if A.get('finished') else None,
  **({'chat_'+k:at(C.get(k)) for k in ('sent','taken','model','shown','finished')} if C else {}),'low_during_chat':min([r['avail'] for r in rows if C and C['sent']<=r['t']<=C.get('finished',end)] or [None])}
res='INVALID' if bad else 'FAIL' if why else 'pass'
print(json.dumps({'run':f,'kills':k,'chat':talk}),flush=True)
res='INVALID' if bad else 'FAIL' if why else 'pass'
print(json.dumps({'run':f,'mb':e,'version':v,'result':res,'why':bad+why,'longest_look_gap_s':round(longest,1),'recorder_hole_s':round(hole,1),'job_s':num(r'JOB cold done in ([0-9.]+)'),'most_held_MB':max(r['anon'] for r in rows),'whole_run':span(t0,end),'gaps_over_5s':[span(a,b) for a,b in gaps if b-a>5]}),flush=True)
