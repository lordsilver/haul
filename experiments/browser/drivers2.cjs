const fs=require('node:fs'),http=require('node:http'),assert=require('node:assert/strict');
const pw=require('playwright-core'), pup=require("puppeteer-core");
const read=n=>fs.readFileSync("crates/haul-desktop/src/"+n,'utf8');
const steps=read('chromium.rs').split('const WALK_STEPS: &str = r#"')[1].split('"#;')[0];
const script='window.__haulLists=true;window.__haulDevTools=true;window.__haulWalks=true;\n'+read('handoff.js');
const html=read('walk_suite.rs');
const server=http.createServer((req,res)=>{
 if(!['/anchor','/icon-popup','/batches','/late-section'].includes(req.url)){res.writeHead(404);res.end();return}
 const fixture=html.split('"GET", "'+req.url+'") => html(')[1].split('r#"')[1].split('"#,')[0];
 res.writeHead(200,{'Content-Type':'text/html; charset=utf-8','Content-Security-Policy':"default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval'; style-src 'unsafe-inline'"});res.end(fixture);
});
const edge=process.env["ProgramFiles(x86)"]+"\\Microsoft\\Edge\\Application\\msedge.exe";
const chrome=process.env.ProgramFiles+"\\Google\\Chrome\\Application\\chrome.exe";
const names=['Playwright Edge','Puppeteer Chrome','Playwright Firefox','Playwright Chrome'];
const launch=n=>n===0?pw.chromium.launch({executablePath:edge,headless:true}):n===1?pup.launch({executablePath:chrome,headless:true}):n===3?pw.chromium.launch({executablePath:chrome,headless:true}):pw.firefox.launch({headless:true});
const median=a=>a.slice().sort((x,y)=>x-y)[Math.floor(a.length/2)];
async function check(n,b,path) {
 const context=n===1?await b.createBrowserContext():await b.newContext({serviceWorkers:'block'});
 try{
  const page=await context.newPage();
  if (path!=='anchor') {
    if(n===1)await page.evaluateOnNewDocument(script);else await page.addInitScript({content:script});
  }
  await page.goto('http://127.0.0.1:'+server.address().port+'/'+path,{waitUntil:"domcontentloaded",timeout:6000});
  if (path==='anchor'||path==='icon-popup') {
    const found=await page.evaluate(steps);
    if (path==='anchor')assert.equal(found.steps[0].leads,'https://mega.nz/file/abc123#AAAAAAAA');
    else assert.deepEqual(found.targets.filter(x=>x.startsWith("https://pixeldrain.com/")),['https://pixeldrain.com/u/abc123']);
  } else {
    const ready=()=>!!window.__haulHandoff?.downloads?.length;
    if(n===1)await page.waitForFunction(ready,{timeout:5000});else await page.waitForFunction(ready,undefined,{timeout:5000});
    const result=await page.evaluate(()=>window.__haulHandoff);
    assert.deepEqual(result.downloads,(path==='batches'?['first','second','third']:['abc123']).map(i=>'https://short.example/'+i));
    assert(!JSON.stringify(result).includes("banner.zip"));
  }
 }finally{await context.close()}
}
server.listen(0,'127.0.0.1',async()=>{
try{
 const results=names.map(name=>({name,cold:[],warm:[],checks:{}}));
 for(let k=0;k<5;k++) for(let i=0;i<4;i++){
   const n=(i+k)%4, r=results[n], start=performance.now(),b=await launch(n);
   try{await check(n,b,'anchor')}finally{await b.close()}
   r.cold.push(Math.round(performance.now()-start));
 }
 for(let n=0;n<4;n++) {
   const r=results[n], b=await launch(n);r.version=await b.version();
   try{
    for(const path of ['anchor','anchor','anchor','anchor','anchor','icon-popup','late-section','batches']) {
      const t=performance.now();await check(n,b,path);const ms=Math.round(performance.now()-t);
      if(path==='anchor')r.warm.push(ms);else r.checks[path]=ms;
    }
    r.medianCold=median(r.cold);r.medianWarm=median(r.warm);console.log(JSON.stringify(r));
   }finally{await b.close()}
 }
}catch(e){console.error(e);process.exitCode=1}finally{server.close()}
})
