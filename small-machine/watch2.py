# The sitter's stand-in and the recorder, 987 MB machine. Holds the memory the KVM's own programs hold, starts a small program every
# second (which needs the disk, as the sitter's looks do), serves the page, and notes every Node process with what it runs.
import http.server,json,os,re,subprocess,sys,threading,time
TARGET=int(sys.argv[1]); held=[]
# The recorder keeps its own pages in memory, so it goes on while the machine stalls. The programs it starts do not inherit that.
import ctypes
LOCKED=ctypes.CDLL(None,use_errno=True).mlockall(3)==0
VM=('workingset_refault_file','workingset_refault_anon','pgmajfault','allocstall_normal','allocstall_dma32','pgscan_direct')
def vm():
    d=dict(l.split() for l in open('/proc/vmstat')); return {k:int(d[k]) for k in VM if k in d}
def psi():
    o={}
    for k in ('cpu','io','memory'):
        try: o[k]=int(re.search(r'^some.*total=(\d+)',open('/proc/pressure/'+k).read(),re.M)[1])
        except Exception: pass
    return o

SYS=('MemFree','Cached','Active(file)','Inactive(file)','Mapped','AnonPages','Slab','SUnreclaim','PageTables','Percpu','Unevictable')
def sysmem():
    d=dict(l.split(':') for l in open('/proc/meminfo')); return {k:int(d[k].split()[0])>>10 for k in SYS if k in d}
def avail(): return next(int(l.split()[1]) for l in open('/proc/meminfo') if l.startswith('MemAvailable'))>>10
def kills(): return next(int(l.split()[1]) for l in open('/proc/vmstat') if l.startswith('oom_kill '))
# Ten seconds before the job, holds memory until as much is available as the KVM's log shows before its job.
def hold():
    while not os.path.exists('/out/go'): time.sleep(.2)
    time.sleep(58); k=kills()
    for _ in range(40):
        extra=avail()-TARGET
        if extra<=2 and extra>=-2: break
        if extra>0: b=bytearray(max(1,extra*3//4 or 1)<<20); b[::4096]=bytes([1])*len(b[::4096]); held.append(b)
        elif held: held.pop()
        time.sleep(.2)
    open('/out/hold.txt','w').write(f'held {sum(map(len,held))>>20} MB, available {avail()} MB, kills before {k}, recorder locked in memory: {LOCKED}\n')
threading.Thread(target=hold,daemon=True).start()
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(s): s.send_response(200); s.end_headers(); s.wfile.write(open('/etc/os-release','rb').read())
    def log_message(s,*a): pass
threading.Thread(target=http.server.ThreadingHTTPServer(('0.0.0.0',8443),H).serve_forever,daemon=True).start()
print('ready',flush=True); t0=time.time(); last=t0; looks=open('/out/looks.txt','w'); procs=open('/out/procs.txt','w'); names={}
# The programs a KVM keeps running need their own files in memory: 72 MB mapped there. Every look reads them again.
HOT='/hot'
def look():
    global last
    while True:
        with open(HOT,'rb') as f:
            while f.read(1<<20): pass
        subprocess.run(['python3','-S','-c','import json,subprocess;open("/etc/os-release").read()']); n=time.time(); looks.write(f'{n:.1f} {n-last:.1f}\n'); looks.flush(); last=n; time.sleep(1)
threading.Thread(target=look,daemon=True).start()
def stat(f,k):
    for l in open(f):
        if l.startswith(k+' '): return int(l.split()[1])
while True:
    row={}; mem={}
    for p in filter(str.isdigit,os.listdir('/proc')):
        try:
            c=open(f'/proc/{p}/cmdline').read().split('\0')
            if not c[0].endswith('node') or '/t/job.cjs' in c: continue
            s=open(f'/proc/{p}/status').read(); r=int(re.search(r'VmRSS:\s+(\d+)',s)[1])//1024; pp=re.search(r'PPid:\s+(\d+)',s)[1]
            a=[x for x in c[1:] if x and not x.startswith('--max')]; n=' '.join(os.path.basename(x) if '/' in x else x[:24] for x in a[:3])
            row[p]=(n,r,pp); mem[p]=[int(re.search(k+r':\s+(\d+)',s)[1])>>10 for k in ('RssAnon','RssFile')]
        except Exception: pass
    m='/sys/fs/cgroup/memory.'
    procs.write(json.dumps({'mem':mem,'sys':sysmem(),'vm':vm(),'psi':psi(),'avail':avail(),'kills':kills(),'t':round(time.time(),1),'p':row,'cur':int(open(m+'current').read())>>20,'anon':stat(m+'stat','anon')>>20,'file':stat(m+'stat','file')>>20,'refault':stat(m+'stat','workingset_refault_file')})+'\n'); procs.flush(); time.sleep(.5)
