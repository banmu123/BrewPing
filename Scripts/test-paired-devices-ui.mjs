/** Real Chromium component test, with synthetic Tauri IPC. No agent, account, or pairing file.
 * Prerequisites: npm ci in Sources/BrewPingwinDesktop; Playwright installed there, or
 * PLAYWRIGHT_MODULE=/absolute/path/to/playwright/index.mjs. Optional SCREENSHOT_DIR.
 */
import assert from "node:assert/strict";
import { mkdtemp, writeFile, rm, mkdir, realpath } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath, pathToFileURL } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const frontend = path.join(root, "Sources/BrewPingwinDesktop");
const require = createRequire(path.join(frontend, "package.json"));
const { createServer } = await import(pathToFileURL(require.resolve("vite")));
const { default: react } = await import(pathToFileURL(require.resolve("@vitejs/plugin-react")));
const { default: tailwind } = await import(pathToFileURL(require.resolve("@tailwindcss/vite")));
const { chromium } = await import(pathToFileURL(process.env.PLAYWRIGHT_MODULE || require.resolve("playwright")));
const directory = await realpath(await mkdtemp(path.join(tmpdir(), "brewping-device-ui-")));
const api = path.join(directory, "api.mjs");
await writeFile(api, `
const clone = x => JSON.parse(JSON.stringify(x));
const device = (id, name) => ({id, name, platform:'ios', createdAt:'2026-01-01T00:00:00Z',lastSeenAt:'2026-01-01T00:00:00Z',lastAddress:null,revokedAt:null});
const mock = window.credentialMock = { state:{devices:[device('dev_00000001','Phone A'),device('dev_00000002','Phone B')],legacy:{createdAt:'2026-01-01T00:00:00Z',revokedAt:null}},calls:[],holdReads:false,holdMutation:false,reads:[],mutations:[],failNext:false };
mock.releaseReads = () => { for (const resolve of mock.reads.splice(0)) resolve(); };
mock.releaseMutations = () => { for (const resolve of mock.mutations.splice(0)) resolve(); };
export async function invoke(command, args) {
  if(command === 'get_paired_devices') { const state = clone(mock.state); if(mock.holdReads) await new Promise(r=>mock.reads.push(r)); return state; }
  mock.calls.push({command,args});
  if(mock.failNext) { mock.failNext=false; throw new Error('synthetic persistence failure'); }
  if(mock.holdMutation) await new Promise(r=>mock.mutations.push(r));
  if(command === 'revoke_all_paired_devices') { for(const d of mock.state.devices) d.revokedAt='2026-01-02T00:00:00Z'; mock.state.legacy.revokedAt='2026-01-02T00:00:00Z'; return; }
  if(command === 'revoke_paired_device') { const device=args.id==='legacy'?mock.state.legacy:mock.state.devices.find(d=>d.id===args.id); if(!device) return false; device.revokedAt='2026-01-02T00:00:00Z'; return true; }
  throw new Error('Unexpected IPC command: '+command);
}
`);
const sourceURL = name => "/@fs/" + path.join(frontend, "src", name).split(path.sep).join("/");
await writeFile(path.join(directory, "index.html"), '<!doctype html><html><head><meta charset="UTF-8"></head><body><div id="root"></div><script type="module" src="/main.tsx"></script></body></html>');
await writeFile(path.join(directory, "fixture.css"), `@import ${JSON.stringify(sourceURL("styles/app.css"))};\n@source ${JSON.stringify(path.join(frontend,"src"))};\n`);
await writeFile(path.join(directory, "main.tsx"), `
import { createRoot } from 'react-dom/client';
import { I18nProvider } from ${JSON.stringify(sourceURL("i18n/index.tsx"))};
import { PairedDevicesCard } from ${JSON.stringify(sourceURL("components/PairedDevicesCard.tsx"))};
import './fixture.css';
createRoot(document.getElementById('root')!).render(<I18nProvider><main style={{maxWidth:480, margin:'32px auto',padding:12}}><PairedDevicesCard/></main></I18nProvider>);
`);
const server = await createServer({
  configFile: false, root: directory, plugins: [react(), tailwind()],
  resolve: { alias: [
    {find:"@tauri-apps/api/core",replacement:api},
    {find:"react-dom",replacement:path.dirname(require.resolve("react-dom/package.json"))},
    {find:"react",replacement:path.dirname(require.resolve("react/package.json"))},
  ], dedupe:["react","react-dom"] },
  server:{host:"127.0.0.1",port:0,fs:{allow:[directory,frontend]}},
});
let browser;
try {
  await server.listen();
  const url = `http://127.0.0.1:${server.httpServer.address().port}`;
  browser = await chromium.launch({headless:true,executablePath:process.env.CHROMIUM_EXECUTABLE || undefined});
  const page = await browser.newPage({viewport:{width:600,height:650}});
  const errors = [];
  page.on("pageerror", error => errors.push(error.message));
  await page.addInitScript(() => localStorage.setItem("brewping.langMode","en"));
  await page.goto(url);
  const row = name => page.getByRole("listitem").filter({hasText:name});
  await row("Phone A").waitFor();
  assert.equal(await page.getByRole("heading",{name:"Authorized devices"}).evaluate(e=>getComputedStyle(e.parentElement).display),"flex");
  if(process.env.SCREENSHOT_DIR) {
    await mkdir(process.env.SCREENSHOT_DIR,{recursive:true});
    await page.screenshot({path:path.join(process.env.SCREENSHOT_DIR,"paired-devices-en.png"),fullPage:true});
  }
  await row("Phone A").getByRole("button",{name:"Revoke access",exact:true}).click();
  assert.equal(await page.evaluate(()=>window.credentialMock.calls.length),0);
  const confirmation = page.getByRole("group");
  assert.equal(await page.getByRole("button",{name:"Cancel",exact:true}).evaluate(e=>e===document.activeElement),true);
  await confirmation.getByRole("button",{name:"Cancel",exact:true}).click();
  assert.equal(await page.evaluate(()=>window.credentialMock.calls.length),0);
  await row("Phone A").getByRole("button",{name:"Revoke access",exact:true}).click();
  await confirmation.getByRole("button",{name:"Revoke access",exact:true}).click();
  await row("Phone A").getByText("Revoked",{exact:true}).waitFor();
  assert.equal(await row("Phone B").getByRole("button",{name:"Revoke access",exact:true}).isEnabled(),true);
  console.log("PASS confirmation/cancel and selective revocation");

  await page.evaluate(()=>{window.credentialMock.failNext=true;});
  await row("Phone B").getByRole("button",{name:"Revoke access",exact:true}).click();
  await confirmation.getByRole("button",{name:"Revoke access",exact:true}).click();
  await page.getByRole("alert").waitFor();
  await page.waitForTimeout(5200); // one automatic read must not erase a failed mutation
  assert.equal(await page.getByRole("alert").isVisible(),true);
  assert.equal(await row("Phone B").getByRole("button",{name:"Revoke access",exact:true}).isEnabled(),true);
  console.log("PASS failed mutation remains visible across automatic refresh");

  await page.evaluate(()=>{window.credentialMock.holdReads=true;});
  await page.getByRole("button",{name:"Refresh",exact:true}).click();
  await page.waitForFunction(()=>window.credentialMock.reads.length>0);
  await page.evaluate(()=>{window.credentialMock.holdReads=false;window.credentialMock.holdMutation=true;});
  await row("Phone B").getByRole("button",{name:"Revoke access",exact:true}).click();
  await confirmation.getByRole("button",{name:"Revoke access",exact:true}).click();
  await page.waitForFunction(()=>window.credentialMock.mutations.length===1);
  assert.equal(await page.getByRole("button",{name:"Refresh",exact:true}).isDisabled(),true);
  await page.evaluate(()=>window.credentialMock.releaseMutations());
  await row("Phone B").getByText("Revoked",{exact:true}).waitFor();
  await page.evaluate(async()=>{window.credentialMock.releaseReads();await new Promise(requestAnimationFrame);await new Promise(requestAnimationFrame);});
  assert.equal(await row("Phone B").getByText("Revoked",{exact:true}).isVisible(),true);
  console.log("PASS in-flight mutation and stale-read isolation");

  const legacy = page.locator("section").locator("div").filter({has:page.getByText("Legacy shared token",{exact:true})}).filter({has:page.getByRole("button",{name:"Revoke access",exact:true})}).last();
  await legacy.getByRole("button",{name:"Revoke access",exact:true}).click();
  await confirmation.getByText("Revoking this requires every client using the old shared token to pair again.",{exact:true}).waitFor();
  await confirmation.getByRole("button",{name:"Cancel",exact:true}).click();
  console.log("PASS explicit legacy warning");

  const chinese = await browser.newPage();
  await chinese.addInitScript(()=>localStorage.setItem("brewping.langMode","zh"));
  await chinese.goto(url);
  await chinese.getByRole("heading",{name:"已授权的设备",exact:true}).waitFor();
  if(process.env.SCREENSHOT_DIR) await chinese.screenshot({path:path.join(process.env.SCREENSHOT_DIR,"paired-devices-zh.png"),fullPage:true});
  assert.deepEqual(errors,[]);
  console.log("PASS Chinese localization and no browser runtime errors");
} finally {
  await browser?.close(); await server.close(); await rm(directory,{recursive:true,force:true});
}
