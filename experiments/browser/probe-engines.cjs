// Engine probe v2: what Haul's walk/driver actually needs from a browser,
// over the same CDP Haul speaks (raw CDP in Rust; Puppeteer here).
// Uniform path for every engine. Fixtures mirror walk_suite.rs shapes.
// Probes: geometry (real layout), timers, iframe postMessage, isolated
// world (page marker invisible), Fetch failRequest navigation guard,
// Haul's handoff.js + WALK_STEPS against suite fixtures, cold time, RSS.
// Usage: node probe-engines.cjs [filter]   (hard timeout per engine: 90s)
// Requires the Obscura builds in obs/, obs-no-render/, obs-stealth/
// subfolders (see README) and `npm ci` in this directory.
const fs = require('node:fs'), http = require('node:http'), path = require('node:path');
const { spawn, execFileSync } = require('node:child_process');
const pup = require('puppeteer-core');

const read = n => fs.readFileSync(path.join(__dirname, '../../crates/haul-desktop/src/', n), 'utf8');
const stepsSrc = read('chromium.rs').split('const WALK_STEPS: &str = r#"')[1].split('"#;')[0];
const handoffSrc = 'window.__haulLists=true;window.__haulDevTools=true;window.__haulWalks=true;\n' + read('handoff.js');
const suiteSrc = read('walk_suite.rs');

function fixtureFor(p) {
  const markers = ['"GET", "' + p + '") => html(', '"GET","' + p + '") => html('];
  for (const marker of markers) {
    const i = suiteSrc.indexOf(marker);
    if (i >= 0) {
      const raw = suiteSrc.slice(i + marker.length).split('r#"')[1].split('"#,')[0];
      return raw.replace(/\{P\}/g, PORT).replace(/\{BUTTON\}/g, 'font-size:20px;padding:10px 30px');
    }
  }
  return null;
}

const CAP = {
  '/cap': `<!doctype html><html><head><title>cap</title></head><body>
    <div id="box" style="position:absolute;left:37px;top:53px;width:120px;height:40px">B</div>
    <input type="checkbox" id="cb" style="position:absolute;left:10px;top:10px">
    <iframe id="fr" src="/inner" style="width:90px;height:80px"></iframe>
    <script>
      window.__marker = 'PAGE_SECRET';
      document.getElementById('cb').addEventListener('change', e => { window.__checked = e.target.checked; });
      setTimeout(() => { document.getElementById('box').style.left = '99px'; window.__timerFired = true; }, 300);
      window.addEventListener('message', e => { window.__got = String(e.data); });
    </script></body></html>`,
  '/inner': `<!doctype html><html><body><script>parent.postMessage('from-frame','*');</script>inner</body></html>`,
};

let PORT = 0;
const server = http.createServer((req, res) => {
  const body = fixtureFor(req.url) || CAP[req.url];
  if (!body) { res.writeHead(404); res.end(); return; }
  res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8',
    'Content-Security-Policy': "default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval'; style-src 'unsafe-inline'; frame-src 'self'" });
  res.end(body);
});
const sleep = ms => new Promise(r => setTimeout(r, ms));

function rssOf(pid) {
  if (!pid) return null;
  try {
    const out = execFileSync('powershell', ['-NoProfile', '-Command',
      `(Get-Process -Id ${pid} -ErrorAction SilentlyContinue).WS`], { encoding: 'utf8' });
    const n = parseInt(out, 10);
    return Number.isFinite(n) ? Math.round(n / 1048576) : null;
  } catch { return null; }
}

async function probe(browser, label) {
  const base = `http://127.0.0.1:${PORT}`;
  const r = {};
  const t = (name, ok, extra) => { r[name] = (ok ? 'pass' : 'FAIL') + (extra ? ' ' + extra : ''); };
  const ctx = await browser.createBrowserContext().catch(() => null);
  const page = ctx ? await ctx.newPage() : await browser.newPage();
  try {
    await page.goto(base + '/cap', { waitUntil: 'domcontentloaded', timeout: 8000 });
    await sleep(700);
    const g = await page.evaluate(() => {
      const b = document.getElementById('box').getBoundingClientRect();
      return { x: b.x, w: b.width, timer: !!window.__timerFired, got: window.__got, ua: navigator.userAgent.slice(0, 44) };
    });
    t('geometry', g.x === 99 && g.w === 120, `x=${g.x} w=${g.w}`);
    t('timer', g.timer === true);
    t('iframe-postMessage', g.got === 'from-frame', `got=${g.got}`);
    r._ua = g.ua;
  } catch (e) { t('load+page-world', false, String(e.message).slice(0, 120)); }
  for (const name of ['anchor', 'icon-popup', 'late-section', 'batches']) {
    try {
      const p2 = ctx ? await ctx.newPage() : await browser.newPage();
      await p2.evaluateOnNewDocument(handoffSrc).catch(() => {});
      await p2.goto(base + '/' + name, { waitUntil: 'domcontentloaded', timeout: 8000 });
      if (name === 'anchor' || name === 'icon-popup') {
        const found = await p2.evaluate(stepsSrc);
        const okA = name === 'anchor'
          ? found.steps?.[0]?.leads === 'https://mega.nz/file/abc123#AAAAAAAA'
          : (found.targets || []).filter(x => x.startsWith('https://pixeldrain.com/')).join() === 'https://pixeldrain.com/u/abc123';
        r['fixture:' + name] = (okA ? 'pass' : 'FAIL') + ' ' + JSON.stringify(found).slice(0, 140);
      } else {
        await p2.waitForFunction(() => !!window.__haulHandoff?.downloads?.length, { timeout: 6000 }).catch(() => {});
        const res = await p2.evaluate(() => window.__haulHandoff).catch(() => null);
        const want = (name === 'batches' ? ['first', 'second', 'third'] : ['abc123']).map(i => 'https://short.example/' + i);
        r['fixture:' + name] = (JSON.stringify(res?.downloads || []) === JSON.stringify(want) ? 'pass' : 'FAIL') + ' ' + JSON.stringify(res?.downloads || []).slice(0, 140);
      }
      await p2.close().catch(() => {});
    } catch (e) { r['fixture:' + name] = 'FAIL ' + String(e.message).slice(0, 140); }
  }
  let cdp;
  try { cdp = await page.createCDPSession(); } catch (e) { t('cdp-session', false, String(e.message).slice(0, 100)); }
  if (cdp) {
    try {
      const frameId = page.mainFrame()._id;
      const { executionContextId } = await cdp.send('Page.createIsolatedWorld', { frameId, worldName: 'haul-probe' });
      const ev = await cdp.send('Runtime.evaluate', { expression: 'typeof window.__marker', contextId: executionContextId, returnByValue: true });
      t('isolated-world', ev.result?.value === 'undefined', `marker=${ev.result?.value}`);
    } catch (e) { t('isolated-world', false, String(e.message).slice(0, 120)); }
    try {
      await cdp.send('Fetch.enable', { patterns: [{ urlPattern: '*blocked*' }] });
      let mode = 'none';
      const onPaused = async (ev) => {
        try { await cdp.send('Fetch.failRequest', { requestId: ev.requestId, errorReason: 'Aborted' }); mode = 'failed'; }
        catch (e) { mode = 'fail-error:' + String(e.message).slice(0, 80); }
      };
      cdp.on('Fetch.requestPaused', onPaused);
      await page.evaluate(() => { const a = document.createElement('a'); a.href = '/blocked'; a.id = 'blk'; document.body.appendChild(a); a.click(); }).catch(() => {});
      await sleep(900);
      cdp.off('Fetch.requestPaused', onPaused);
      const alive = await page.evaluate(() => !!document.getElementById('box')).catch(() => false);
      t('fetch-fail-nav', mode === 'failed' && alive === true, `mode=${mode} alive=${alive}`);
      await cdp.send('Fetch.disable').catch(() => {});
    } catch (e) { t('fetch-fail-nav', false, String(e.message).slice(0, 120)); }
    try { await cdp.detach(); } catch {}
  }
  await page.close().catch(() => {});
  if (ctx) await ctx.close().catch(() => {});
  return r;
}

async function runChromium(exe, label) {
  const t0 = performance.now();
  const b = await pup.launch({ executablePath: exe, headless: true });
  const cold = Math.round(performance.now() - t0);
  const r = await probe(b, label);
  const mb = await rssOf(b.process()?.pid);
  await b.close().catch(() => {});
  return { cold_ms: cold, rss_mb: mb, ...r };
}

async function runObs(kind) {
  const exe = (kind === 'obs-stealth' && process.env.HAUL_OBSCURA) || path.join(__dirname, kind, 'obscura.exe');
  const temp = fs.mkdtempSync(path.join(__dirname, 'probe-'));
  const ready = path.join(temp, 'addr');
  const t0 = performance.now();
  const child = spawn(exe, ['serve', '--host', '127.0.0.1', '--port', '0', '--ready-file', ready, '--allow-private-network'], { windowsHide: true, cwd: temp, stdio: 'ignore' });
  let b;
  try {
    for (let i = 0; i < 200 && !fs.existsSync(ready); i++) await sleep(10);
    const info = JSON.parse(fs.readFileSync(ready, 'utf8').trim());
    b = await pup.connect({ browserURL: `http://${info.host}:${info.port}`, protocolTimeout: 8000 });
    const cold = Math.round(performance.now() - t0);
    const r = await probe(b, kind);
    const mb = await rssOf(child.pid);
    return { cold_ms: cold, rss_mb: mb, ...r };
  } finally {
    try { await b?.disconnect(); } catch {}
    try { child.kill(); } catch {}
  }
}

server.listen(0, '127.0.0.1', async () => {
  PORT = server.address().port;
  const filter = process.argv[2] || '';
  const engines = [
    ['edge', () => runChromium(path.join(process.env['ProgramFiles(x86)'], 'Microsoft/Edge/Application/msedge.exe'), 'edge')],
    ...(process.env.HAUL_CHROMIUM ? [['chromium', () => runChromium(process.env.HAUL_CHROMIUM, 'chromium')]] : []),
    ['obs', () => runObs('obs')],
    ['obs-no-render', () => runObs('obs-no-render')],
    ['obs-stealth', () => runObs('obs-stealth')],
  ].filter(([n]) => !filter || filter.split(',').some(f => n.includes(f)));
  const out = {};
  for (const [name, fn] of engines) {
    console.log('===', name);
    try {
      out[name] = await Promise.race([
        fn(),
        sleep(90000).then(() => { throw new Error('engine timeout 90s'); }),
      ]);
    } catch (e) { out[name] = { error: String(e.message).slice(0, 240) }; }
    console.log(name, JSON.stringify(out[name]).slice(0, 2600));
  }
  fs.writeFileSync(process.env.HAUL_PROBE_RESULTS || path.join(__dirname, 'probe-results.json'), JSON.stringify(out, null, 1));
  server.close();
  process.exit(0);
});
