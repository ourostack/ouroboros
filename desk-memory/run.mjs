import {spawn,execSync} from 'node:child_process';import fs from 'node:fs';
const mcp=process.argv[2],out=process.argv[3],flags=(process.argv[4]||'').split(' ').filter(Boolean);
const H=fs.mkdtempSync('/tmp/h-'),root=H+'/desk';fs.mkdirSync(root+'/house',{recursive:true});
fs.writeFileSync(H+'/.gitconfig','[user]\nname=t\nemail=t@example.com\n[init]\ndefaultBranch=main\n');fs.writeFileSync(root+'/house/track.md','---\nschema_version: 1\ntitle: House\nstatus: active\nscope: the house\n---\n');
if(process.env.DESK_KEEP)fs.cpSync(process.env.DESK_KEEP,H+'/.cache',{recursive:true});const env={PATH:process.env.PATH,HOME:H,PROBE_OUT:out,PROBE_T0:String(Date.now()),NODE_OPTIONS:'--require /t/probe.cjs',NODE_COMPILE_CACHE:'/tmp/cc',...JSON.parse(process.env.VENV||'{}')};fs.writeFileSync(out,'');
execSync(`git init -q --bare ${H}/r.git && git init -q && git add -A && git commit -qm s && git remote add origin ${H}/r.git && git push -qu origin main`,{cwd:root,env:{PATH:env.PATH,HOME:H}});
const c=spawn(process.execPath,[...flags,mcp+'/bootstrap.cjs','--root',root],{env,cwd:H,stdio:['pipe','pipe',fs.openSync(out+'.err','w')]});
const peak={};const nm=(p)=>{try{return fs.readFileSync(`/proc/${p}/cmdline`,'utf8').split('\0').filter(x=>x&&!x.startsWith('--')).slice(0,3).map(x=>x.split('/').pop()).join(' ').slice(0,60)}catch{return ''}};
let now=0;const at=()=>((Date.now()-env.PROBE_T0)/1000).toFixed(1);
setInterval(()=>{let own=0;const row=[];for(const p of fs.readdirSync('/proc').filter(x=>/^\d+$/.test(x)&&+x!==process.pid)){try{const t=fs.readFileSync(`/proc/${p}/smaps_rollup`,'utf8'),g=(k)=>+(t.match(new RegExp('^'+k+':\\s+(\\d+)','m'))||[0,0])[1]>>10,a=g('Anonymous'),r=g('Rss');if(r<5)continue;own+=a;const n=nm(p);if(n.startsWith('node index.js'))now=a;row.push(`${n}#${p} own ${a} of ${r}`);const q=peak[p+' '+n]??={own:0,rss:0};if(a>q.own){q.own=a;q.at=at()}q.rss=Math.max(q.rss,r)}catch{}}
if(own>(peak.all?.own||0)){peak.all={own,at:at(),row}}},100).unref();
let b='',id=0;const wait={};c.stdout.on('data',d=>{b+=d;let i;while((i=b.indexOf('\n'))>=0){const l=b.slice(0,i);b=b.slice(i+1);try{const m=JSON.parse(l);wait[m.id]?.(m)}catch{}}});
const mark=(s)=>fs.appendFileSync(out,`${((Date.now()-env.PROBE_T0)/1000).toFixed(1)} == ${s}\n`);
const ask=(method,params)=>new Promise(r=>{const n=++id;wait[n]=r;c.stdin.write(JSON.stringify({jsonrpc:'2.0',id:n,method,params})+'\n')}),nap=(s)=>new Promise(r=>setTimeout(r,s*1000));
await ask('initialize',{protocolVersion:'2025-03-26',capabilities:{},clientInfo:{name:'ouroboros',version:'1'}});c.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n');mark('init');
const l=await ask('tools/list',{});mark('tools '+l.result?.tools?.length);await nap(20);mark('idle');peak.idle={own:now};
const T=async(n,a)=>{let r;for(let i=0;i<60;i++){r=await ask('tools/call',{name:n,arguments:a});if(!/no operation was dispatched/.test(JSON.stringify(r)))break;await nap(1)}mark(n+' '+JSON.stringify(r).slice(0,300))};
await T('task_create',{track:'house',slug:'s1',title:'Speed test',status:'processing',body:'This was a test.',steps:[{id:'say-so',state:'pending',depends_on:[],repo:'—'}]});
await T('task_update',{track:'house',slug:'s1',status:'done',step:{id:'say-so',state:'delivered',evidence:'the line'},evidence:{kind:'steps'},note:'This was a test.'});
await nap(45);mark('end');peak.end={own:now};fs.writeFileSync(out+'.json',JSON.stringify(peak));fs.appendFileSync(out,JSON.stringify(peak,null,1)+'\n');c.stdin.end();await nap(3);console.log(execSync(`git --git-dir=${H}/r.git log --oneline main`,{encoding:'utf8'}));c.kill();process.exit(0)
