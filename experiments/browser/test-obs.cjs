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
const {spawn}=require('node:child_process'),path=require('node:path');
const sleep=ms=>new Promise(r=>setTimeout(r,ms));
async function start(kind) {
 const temp=fs.mkdtempSync(path.join(__dirname,'mytest-')), ready=path.join(temp,'addr');
 const child=spawn(path.join(__dirname,kind,'obscura.exe'),['serve','--host','127.0.0.1','--port','0','--ready-file',ready,'--allow-private-network'],{windowsHide:true,cwd:temp,stdio:'ignore'});
 try{
  for(let i=0;i<200&&!fs.existsSync(ready);i++)await sleep(10);
  const addr=fs.readFileSync(ready,'utf8').trim();
  const info=JSON.parse(addr);const url=info.host==='127.0.0.1'&&('127.0.0.1:'+info.port);
  if(!url)throw Error('check ready file '+addr.slice(0,125));
  const b=await pup.connect({browserURL:'http://'+url,protocolTimeout:3500});
  return {child,b};
 }catch(e){child.kill();throw e;}
}
server.listen(0,'127.0.0.1',async()=>{
try{
for(const kind of ['obs','obs-no-render']){
 const cold=[],warm=[];
 for (let i=0;i<5;i++){
  const t=performance.now(),{child,b}=await start(kind);
  try{await check(1,b,'anchor')}catch(e){console.log(kind,'anchor',e.message.slice(0,220));break}
  finally{await b.disconnect();child.kill();if(child.exitCode===null&&child.signalCode===null)await Promise.race([new Promise(r=>child.once('exit',r)),sleep(200)]);}
  cold.push(Math.round(performance.now()-t));
 }
 const {child,b}=await start(kind);
 try{
 for (const name of [...(cold.length?Array(5).fill('anchor'):[]),'icon-popup','late-section','batches']) {
   const t=performance.now();
   try{await check(1,b,name); const ms=Math.round(performance.now()-t);if(name==='anchor')warm.push(ms);else console.log(kind,name,'OK',ms)}
   catch(e){console.log(kind,name,'error',e.message.slice(0,200))}
 }
 console.log(kind,'cold',cold,'warm',warm)
 }finally{await b.disconnect();child.kill()}
}
}catch(e){console.error(e.message.slice(0,250));process.exitCode=1}finally{server.close()}
})
