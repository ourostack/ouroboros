const fs=require('fs'),wt=require('worker_threads'),cp=require('child_process');const out=process.env.PROBE_OUT;if(out){
const t0=Date.now(),who=process.pid+(wt.isMainThread?'':'/w'+wt.threadId);
const w=(m)=>{const u=process.memoryUsage();fs.appendFileSync(out,`${((Date.now()-(+process.env.PROBE_T0||t0))/1000).toFixed(1)} ${who} rss=${u.rss>>20} heap=${u.heapUsed>>20}/${u.heapTotal>>20} ext=${u.external>>20} ab=${u.arrayBuffers>>20} ${m}\n`)};
w('START '+process.argv.slice(1,4).map(x=>x.split('/').slice(-2).join('/')).join(' '));
let hi=0;setInterval(()=>{const r=process.memoryUsage().rss>>20;if(r>hi+8){hi=r;w('up')}},100).unref();
if(wt.isMainThread){for(const k of ['spawn','spawnSync','execFile','execFileSync'])  {const o=cp[k];cp[k]=function(c,a,...r){w(k+' '+String(c).split('/').pop()+' '+(Array.isArray(a)?a:[]).filter(x=>!/^core\.|^-c$|^log\.|^-C$/.test(x)).join(' ').slice(0,120));return o.call(this,c,a,...r)}};require('module').syncBuiltinESMExports();
process.on('exit',()=>w('EXIT maxrss='+(process.resourceUsage().maxRSS>>10)))}
const W=wt.Worker;wt.Worker=class extends W{constructor(u,o){super(u,o);w('WORKER '+String(u).split('/').pop())}};require('module').syncBuiltinESMExports();}
