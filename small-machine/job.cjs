const fs=require('fs'),path=require('path'),{spawnSync,spawn,execSync}=require('child_process')
const PKG='/ouro/node_modules/@ouro.bot/cli', D=PKG+'/dist/heart'
process.chdir(PKG); const nap=(ms)=>new Promise(r=>setTimeout(r,ms)), say=(...a)=>console.log(new Date().toISOString().slice(11,21),...a)
const text=(m)=>typeof m.content==='string'?m.content:(m.content||[]).map(c=>c.text||'').join(' ')
let n=0,done=0
const {createHermeticRuntimeHarness}=require('/t/harness.cjs')
const reply=(messages)=>{ const last=messages.at(-1); if(last.role==='tool') say('tool said',text(last).replace(/\s+/g,' ').slice(0,140))
  const step=messages.slice(messages.findLastIndex(m=>m.role==='user')).filter(m=>m.role==='tool').length, slug='speed-test-'+n
  say('model call',step)
  if(step===0) return {wait:4000,calls:[{name:'mcp__desk__task_create',args:{track:'house',slug,title:'Speed test',status:'processing',body:'This was a test.',steps:[{id:'say-so',state:'pending',depends_on:[],repo:'—'}]}}]}
  if(step===1) return {wait:3000,calls:[{name:'mcp__desk__task_update',args:{track:'house',slug,status:'done',step:{id:'say-so',state:'delivered',evidence:'the line on this card'},evidence:{kind:'steps'},note:'This was a test.'}}]}
  done++; if(done>n) return {text:'finished'}; return {wait:3000,calls:[{name:'rest',args:{}}]} }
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
  say(service('start')); await nap(25000); await job('warm-up'); await nap(20000); say(service('stop')); await nap(3000)
  say('launcher is',fs.readFileSync(C+'/bin/ouro-launcher.js','utf8')===L.OURO_RECOVERY_LAUNCHER_SCRIPT?'this version\'s':'the KVM\'s old one'); say('READY'); fs.writeFileSync('/out/ready',''); while(!fs.existsSync('/out/go')) await nap(500)
  say(service('start')); await nap(70000); fs.writeFileSync('/out/t0',String(Date.now()/1000)); await job('cold'); await nap(150000); fs.writeFileSync('/out/t1',String(Date.now()/1000)); say('cards done:',sh('grep -l "^status: done" desk/house/speed-test-*/task.md 2>/dev/null | wc -l').trim(),'of 2')
  const count=(c)=>execSync(c,{encoding:'utf8',cwd:root,env:{...process.env,HOME:home}}).trim(); for(let i=0;i<60&&count('git log --oneline | wc -l').trim()!==count('git -C /tmp/remote.git rev-list --count main');i++) await nap(3000) // a push may wait, never be lost
  say('commits',sh('git log --oneline | wc -l').trim(),'pushed',execSync('git -C /tmp/remote.git rev-list --count main',{encoding:'utf8'}).trim(),'alert',fs.existsSync('/tmp/alert')); process.exit(0)
})().catch(e=>{console.error(e);process.exit(1)})
