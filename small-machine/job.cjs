const fs=require('fs'),path=require('path'),{spawnSync,spawn,execSync}=require('child_process')
const PKG='/ouro/node_modules/@ouro.bot/cli', D=PKG+'/dist/heart'
process.chdir(PKG); const nap=(ms)=>new Promise(r=>setTimeout(r,ms)), say=(...a)=>console.log(new Date().toISOString().slice(11,21),...a)
const text=(m)=>typeof m.content==='string'?m.content:(m.content||[]).map(c=>c.text||'').join(' ')
let n=0,done=0,fire=()=>{}
// The app's chat, sent the way the KVM's page sends it (housesitter's device/page.py, `begin`): one line to the daemon's frontend socket, held until the turn ends.
const WHEN=process.env.CHAT||'writing', chats={}, times={}, now=()=>Date.now()/1000
const chat=(id)=>new Promise(end=>{ if(chats[id]) return end(); const c=chats[id]={sent:now()}, who={agent:'slugger',friendId:'root',sessionKey:'housesitter-app'}; say('CHAT',id,'sent')
  const s=require('net').connect('/tmp/ouroboros-daemon.sock.frontend'), ask=(method,params)=>s.write(JSON.stringify({protocolVersion:1,id:method,method,params:{...who,...params}})+'\n'); let b=''
  const over=(how)=>{ if(c.how) return; c.how=how; c.finished=now(); say('CHAT',id,how,'after',(c.finished-c.sent).toFixed(1),'s'); s.destroy(); end() }
  s.setEncoding('utf8'); s.on('error',e=>over('error '+e.message)); s.on('close',()=>over('hung up'))
  s.on('connect',()=>{ ask('session.subscribe',{}); ask('turn.start',{turnId:id,channel:'cli',message:`[Asked in the app. The only Mac you can see or touch is this one.]\n\nCHAT ${id}: are you there?`}) })
  s.on('data',d=>{ b+=d; let i; while((i=b.indexOf('\n'))>=0){ const e=JSON.parse(b.slice(0,i)); b=b.slice(i+1)
    if(e.ok===false) over('refused '+JSON.stringify(e.error)); if(e.id==='turn.start'&&e.ok) c.taken=now(); if(e.turnId!==id) continue
    const k=String(e.event).replace('.','_'), whole=JSON.stringify(e); if(!c.shown&&k!=='user_message'&&whole.includes('YES-'+id)) c.shown=now(); if(/^turn_(completed|failed|cancelled)$/.test(k)) over(k) } }) })
const {createHermeticRuntimeHarness}=require('/t/harness.cjs')
const reply=(messages)=>{ const asked=messages.filter(m=>m.role==='user').map(m=>text(m).match(/CHAT ([a-z]+): are you there/)).filter(Boolean).at(-1)
  if(asked){ const id=asked[1], c=chats[id]; say('model call for chat',id); if(c&&!c.model) c.model=now(); return {wait:3000,calls:[{name:'settle',args:{answer:'YES-'+id,intent:'direct_reply'}}]} }
  const last=messages.at(-1); if(last.role==='tool') say('tool said',text(last).replace(/\s+/g,' ').slice(0,140))
  const step=messages.slice(messages.findLastIndex(m=>m.role==='user')).filter(m=>m.role==='tool').length, slug='speed-test-'+n
  say('model call',step); if(n===2){ times['step'+step]??=now(); if(step===(WHEN==='done'?2:1)-(WHEN==='writing'?1:0)) setTimeout(()=>fire(),WHEN==='writing'?4100:0) }
  if(step===0) return {wait:4000,calls:[{name:'mcp__desk__task_create',args:{track:'house',slug,title:'Speed test',status:'processing',body:'This was a test.',steps:[{id:'say-so',state:'pending',depends_on:[],repo:'—'}]}}]}
  if(step===1) return {wait:3000,calls:[{name:'mcp__desk__task_update',args:{track:'house',slug,status:'done',step:{id:'say-so',state:'delivered',evidence:'the line on this card'},evidence:{kind:'steps'},note:'This was a test.'}}]}
  done++; if(done>n) return {text:'finished'}; if(n===2) times.rest=now()+3; return {wait:3000,calls:[{name:'rest',args:{}}]} }
;(async()=>{
  const h=await createHermeticRuntimeHarness({reply}), home=h.homeDir, root=h.agentRoot, sh=(c)=>execSync(c,{encoding:'utf8',cwd:root,env:{...process.env,HOME:home}})
  fs.writeFileSync(home+'/.gitconfig','[user]\nname=t\nemail=t@example.com\n[init]\ndefaultBranch=main\n')
  fs.writeFileSync(root+'/.gitignore','state/\n'); fs.mkdirSync(root+'/desk/house',{recursive:true}); fs.writeFileSync(root+'/desk/house/track.md','---\nschema_version: 1\ntitle: House\nstatus: active\nscope: the house\n---\n')
  sh('git init -q --bare /tmp/remote.git && git init -q && git add -A && git commit -qm start && git remote add origin /tmp/remote.git && git push -qu origin main')
  // the real command: its wrapper, its launcher and the installed version, laid out as on the KVM
  const C=home+'/.ouro-cli', V=C+'/versions/v'; fs.mkdirSync(C+'/bin',{recursive:true}); fs.mkdirSync(V,{recursive:true}); execSync(`cp -a /ouro/node_modules ${V}/ && rm -rf /ouro/node_modules && ln -s ${V}/node_modules /ouro/node_modules`); fs.symlinkSync(V,C+'/CurrentVersion')
  const L=require(D+'/versioning/ouro-recovery-launcher.js'); fs.writeFileSync(C+'/bin/ouro',L.OURO_WRAPPER_SCRIPT,{mode:0o755}); fs.copyFileSync('/t/kvm-launcher.js',C+'/bin/ouro-launcher.js')
  const env={...process.env,HOME:home,PATH:h.fakeBinDir+':'+process.env.PATH,OURO_BW_BINARY:h.fakeBinDir+'/bw',OURO_VAULT_NATIVE_READS:'0',NODE_COMPILE_CACHE:'/tmp/compile'}
  const ouro=(...a)=>new Promise(r=>{const c=spawn(C+'/bin/ouro',a,{env,cwd:'/tmp'});let o='';c.stdout.on('data',d=>o+=d);c.stderr.on('data',d=>o+=d);c.on('close',x=>r([x,o.trim().slice(-200)]))})
  say('install',...(await ouro('service','install','--init','sysv','--path','/etc/S99ouro','--max-old-space-size','160','--worker-idle-minutes','10','--min-mem-available-mb','50','--alert-file','/tmp/alert')))
  const service=(w)=>spawnSync('/bin/sh',['/etc/S99ouro',w],{env,encoding:'utf8'}).stdout.trim()
  const job=async(label)=>{ n++; const want=done+1, t=Date.now(); say('JOB',label,'sent'); const m=ouro('msg','--to','slugger','Make a Desk card, write one line, mark it done.','--why','a test').then(x=>say('ouro msg left after',(Date.now()-t)/1000,'s',...x)); for(let i=0;i<900&&done<want;i++) await nap(1000); say('JOB',label,done>=want?'done in':'NOT DONE after',(Date.now()-t)/1000,'s'); await m }
  say(service('start')); await nap(25000); await job('warm-up'); await nap(20000); await chat('alone'); await nap(10000); say(service('stop')); await nap(3000)
  say('launcher is',fs.readFileSync(C+'/bin/ouro-launcher.js','utf8')===L.OURO_RECOVERY_LAUNCHER_SCRIPT?'this version\'s':'the KVM\'s old one'); say('READY'); fs.writeFileSync('/out/ready',''); while(!fs.existsSync('/out/go')) await nap(500)
  say(service('start')); await nap(70000); fs.writeFileSync('/out/t0',String(Date.now()/1000)); const ref='/tmp/remote.git/refs/heads/main', pushes=[], look=setInterval(()=>{ try{ const at=fs.statSync(ref).mtimeMs/1000; if(at>(pushes.at(-1)?.at??times.t0)) pushes.push({at,sha:fs.readFileSync(ref,'utf8').trim()}) }catch{} },500); times.t0=now()
  let told; const heard=new Promise(r=>told=r); fire=()=>chat('during').then(told); await job('cold'); await Promise.all([nap(150000),Promise.race([heard,nap(300000)])]); clearInterval(look); fs.writeFileSync('/out/t1',String(Date.now()/1000)); say('cards done:',sh('grep -l "^status: done" desk/house/speed-test-*/task.md 2>/dev/null | wc -l').trim(),'of 2')
  const count=(c)=>execSync(c,{encoding:'utf8',cwd:root,env:{...process.env,HOME:home}}).trim(); for(let i=0;i<60&&count('git log --oneline | wc -l').trim()!==count('git -C /tmp/remote.git rev-list --count main');i++) await nap(3000) // a push may wait, never be lost
  const card=sh('git log -1 --format=%H -- desk/house/speed-test-2').trim(); times.saved=pushes.find(p=>{ try{ execSync(`git merge-base --is-ancestor ${card} ${p.sha}`,{cwd:root,env:{...process.env,HOME:home},stdio:'ignore'}); return true }catch{ return false } })?.at
  fs.writeFileSync('/out/chat.json',JSON.stringify({when:WHEN,times,chats,pushes}))
  for(const f of sh(`find ${home} -name '*.ndjson'`).trim().split('\n').filter(Boolean)) fs.writeFileSync('/out/log-'+f.replace(home,'').replace(/[^a-z.]+/gi,'-'),fs.readFileSync(f,'utf8').split('\n').filter(l=>{ const m=l.match(/"ts":"([^"]+)/); return m&&Date.parse(m[1])/1000>=times.t0-1 }).join('\n')) // when the job's after-work ended, and what held the chat
  say('commits',sh('git log --oneline | wc -l').trim(),'pushed',execSync('git -C /tmp/remote.git rev-list --count main',{encoding:'utf8'}).trim(),'alert',fs.existsSync('/tmp/alert')); process.exit(0)
})().catch(e=>{console.error(e);process.exit(1)})
