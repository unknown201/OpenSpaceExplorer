// Real UI + WebSocket + restart check from the deterministic Mun report checkpoint.
// Transfer/return geometry is a declared fixture; this is not a flown Mun mission.
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import fs from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import net from 'node:net';
const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const require = createRequire(process.env.OSE_E2E_PACKAGE || path.join(root, 'e2e/package.json'));
const { chromium } = require('@playwright/test');
const fixtures = process.env.OSE_JOURNEY_FIXTURES || path.join(root, '.cache/exploration-evidence');
const out = path.join(fixtures, 'browser');
const executable = process.env.OSE_SERVER_EXE;
const web = process.env.OSE_STATIC_DIR;
assert.ok(executable && web, 'Set OSE_SERVER_EXE and OSE_STATIC_DIR to the matching fresh builds');
await fs.mkdir(out, {recursive:true});
const runId=Date.now();
for (const name of ['failure.json','failure.png']) {
  await fs.rename(path.join(out,name),path.join(out,`previous-${runId}-${name}`))
    .catch(error=>{ if(error.code!=='ENOENT') throw error; });
}
await fs.writeFile(path.join(out,'results.json'),JSON.stringify({status:'running'}));
const savePath = path.join(out, 'save.json');
const accountsPath = path.join(out, 'accounts.json');
await fs.copyFile(path.join(fixtures, 'mun_collected_data36_sample108.json'), savePath);
const campaignId=JSON.parse(await fs.readFile(savePath,'utf8')).campaign.id;
// Each invocation has its own accounts file; no player accounts are overwritten.
const runAccounts = accountsPath.replace('.json', `-${Date.now()}.json`);
const listener = net.createServer();
listener.listen(0, '127.0.0.1'); await once(listener, 'listening');
const port = listener.address().port; await new Promise(r => listener.close(r));
const base = `http://127.0.0.1:${port}`;
let server;
let browser;
let page;
const events = [];
async function start() {
  server = spawn(executable, ['--listen',`127.0.0.1:${port}`,'--db',runAccounts,
    '--save',savePath,'--save-interval-s','0.2','--static-dir',web,
    ...(process.env.OSE_ASSETS_DIR ? ['--assets-dir',process.env.OSE_ASSETS_DIR] : [])],
    {cwd:root, windowsHide:true, stdio:['ignore','ignore','pipe']});
  server.stderr.on('data', () => {});
  for (let i=0;i<300;i++) {
    if (server.exitCode !== null) throw new Error(`server exited ${server.exitCode}`);
    if (await fetch(`${base}/health`).then(r=>r.ok).catch(()=>false)) return;
    await new Promise(r=>setTimeout(r,100));
  }
  throw new Error('server startup timeout');
}
async function stop() {
  if (server && server.exitCode === null) { const exited=once(server,'exit'); server.kill(); await exited; }
}
async function saved(predicate) {
  for (let i=0;i<300;i++) {
    const value=await fs.readFile(savePath,'utf8').then(JSON.parse).catch(()=>null);
    if (value && predicate(value)) return value;
    await new Promise(r=>setTimeout(r,100));
  }
  throw new Error('saved state timeout');
}
try {
  await start();
  browser = await chromium.launch({headless:true,args:['--disable-gpu']});
  page = await browser.newPage({viewport:{width:1440,height:1000}});
  page.on('pageerror', e=>events.push({kind:'pageerror',message:e.message}));
  page.on('dialog', dialog=>dialog.accept());
  async function capture(name) {
    await page.locator('#loading').waitFor({state:'hidden'});
    await page.screenshot({path:path.join(out,name)});
  }
  async function join() {
    await page.goto(base);
    await page.locator('#play').click();
    await page.locator(`[data-ose="session"][data-ose-id="${campaignId}"] [data-ose="session-join"]`).click();
    await page.locator('[data-ose="ksc"]').waitFor({state:'visible'});
    const hints=page.getByRole('button',{name:'No more hints',exact:true});
    if (await hints.isVisible()) await hints.click();
  }
  async function fly() {
    await page.locator('[data-ose="ksc-tracking"]').click();
    await page.locator('[data-ose="ts-vessel"]').first().click();
    await page.locator('[data-ose="ts-fly"]').click();
    await page.locator('[data-ose="flight"].open').waitFor();
  }
  // Check a genuinely fresh agency through the menu before resuming the separate
  // deterministic Mun fixture. Its science is never copied into that fixture.
  await page.goto(base);
  await page.locator('#play').click();
  await page.locator('#create-details > summary').click();
  await page.locator('#create-mode').selectOption('Exploration');
  await page.locator('#create-name').fill('Fresh browser exploration audit');
  await page.locator('#create').click();
  await page.locator('[data-ose="ksc"]').waitFor({state:'visible'});
  const hints=page.getByRole('button',{name:'No more hints',exact:true});
  if (await hints.isVisible()) await hints.click();
  await page.locator('[data-ose="ksc-rnd"]').click();
  assert.match(await page.locator('[data-ose="rd-summary"]').innerText(),/0 science points free of 0/);
  await page.locator('[data-ose="rnd-back"]').click();
  await page.locator('[data-ose="ksc-mission"]').click();
  assert.equal(await page.locator('[data-ose="mc-mission"]').count(),1);
  assert.equal(await page.locator('[data-ose="mc-mission"]').getAttribute('data-ose-mission'),'Main_Kerbin_01');
  await capture('fresh-mission-order.png');
  await page.locator('[data-ose="mc-back"]').click();
  await page.locator('[data-ose="ksc-sessions"]').click();
  events.push({kind:'fresh_campaign',capacity:0,allocated:0,missions:['Main_Kerbin_01']});
  await join();
  await fly();
  await page.locator('#fh-inv-btn').click();
  await page.locator('#fh-inv-list .inv-report').nth(2).waitFor();
  events.push({kind:'inventory_before',text:await page.locator('#fh-inv-list').innerText()});
  console.log('UI: restored Mun inventory contains three reports');
  await capture('mun-before-transmission.png');
  await page.locator('#fh-transmit').click();
  const sent = await saved(v=>v.campaign.science.submitted.length===2 && v.vessels[0]?.science.length===1);
  assert.ok(sent.vessels[0].science[0].sample);
  assert.equal(sent.vessels[0].science[0].value,108);
  assert.equal(sent.campaign.science.submitted.reduce((sum,x)=>sum+x.report.value,0),60);
  events.push({kind:'data_sent',capacity:360,remaining:sent.vessels[0].science});
  console.log('UI: data submitted, sample retained');
  await capture('mun-sample-retained.png');
  // Use the actual in-game save/load buttons, then reconnect the browser page.
  await page.keyboard.press('Escape');
  await page.locator('#to-quicksave').click();
  await page.locator('#to-quickload').click();
  await join();
  await fly();
  await saved(v=>v.vessels[0]?.science.length===1 && v.vessels[0].science[0].sample);
  await stop();
  // Preserve the real browser campaign, reports, points and ownership. Only the
  // vessel's return coordinates are borrowed from the declared geometry fixture.
  const current=JSON.parse(await fs.readFile(savePath,'utf8'));
  const returned=JSON.parse(await fs.readFile(path.join(fixtures,'return_geometry_fixture.json'),'utf8'));
  const vessel=current.vessels[0], geometry=returned.vessels[0];
  vessel.body=geometry.body;
  vessel.elements=geometry.elements;
  for (const field of ['r','v','facing','own_top','angvel','roll_rate',
    'landed','splashed','crashed','tipped','ground_contact']) {
    vessel.flight[field]=geometry.flight[field];
  }
  current.campaign.quicksave=null;
  await fs.writeFile(savePath,JSON.stringify(current));
  await start();
  await join();
  await fly();
  await page.locator('#fh-recover').click();
  await saved(v=>v.vessels.length===0 && v.campaign.science.submitted.length===3);
  console.log('UI: sample recovered on Kerbin');
  await capture('sample-recovery.png');
  // Recovery returns to the KSC or shows its report; close the report when present.
  const reportClose=page.locator('[data-ose="fr-close"]');
  if (await reportClose.isVisible()) await reportClose.click();
  if (!(await page.locator('[data-ose="ksc"]').isVisible())) await page.locator('#ksc-button').click();
  await page.locator('[data-ose="ksc-mission"]').click();
  await page.locator('[data-ose="mc-mission"][data-ose-mission="Main_Mun_OSS"]').click();
  await page.locator('[data-ose="mc-turnin"]').click();
  await saved(v=>v.campaign.science.missions.find(m=>m.id==='Main_Mun_OSS')?.turned_in);
  await capture('mission-reward.png');
  await page.locator('[data-ose="mc-back"]').click();
  await page.locator('[data-ose="ksc-rnd"]').click();
  await page.locator('[data-ose="rd-node"][data-ose-node="tNode_0v_utility"]').click();
  await page.locator('[data-ose="rd-research"]').click();
  await saved(v=>v.campaign.science.unlocked.includes('tNode_0v_utility'));
  await capture('research-final.png');
  events.push({kind:'final_rnd',text:await page.locator('[data-ose="rd-summary"]').innerText()});
  assert.match(events.at(-1).text,/733 science points free of 768/);
  await stop();
  await start();
  await join();
  await page.locator('[data-ose="ksc-rnd"]').click();
  await page.locator('[data-ose="rd-node"][data-ose-node="tNode_0v_utility"].researched').waitFor();
  assert.match(await page.locator('[data-ose="rd-summary"]').innerText(),/733 science points free of 768/);
  assert.equal(events.filter(e=>e.kind==='pageerror').length,0,JSON.stringify(events));
  await fs.writeFile(path.join(out,'results.json'),JSON.stringify({status:'passed',
    boundary:'Seeded Mun checkpoint; fixture return geometry; Canvas renderer. Not a fully flown or native KSP2 UI comparison.',
    events},null,2));
  console.log('PASS: UI transmission retains 108-point sample; F5/F9, page reconnect, server restart, recovery, reward, research and second restart.');
} catch(error) {
  await page?.screenshot({path:path.join(out,'failure.png')}).catch(()=>{});
  await fs.writeFile(path.join(out,'failure.json'),JSON.stringify({error:String(error),events},null,2));
  await fs.writeFile(path.join(out,'results.json'),JSON.stringify({status:'failed',error:String(error),events},null,2));
  throw error;
} finally {
  await browser?.close();
  await stop();
}
