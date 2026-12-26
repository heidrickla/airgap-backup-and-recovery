// Behavioral test of the console page in headless Chromium, driven over the DevTools protocol.
// The page is served as the console serves it (index.html, the console scripts joined as /app.js,
// the same content security policy) with /api/overview from the fixture the console's own
// `ui_fixture` test writes. Presses and clicks are real input events, so the browser decides
// what a press on a native scrollbar does, as it does for a person.
//
//   node console/ui-test/run.mjs <overview.json> [assets dir]
//
// The assets directory defaults to console/assets; another one runs the same checks against an
// older copy of the page (how each check is shown to fail).
import { spawn } from "node:child_process";
import { withInfrastructure, testInfrastructure } from "./infrastructure.mjs";
import { testInventoryUx } from "./inventory-ux.mjs";
import { testBackupList } from "./inventory-backups.mjs";
import { testOperationsUx } from "./operations-ux.mjs";
import { withJobs, testJobs } from "./jobs.mjs";
import { membershipPreview, testJobRules } from "./job-rules.mjs";
import { withDestinations, testDestinations } from "./destinations.mjs";
import { testCapacity } from "./capacity.mjs";
import { testRefreshFocus } from "./refresh-focus.mjs";
import { testMenus } from "./menus.mjs";
import { testNative } from "./native.mjs";
import { testHyperv } from "./hyperv.mjs";
import { testReplication } from "./replication.mjs";
import { cleanroomFixture, testCleanroom } from "./cleanroom.mjs";
import { recoveryExamples } from "./docs-recovery.mjs";
import { withArchive, testArchive } from "./archive.mjs";
import { cleanupFixture, testCleanup } from "./cleanup.mjs";
import { testPoints } from "./points.mjs";
import { testRestoreUx } from "./restore-ux.mjs";
import { testRestoreHa } from "./restore-ha.mjs";
import { captureDocs, testPreview } from "./docs.mjs";
import { testStagedVm } from "./staged-vm.mjs";
import { applicationFixtureDownload, testApplicationRecovery } from "./application-recovery.mjs";
import { testDashboard, testWorkspaceAccess } from "./dashboard.mjs";
import { configurePortable, testPortable, portableRequest } from "./portable.mjs";
import { repositoryFixture, testRepositorySetup } from "./repo-setup.mjs";
import { reportingFixture, testReports } from "./reports.mjs";
import { startFixture, testStart } from "./start.mjs";
import { testNewcomer } from "./newcomer.mjs";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";

const [fixture, assetsArg] = process.argv.slice(2);
if (!fixture) {
  console.error("usage: node console/ui-test/run.mjs <overview.json> [assets dir]");
  process.exit(2);
}
const assets = assetsArg || path.join(import.meta.dirname, "..", "assets");
let overview = fs.readFileSync(fixture, "utf8");
const posted = [];
const repoFixture = repositoryFixture();
const cleanrooms = cleanroomFixture();
let guideRecovery;
const cleanups = cleanupFixture(path.join(path.dirname(fixture), "cleanup.json"));
const reportFixture = reportingFixture(process.env.AIRGAP_REPORTING_UI);
const start = startFixture(process.env.AIRGAP_START_UI);
const PROBE_ACTION = "20261117T020000-bbbbbb";
const STAGE_ACTION = "20261117T020000-cccccc";
const read = (f) => fs.readFileSync(path.join(assets, f), "utf8");
const page = read("index.html");
const scripts = ["app.js", "guest-files.js", "application-recovery.js", "directory-recovery.js", "cleanroom.js",
  "layout.js", "inventory.js", "inventory-backups.js", "service-links.js", "operations.js", "jobs.js", "job-rules.js", "storage.js", "menus.js",
  "metrics.js", "archive.js", "cleanup.js", "dashboard.js", "repo-setup.js", "portable.js", "reports.js","start.js","workspace.js"];
const optional = new Set(["directory-recovery.js", "cleanroom.js"]);
const script = scripts.filter(name=>!optional.has(name) || fs.existsSync(path.join(assets,name))).map(read).join("\n");
const CSP =
  "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'";
const HOLD = 800; // longer than layout.js's 450 ms hold

const server = http.createServer((req, res) => {
  const url = new URL(req.url, "http://x");
  const send = (code, type, body) => {
    res.writeHead(code, { "content-type": type, "content-security-policy": CSP, "cache-control": "no-store" });
    res.end(body);
  };
  // The console writes its server's zone on the page. The file itself has America/Chicago.
  if (url.pathname === "/") return send(200, "text/html; charset=utf-8", url.searchParams.has("zone")
    ? page.replace('data-zone="America/Chicago"', `data-zone="${url.searchParams.get("zone")}"`) : page);
  if (url.pathname === "/jobs.css") return send(200,"text/css; charset=utf-8",read("jobs.css"));
  if (url.pathname === "/storage.css") return send(200,"text/css; charset=utf-8",read("storage.css")+"\n"+read("menus.css")+"\n"+read("archive.css")+"\n"+read("cleanup.css")+"\n"+read("shell.css")+"\n"+read("points.css")+"\n"+read("inventory.css")+"\n"+read("operations.css")+"\n"+read("portable.css")+"\n"+read("application-recovery.css")+"\n"+read("reports.css")+"\n"+read("start.css"));
  if (url.pathname === "/app.js") return send(200, "text/javascript; charset=utf-8", script);
  if (url.pathname.startsWith("/api/portable/")) return portableRequest(req, res, url, send);
  if (url.pathname === "/api/approvals") {
    const queue = repoFixture.queue();
    return send(200, "application/json", JSON.stringify({...queue, records:[...queue.records,...cleanrooms.queue()]}));
  }
  if (url.pathname === "/api/cleanrooms") return send(200, "application/json", JSON.stringify(guideRecovery ? [guideRecovery.cleanroom] : cleanrooms.list()));
  if (guideRecovery && url.pathname === "/api/directory-recovery/corp-recovery") {
    return send(200, "application/json", JSON.stringify(guideRecovery.directory));
  }
  if (url.pathname === "/api/overview") return send(200, "application/json", overview);
  if (cleanups?.route(req,url,send)) return;
  if (reportFixture?.route(url,send)) return;
  if (start?.route(req,res,url,send)) return;
  const applicationFixture = process.env.AIRGAP_APPLICATION_UI;
  if (applicationFixture && url.pathname === "/api/download/" + applicationFixtureDownload) {
    return send(200, "application/vnd.sqlite3", fs.readFileSync(applicationFixture.replace(/\.json$/, ".sqlite")));
  }
  if (url.pathname === "/api/ha/files" && url.searchParams.has("rev")) {
    return send(200, "application/json", JSON.stringify(["configuration.yaml","automations.yaml"]));
  }
  if(url.pathname==="/api/jobs/membership-preview" && req.method==="POST" && req.headers["x-airgap-request"]==="1") {
    let payload="";
    req.on("data",chunk=>{payload+=chunk;});
    req.on("end",()=>send(200,"application/json",JSON.stringify(membershipPreview(JSON.parse(payload)))));
    return;
  }
  if(url.pathname==="/api/actions" && req.method==="POST" && req.headers["x-airgap-request"]==="1") {
    let payload="";
    req.on("data",b=>{payload+=b;});
    req.on("end",()=>{
      const { action } = JSON.parse(payload);
      posted.push(action);
      const cleanupAction = cleanups?.action(action);
      if (cleanupAction) return send(200,"application/json",JSON.stringify({id:cleanupAction,summary:"Cleanup fixture action"}));
      const cleanroomAction = cleanrooms.action(action);
      if (cleanroomAction) return send(200,"application/json",JSON.stringify({id:cleanroomAction,summary:"Cleanroom fixture action"}));
      const repositoryAction = repoFixture.action(action);
      if (repositoryAction) return send(200,"application/json",JSON.stringify({id:repositoryAction,summary:"Repository fixture action"}));
      const reportAction = reportFixture?.action(action);
      if (reportAction) return send(200,"application/json",JSON.stringify({id:reportAction,summary:"Reporting fixture action"}));
      const startAction = start?.action(action);
      if (startAction) return send(200,"application/json",JSON.stringify({id:startAction,summary:"Back up a system fixture action"}));
      const id = action.kind === "inventory-probe" ? PROBE_ACTION :
        action.kind === "archive-recovery" ? STAGE_ACTION : "20261117T020000-aaaaaa";
      const approval_required=action.kind==="destination" && action.task.op==="capacity";
      send(200,"application/json",JSON.stringify({id,summary:"Fixture request",approval_required}));
    });
    return;
  }
  const repositoryResult = url.pathname.startsWith("/api/actions/") && repoFixture.result(url.pathname.split("/")[3]);
  if (repositoryResult) return send(200,"application/json",JSON.stringify(repositoryResult));
  const cleanroomResult = url.pathname.startsWith("/api/actions/") && cleanrooms.result(url.pathname.split("/")[3]);
  if (cleanroomResult) return send(200,"application/json",JSON.stringify(cleanroomResult));
  const reportResult = url.pathname.startsWith("/api/actions/") && reportFixture?.result(url.pathname.split("/")[3]);
  if (reportResult) return send(200,"application/json",JSON.stringify(reportResult));
  if(url.pathname==="/api/actions/20261117T020000-aaaaaa") return send(200,"application/json",JSON.stringify({id:"20261117T020000-aaaaaa",state:"ok",message:"Imported"}));
  if (url.pathname===`/api/actions/${STAGE_ACTION}`) {
    const op=posted.findLast(a=>a.kind==="archive-recovery").task.op;
    const name="long-directory-name/".repeat(7)+"disk.raw<img>";
    const entry={name,bytes:4194304,index:0};
    const fixture={
      list:{recovery:{total:1,points:[{snapshot:"20261117-010101_database",bytes:entry.bytes,files:1}]}},
      files:{recovery:{total:1,files:[entry]}}, verify:{message:"Point checked"},
      restore:{download:STAGE_ACTION+".archive",download_name:name,message:"Restored"}
    };
    return send(200,"application/json",JSON.stringify({id:STAGE_ACTION,state:"ok",...fixture[op]}));
  }
  if(url.pathname===`/api/actions/${PROBE_ACTION}`) return send(200,"application/json",JSON.stringify({
    id:PROBE_ACTION,state:"ok",message:"Read 2 inventory objects. Backup routes cover 1 of 2 systems, with current job eligibility for 1. Import and test backup access before scheduling."
  }));
  if (/^\/api\/actions\/[^/]+\/log$/.test(url.pathname)) return send(200, "text/plain", "line one\nline two\n");
  send(404, "application/json", JSON.stringify({ error: "not served by the UI test" }));
});

function chromiumBinary() {
  for (const b of ["chromium", "chromium-browser", "google-chrome"]) {
    for (const d of (process.env.PATH || "").split(":")) {
      const p = path.join(d, b);
      if (fs.existsSync(p)) return p;
    }
  }
  return null;
}

function waitForDevTools(child, profile) {
  const readyFile = path.join(profile, "DevToolsActivePort");
  let stderr = "";
  child.stderr.on("data", (chunk) => { stderr = (stderr + chunk).slice(-16_384); });
  return new Promise((resolve, reject) => {
    const startupSeconds = 45;
    const exited = (code, signal) => finish(new Error(`chromium exited (${code ?? signal}):\n${stderr}`));
    const spawnFailed = (error) => finish(new Error(`chromium did not start: ${error.message}`));
    const deadline = setTimeout(() => {
      finish(new Error(`chromium did not publish DevToolsActivePort in ${startupSeconds} seconds:\n${stderr}`));
    }, startupSeconds * 1000);
    const poll = setInterval(() => {
      try {
        // Chromium writes the port and browser socket path inside this run's fresh profile.
        const ready = fs.readFileSync(readyFile, "utf8").trim();
        const match = /^([1-9]\d{0,4})\r?\n(\/devtools\/browser\/[a-f0-9-]{36})$/i.exec(ready);
        if (match && Number(match[1]) <= 65_535) {
          finish(null, `ws://127.0.0.1:${match[1]}${match[2]}`);
        }
      } catch (error) {
        if (error.code !== "ENOENT") finish(error);
      }
    }, 100);
    child.once("exit", exited);
    child.once("error", spawnFailed);

    function finish(error, url) {
      clearInterval(poll);
      clearTimeout(deadline);
      child.off("exit", exited);
      child.off("error", spawnFailed);
      if (error) reject(error);
      else resolve(url);
    }
  });
}

class Cdp {
  constructor(ws) {
    this.ws = ws;
    this.n = 0;
    this.pending = new Map();
    this.events = [];
    ws.onmessage = (m) => {
      const d = JSON.parse(m.data);
      if (d.id && this.pending.has(d.id)) {
        const { ok, fail } = this.pending.get(d.id);
        this.pending.delete(d.id);
        if (d.error) fail(new Error(`${d.error.message} (${d.error.code})`));
        else ok(d.result);
      } else if (d.method) this.events.push(d);
    };
  }
  send(method, params = {}, sessionId) {
    const id = ++this.n;
    this.ws.send(JSON.stringify({ id, method, params, sessionId }));
    return new Promise((ok, fail) => this.pending.set(id, { ok, fail }));
  }
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const results = [];
let chrome = null;
// Settles when Chromium has exited, however it ended: made at the spawn, so a Chromium that died
// before the teardown (by a signal, with exitCode still null) is not waited for again.
let chromeExited = null;
let profile = null;

async function main() {
  const bin = chromiumBinary();
  if (!bin) throw new Error("chromium is not installed: the UI test needs it");
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  const origin = `http://127.0.0.1:${server.address().port}`;
  // Chromium puts a socket below this directory, and a socket path holds at most 107 bytes. A
  // build machine's own temporary directory can already be too deep for that.
  const scratch = os.tmpdir().length > 38 ? "/tmp" : os.tmpdir();
  profile = fs.mkdtempSync(path.join(scratch, "airgap-ui-test-"));
  if (process.env.AIRGAP_PORTABLE_UI_BIN) configurePortable(path.resolve(process.env.AIRGAP_PORTABLE_UI_BIN), profile);
  const args = ["--headless=new", "--disable-gpu", "--no-first-run", "--no-default-browser-check", "--disable-extensions", `--user-data-dir=${profile}`, "--remote-debugging-address=127.0.0.1", "--remote-debugging-port=0", "--window-size=1400,1000", "about:blank"];
  // Chromium refuses to run as root with its sandbox; a gate may run as root.
  if (process.getuid && process.getuid() === 0) args.unshift("--no-sandbox");
  // Chromium's own scratch (its singleton socket directory) goes inside the profile, which is
  // removed after the SIGKILL that leaves Chromium no chance to remove it.
  // Its own process group, so the teardown kills every Chromium process at once: a helper left
  // running writes into the profile after it is removed.
  chrome = spawn(bin, args, { stdio: ["ignore", "ignore", "pipe"], env: { ...process.env, TMPDIR: profile }, detached: true });
  chromeExited = new Promise((r) => {
    chrome.once("exit", r);
    chrome.once("error", r); // a spawn that failed has no exit to wait for
  });
  const wsUrl = await waitForDevTools(chrome, profile);
  const ws = new WebSocket(wsUrl);
  await new Promise((ok, fail) => {
    ws.onopen = ok;
    ws.onerror = () => fail(new Error("DevTools socket did not open"));
  });
  const cdp = new Cdp(ws);
  const { targetId } = await cdp.send("Target.createTarget", { url: "about:blank" });
  const { sessionId } = await cdp.send("Target.attachToTarget", { targetId, flatten: true });
  // DevTools can acknowledge a metrics change before the page switches layouts.
  // Wait for the same viewport the console uses for its media queries.
  let desktopWidth;
  const s = async (m, p) => {
    const result = await cdp.send(m, p, sessionId);
    if (m === "Emulation.setDeviceMetricsOverride" || m === "Emulation.clearDeviceMetricsOverride") {
      const width = p?.width ?? desktopWidth;
      const started = Date.now();
      while (!await evaluate(`matchMedia("(width: ${width}px)").matches`)) {
        if (Date.now() - started > 3000) {
          throw new Error(`Expected ${width}px viewport after ${m}, got ${await evaluate("innerWidth")}px`);
        }
        await sleep(10);
      }
    }
    return result;
  };
  await s("Runtime.enable");
  await s("Page.enable");

  const evaluate = async (expression) => {
    const r = await s("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true });
    if (r.exceptionDetails) throw new Error(`page threw: ${r.exceptionDetails.exception?.description || r.exceptionDetails.text}`);
    return r.result.value;
  };
  const mouse = (type, x, y) => s("Input.dispatchMouseEvent", { type, x, y, button: "left", buttons: type === "mouseReleased" ? 0 : 1, clickCount: 1 });
  const click = async (x, y) => {
    await mouse("mouseMoved", x, y);
    await mouse("mousePressed", x, y);
    await mouse("mouseReleased", x, y);
    await sleep(50);
  };
  // Presses at (x, y), holds past the pick-up time, reads whether a card was lifted, releases.
  const hold = async (x, y) => {
    await mouse("mouseMoved", x, y);
    await mouse("mousePressed", x, y);
    await sleep(HOLD);
    const lifted = await evaluate(`document.body.classList.contains("cards-dragging")`);
    await mouse("mouseReleased", x, y);
    await sleep(350);
    return lifted;
  };
  // The centre of an element after it is scrolled into the middle of the viewport.
  const centre = (sel) =>
    evaluate(`(() => { const e = document.querySelector(${JSON.stringify(sel)}); if (!e) return null; e.scrollIntoView({ block: "center" }); const r = e.getBoundingClientRect(); return { x: r.left + Math.min(r.width / 2, 40), y: r.top + r.height / 2 }; })()`);
  const check = async (name, fn) => {
    try {
      await fn();
      results.push([true, name]);
    } catch (e) {
      results.push([false, name, e.message]);
    }
  };
  const expect = (cond, msg) => {
    if (!cond) throw new Error(msg);
  };

  const pageErrors = () =>
    cdp.events
      .filter((e) => e.method === "Runtime.exceptionThrown" || (e.method === "Runtime.consoleAPICalled" && e.params.type === "error"))
      .map((e) => (e.method === "Runtime.exceptionThrown" ? e.params.exceptionDetails.exception?.description || e.params.exceptionDetails.text : e.params.args.map((a) => a.value ?? a.description).join(" ")));
  // The page refreshes itself every 30 s. A refresh that lands inside a check swaps that check's data
  // and closes what it opened, so the timer is held here and a check that wants a refresh asks for one.
  await s("Page.addScriptToEvaluateOnNewDocument", { source: `{
    const start = window.setInterval.bind(window);
    window.setInterval = (run, every, ...args) => {
      if (run.name !== "load") return start(run, every, ...args);
      window.heldRefresh = { run, every };
      return 0;
    };
  }` });
  const navigation = await s("Page.navigate", { url: origin + "/" });
  if (navigation.errorText) throw new Error("the fixture page could not open: " + navigation.errorText);
  const t0 = Date.now();
  while (!(await evaluate(`typeof D !== "undefined" && D !== null && !!document.querySelector("#runs tr[data-open]")`).catch(() => false))) {
    if (Date.now() - t0 > 15000) throw new Error("the page did not render the overview in 15 s: " + pageErrors().join(" | "));
    await sleep(100);
  }
  await sleep(300);
  desktopWidth = await evaluate("innerWidth");

  await check("The page refreshes its overview every 30 seconds, and here only when a check asks", async () => {
    const seen = await evaluate(`(async () => {
      const before = D;
      await heldRefresh.run();
      return { every: heldRefresh.every, replaced: D !== before };
    })()`);
    expect(seen.every === 30000 && seen.replaced, JSON.stringify(seen));
  });

  await check("A queued close event cannot cancel the next confirmation", async () => {
    const state = await evaluate(`(async () => {
      const a = ask("First", "Dismiss", null);
      $("dlg-no").click();
      const b = ask("Second", "Confirm explicitly", "second");
      // close fires asynchronously. This is the close from First.
      $("dlg").dispatchEvent(new Event("close"));
      const reviewing = $("dlg").open && $("dlg-ok").disabled;
      $("dlg-in").value = "second";
      $("dlg-in").dispatchEvent(new Event("input"));
      $("dlg-ok").click();
      return [await a, reviewing, await b];
    })()`);
    expect(state[0] === null && state[1] && state[2] === "second", JSON.stringify(state));
  });

  await check("every part of the page renders the overview without an error", async () => {
    const errs = cdp.events
      .filter((e) => e.method === "Runtime.exceptionThrown" || (e.method === "Runtime.consoleAPICalled" && e.params.type === "error"))
      .map((e) => (e.method === "Runtime.exceptionThrown" ? e.params.exceptionDetails.exception?.description || e.params.exceptionDetails.text : e.params.args.map((a) => a.value ?? a.description).join(" ")));
    expect(errs.length === 0, "errors: " + errs.join(" | "));
  });

  await testDashboard({check,expect,evaluate,s,posted,sleep,centre,click});
  await testStart({check,expect,evaluate,s,sleep,centre,click}, start);
  await evaluate('go("home","all")');

  await check("ready backups can be reinspected and stale cards hide live repair controls", async () => {
    const states = await evaluate(`(() => {
      const r = {vm:"example", inspected:true, state:"ready", missing:[], notes:[]};
      const d = {engine:{readiness:{rows:[r]}}, actions:[]};
      const read = () => { renderReadiness(d); return document.querySelector("#rd").innerHTML; };
      try {
        const ready = read();
        INSPECTING.add(r.vm);
        const busy = read();
        INSPECTING.delete(r.vm);
        OPEN.add("rdy:" + r.vm);
        r.inspected = false;
        r.state = "not inspected";
        return [ready, busy, read()];
      } finally {
        INSPECTING.delete(r.vm);
        OPEN.delete("rdy:" + r.vm);
        renderReadiness(D);
      }
    })()`);
    expect(states[0].includes("Inspect again"), "ready VM cannot refresh its inspection");
    expect(states[1].includes("inspecting") && !states[1].includes("data-inspect"), "duplicate inspection enabled");
    expect(states[2].includes("data-inspect") && !states[2].includes("data-mkready") && !states[2].includes("Convert at restore"), "stale repair controls");
  });

  await check("active backups show measured activity, historical estimates, and unavailable sources", async () => {
    const rows = await evaluate(`[...document.querySelectorAll(".backup-progress-row")].map((r) => r.innerText)`);
    expect(rows.some((r) => r.includes("Workstation") && r.includes("ETA unavailable") && r.includes("6.0 GB written") && r.includes("Local disk I/O")), JSON.stringify(rows));
    expect(rows.some((r) => r.includes("Project files") && r.includes("50% source bytes processed") && r.includes("2 min left for source data processing") && r.includes("1,500 of 6,750 entries") && r.includes("Backup ETA about 4 min")), JSON.stringify(rows));
    expect(await evaluate(`document.querySelector('progress[aria-label="source bytes processed"]')?.value === 50`), "incorrect accessible progress");
    expect(rows.some((r) => r.includes("VM image export") && r.includes("2 min left") && r.includes("3 successful runs")), JSON.stringify(rows));
    expect(await evaluate(`document.querySelector("#backup-progress-data").innerText.includes("Offsite worker status unavailable")`), "missing offline source");
    const empty = await evaluate(`(() => {
      renderBackupProgress({backup_progress: {jobs: [], unavailable: []}});
      const text = document.querySelector("#backup-progress-data").innerText;
      renderBackupProgress(D);
      return text;
    })()`);
    expect(empty === "No backups are running.", empty);
  });

  await check("a click on a run row opens its detail box under it, a refresh keeps it, a second click closes it", async () => {
    const history = await centre(".engine-history summary");
    expect(history, "engine run history is missing");
    await click(history.x, history.y);
    expect(await evaluate('document.querySelector(".engine-history").open'),"run history did not open");
    const sel = 'tr[data-open="run:20261117-010000"]';
    const box = `(() => { const n = document.querySelector('${sel}')?.nextElementSibling; return n && n.classList.contains("detail") ? n.textContent : null; })()`;
    expect((await evaluate(box)) === null, "the box is open before any click");
    let p = await centre(sel);
    expect(p, "no row for engine run 20261117-010000");
    await click(p.x, p.y);
    const text = await evaluate(box);
    expect(text && text.includes("Failed at") && text.includes("vadp: snapshot") && text.includes("zabbix"), "the box under the row does not show zabbix failing at vadp: snapshot: " + text);
    await evaluate("load()");
    expect((await evaluate(box)) !== null, "the 30 s refresh closed the box");
    p = await centre(sel);
    await click(p.x, p.y);
    expect((await evaluate(box)) === null, "a second click left the box open");
  });

  await check("Run details are keyboard accessible and refresh preserves the disclosure and focus",async()=>{
    const selector='[data-detail="run:20261117-010000"]';
    const press=async()=>{
      for (const type of ["keyDown","keyUp"]) await s("Input.dispatchKeyEvent",{type,key:"Enter",code:"Enter",windowsVirtualKeyCode:13,text:type==="keyDown"?"\r":""});
    };
    await evaluate(`document.querySelector('${selector}').focus()`);
    await press();
    await evaluate("load()");
    const focused=await evaluate(`document.activeElement.matches('${selector}[aria-expanded=true]')`);
    expect(focused,"active disclosure lost on refresh");
    await press();
    expect(await evaluate(`document.activeElement.matches('${selector}[aria-expanded=false]')`),"keyboard collapse lost focus");
  });

  await check("a press and hold on a card picks the card up (the control for the scrollbar checks)", async () => {
    const p = await centre('[data-card="run-history"] h2');
    expect(await hold(p.x, p.y), "holding on the Run history heading did not lift the card");
    expect(!(await evaluate(`document.body.classList.contains("cards-dragging")`)), "the card stayed lifted after the release");
  });

  await check("a press held on the scrollbar of a detail box's log never picks the card up", async () => {
    const row = 'tr[data-open="job:vm-image-backup"]';
    const point = async () => {
      // The first cell now contains the keyboard disclosure button. Hit the
      // time field so this test continues to exercise the row itself.
      const p = await centre(row+" > td:nth-child(2)");
      expect(p, "no row for vm-image-backup");
      const hit = await evaluate(`(() => {
        const cell = document.elementFromPoint(${p.x},${p.y});
        return {row:cell?.closest("tr[data-open]")?.dataset.open,tag:cell?.tagName,control:!!cell?.closest("button,a,input,select,label")};
      })()`);
      expect(hit?.row === "job:vm-image-backup" && !hit.control, "run row click missed: " + JSON.stringify({p,hit}));
      return p;
    };
    const p = await point();
    await click(p.x,p.y);
    const g = await evaluate(`(() => { const e = document.querySelector('${row}').nextElementSibling?.querySelector("pre.log"); if (!e) return null; e.scrollIntoView({ block: "center" }); const r = e.getBoundingClientRect(); return { left: r.left, top: r.top, cl: e.clientLeft, ct: e.clientTop, cw: e.clientWidth, ch: e.clientHeight, sb: e.offsetWidth - e.clientWidth - 2 * e.clientLeft, tall: e.scrollHeight > e.clientHeight }; })()`);
    const logState = await evaluate(`({
      expanded:OPEN.has("job:vm-image-backup"),
      lines:D.inventory.run_logs?.["vm-image-backup"]?.lines?.length || 0,
      detail:document.querySelector('${row}').nextElementSibling?.className
    })`);
    expect(g, "the vm-image-backup box has no log: " + JSON.stringify(logState));
    expect(g.tall, "the log does not scroll, so there is no scrollbar to press");
    expect(g.sb > 0, "headless Chromium drew no classic scrollbar on the log (width 0): this check cannot run");
    const x = g.left + g.cl + g.cw + g.sb / 2;
    const lifted = await hold(x, g.top + g.ct + 30);
    // Scrolling the log into view changes the viewport position of the original row.
    const close = await point();
    await click(close.x, close.y);
    expect(!(await evaluate('OPEN.has("job:vm-image-backup")')), "the real row click did not close the log");
    expect(!lifted, "the card was lifted while its log's scrollbar was held");
  });

  await check("a press held on a table's horizontal scrollbar never picks the card up", async () => {
    await s("Emulation.setDeviceMetricsOverride", { width: 640, height: 900, deviceScaleFactor: 1, mobile: false });
    try {
      await sleep(200);
      const g = await evaluate(`(() => { const e = document.querySelector('[data-card="run-history"] .tw'); e.scrollIntoView({ block: "end" }); const r = e.getBoundingClientRect(); return { left: r.left, top: r.top, cl: e.clientLeft, ct: e.clientTop, cw: e.clientWidth, ch: e.clientHeight, sb: e.offsetHeight - e.clientHeight - 2 * e.clientTop, wide: e.scrollWidth > e.clientWidth }; })()`);
      expect(g.wide, "the run history table does not scroll sideways at 640 px");
      expect(g.sb > 0, "headless Chromium drew no classic horizontal scrollbar (height 0): this check cannot run");
      const y = g.top + g.ct + g.ch + g.sb / 2;
      expect(y > 0 && y < 900, "the table's scrollbar is outside the viewport at y " + y);
      const lifted = await hold(g.left + g.cl + 30, y);
      expect(!lifted, "the card was lifted while the table's scrollbar was held");
    } finally {
      await s("Emulation.clearDeviceMetricsOverride");
    }
  });

  await check("the card order is as it started", async () => {
    const o = await evaluate(`[...document.querySelector(".grid").children].map((c) => c.dataset.card).filter(Boolean).join(",")`);
    const first = "kpi-points,kpi-vm,kpi-offsite,kpi-next,backup-progress,activity-chart,posture";
    expect(o.startsWith(first), "the order moved: " + o);
  });
  await check("a failed live fix that is not pending shows as needing a person, never as a retry", async () => {
    const card = (pending) => evaluate(`liveLine({ live: { status: "failed", at: null, step: null, error: "x", pending: ${pending}, snapshot_kept: true, reverted: false, steps: [], left: [] } })`);
    const kept = await card(false);
    expect(kept.includes("kept for a person to revert or remove") && !kept.includes("tries again"), "a kept snapshot did not read as needing a person: " + kept);
    const retry = await card(true);
    expect(retry.includes("tries again"), "a pending undo did not read as retried: " + retry);
  });

  const visible = (id) => evaluate(`!document.getElementById(${JSON.stringify(id)}).hidden`);
  const home = async () => {
    const p = await evaluate(`(() => { window.scrollTo(0, 0); const r = document.getElementById("nav-home").getBoundingClientRect(); return { x: r.left + r.width / 2, y: r.top + r.height / 2 }; })()`);
    await click(p.x, p.y);
    expect(await evaluate(`!document.querySelector(".grid").hidden && location.hash === ""`), "Home did not return to the dashboard");
  };

  await check("the Offsite card opens the Backblaze page with every bucket, and Home returns", async () => {
    const p = await centre('[data-card="kpi-offsite"] .l');
    await click(p.x, p.y);
    expect((await evaluate("location.hash")) === "#/backblaze", "the hash is " + (await evaluate("location.hash")));
    expect(await visible("v-backblaze"), "the Backblaze page is hidden");
    expect(await visible("nav-home"), "no Home button on the Backblaze page");
    const n = await evaluate(`document.querySelectorAll("#b2-buckets .bkt").length`);
    expect(n === 2, n + " bucket panels");
    const text = await evaluate(`document.getElementById("v-backblaze").textContent`);
    for (const want of ["lh-airgap-store", "compliance 14 days", "unknown", "the B2 API does not expose them", "/TB-month", "98.5 MB/s"])
      expect(text.includes(want), "the page lacks " + JSON.stringify(want));
    expect(await evaluate(`!!document.querySelector("#b2-chart polyline")`), "no storage line");
    await home();
  });

  await check("the Backblaze B2 storage target opens the Backblaze page", async () => {
    const p = await centre('#targets [data-goto="backblaze"] b');
    await click(p.x, p.y);
    expect((await evaluate("location.hash")) === "#/backblaze" && (await visible("v-backblaze")), "the tile did not open the Backblaze page");
    await home();
  });

  await check("the Recovery points card opens the points page: an arc per sized type, folding groups, a point opens on Restore", async () => {
    const p = await centre('[data-card="kpi-points"] .l');
    await click(p.x, p.y);
    expect((await evaluate("location.hash")) === "#/points" && (await visible("v-points")), "the card did not open the points page");
    const arcs = await evaluate(`[...document.querySelectorAll("#rp-ring [data-arc]")].map((c) => c.dataset.arc).join(",")`);
    const want = await evaluate(`D.recovery.arcs.map((a) => a.id).join(",")`);
    expect(arcs === want && arcs.split(",").length >= 5, "arcs " + arcs + " against " + want);
    expect((await evaluate(`document.getElementById("rp-total").textContent`)).match(/GB|TB/), "no total in the ring");
    const rows = () => evaluate(`document.querySelectorAll("#rp-table tr:not(.grp)").length`);
    const before = await rows();
    let g = await centre('#rp-table tr.grp[data-rpg="vm"] td');
    await click(g.x, g.y);
    expect((await rows()) < before, "folding VM images hid no row");
    g = await centre('#rp-table tr.grp[data-rpg="vm"] td');
    await click(g.x, g.y);
    expect((await rows()) === before, "unfolding did not bring the rows back");
    const c = await centre('#rp-chips [data-rpt="ha"]');
    await click(c.x, c.y);
    expect((await evaluate(`[...document.querySelectorAll("#rp-table tr.grp")].map((r) => r.dataset.rpg).join(",")`)) === "ha", "the HA filter shows other types");
    const all = await centre('#rp-chips [data-rpt="all"]');
    await click(all.x, all.y);
    const b = await centre('#rp-table tr.grp[data-rpg="vm"] + tr button[data-pt]');
    await click(b.x, b.y);
    expect((await evaluate("location.hash")) === "#/restore" && (await evaluate("W.kind")) === "vm", "the point did not open on Restore");
    await home();
  });

  await evaluate('go("home","summary")');

  await check("both pages fit a phone's width without sideways scrolling", async () => {
    await s("Emulation.setDeviceMetricsOverride", { width: 390, height: 844, deviceScaleFactor: 1, mobile: true });
    try {
      for (const v of ["backblaze", "points"]) {
        await evaluate(`go(${JSON.stringify(v)})`);
        await sleep(200);
        const w = await evaluate("document.documentElement.scrollWidth");
        expect(w <= 390, `#/${v} is ${w} px wide at 390`);
      }
      await evaluate(`go("home")`);
    } finally {
      await s("Emulation.clearDeviceMetricsOverride");
    }
  });

  await check("both pages say where each figure comes from: the key per field, the production copy, unknown and default sources", async () => {
    await evaluate(`go("backblaze")`);
    const b = await evaluate(`document.getElementById("v-backblaze").textContent`);
    for (const want of ["via B2_AIRGAP_*", "airgap-lock/airgap-store/, the production copy", "Inputs from", "Listed whole by"])
      expect(b.includes(want), "the Backblaze page lacks " + JSON.stringify(want));
    await evaluate(`go("points")`);
    const p = await evaluate(`document.getElementById("v-points").textContent`);
    for (const want of ["script default", "in effect", "size unknown", "31 versions", "Repository mirrors: unknown (a mirror's size could not be read)"])
      expect(p.includes(want), "the points page lacks " + JSON.stringify(want));
    const vm = await evaluate('document.querySelector("#rp-types [data-rptype=vm]").textContent');
    // This VM has one complete export and one interrupted transfer.
    expect(vm.includes("Complete points") && vm.includes("1 retained") && !vm.includes("2 retained"),
      "a partial upload counted as retained: " + vm);
    const titles = await evaluate(`[...document.querySelectorAll("#rp-types [title]")].map((e) => e.title).join("\\n")`);
    for (const want of ["over the whole history", "points pruned since are not seen", "the effective value is not recorded"])
      expect(titles.includes(want), "no hover says " + JSON.stringify(want));
    expect((await evaluate(`document.getElementById("rp-total-l").textContent`)) === "KNOWN, NOT ALL CURRENT", "the ring total does not say a size is missing");
    await evaluate(`go("home")`);
  });

  await check("past valid_until with a failed refresh the whole view says stale since then; the total says complete only with nothing left out", async () => {
    const r = await evaluate(`(async () => {
      go("points");
      const fresh = document.getElementById("stale").hidden;
      // The overview's figures expire; the next refresh fails.
      const real = api;
      api = async () => { throw new Error("console restarting"); };
      D.sent = performance.now() - (D.valid_until - D.now + 1) * 1000;
      await load();
      api = real;
      const banner = document.getElementById("stale");
      const stale = { hidden: banner.hidden, text: banner.textContent };
      const d = JSON.parse(JSON.stringify(D));
      d.recovery.left_out = [];
      d.backup_progress.workstation_points = [];
      d.infrastructure = {sources:[]};
      renderPoints(d);
      const whole = document.getElementById("rp-total-l").textContent;
      await load();
      return { fresh, stale, whole, after: document.getElementById("stale").hidden, gaps: document.getElementById("rp-total-l").title };
    })()`);
    expect(r.fresh, "a fresh overview shows the stale banner");
    expect(!r.stale.hidden && r.stale.text.startsWith("Stale since ") && r.stale.text.includes("no newer one has arrived"), JSON.stringify(r.stale));
    expect(r.whole === "TOTAL STORED", "with nothing left out the total says " + r.whole);
    expect(r.after, "a fresh overview did not clear the stale banner");
    expect(r.gaps.includes("Repository mirrors: unknown"), "the total does not name the unknown size: " + r.gaps);
    await evaluate(`go("home")`);
  });

  await check("a reply's age starts at its request, and a reply older than the one shown is dropped", async () => {
    const r = await evaluate(`(async () => {
      const real = api;
      const base = JSON.parse(JSON.stringify(D));
      const reply = (now, life, ms) => new Promise((ok) => setTimeout(() => ok(Object.assign(JSON.parse(JSON.stringify(base)), { now, valid_until: now + life })), ms));
      // Judged current for 0.3 s at the server, delivered 0.6 s after it was asked for.
      api = () => reply(base.now, 0.3, 600);
      await load();
      const late = !document.getElementById("stale").hidden;
      // Two polls: the first asked answers last and is dropped.
      let n = 0;
      api = () => (++n === 1 ? reply(base.now + 100, 3600, 400) : reply(base.now + 130, 3600, 10));
      const first = load();
      const second = load();
      await Promise.all([first, second]);
      const kept = D.now - base.now;
      api = real;
      await load();
      return { late, kept, fresh: document.getElementById("stale").hidden };
    })()`);
    expect(r.late, "a reply that arrived after its deadline was shown as current");
    expect(r.kept === 130, "an older reply replaced the newer one: now is base + " + r.kept);
    expect(r.fresh, "a fresh overview did not clear the stale banner");
  });

  await check("a key that signed in counts as signed in, and a failed bucket discovery is its own line", async () => {
    const r = await evaluate(`(() => {
      go("backblaze");
      const d = JSON.parse(JSON.stringify(D));
      d.b2meta.keys = [Object.assign({}, d.b2meta.keys[0], { ok: true, error: "", discovery: "b2_list_buckets: HTTP 401" })];
      renderBackblaze(d);
      const out = { n: document.getElementById("b2-k-keys").textContent, card: document.getElementById("b2-keys").textContent };
      renderBackblaze(D);
      return out;
    })()`);
    expect(r.n.startsWith("1") && r.n.includes("of 1"), "the key count reads " + r.n);
    expect(r.card.includes("signed in") && r.card.includes("Bucket discovery failed: b2_list_buckets: HTTP 401"), r.card);
    await evaluate(`go("home")`);
  });

  await check("bucket names from Backblaze key a Map: constructor and __proto__ draw their own lines", async () => {
    const r = await evaluate(`(() => {
      const d = JSON.parse(JSON.stringify(D));
      d.engine = { store_sizes: [] };
      d.b2meta.history = ["constructor", "__proto__", "toString"].flatMap((n, i) => [{ time: 1e9, bucket: n, bucket_id: n, bytes: 10 + i }, { time: 1e9 + 86400, bucket: n, bucket_id: n, bytes: 20 + i }]);
      const c = storageChart(d);
      return { note: c.note, lines: (c.svg.match(/<polyline/g) || []).length, proto: Object.prototype.constructor === Object };
    })()`);
    expect(r.lines === 3 && r.note.startsWith("3 buckets") && r.proto, JSON.stringify(r));
  });

  await check("arcs and gaps are laid out together: every arc shows, none overlaps, the whole fits the ring", async () => {
    const r = await evaluate(`(() => {
      const C = 2 * Math.PI * 88;
      const l = ringLayout([{ id: "vm", frac: 0.9998 }, { id: "ca", frac: 0.0001 }, { id: "ha", frac: 0.0001 }], C);
      const svg = ringSvg({ arcs: [{ id: "vm", frac: 0.9998 }, { id: "ca", frac: 0.0001 }, { id: "ha", frac: 0.0001 }], types: [] });
      const m = svg.match(/stroke-dasharray="([0-9.]+) [0-9.]+"[^>]*data-arc="ca"/);
      const end = l[l.length - 1].start + l[l.length - 1].len + ARC_GAP;
      const apart = l.every((a, i) => i === 0 || a.start >= l[i - 1].start + l[i - 1].len + ARC_GAP - 1e-9);
      return { C, end, apart, min: Math.min(...l.map((a) => a.len)), ca: m && Number(m[1]), one: ringLayout([{ id: "vm", frac: 1 }], C)[0].len };
    })()`);
    expect(r.min >= 3 && r.ca >= 3, "a 0.01 % arc drew " + JSON.stringify(r));
    expect(r.apart && Math.abs(r.end - r.C) < 1e-9, "arcs overlap or overrun the ring: " + JSON.stringify(r));
    expect(Math.abs(r.one - r.C) < 1e-9, "a single arc should close the ring: " + JSON.stringify(r));
  });

  await check("the new pages raised no error", async () => {
    const errs = pageErrors();
    expect(errs.length === 0, "errors: " + errs.join(" | "));
  });

  await evaluate('go("home","engine")');
  await check("engine points show the newest per system and disclose the matching older snapshots in order", async () => {
    const r = await evaluate(`(() => {
      const point = (vm, snapshot, time, in_store = true) => ({ vm, snapshot, time, in_store });
      const d = { ...D, engine: { ...D.engine, points: [
        point('Alpha "VM"', 'old', 20), point('constructor', 'only', 30),
        point('Alpha "VM"', 'unknown', null), point('Alpha "VM"', 'latest', 50),
        point('Alpha "VM"', 'expired', 60, false), point('Alpha "VM"', 'previous', 40),
      ] } };
      const table = document.getElementById('eng-points');
      const visible = () => [...table.querySelectorAll('.ptmain')]
        .filter(row => row.getClientRects().length).map(row => row.dataset.snap);
      try {
        renderEngine(d);
        const collapsed = visible();
        const button = table.querySelector('[data-point-system]');
        if (!button) return { collapsed };
        const before = button.getAttribute('aria-expanded');
        button.focus();
        button.click();
        const expanded = visible();
        const previous = table.querySelector('.ptmain[data-snap="previous"] template[data-row-menu-items]').content;
        const action = JSON.parse(previous.querySelector('[data-pt]').dataset.pt).snapshot;
        renderEngine(d);
        const reopened = table.querySelector('[data-point-system]');
        const after = reopened.getAttribute('aria-expanded');
        const focus = document.activeElement === reopened;
        const refreshed = visible();
        reopened.click();
        return { collapsed, expanded, refreshed, action, focus, before, after,
          closedAgain: visible(), controls: table.querySelectorAll('[data-point-system]').length };
      } finally {
        renderEngine(D);
      }
    })()`);
    const latest = ["latest", "only"].join();
    const history = ["latest", "previous", "old", "unknown", "only"].join();
    expect(r.collapsed.join() === latest && r.closedAgain?.join() === latest, JSON.stringify(r));
    expect(r.expanded.join() === history && r.refreshed.join() === history, JSON.stringify(r));
    expect(r.action === "previous" && r.before === "false" && r.after === "true" && r.focus && r.controls === 1, JSON.stringify(r));
  });

  await check("Engine, Protect and Restore use each snapshot's recorded consistency", async () => {
    const r = await evaluate(`(() => {
      const classifications = ["powered-off", "running-no-tools", "quiesced", "tools-stopped",
        "quiesce-failed", "suspended", "running-unquiesced", "not-quiesced", "crash", "crash-consistent", null];
      const vm = "Consistency example";
      const points = classifications.map((consistency, index) => ({
        vm, snapshot: "snapshot-" + index, time: 100 - index, in_store: true, consistency,
        consistency_note: index === 1 ? "Running without VMware Tools <example>." : "",
      })).reverse();
      const d = { ...D, engine: { ...D.engine, points, vms: [vm],
        vcenter: { vms: [{ vm, power: "poweredOn", cbt: true }] } },
        inventory: { ...D.inventory, b2: { ...D.inventory.b2, vms: [] } } };
      const open = new Set(OPEN);
      const previous = { kind: W.kind, vm: W.vm, sel: { ...W.sel } };
      try {
        OPEN.delete("engine-points:vm:" + vm);
        renderEngine(d);
        const table = $("eng-points");
        const latest = table.querySelector("tbody:not(.point-history) .point-consistency");
        const tone = latest.classList.contains("t");
        [...table.querySelectorAll("[data-point-system]")].find(b => b.dataset.pointSystem === "vm:" + vm).click();
        const history = [...table.querySelectorAll(".ptmain .point-consistency")].map(b => b.textContent);

        renderProtect(d);
        const tile = $("pane-protect").querySelector(".vmt");
        const currentPower = tile.querySelector(".dot").title;
        const protect = tile.querySelector(".point-consistency").textContent;

        pick("engine", null, vm);
        renderRestore(d);
        const list = [...$("rs-points").querySelectorAll(".point-consistency")].map(b => b.textContent);
        const initial = $("rs-points").querySelector(".prow.on").dataset.rp;
        pick("engine", "snapshot-1", vm);
        renderRestore(d);
        const note = $("rs-act").querySelector(".point-note");
        return { history, protect, currentPower, list, initial, tone, note: note?.textContent,
          hasMarkup: Boolean(note?.querySelector("example")) };
      } finally {
        OPEN.clear();
        for (const key of open) OPEN.add(key);
        Object.assign(W, previous);
        renderEngine(D);
        renderProtect(D);
        renderRestore(D);
      }
    })()`);
    const expected = ["Powered off", "Crash-consistent", "Quiesced", "Tools stopped", "Quiesce failed",
      "Suspended", "Not quiesced", "Not quiesced", "Not quiesced", "Not quiesced", "Not recorded"];
    expect(r.history.join() === expected.join() && r.list.join() === expected.join() && r.initial === "snapshot-0", JSON.stringify(r));
    expect(r.currentPower === "poweredOn" && r.protect === "Powered off" && r.tone, JSON.stringify(r));
    expect(r.note === "Running without VMware Tools <example>." && !r.hasMarkup, JSON.stringify(r));
  });

  await check("Back up shows the elapsed time once for snapshots and OVF images", async () => {
    const {labels,tiles} = await evaluate(`(() => {
      const now = D.now;
      renderProtect(D);
      return {
        labels: [0, now-60, now-7200, now-3*DAY].map(t => agoText(t,now)),
        tiles: $("pane-protect").querySelector(".vmt").textContent
      };
    })()`);
    expect(labels.join("|") === "never|1 min ago|2 h ago|3 d ago", labels.join("|"));
    expect(tiles.includes("ago") && !tiles.includes("ago ago"), tiles);
  });

  await check("consistency details open by keyboard without submitting an action", async () => {
    const count = posted.length;
    const keyPress = async (key, code, text) => {
      await s("Input.dispatchKeyEvent", { type: "keyDown", key, code: key, windowsVirtualKeyCode: code, text });
      await s("Input.dispatchKeyEvent", { type: "keyUp", key, code: key, windowsVirtualKeyCode: code });
    };
    try {
      await evaluate(`(() => {
        const point = { vm: "Snapshot example", snapshot: "example-snapshot", time: 100, in_store: true,
          consistency: "powered-off", consistency_note: "Powered off at snapshot time." };
        renderEngine({ ...D, engine: { ...D.engine, points: [point] } });
        $("eng-points").querySelector(".point-consistency").focus();
      })()`);
      await keyPress("Enter", 13, "\r");
      const detail = await evaluate(`[$("consistency-details").open, $("consistency-note").textContent]`);
      expect(detail[0] && detail[1] === "Powered off at snapshot time.", JSON.stringify(detail));
      await keyPress("Escape", 27, "");
      expect(await evaluate(`!$("consistency-details").open && document.activeElement.matches(".point-consistency")`), "Escape did not close and return focus");
      expect(posted.length === count, "Reading the snapshot note submitted an action");
    } finally {
      await evaluate(`$("consistency-details").close(); renderEngine(D)`);
    }
  });

  await check("phone Protect view exposes the CBT action and lets a tap read snapshot details", async () => {
    const count = posted.length;
    const tap = async (selector) => {
      const point = await centre(selector);
      expect(point && point.x > 0 && point.x < 375, "Control lies outside the phone viewport: " + selector);
      await s("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [point] });
      await s("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
    };
    try {
      await s("Emulation.setDeviceMetricsOverride", { width: 375, height: 850, deviceScaleFactor: 1, mobile: true });
      await s("Emulation.setTouchEmulationEnabled", { enabled: true });
      const state = await evaluate(`(() => {
        const vms = [
          { vm: "A Example enabled VM", cbt: true, power: "poweredOff" },
          { vm: "B Example disabled VM", cbt: false, power: "poweredOn" },
          { vm: "C Example enabling VM", cbt: false, power: "poweredOn" },
          { vm: "D Example unknown VM", cbt: null, power: "poweredOn" },
        ];
        const points = [{ vm: vms[1].vm, snapshot: "example-live", time: 100, in_store: true,
          consistency: "running-no-tools", consistency_note: "Running without VMware Tools." }];
        const actions = [{ kind: "enable-cbt", state: "queued", summary: "enable CBT on " + vms[2].vm }];
        const d = { ...D, actions, engine: { ...D.engine, vms: vms.map(v => v.vm), vcenter: { vms }, points },
          inventory: { ...D.inventory, b2: { ...D.inventory.b2, vms: [] } } };
        setView("protect");
        renderProtect(d);
        const body = $("pane-protect");
        const controls = [...body.querySelectorAll("h3 :is(.tag,[data-cbt])")].map(b => [b.tagName, b.textContent]);
        const live = body.querySelector(".point-consistency");
        return { controls, label: live?.textContent, fits: document.documentElement.scrollWidth <= 375,
          help: body.querySelector(".cbt-help")?.textContent };
      })()`);
      expect(JSON.stringify(state.controls) === JSON.stringify([
        ["SPAN", "Reads only changes"], ["BUTTON", "Read only changes"], ["SPAN", "Turning on"]
      ]), JSON.stringify(state));
      expect(state.fits && state.label === "Crash-consistent" && state.help.includes("(CBT)") && state.help.includes("quiesced"), JSON.stringify(state));

      await tap("#pane-protect .point-consistency");
      expect(await evaluate(`$("consistency-details").open && $("consistency-note").textContent === "Running without VMware Tools."`), "Tap did not show snapshot details");
      await tap("#consistency-details button");
      await tap("#pane-protect [data-cbt]");
      const confirm = await evaluate(`[$("dlg").open, $("dlg-t").textContent, $("dlg-ok").textContent, $("dlg-no").textContent]`);
      expect(confirm.join() === "true,Read only changes on B Example disabled VM,Yes,No" && posted.length === count, JSON.stringify(confirm));
      await tap("#dlg-no");
      expect(!(await evaluate('$("dlg").open')) && posted.length === count, "Cancelling sent a CBT request");
      await tap("#pane-protect [data-cbt]");
      await tap("#dlg-ok");
      for (let attempt = 0; attempt < 20 && posted.length === count; attempt++) await sleep(25);
      expect(posted.length === count + 1 && posted[count].kind === "enable-cbt" && posted[count].vm === "B Example disabled VM", JSON.stringify(posted.slice(count)));
    } finally {
      await evaluate(`$("consistency-details").close(); $("dlg").close(); go("home")`);
      await s("Emulation.setTouchEmulationEnabled", { enabled: false });
      await s("Emulation.clearDeviceMetricsOverride");
    }
  });

  await check("idle workstations show their committed offsite points without VM actions", async () => {
    const result = await evaluate(`(() => {
      const d = { ...D, backup_progress: { jobs: [], workstation_points: [{
        host: "Example workstation",
        points: [{run: "20261211-013008-6000e755", time: 60}, {run: "20261210-013008-6000e755", time: 50}],
      }] } };
      try {
        renderEngine(d);
        const latest = document.querySelector('[data-snap="20261211-013008-6000e755"]');
        const older = document.querySelector('[data-snap="20261210-013008-6000e755"]');
        const hidden = !older?.getClientRects().length;
        latest?.querySelector("button")?.click();
        return {host: latest?.textContent.includes("Example workstation"),
          committed: latest?.textContent.includes("Offsite committed"),
          hidden, shown: Boolean(older?.getClientRects().length),
          actions: document.querySelectorAll('[data-snap$="-6000e755"] [data-menu-trigger]').length};
      } finally {
        renderEngine(D);
      }
    })()`);
    expect(result.host && result.committed && result.hidden && result.shown && result.actions === 0, JSON.stringify(result));
  });

  await check("recovery point menu triggers fit the engine card at 1280, 900 and 375 px without page scroll", async () => {
    for (const w of [1280, 900, 375]) {
      await s("Emulation.setDeviceMetricsOverride", { width: w, height: 900, deviceScaleFactor: 1, mobile: w < 600 });
      await sleep(250);
      const r = await evaluate(`(() => {
        const card = document.querySelector('[data-card="engine-points"]');
        const c = card.getBoundingClientRect();
        const triggers = [...card.querySelectorAll('#eng-points [data-menu-trigger]')].filter(b => b.getClientRects().length);
        const out = triggers.filter(b => { const r = b.getBoundingClientRect(); return r.left < c.left - 0.5 || r.right > c.right + 0.5; }).map(b => b.getAttribute("aria-label"));
        const hasRestore = triggers.some(b => b.closest("tr").querySelector("template").content.querySelector("[data-pt]"));
        return { count: triggers.length, hasRestore, out, page: document.documentElement.scrollWidth - document.documentElement.clientWidth };
      })()`);
      expect(r.count > 0 && r.hasRestore, `no engine recovery point with Restore at ${w} px: ${JSON.stringify(r)}`);
      expect(r.out.length === 0, `at ${w} px these menu triggers lie outside the card: ${r.out.join(", ")}`);
      expect(r.page <= 0, `at ${w} px the page scrolls sideways by ${r.page} px`);
    }
    await s("Emulation.clearDeviceMetricsOverride");
  });

  overview=withInfrastructure(overview);
  const controls = {evaluate,check,expect,s,sleep,posted,pageErrors};
  await testInfrastructure(controls);
  await testInventoryUx(controls);
  await testOperationsUx(controls);
  overview=withJobs(overview);
  await check("reduced motion stops the scan and status animations", async () => {
    await s("Emulation.setEmulatedMedia",{features:[{name:"prefers-reduced-motion",value:"reduce"}]});
    try {
      const styles = await evaluate('[...document.querySelectorAll(".scan,.live")].map(e => getComputedStyle(e).animationName)');
      expect(styles.length > 0 && styles.every(name => name === "none"),JSON.stringify(styles));
    } finally {
      await s("Emulation.setEmulatedMedia",{features:[]});
    }
  });
  const serve=change=>{
    const previous=overview;
    const extended=JSON.parse(previous);
    change(extended);
    overview=JSON.stringify(extended);
    return ()=>{ overview=previous; };
  };
  await testBackupList(controls,serve);
  await testJobs(controls,serve);
  await testJobRules(controls,serve);
  await testNative(controls,serve);
  await testHyperv(controls,serve);
  await testReplication(controls,serve);
  await testCleanroom(controls,serve,cleanrooms);
  overview=withDestinations(overview);
  await testDestinations(controls);
  await testCapacity(controls,serve);
  await testRefreshFocus(controls);
  // Serve the same points to both the initial and periodic overview requests.
  const restoreMenus = serve(d => {
    const point = (vm,snapshot,time,extra={}) => ({vm,snapshot,time,in_store:true,...extra});
    d.engine.points = [
      point("Menu VM","menu-new",d.now-10), point("Menu VM","menu-old",d.now-20),
      point("Menu storage","menu-media",d.now-30,{media:true,mounted:true})
    ];
  });
  try {
    await testMenus(controls);
  } finally {
    restoreMenus();
    await evaluate("load()");
  }
  await testPoints(controls);
  await testRestoreUx(controls);
  await testRestoreHa(controls);
  await testStagedVm(controls);
  await testApplicationRecovery(controls);
  overview=withArchive(overview);
  await testArchive(controls,serve);
  if (!cleanups) throw new Error("the console wrote no cleanup.json beside the overview");
  await testCleanup(controls,cleanups);
  await testWorkspaceAccess(controls);
  await testPortable(controls);
  await testRepositorySetup(controls,serve,repoFixture);
  await testReports(controls,reportFixture);
  await testNewcomer(controls,serve,fixture);

  // With AIRGAP_UI_SHOTS=<dir>, capture dashboard cards and the detail pages.
  const shots = process.env.AIRGAP_UI_SHOTS;
  if (shots) {
    // Clear the notification left by the test that simulates an unavailable console.
    await evaluate('go("home","all"); document.getElementById("toast").style.display = "none"');
    for (const w of [1280, 900, 375]) {
      await s("Emulation.setDeviceMetricsOverride", { width: w, height: 900, deviceScaleFactor: 1, mobile: w < 600 });
      await sleep(250);
      for (const card of ["backup-progress", "engine-points"]) {
        const selector = JSON.stringify(`[data-card="${card}"]`);
        const r = await evaluate(`(() => { const r = document.querySelector(${selector}).getBoundingClientRect(); return { x: r.left + scrollX, y: r.top + scrollY, width: r.width, height: r.height }; })()`);
        const shot = await s("Page.captureScreenshot", { format: "png", captureBeyondViewport: true, clip: { ...r, scale: 1 } });
        const file = path.join(shots, `${card}-${w}.png`);
        fs.writeFileSync(file, Buffer.from(shot.data, "base64"));
        console.log("screenshot " + file);
      }
    }
    await s("Emulation.clearDeviceMetricsOverride");
  }
  if (shots) {
    for (const [w, h, tag] of [[1400, 1000, "desktop"], [390, 844, "phone"]]) {
      await s("Emulation.setDeviceMetricsOverride", { width: w, height: h, deviceScaleFactor: 1, mobile: w < 600 });
      for (const v of ["backblaze", "points", "inventory", "jobs", "storage", "operations"]) {
        await evaluate(`go(${JSON.stringify(v)})`);
        if(v==="inventory") await evaluate('IV.selected=D.infrastructure.sources[0].id+"|vm-1";renderInventory(D)');
        await sleep(400);
        const m = await s("Page.getLayoutMetrics");
        const height = Math.ceil(m.cssContentSize.height);
        const shot = await s("Page.captureScreenshot", { format: "png", captureBeyondViewport: true, clip: { x: 0, y: 0, width: w, height, scale: 1 } });
        const file = path.join(shots, `${v}-${tag}.png`);
        fs.writeFileSync(file, Buffer.from(shot.data, "base64"));
        console.log("screenshot " + file);
      }
    }
    await s("Emulation.clearDeviceMetricsOverride");
  }

  if (process.env.AIRGAP_UI_DOCS) {
    const sample=fs.readFileSync(fixture,"utf8");
    guideRecovery=recoveryExamples(JSON.parse(sample).now);
    await captureDocs(controls, {
      reports:reportFixture,start,cleanups,origin,
      fixture:sample, output:process.env.AIRGAP_UI_DOCS,
      serve:next=>{const previous=overview; overview=next; return ()=>{overview=previous;};}
    });
  }
  await testPreview(controls);
  ws.close();
}

let code = 0;
const guard = setTimeout(() => {
  console.error("the UI test took over 240 s");
  cleanup();
  process.exit(1);
}, 240000);
function killChrome() {
  if (!chrome) return;
  try {
    process.kill(-chrome.pid, "SIGKILL");
  } catch {}
}
function cleanup() {
  killChrome();
  server.close();
  if (profile) fs.rmSync(profile, { recursive: true, force: true });
}
try {
  await main();
} catch (e) {
  console.error("not ok - setup: " + e.message);
  code = 1;
} finally {
  clearTimeout(guard);
  killChrome();
  if (chromeExited) await chromeExited;
  server.close();
  if (profile) fs.rmSync(profile, { recursive: true, force: true });
}
for (const [ok, name, msg] of results) {
  console.log(`${ok ? "ok" : "not ok"} - ${name}${ok ? "" : ": " + msg}`);
  if (!ok) code = 1;
}
console.log(`${results.filter((r) => r[0]).length} of ${results.length} UI checks passed`);
process.exit(code);
