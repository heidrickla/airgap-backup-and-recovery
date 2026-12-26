"use strict";
// Airgap Console page: everything shown comes from /api/overview, refreshed every 30 s.

// The server writes the zone its schedules run in on the page, and every time is shown in it.
const TZ = (() => {
  const zone=document.documentElement.dataset.zone;
  try { return new Intl.DateTimeFormat("en-GB",{timeZone:zone}) && zone; } catch { return "UTC"; }
})();
const DAY = 86400;
let D = null; // last overview
// Expanded rows and recovery point groups keep their keys across overview refreshes.
const OPEN = new Set();
const ACTLOG = {};

const $ = (id) => document.getElementById(id);
const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
const fmt = new Intl.DateTimeFormat("en-GB", { timeZone: TZ, day: "2-digit", month: "short", hour: "2-digit", minute: "2-digit", hour12: false });
const fmtDay = new Intl.DateTimeFormat("en-GB", { timeZone: TZ, weekday: "short", day: "2-digit", month: "short" });
const fmtHM = new Intl.DateTimeFormat("en-GB", { timeZone: TZ, hour: "2-digit", minute: "2-digit", hour12: false });
const when = (t) => (t ? fmt.format(new Date(t * 1000)) : "never");
// Which letters a zone has depends on the reader's country: CT is American, CET is European. The
// first language that has letters for this one names it, and else its offset does (GMT+3).
const ZONE_NAMES = [["en-US","shortGeneric"],["en-US","longGeneric"],...["en-GB","en-US","en-AU","en-NZ","en-ZA","en-IN"].map(l=>[l,"short"])]
  .map(([locale,style])=>new Intl.DateTimeFormat(locale,{timeZone:TZ,timeZoneName:style}));
function zoneNames(t) {
  if (/^(Etc\/)?(UTC|UCT|Zulu|Universal)$/.test(TZ)) return {short:"UTC",long:"UTC"};
  const [generic,long,...others]=ZONE_NAMES.map(f=>f.formatToParts(new Date(t*1000)).find(p=>p.type==="timeZoneName").value);
  const letters=name=>/^[A-Z]{2,5}$/.test(name);
  if (letters(generic) && long.endsWith(" Time")) return {short:generic,long:long.slice(0,-5)};
  const short=others.find(letters) || others[0];
  return {short,long:short};
}
const zoneAt = (t) => zoneNames(t || Date.now()/1000).short;
const zoneLong = () => zoneNames(Date.now()/1000).long;
const at = (t) => when(t) + " " + zoneAt(t);
const gb = (b) => (b == null ? "size unknown" : b >= 1e9 ? (b / 1e9).toFixed(1) + " GB" : b >= 1e6 ? (b / 1e6).toFixed(1) + " MB" : (b / 1e3).toFixed(0) + " kB");
const retentionUtc = new Intl.DateTimeFormat("en-US", {
  timeZone: "UTC", year: "numeric", month: "short", day: "numeric", hour: "2-digit", minute: "2-digit", hourCycle: "h23", timeZoneName: "short"
});
const retentionDate = (seconds) => retentionUtc.format(seconds * 1000);
const ROLLUP_DAYS = [30, 90, 365];

function backupCaptureTime(run) {
  const match = /^(\d{4})(\d{2})(\d{2})-(\d{2})(\d{2})(\d{2})$/.exec(run);
  if (!match) return null;
  const [,year,month,day,hour,minute,second] = match;
  const iso = `${year}-${month}-${day}T${hour}:${minute}:${second}.000Z`;
  const date = new Date(iso);
  return Number.isFinite(date.getTime()) && date.toISOString() === iso ? date.getTime()/1000 : null;
}

function retentionOptions(capture, now) {
  if (capture === null || !Number.isFinite(now)) return [];
  return ROLLUP_DAYS.map(days=>({days,until:capture+days*DAY})).filter(option=>option.until>now);
}

const ratio = (r) => (r ? r.toFixed(1) + ":1" : "n/a");
function ago(t, now) {
  const s = now - t;
  if (s < 3600) return [Math.max(0, Math.round(s / 60)), "min ago"];
  if (s < 2 * DAY) return [Math.round(s / 3600), "h ago"];
  return [Math.round(s / DAY), "d ago"];
}
function dur(s) {
  if (s == null) return "-";
  if (s < 90) return s + " s";
  if (s < 5400) return Math.round(s / 60) + " min";
  return (s / 3600).toFixed(1) + " h";
}
function centralHour(t) {
  const p = new Intl.DateTimeFormat("en-GB", { timeZone: TZ, hour: "2-digit", minute: "2-digit", hour12: false }).formatToParts(new Date(t * 1000));
  const h = +p.find((x) => x.type === "hour").value % 24, m = +p.find((x) => x.type === "minute").value;
  return h + m / 60;
}

function toast(msg, bad) {
  const t = $("toast");
  t.textContent = msg;
  t.style.color = bad ? "var(--red)" : "var(--teal)";
  t.style.display = "block";
  clearTimeout(toast.h);
  toast.h = setTimeout(() => (t.style.display = "none"), 6000);
}

async function api(path, opts = {}) {
  const r = await fetch(path, { credentials: "same-origin", ...opts });
  if (r.status === 401) {
    location.href = "/auth/login";
    throw new Error("signed out");
  }
  const ct = r.headers.get("content-type") || "";
  const body = ct.includes("json") ? await r.json() : await r.text();
  if (!r.ok) throw Object.assign(new Error(body.error || body || r.statusText),{status:r.status});
  return body;
}

// labels: {ok, no} for the two buttons; Go and Cancel when not given.
function ask(title, body, expect, labels) {
  return new Promise((resolve) => {
    const d = $("dlg");
    $("dlg-t").textContent = title;
    $("dlg-b").textContent = body;
    $("dlg-ok").textContent = (labels && labels.ok) || "Go";
    $("dlg-no").textContent = (labels && labels.no) || "Cancel";
    $("dlg-x").style.display = expect ? "" : "none";
    $("dlg-w").textContent = expect || "";
    $("dlg-in").value = "";
    const ok = $("dlg-ok"), no = $("dlg-no");
    const check = () => (ok.disabled = !!expect && $("dlg-in").value !== expect);
    check();
    $("dlg-in").oninput = check;
    let done = false;
    const finish = (v) => { if (done) return; done = true; d.close(); resolve(v); };
    ok.onclick = () => finish(expect ? $("dlg-in").value : true);
    no.onclick = () => finish(null);
    // A previous close can arrive after this same dialog has reopened.
    d.onclose = () => { if (!d.open) finish(null); };
    d.showModal();
    if (expect) $("dlg-in").focus();
  });
}

async function act(action, title, body, expect, labels) {
  const typed = await ask(title, body, expect, labels);
  if (typed == null) return;
  const {kind,task} = action;
  const rollup = kind === "workstation" && task.op === "rollup";
  try {
    if (kind === "workstation" && (task.op === "full" || rollup)) {
      const source = D?.infrastructure?.sources?.find(s=>s.id===action.source);
      const ready = rollup ? workstationRollupReady(source,task.run,task.days) : workstationFullReady(source,task.after);
      if (!ready) {
        throw new Error("The workstation report changed. Review the current backup point again.");
      }
      task.confirmation = typed;
    } else if (expect && kind !== "destination" && kind !== "protection") {
      action.confirm = typed;
    }
    if (kind === "engine-rollup" && !engineRollupOptions(currentEnginePoint(action.snapshot),D?.now).some(o=>o.days===action.days)) {
      throw new Error("The recovery point or retention options changed. Review the point again.");
    }
    if (kind === "destination" && task.revision !== D?.destinations?.revision) {
      throw new Error("Storage settings changed. Review the current settings before continuing.");
    }
    if (kind === "destination" && task.op === "capacity") storageCapacityCheck(task,D?.destinations);
    if (kind === "protection") jobConfirmCurrent(task);
    const r = await api("/api/actions", { method: "POST", headers: { "content-type": "application/json", "x-airgap-request": "1" }, body: JSON.stringify({ action }) });
    toast(r.approval_required ? "Sent for second approval. Open Configuration to review." :
      kind === "engine-rollup" ? "Roll-up request queued. Check this point for verified local and offsite retention." :
      rollup ? "Roll-up request queued. Verification is pending." : "Started: " + r.summary);
    OPEN.add("act:" + r.id);
    load();
  } catch (e) {
    toast(e.message, true);
  }
}

// ---------- rendering ----------

function renderHeader(d) {
  const bad = d.alerts.filter((a) => a.level === "bad").length, warn = d.alerts.length - bad;
  const s = $("status");
  s.className = "pill " + (bad ? "bad" : warn ? "warn" : "ok");
  const n=bad+warn;
  s.innerHTML='<span class="live"></span>'+esc(n ? n+(n===1?" alert":" alerts") : "No active alerts");
  $("user").textContent = d.user;
}

function renderWorkstationProgress(work, now) {
  const stage = {
    counting: "Counting snapshot contents",
    processing: "Processing snapshot",
    preparing_verification: "Preparing verification",
    verifying: "Verifying packs",
    publishing: "Publishing recovery point",
    committed: "Recovery point committed",
  }[work.phase];
  const count = work.phase === "verifying" ? work.packs
    : work.phase === "processing" ? (work.bytes?.total > 0 ? work.bytes : work.entries) : null;
  const label = work.phase === "verifying" ? "packs verified"
    : work.bytes?.total > 0 ? "source bytes processed" : "entries processed";
  const percent = count?.total > 0
    ? (count.done === count.total ? 100 : Math.floor(1000 * count.done / count.total) / 10) : null;
  const bar = percent == null ? "" : `<b>${esc(percent)}% ${label}</b>
    <progress value="${esc(percent)}" max="100" aria-label="${label}">${esc(percent)}%</progress>`;
  const counters = [
    work.bytes && work.bytes.total > 0 && `${gb(work.bytes.done)} of ${gb(work.bytes.total)} source data`,
    work.entries && `${work.entries.done.toLocaleString()} of ${work.entries.total.toLocaleString()} entries`,
    work.packs && `${work.packs.done.toLocaleString()} of ${work.packs.total.toLocaleString()} packs verified`,
  ].filter(Boolean).map((label) => `<span>${esc(label)}</span>`).join("");
  const remaining = work.eta_seconds == null ? null : work.sampled_at + work.eta_seconds - now;
  const target = work.phase === "verifying" ? "pack verification"
    : work.bytes?.total > 0 ? "source data processing" : "metadata processing";
  const eta = remaining > 0
    ? `<span>About ${esc(dur(remaining))} left for ${target}, at the recent rate</span>`
    : work.phase !== "committed" ? "<span>Phase ETA unavailable</span>" : "";
  const untilDone = work.completion_eta_seconds == null ? null : work.sampled_at + work.completion_eta_seconds - now;
  const finish = untilDone > 0
    ? `<b>Backup ETA about ${esc(dur(untilDone))}</b><span>${esc(at(now + untilDone))}, using recent rate and prior completions</span>`
    : "";
  return { stage, detail: bar + counters + eta + finish };
}

function renderBackupProgress(d) {
  const { jobs, unavailable } = d.backup_progress ?? {
    jobs: [], unavailable: [{ host: "Backup server", last_seen: null }],
  };
  $("backup-progress-count").textContent = jobs.length ? `${jobs.length} running` : "";
  $("backup-progress-title").closest("section").classList.toggle("idle",!jobs.length && !unavailable.length);
  const phase = { starting: "Starting", running: "Running", finishing: "Finishing" };
  const rows = jobs.map((job) => {
    const elapsed = job.started == null ? null : Math.max(0, d.now - job.started);
    const work = job.work ? renderWorkstationProgress(job.work, d.now) : null;
    const timing = work?.detail || (job.estimate
      ? `<b>About ${esc(dur(job.estimate.finish - d.now))} left</b><span>${esc(at(job.estimate.finish))}, based on ${esc(job.estimate.samples)} successful runs</span>`
      : "<b>ETA unavailable</b><span>No reliable completion estimate</span>");
    const activity = [
      job.read_bytes == null ? null : `${gb(job.read_bytes)} read`,
      job.written_bytes == null ? null : `${gb(job.written_bytes)} written`,
    ].filter(Boolean);
    const rate = elapsed >= 60 && job.written_bytes > 0
      ? ` · ${gb(job.written_bytes / elapsed)}/s avg written` : "";
    const updated = `Updated ${at(job.observed_at)}`;
    return `<li class="backup-progress-row">
      <div><b>${esc(job.name)}</b><span>${esc(job.host)}</span></div>
      <div><b>${esc(work?.stage || phase[job.phase] || "In progress")}</b><span>${elapsed == null ? "Start time unavailable" : esc(dur(elapsed)) + " elapsed"}</span></div>
      <div>${timing}</div>
      <div><b>${activity.length ? esc(activity.join(" / ")) : esc(updated)}</b>
        ${activity.length ? `<span>Local disk I/O since start${esc(rate)}</span><span>${esc(updated)}</span>` : ""}</div>
    </li>`;
  }).join("");
  const missing = unavailable.map(({ host, last_seen }) =>
    `<p class="backup-progress-note warn">${esc(host)} status unavailable${last_seen ? ` (last seen ${esc(at(last_seen))})` : ""}.</p>`).join("");
  const empty = unavailable.length ? "No active backups reported by available hosts." : "No backups are running.";
  // Keep the scroll container mounted while the reader follows a running job.
  $("active-backups").hidden = !rows;
  $("active-backups").innerHTML = rows;
  $("progress-notes").innerHTML = (rows ? "" : `<p class="backup-progress-note">${empty}</p>`) + missing;
}

function renderAlerts(d) {
  $("alert-count").textContent=d.alerts.length ? n0(d.alerts.length)+" active" : "No active alerts";
  $("alerts").hidden=!d.alerts.length;
  $("alerts").innerHTML = d.alerts.length
    ? d.alerts
        .map((a) => `<div class="alert ${a.level === "bad" ? "" : "k"}"><span class="dot d-${a.level === "bad" ? "bad" : "warn"}" style="margin-top:5px"></span><div><b>${esc(a.title)}</b><span>${esc(a.detail)}</span></div><span class="t">${esc(a.time ? when(a.time) : "")}</span></div>`)
        .join("")
    : "";
}

function vmTransferLabel(p) {
  if (p.export_status === "uploading") return "Export in progress";
  if (p.export_status === "awaiting_listing") return "Awaiting inventory";
  return "";
}

// The target of a connected system's row (engine/native.rs).
const SYSTEM_STORE = "backup store";

function renderAssets(d) {
  const status={ok:"On target", warn:"Warning", bad:"Overdue", off:"Excluded", pending:"Pending"};
  const table=$("assets");
  const key=b=>b.dataset.asset;
  irRefreshView(table,key,$("nav-home"),()=>{
    const rows=d.assets.map(a=>{
      const kind=a.kind==="engine snapshot" ? "engine" : a.kind==="VM image" ? "vm" : a.kind==="Linux server" ? "files" : "";
      const obj=!a.objective_s ? "No limit" : a.objective_s%DAY ? a.objective_s/3600+" h" : a.objective_s/DAY+" d";
      const mark='<span class="dot d-'+esc(a.state)+'" aria-hidden="true"></span>';
      const label=esc((a.state==="pending" || a.state==="off" && a.target===SYSTEM_STORE) && a.note || status[a.state] || "Unknown");
      const points=kind && a.points>0
        ? `<button type="button" class="g asset-link" data-asset="${esc(JSON.stringify([kind,a.name]))}"
            aria-label="View ${esc(a.points)} recovery points for ${esc(a.name)}, ${esc(a.kind)}">${esc(a.points)}</button>`
        : esc(a.points);
      return `<tr>
        <td><b>${esc(a.name)}</b><small>${esc([a.kind,a.address].filter(Boolean).join(" · "))}</small></td>
        <td>${esc(when(a.last_good))}<small title="${esc(a.note)}">${mark}${label}</small></td>
        <td>${esc(obj)}</td><td>${points}</td>
        <td>${esc(a.target)}<small title="${esc(a.compression_note)}">${a.compression && a.compression!=="n/a"?"Compression "+esc(a.compression):""}</small></td>
      </tr>`;
    });
    table.innerHTML='<thead><tr><th>Asset</th><th>Last good</th><th title="Recovery point objective (RPO): how old the newest backup may get">Max age</th><th>Points</th><th>Target</th></tr></thead><tbody>'+(rows.join("") || '<tr><td colspan="5" class="calm">Nothing is backed up yet.</td></tr>')+"</tbody>";
  });
}
$("assets").addEventListener("click",event=>{
  const button=event.target.closest("[data-asset]");
  if (!button) return;
  const [kind,vm]=JSON.parse(button.dataset.asset);
  if (!pointsOf(D,kind).some(p=>p.vm===vm)) return toast("No points for this system in the current inventory.",true);
  pick(kind,null,vm);
  go("restore");
  $("rs-search").focus({preventScroll:true});
});

// A server shows a row for each thing it backs up, not for each thing it could.
const isSetUp = (d,what,seen) => d.inventory.monitored?.[what]!==false || !!seen;
const INSTANT_RECOVERY_MOUNT = "/srv/airgap-scratch";

// The store can be on a share, while this disk only holds what is being exported or restored.
function holdsStore(d,mount) {
  const network=d.destinations?.network, current=network?.targets?.find(t=>t.id===network.current);
  return !!current && (current.path+"/").startsWith(mount+"/");
}

function renderTargets(d) {
  const inv = d.inventory, out = [];
  const icon = (c, p) => `<div class="ic"><svg width="20" height="20" viewBox="0 0 20 20" fill="none" stroke="${c}" stroke-width="1.5">${p}</svg></div>`;
  const cloud = '<path d="M5 15h10a4 4 0 0 0 .5-8 5.5 5.5 0 0 0-10.6 1.5A3.3 3.3 0 0 0 5 15z"/>';
  const diskI = '<rect x="3" y="4" width="14" height="5" rx="1.5"/><rect x="3" y="11" width="14" height="5" rx="1.5"/>';
  const gitI = '<circle cx="6" cy="5" r="2"/><circle cx="6" cy="15" r="2"/><circle cx="14" cy="8" r="2"/><path d="M6 7v6M14 10c0 3-8 2-8 3"/>';
  const saved = inv.b2.ratio_raw_bytes - inv.b2.ratio_stored_bytes;
  if (isSetUp(d,"exports",inv.b2.total_bytes)) out.push(`<div class="tgt" data-goto="backblaze" tabindex="0" role="link" title="Open the Backblaze page">${icon("#9a7bff", cloud)}<div><b>Backblaze B2, vmcrypt</b><span title="Ratio over the points whose disk usage was read from vCenter on the day of the export: ${gb(inv.b2.ratio_raw_bytes)} used on disk exported as ${gb(inv.b2.ratio_stored_bytes)} of streamOptimized VMDK.">rclone crypt; VM images ${ratio(inv.b2.ratio)}${inv.b2.ratio ? ", " + gb(saved) + " saved" : ""}</span></div><div class="u">${gb(inv.b2.total_bytes)}<small>${inv.b2.points} recovery points</small></div></div>`);
  for (const fs of inv.disk.filesystems) {
    const used = fs.total - fs.avail, pct = fs.total ? Math.round((100 * used) / fs.total) : 0;
    const scratch = fs.mount === INSTANT_RECOVERY_MOUNT;
    // Nothing is mounted there. It matters only where the backups belong.
    if (fs.mount !== "/" && !scratch && !fs.total && !holdsStore(d,fs.mount)) continue;
    const label = fs.mount === "/" ? "system disk, /" : scratch ? "instant scratch disk, " + fs.mount : "backup disk, " + fs.mount;
    const detail = fs.mount === "/" ? isSetUp(d,"mirrors",inv.disk.mirrors_bytes) || isSetUp(d,"ca",inv.disk.ca_bytes) ? `git mirrors ${gb(inv.disk.mirrors_bytes)}, CA backups ${gb(inv.disk.ca_bytes)}` : "Airgap itself runs from this disk" : scratch ? (fs.mounted === false ? "NOT MOUNTED: instant recovery cannot start" : "instant VMs' folders, swap and writes until kept") : (!fs.total ? "Not connected" : holdsStore(d,fs.mount) ? "Holds the backups and the files being restored" : "Working space for VM exports and the files being restored") + (inv.disk.restore_bytes ? ` · ${gb(inv.disk.restore_bytes)} restored` : "");
    out.push(`<div class="tgt">${icon("#3fd8ff", diskI)}<div><b>${esc(label)}</b><span>${esc(detail)}</span><div class="meter"><b style="width:${pct}%"></b></div></div><div class="u">${pct}%<small>${gb(used)} of ${gb(fs.total)}</small></div></div>`);
  }
  if (isSetUp(d,"mirrors",inv.mirrors.groups.length)) out.push(`<div class="tgt">${icon("#2ef0c0", gitI)}<div><b>Git mirrors, /srv/git-mirrors</b><span title="Sum of uncompressed object sizes against pack and loose object sizes (git count-objects).">${gb(inv.mirrors.raw_bytes)} of objects in ${gb(inv.mirrors.pack_bytes)}, ${ratio(inv.mirrors.ratio)}</span></div><div class="u">${inv.mirrors.groups.reduce((n, g) => n + g.repos.length, 0)}<small>mirrors</small></div></div>`);
  if (isSetUp(d,"ha",inv.ha.count)) out.push(`<div class="tgt">${icon("#ffb547", gitI)}<div><b>Home Assistant configuration</b><span title="Working tree size against the .git size holding every version.">tree ${gb(inv.ha.tree_bytes || 0)} against .git ${gb(inv.ha.git_bytes || 0)}, ${ratio(inv.ha.ratio)}</span></div><div class="u">${inv.ha.count}<small>commits</small></div></div>`);
  const images=stagedImages(d);
  for (const s of inv.disk.stages) {
    const image=images.find(p=>p.stage===s.id);
    const label=image ? esc(image.vm)+" · "+esc(image.point) : "Staged copy";
    out.push(`<div class="tgt">${icon("#ffb547", diskI)}<div><b>${label}</b><span>${esc(s.id)} · ${esc(gb(s.bytes))} · ${esc(when(s.time))}</span></div><div class="u stage-actions">${image?stageButton(image):""}<button class="g" data-discard="${esc(s.id)}">Discard</button></div></div>`);
  }
  $("targets").innerHTML = out.join("");
}

function renderTimeline(d) {
  const inv = d.inventory, now = d.now, span = 30 * DAY, t0 = now - span;
  const eng = enginePoints(d);
  const engDot = (p) => ({ t: p.time, cls: "e", tip: `${p.vm} ${p.run} engine snapshot, read ${p.read_bytes != null ? gb(p.read_bytes) : "?"} of ${p.logical_bytes != null ? gb(p.logical_bytes) : "?"}, ${ratio(p.dedup_ratio)}`, snapshot: p.snapshot });
  const rows = inv.b2.vms.map((v) => [v.name, v.points.map((p) => ({ t: p.time, cls: p.export_status ? "pending" : p.complete ? "v" : "i", tip: `${v.name} ${p.stamp} ${gb(p.bytes)}${p.complete ? "" : " " + (vmTransferLabel(p) || (p.complete===false ? "INCOMPLETE" : "UNKNOWN"))} ${ratio(p.ratio)}`, vm: v.name, point: p.stamp })).concat(eng.filter((e) => e.vm === v.name).map(engDot))]);
  for (const vm of [...new Set(eng.map((e) => e.vm))].filter((n) => !inv.b2.vms.some((v) => v.name === n))) rows.push([vm, eng.filter((e) => e.vm === vm).map(engDot)]);
  const stations = new Map();
  for (const p of workstationRecoveryPoints(d)) stations.set(p.host, [...(stations.get(p.host) || []), p]);
  for (const [host, points] of stations) rows.push([points[0].label, points.map((p) => ({ t: p.time, cls: "w", tip: `${host} ${p.run} workstation backup${p.reason ? ", " + p.reason.toLowerCase() : ""}`, tree: p.key, run: p.run }))]);
  for (const points of Map.groupBy(systemPoints(d),p=>p.slot).values()) rows.push([points[0].name, points.map((p) => ({ t: p.time, cls: p.group==="computer" ? "w" : "e", tip: `${p.name} ${p.run} ${p.kind} backup`, system: p.snapshot }))]);
  if (isSetUp(d,"vcenter",inv.b2.vcenter.length)) rows.push(["vCenter", inv.b2.vcenter.map((a) => ({ t: a.time, cls: "", tip: a.name + " " + gb(a.bytes), archive: a.name }))]);
  if (isSetUp(d,"ha",inv.ha.commits.length)) rows.push(["HA config", inv.ha.commits.map((c) => ({ t: c.time, cls: "h", tip: c.rev.slice(0, 8) + " " + c.subject, rev: c.rev }))]);
  if (isSetUp(d,"ca",inv.ca.length)) rows.push(["Root CA", inv.ca.map((c) => ({ t: c.time, cls: "r", tip: c.file, ca: c.file }))]);
  const html = rows.map(([name, pts]) => {
    const dots = pts.filter((p) => p.t >= t0).map((p) => `<button class="pt ${p.cls}" style="left:${((p.t - t0) / span) * 100}%" title="${esc(p.tip + "  " + when(p.t))}" data-pt='${esc(JSON.stringify(p))}'></button>`).join("");
    return `<div class="row"><label title="${esc(name)}">${esc(name)}</label><div class="track"></div>${dots}</div>`;
  });
  html.push(`<div class="axis">${[30, 24, 18, 12, 6, 0].map((x) => `<span>${x ? x + " d ago" : "now"}</span>`).join("")}</div>`);
  $("tl").innerHTML = html.join("");
}

function option(v, label, sel) {
  return `<option value="${esc(v)}"${sel ? " selected" : ""}>${esc(label)}</option>`;
}

function keepSelect(id, html) {
  const el = $(id), prev = el.value;
  el.innerHTML = html;
  if ([...el.options].some((o) => o.value === prev)) el.value = prev;
}

function renderOptions(d) {
  const inv = d.inventory;
  keepSelect("vm-pick", inv.b2.vms.flatMap((v) => v.points.filter(p=>!p.export_status).toSorted((a, b) => b.time - a.time).map((p) => option(JSON.stringify({ vm: v.name, point: p.stamp }), `${v.name}  ${p.stamp}  ${gb(p.bytes)}${p.complete ? "" : "  incomplete"}`))).join(""));
  $("vm-deploy").disabled = !!d.deploy_disabled;
  $("vm-why").textContent = d.deploy_disabled ? "Deploy is off: " + d.deploy_disabled : "";
  keepSelect("vc-pick", inv.b2.vcenter.toSorted((a, b) => b.time - a.time).map((a) => option(a.name, `${a.name}  ${gb(a.bytes)}`)).join(""));
  keepSelect("repo-pick", inv.mirrors.groups.map((g) => `<optgroup label="${esc(g.key)} (${esc(g.source)})">` + g.repos.map((m) => option(m.path, `${m.name}  ${gb(m.stored_bytes)}  ${ratio(m.ratio)}`)).join("") + "</optgroup>").join(""));
  $("repo-push").disabled = !!d.forge_push_disabled;
  $("repo-why").textContent = d.forge_push_disabled ? "Push to forge is off: " + d.forge_push_disabled : "";
  $("repo-push").title = d.forge_push_disabled || "";
  keepSelect("ha-rev", inv.ha.commits.map((c) => option(c.rev, `${c.rev.slice(0, 8)}  ${when(c.time)}  ${c.subject}`)).join(""));
  keepSelect("ca-pick", inv.ca.toReversed().map((c) => option(c.file, `${c.file}  ${gb(c.bytes)}`)).join(""));
  keepSelect("job-pick", d.jobs.map((j) => option(j, j)).join(""));
  if (document.body.dataset.view==="home" && !$("ha-file").closest("[data-card]").hidden) requestHaFiles();
}

function requestHaFiles() {
  const rev=$("ha-rev").value;
  if ($("ha-file").dataset.rev!==rev) loadHaFiles();
}

let haOptionsRequest=0;
$("ha-refresh").onclick=()=>loadHaFiles();
async function loadHaFiles() {
  const rev=$("ha-rev").value;
  const request=++haOptionsRequest;
  const select=$("ha-file");
  select.dataset.rev=rev;
  select.replaceChildren();
  select.disabled=$("ha-diff").disabled=$("ha-roll").disabled=true;
  $("ha-refresh").hidden=true;
  if (!rev) return;
  try {
    const files=await api("/api/ha/files?rev="+encodeURIComponent(rev));
    if (request!==haOptionsRequest || $("ha-rev").value!==rev) return;
    if (!files.length) {
      select.add(new Option("No eligible files",""));
      return;
    }
    keepSelect("ha-file",files.map(f=>option(f,f)).join(""));
    select.disabled=$("ha-diff").disabled=$("ha-roll").disabled=false;
  } catch (e) {
    if (request!==haOptionsRequest || $("ha-rev").value!==rev) return;
    $("ha-refresh").hidden=false;
    select.add(new Option("File list unavailable",""));
    toast(e.message,true);
  }
}

function renderSchedule(d) {
  const svg = $("clock24"), cx = 105, cy = 105, NS = "http://www.w3.org/2000/svg";
  svg.replaceChildren();
  const el = (n, a) => { const e = document.createElementNS(NS, n); for (const k in a) e.setAttribute(k, a[k]); svg.appendChild(e); return e; };
  el("circle", { cx, cy, r: 92, fill: "none", stroke: "rgba(90,200,255,.14)" });
  el("circle", { cx, cy, r: 70, fill: "none", stroke: "rgba(90,200,255,.08)", "stroke-dasharray": "2 5" });
  const ang = (h) => (h / 24) * 2 * Math.PI - Math.PI / 2;
  for (let h = 0; h < 24; h++) {
    const a = ang(h), r1 = h % 6 ? 88 : 83;
    el("line", { x1: cx + r1 * Math.cos(a), y1: cy + r1 * Math.sin(a), x2: cx + 92 * Math.cos(a), y2: cy + 92 * Math.sin(a), stroke: "rgba(127,147,168,.5)" });
    if (h % 6 === 0) el("text", { x: cx + 74 * Math.cos(a), y: cy + 74 * Math.sin(a) + 3, "text-anchor": "middle", fill: "var(--dim)", "font-size": "11", "font-family": "monospace" }).textContent = String(h).padStart(2, "0");
  }
  const daily = [], rows = [];
  for (const u of d.units) {
    const cal = u.calendars.join("; ");
    const frequent = /\*:|\/\d|minutely|hourly/.test(cal) || u.monotonic.length > 0;
    const color = u.active === "failed" ? "#ff4d6a" : u.enabled === "enabled" ? "#2ef0c0" : "#4a5b6d";
    if (u.next && !frequent) {
      const h = centralHour(u.next);
      const weekly = /^(Mon|Tue|Wed|Thu|Fri|Sat|Sun)/.test(cal);
      const a = ang(h), r = weekly ? 78 : 92;
      const c = el("circle", { cx: cx + r * Math.cos(a), cy: cy + r * Math.sin(a), r: weekly ? 4 : 5, fill: color, style: `filter:drop-shadow(0 0 4px ${color})` });
      const tt = document.createElementNS(NS, "title");
      tt.textContent = `${u.job} next ${when(u.next)} (${cal})`;
      c.appendChild(tt);
      if (!weekly) daily.push(u);
    }
    const what = frequent ? (u.monotonic.join(", ") || cal) : cal;
    rows.push([u.next || Infinity, `<div>${esc(u.job)}<span title="${esc(cal || u.monotonic.join(", "))}">${esc(u.next ? fmtDay.format(new Date(u.next * 1000)) + " " + fmtHM.format(new Date(u.next * 1000)) : "-")} ${frequent ? "/ " + esc(what.replace("OnUnitActiveUSec=", "every ").replace("OnBootUSec=", "boot+")) : ""}</span></div>`]);
  }
  const a = ang(centralHour(d.now));
  el("line", { x1: cx, y1: cy, x2: cx + 60 * Math.cos(a), y2: cy + 60 * Math.sin(a), stroke: "#3fd8ff", "stroke-width": 2, "stroke-linecap": "round", style: "filter:drop-shadow(0 0 4px #3fd8ff)" });
  el("circle", { cx, cy, r: 4, fill: "#3fd8ff" });
  el("text", { x: cx, y: cy + 26, "text-anchor": "middle", fill: "#7f93a8", "font-size": "10", "font-family": "monospace" }).textContent = `${daily.length} DAILY JOBS`;
  $("wk").innerHTML = rows.sort((x, y) => x[0] - y[0]).map((r) => r[1]).join("");
}

function spark(runs, failed) {
  const pts = runs.slice(-20).filter((r) => r.duration_s != null);
  if (pts.length < 2) return '<span class="calm">-</span>';
  const max = Math.max(...pts.map((r) => r.duration_s), 1), w = 160, h = 24;
  const xy = pts.map((r, i) => `${((i / (pts.length - 1)) * w).toFixed(1)},${(h - 3 - (r.duration_s / max) * (h - 6)).toFixed(1)}`).join(" ");
  const bad = pts.map((r, i) => (r.result !== "success" ? `<circle cx="${((i / (pts.length - 1)) * w).toFixed(1)}" cy="${(h - 3 - (r.duration_s / max) * (h - 6)).toFixed(1)}" r="2" fill="#ff4d6a"/>` : "")).join("");
  return `<svg class="spark" width="${w}" height="${h}" viewBox="-2 0 ${w + 4} ${h}"><title>max ${dur(max)}</title><polyline fill="none" stroke="${failed ? "#ff4d6a" : "#3fd8ff"}" stroke-width="1.5" points="${xy}"/>${bad}</svg>`;
}

function detailButton(key,title) {
  return `<button type="button" class="row-toggle" data-detail="${esc(key)}" aria-expanded="${OPEN.has(key)}">${esc(title)}</button>`;
}

function refreshHistory(id,rows) {
  const table=$(id);
  const key=b=>b.dataset.detail || (b.dataset.log ? "log:"+b.dataset.log : b.dataset.run ? "run-job:"+b.dataset.run : b.getAttribute("href"));
  irRefreshView(table,key,$("main"),()=>{ table.innerHTML=rows; });
}

function renderRuns(d) {
  const rows = d.units.map((u) => {
    const jr = d.inventory.runs.find((r) => r.job === u.job) || { runs: [], source: "" };
    const last = jr.runs[jr.runs.length - 1];
    const ok = last && last.result === "success";
    const res = last ? (ok ? '<span class="tag t">success</span>' : `<span class="tag x">${esc(last.exit && last.exit !== "0" ? "exit " + last.exit : last.result)}</span>`) : '<span class="tag g">no runs</span>';
    const key = "job:" + u.job;
    return `<tr data-open="${esc(key)}" class="opens${OPEN.has(key) ? " on" : ""}"><td>${detailButton(key,u.job)}</td><td class="m">${esc(last ? when(last.started) : "-")}</td><td>${res}</td><td class="m">${esc(!last ? "-" : last.result === "running" ? "running" : dur(last.duration_s))}</td><td>${spark(jr.runs, last && !ok)}</td><td class="m">${esc(jr.source)}</td><td class="m">${esc(u.next ? when(u.next) : "-")}</td><td><button class="g" data-run="${esc(u.job)}">Run</button></td></tr>` + (OPEN.has(key) ? detailRow(8, jobDetail(d, u.job, jr)) : "");
  });
  refreshHistory("runs",`<tr><th>Job</th><th>Last run</th><th>Result</th><th>Duration</th><th>Last 20 runs</th><th>Source</th><th>Next</th><th>Action</th></tr>` + rows.join(""));
  const vr = d.inventory.vm_runs;
  $("vmruns").innerHTML = vr.length
    ? `<tr><th>VM, newest image run</th><th>Run</th><th>Outcome</th><th>Detail</th></tr>` + vr.map((r) => `<tr><td>${esc(r.vm)}</td><td class="m">${esc(when(r.run_epoch))}</td><td><span class="tag ${r.outcome === "success" ? "t" : r.outcome === "started" ? "a" : "x"}">${esc(r.outcome)}</span></td><td class="m">${esc(r.detail)}</td></tr>`).join("")
    : "";
}

function renderActions(d) {
  const tagOf = { ok: "t", failed: "x", running: "a", queued: "g" };
  refreshHistory("actions",d.actions.length
    ? `<tr><th>Requested</th><th>Action</th><th>By</th><th>State</th><th>Result</th><th>Log</th></tr>` +
      d.actions.map((a) => `<tr data-open="act:${esc(a.id)}" class="opens${OPEN.has("act:" + a.id) ? " on" : ""}"><td class="m">${esc(when(a.requested_at))}</td><td>${esc(a.summary)}</td><td class="m">${esc(a.requested_by)}</td><td><span class="tag ${tagOf[a.state] || "g"}">${esc(a.state)}</span></td><td class="m" style="white-space:normal">${esc(a.message)}${a.download && a.state === "ok" ? ` <a class="dl" href="/api/download/${esc(a.id)}">download</a>` : ""}</td><td><button class="g" data-log="${esc(a.id)}" aria-expanded="${OPEN.has("act:"+a.id)}" aria-label="Action log for ${esc(a.summary)}">${OPEN.has("act:" + a.id) ? "Close" : "Log"}</button></td></tr>` + (OPEN.has("act:" + a.id) ? detailRow(6, `<pre class="log" data-actlog="${esc(a.id)}">${esc(ACTLOG[a.id] ?? "loading...")}</pre>`) : "")).join("")
    : '<tr><td class="calm">No actions yet.</td></tr>');
  for (const a of d.actions) if (OPEN.has("act:" + a.id)) fetchActLog(a.id);
}

// The action's unit output, fetched into its open box; a running action's grows each refresh.
async function fetchActLog(id) {
  try {
    const t = await api(`/api/actions/${encodeURIComponent(id)}/log`);
    ACTLOG[id] = `airgap-act@${id}.service\n` + (t || "(no output yet)");
  } catch (e) {
    ACTLOG[id] = "log not read: " + e.message;
  }
  const pre = document.querySelector(`pre[data-actlog="${CSS.escape(id)}"]`);
  if (pre) {
    const atEnd = pre.scrollTop + pre.clientHeight >= pre.scrollHeight - 4;
    pre.textContent = ACTLOG[id];
    if (atEnd) pre.scrollTop = pre.scrollHeight;
  }
}

function detailRow(cols, html) {
  return `<tr class="detail"><td colspan="${cols}">${html}</td></tr>`;
}

function runRetention(r) {
  const deleted = r.deleted?.length ? "Retention deleted " + r.deleted.join(", ") + "." : "";
  return [r.gc, deleted].filter(Boolean).join(" ");
}

function runDetail(r) {
  const vms = (r.vms || []).map((v) => `<tr><td>${esc(v.vm)}</td><td><span class="tag ${v.ok ? "t" : v.ok === false ? "x" : "g"}">${v.ok ? "ok" : v.ok === false ? "failed" : "?"}</span></td><td class="m">${esc(v.step || (v.ok === false ? "not recorded" : "-"))}</td><td class="m" style="white-space:normal">${esc(v.error || (v.snapshot ? "snapshot " + v.snapshot : ""))}</td></tr>`).join("");
  const retention = runRetention(r);
  return (vms ? `<table class="sub"><tr><th>VM</th><th>Outcome</th><th>Failed at</th><th>Error or snapshot</th></tr>${vms}</table>` : '<div class="calm">No VM results in this run.</div>') +
    (retention ? `<div class="calm" style="margin-top:6px;white-space:normal">${esc(retention)}</div>` : "");
}

// A job's last run: its outcome, recent runs, per-VM results where the job records them, and the
// log lines of its newest invocation.
function jobDetail(d, job, jr) {
  const runs = jr.runs.slice(-5).reverse().map((r) => `<tr><td class="m">${esc(when(r.started))}</td><td><span class="tag ${r.result === "success" ? "t" : r.result === "running" ? "a" : "x"}">${esc(r.result)}</span></td><td class="m">${esc(r.exit || "-")}</td><td class="m">${esc(r.duration_s != null ? dur(r.duration_s) : "-")}</td></tr>`).join("");
  let html = runs ? `<table class="sub"><tr><th>Started</th><th>Result</th><th>Exit</th><th>Duration</th></tr>${runs}</table>` : '<div class="calm">No runs recorded.</div>';
  const E = d.engine || {};
  if (job === "airgap-engine-backup" && (E.runs || []).length) html += `<h4>Engine run ${esc(E.runs[0].run)}</h4>` + runDetail(E.runs[0]);
  if (job === "vm-image-backup" && d.inventory.vm_runs.length) html += `<h4>Each VM, newest image run</h4><table class="sub">${d.inventory.vm_runs.map((r) => `<tr><td>${esc(r.vm)}</td><td><span class="tag ${r.outcome === "success" ? "t" : r.outcome === "started" ? "a" : "x"}">${esc(r.outcome)}</span></td><td class="m" style="white-space:normal">${esc(r.detail)}</td></tr>`).join("")}</table>`;
  const lg = (d.inventory.run_logs || {})[job];
  html += lg && lg.lines.length ? `<h4>Log of the newest run (${esc(lg.active)})</h4><pre class="log">${esc(lg.lines.join("\n"))}</pre>` : '<div class="calm" style="margin-top:6px">No log lines from the newest run (the inventory pass reads them as root).</div>';
  return html;
}

function toggleOpen(key) {
  if (OPEN.has(key)) OPEN.delete(key);
  else OPEN.add(key);
  for (const f of [renderRuns, renderActions, renderEngine]) {
    try { f(D); } catch (e) { console.error(f.name, e); }
  }
}

// A click on a row (not on a control inside it) opens or closes its detail box.
document.addEventListener("click", (ev) => {
  const tr = ev.target.closest("tr[data-open]");
  if (!tr || ev.target.closest("button,a,input,select,label") || !D) return;
  toggleOpen(tr.dataset.open);
});

// A reply's age starts at its request: `sent` is when it was asked for, on the monotonic clock.
// Replies may arrive out of order; one asked for before the overview on screen is dropped.
let asked = 0;
let shown = 0;
async function load() {
  const seq = ++asked;
  const sent = performance.now();
  let r;
  try {
    r = await api("/api/overview");
  } catch (e) {
    toast("Overview failed: " + e.message, true);
    return staleCheck();
  }
  if (seq < shown) return staleCheck();
  shown = seq;
  D = r;
  D.sent = sent;
  staleCheck();
  for (const el of document.querySelectorAll("[data-tz]")) el.textContent = zoneNames(D.now)[el.dataset.tz];
  const parts = [renderHeader, renderKpis, renderActivityChart, renderBackupProgress, renderPosture, renderAlerts, renderAssets, renderTargets, renderTimeline, renderOptions, renderSchedule, renderRuns, renderActions, renderEngine, renderBackends, renderTransports, renderProxies, renderBootchecks, renderReadiness, renderVcenter, renderBrowser, renderWorkspace, cleanroom.update];
  for (const f of parts) {
    try { f(D); } catch (e) { console.error(f.name, e); }
  }
  const stamp = D.inventory.generated ? `Inventory ${at(D.inventory.generated)}` : "Waiting for first inventory";
  $("foot").textContent = `${stamp} · Updated ${at(D.now)} · Refreshes every 30 seconds`;
}

// The server judged every figure once and said until when that holds; past it without a newer
// overview the whole view is stale. The time since the request started counts against it, so a
// reply that took long to arrive is no fresher for it.
function staleCheck() {
  const s = D && D.valid_until != null && D.now + (performance.now() - D.sent) / 1000 > D.valid_until;
  if (D && document.body.dataset.view==="backblaze" && ArchiveView.expires!=null &&
      D.now+(performance.now()-D.sent)/1000>ArchiveView.expires) renderArchive(D);
  if (D && document.body.dataset.view==="inventory" && IV.overview===D && ivOverviewTime(D)>IV.expires) {
    IV.expires=Infinity;
    renderInventory(D);
  }
  const progressStale = D && performance.now() - D.sent > 90000;
  $("backup-progress-stale").hidden = !progressStale;
  $("backup-progress-data").hidden = !!progressStale;
  $("backup-progress-count").hidden = !!progressStale;
  $("stale").hidden = !s;
  if (s) $("stale").textContent = `Stale since ${when(D.valid_until)}: the figures below are from the overview served ${when(D.now)}, and no newer one has arrived.`;
}

function tick() {
  staleCheck();
  const d = new Date();
  $("clk").textContent = fmtHM.format(d);
  $("clkd").textContent = fmtDay.format(d);
}

// ---------- actions ----------

function pickedVm() {
  try { return JSON.parse($("vm-pick").value); } catch { return null; }
}

function restoreFolder() {
  return D.inventory.disk.restore || "/var/backups/vmimages/restore";
}

function vmActions(vm, point) {
  return {
    verify: () => act({ kind: "verify-vm", vm, point }, "Verify recovery point", `Check every file the .ovf of ${vm} ${point} names is in B2 with a size, and that each disk decrypts to a VMDK header.`),
    stage: () => act({ kind: "stage-vm", vm, point }, "Stage recovery point", `Pull and decrypt ${vm} ${point} to the backup storage under ${restoreFolder()}.`),
    deploy: () => act({ kind: "deploy-vm", vm, point }, "Deploy VM image to ESXi", `Import ${vm} ${point} as a new, powered-off VM beside the original. The original is not touched.`, `${vm}-restored-${point}`),
  };
}

document.addEventListener("click", (ev) => {
  const t = ev.target.closest("button,[data-pt]");
  if (!t) return;
  if (t.dataset.detail) return toggleOpen(t.dataset.detail);
  if (t.dataset.eng) return engineClick(t);
  if (t.dataset.run) act({ kind: "run", job: t.dataset.run }, "Run job now", `Start ${t.dataset.run}.service now.`);
  else if (t.dataset.log) toggleOpen("act:" + t.dataset.log);
  else if (t.dataset.discard) act({ kind: "discard", stage: t.dataset.discard }, "Discard staged copy", `Delete ${restoreFolder()}/${t.dataset.discard}.`);
  else if (t.dataset.pt) {
    const p = JSON.parse(t.dataset.pt);
    if (p.vm) {
      $("vm-pick").value = JSON.stringify({ vm: p.vm, point: p.point });
      $("vm-pick").scrollIntoView({ behavior: "smooth", block: "center" });
    } else if (p.archive) {
      $("vc-pick").value = p.archive;
      $("vc-pick").scrollIntoView({ behavior: "smooth", block: "center" });
    } else if (p.rev) {
      $("ha-rev").value = p.rev;
      loadHaFiles();
      $("ha-rev").scrollIntoView({ behavior: "smooth", block: "center" });
    } else if (p.ca) {
      $("ca-pick").value = p.ca;
      $("ca-pick").scrollIntoView({ behavior: "smooth", block: "center" });
    } else if (p.snapshot) {
      const row = document.querySelector(`tr[data-snap="${CSS.escape(p.snapshot)}"]`);
      if (row) {
        row.scrollIntoView({ behavior: "smooth", block: "center" });
        row.style.outline = "1px solid var(--cyan)";
        setTimeout(() => (row.style.outline = ""), 2500);
      }
    }
  }
});

$("vm-verify").onclick = () => { const p = pickedVm(); if (p) vmActions(p.vm, p.point).verify(); };
$("vm-stage").onclick = () => { const p = pickedVm(); if (p) vmActions(p.vm, p.point).stage(); };
$("vm-deploy").onclick = () => { const p = pickedVm(); if (p) vmActions(p.vm, p.point).deploy(); };
$("vc-verify").onclick = () => act({ kind: "verify-vcenter", archive: $("vc-pick").value }, "Verify vCenter archive", `Check ${$("vc-pick").value} is in B2 and decrypts.`);
$("vc-stage").onclick = () => act({ kind: "stage-vcenter", archive: $("vc-pick").value }, "Stage vCenter archive", `Pull ${$("vc-pick").value} and decrypt it to the backup disk with the restore steps.`);
$("repo-bundle").onclick = () => act({ kind: "bundle", mirror: $("repo-pick").value }, "Repository bundle", `Make a git bundle of ${$("repo-pick").value}; a download link appears in the action log.`);
$("repo-verify").onclick = () => act({ kind: "verify-mirror", mirror: $("repo-pick").value }, "Check mirror", `Run git fsck on ${$("repo-pick").value}.`);
$("repo-push").onclick = () => pushForge($("repo-pick").value);
// Push to forge: a new private repository <name>-restored-<date> under the forge owner, its
// branches and tags from the mirror. The exact target name is typed to confirm.
function pushForge(mirror) {
  const name = (mirror || "").replace(/\.git$/, "").split("/").pop();
  if (!name) return;
  const date = new Date().toISOString().slice(0, 10).replaceAll("-", "");
  const target = `${name}-restored-${date}`;
  return act({ kind: "push-forge", mirror }, "Push to forge", `Create the private forge repository ${target} and push the branches and tags of the mirror ${mirror} to it. Nothing existing on the forge is changed.`, target);
}
$("ha-rev").onchange = loadHaFiles;
$("ha-diff").onclick = () => act({ kind: "ha-diff", rev: $("ha-rev").value, path: $("ha-file").value }, "Diff with live", `Compare ${$("ha-file").value} at ${$("ha-rev").value.slice(0, 8)} with the live file on Home Assistant.`);
$("ha-roll").onclick = () => act({ kind: "ha-rollback", rev: $("ha-rev").value, path: $("ha-file").value }, "Roll back a Home Assistant file", `Replace /homeassistant/${$("ha-file").value} with version ${$("ha-rev").value.slice(0, 8)}. The live file is copied to /homeassistant/.airgap-rollback/ first, then ha core check runs.`, $("ha-file").value);
$("ca-dl").onclick = () => act({ kind: "ca-download", file: $("ca-pick").value }, "Root CA backup", `Prepare ${$("ca-pick").value} for download.`);
$("job-run").onclick = () => act({ kind: "run", job: $("job-pick").value }, "Run job now", `Start ${$("job-pick").value}.service now.`);
$("refresh").onclick = async () => {
  try {
    await api("/api/refresh", { method: "POST", headers: { "x-airgap-request": "1" } });
    toast("Inventory started; the page updates when it finishes.");
  } catch (e) {
    toast(e.message, true);
  }
};

// ---------- engine ----------

const mb = (x) => (x == null ? "-" : x >= 100 ? x.toFixed(0) : x.toFixed(1));
const gbps = (x) => (x == null ? "-" : x >= 1 ? x.toFixed(2) : x.toFixed(3));
const sz = (b) => (b < 1e3 ? b + " B" : gb(b));
const enginePoints = (d) => ((d.engine && d.engine.points) || []).filter((p) => p.in_store);
// Backups of servers and other connected systems, which are in the same store.
const systemPoints = (d) => d.engine?.systems || [];
const newestPointFirst = (a, b) => (b.time ?? -Infinity) - (a.time ?? -Infinity) || (b.run ?? "").localeCompare(a.run ?? "");

function currentEnginePoint(snapshot) {
  const matches = D ? enginePoints(D).filter(p=>p.snapshot===snapshot) : [];
  return matches.length === 1 ? matches[0] : null;
}

function engineRollupProof(point) {
  return point?.in_store && !point.media && !point.workstation ? point.rollup : null;
}

function engineRollupOptions(point, now) {
  const proof = engineRollupProof(point);
  if (!["eligible","active","expired"].includes(proof?.status) || !point.snapshot?.startsWith(point.run+"_")) return [];
  const capture = backupCaptureTime(point.run);
  return capture > now ? [] : retentionOptions(capture,now);
}

function engineRollupActionLabel(point, now) {
  if (!engineRollupProof(point)) return "";
  return engineRollupOptions(point,now).length ? "Roll up" : "Roll-up status";
}

function engineRollupFacts(point, now) {
  const proof = engineRollupProof(point);
  if (!proof) return [];
  const stamp = value=>Number.isFinite(value) && value>0 ? retentionDate(value) : "";
  const expires = stamp(proof.until ?? proof.requested_until);
  const term = Number.isFinite(proof.days) ? ` · ${proof.days} days from capture` : "";
  const local = {
    eligible:"No local hold reported",
    active:expires ? `Locked through ${expires}${term}` : "Unknown expiration",
    expired:expires ? `Expired ${expires}${term}` : "Expired"
  }[proof.status] || "Unknown";
  const offsite = stamp(proof.offsite_until);
  const pending = proof.status==="active" && (!offsite || proof.offsite_until<proof.until);
  const remote = offsite ? `${proof.offsite_until>now?"Locked through":"Expired"} ${offsite}` : "Unverified";
  const cbt = point.transport?.startsWith("vadp: cbt");
  const inheritance = proof.inherited_bytes ?? (cbt ? proof.original_cbt_reused_bytes : null);
  const verified = stamp(proof.verified_at);
  return [
    ["Local roll-up",local],
    ["Offsite Object Lock",remote+(pending ? ". Recheck after the next production mirror." : "")],
    ["Original CBT reuse",inheritance==null ? (cbt ? "Unreported" : null) : gb(inheritance)],
    ["Shared with older VM points",proof.logical_bytes_shared_with_older_vm_points==null ?
      (proof.verified_at ? "Unreported" : null) : gb(proof.logical_bytes_shared_with_older_vm_points)],
    ["Local verification",verified ? `${verified} · ${proof.verification_scope || "Scope unreported"}` : null]
  ];
}

function engineRollupDialog(snapshot) {
  const point = currentEnginePoint(snapshot);
  const facts = engineRollupFacts(point,D?.now);
  if (!facts.length) return toast("This VMware recovery point is no longer available for roll-up.",true);
  const options = engineRollupOptions(point,D.now);
  const title = "Roll up recovery point for "+point.vm;
  const explanation = "Airgap holds the full map in the local repository. The next successful production Object Lock mirror extends retention for the required packs, config, and manifest.";
  const warning = "Longer existing locks stay in effect. Offsite lock extensions are irreversible until expiry and may increase storage costs.";
  const captured = backupCaptureTime(point.run);
  const details = `<div class="rollup-facts">${ivFacts([
    ["Snapshot",snapshot],["Original capture",captured===null ? null : retentionDate(captured)],...facts
  ])}</div>`;
  if (!options.length) return irDialog("Roll-up status for "+point.vm,details);
  irDialog(title,details+
    irField("vm-rollup-days","Retention from original capture",options.map(({days,until})=>[days,`${days} days · ${retentionDate(until)}`]))+
    `<p>${explanation} ${warning}</p>`,
    "Review roll-up",()=>{
      const days = Number($("vm-rollup-days").value);
      const selected = engineRollupOptions(currentEnginePoint(snapshot),D?.now).find(option=>option.days===days);
      if (!selected) throw new Error("The recovery point or retention options changed. Review the point again.");
      return ()=>act({kind:"engine-rollup",snapshot,days},title,
        `Keep ${snapshot} for ${days} days from capture, through ${retentionDate(selected.until)}. ${explanation} ${warning}`,
        snapshot,{ok:"Queue roll-up"});
    });
  $("vm-rollup-days").focus();
}

const LEGACY_UNQUIESCED = ["Not quiesced", "a", "Guest writes were not quiesced. This point does not record the VM power or VMware Tools state."];
const POINT_CONSISTENCY = new Map([
  ["powered-off", ["Powered off", "t", "The VM was powered off when this snapshot was taken."]],
  ["quiesced", ["Quiesced", "t", "The guest flushed and paused disk writes for this snapshot."]],
  ["running-no-tools", ["Crash-consistent", "a", "The VM was running without VMware Tools. Guest writes were not quiesced."]],
  ["tools-stopped", ["Tools stopped", "a", "VMware Tools were not running when this snapshot was taken. Guest writes were not quiesced."]],
  ["quiesce-failed", ["Quiesce failed", "a", "The guest could not quiesce writes before this snapshot."]],
  ["suspended", ["Suspended", "g", "The VM was suspended when this snapshot was taken."]],
  ["running-unquiesced", ["Not quiesced", "a", "The VM was running. Guest writes were not quiesced."]],
  ["not-quiesced", ["Not quiesced", "a", "The available evidence does not confirm guest quiescing or a more specific capture state."]],
  ["crash", LEGACY_UNQUIESCED],
  ["crash-consistent", LEGACY_UNQUIESCED],
]);

function pointConsistency(point) {
  const [label, color, fallback] = POINT_CONSISTENCY.get(point.consistency)
    || ["Not recorded", "g", "Snapshot consistency was not recorded for this point."];
  const note = point.consistency_note?.trim() || fallback;
  return { label, color, note };
}

function consistencyBadge({ label, color, note }, interactive = false) {
  const cls = `tag ${color} point-consistency`;
  if (!interactive) return `<span class="${cls}" title="${esc(note)}">${label}</span>`;
  return `<button type="button" class="${cls}" title="${esc(note)}" aria-haspopup="dialog" data-consistency-note="${esc(note)}">${label}</button>`;
}

document.addEventListener("click", (ev) => {
  const badge = ev.target.closest("button[data-consistency-note]");
  if (!badge) return;
  $("consistency-title").textContent = badge.textContent;
  $("consistency-note").textContent = badge.dataset.consistencyNote;
  $("consistency-details").showModal();
});
const iso = (s) => (s ? when(s) : "-");

function lineSpark(vals, color, title) {
  const v = vals.filter((x) => x != null);
  if (v.length < 2) return '<span class="calm">' + (v.length ? "one measurement" : "-") + "</span>";
  const w = 120, h = 24, max = Math.max(...v), min = Math.min(...v), span = max - min || 1;
  const xy = v.map((y, i) => `${((i / (v.length - 1)) * w).toFixed(1)},${(h - 3 - ((y - min) / span) * (h - 6)).toFixed(1)}`).join(" ");
  return `<svg class="spark" width="${w}" height="${h}" viewBox="-2 0 ${w + 4} ${h}"><title>${esc(title)}</title><polyline fill="none" stroke="${color}" stroke-width="1.5" points="${xy}"/></svg>`;
}

function readBar(read, disk) {
  if (read == null || !disk) return '<span class="calm">-</span>';
  const pct = Math.max(0.5, Math.min(100, (100 * read) / disk));
  return `<div class="rb" title="${esc(gb(read))} read of a ${esc(gb(disk))} disk (${((100 * read) / disk).toFixed(2)}%)"><div class="meter"><b style="width:${pct}%"></b></div><span>${esc(gb(read))} / ${esc(gb(disk))}</span></div>`;
}

function enginePointRows(p, name = "", now=D?.now) {
  if (p.workstation) {
    const summary=p.rollup ? workstationRollupFacts(p,now)
      .filter(([label])=>label!=="Inherited from earlier points" && label!=="Roll-up")
      .map(([label,value])=>label==="Referenced packs" ? value+" referenced" : label+" "+value).join(" · ") : "";
    return `<tr class="ptmain" data-snap="${esc(p.snapshot)}"><td>${name}</td><td></td><td class="m">${p.time==null?"Unknown":esc(retentionDate(p.time))} <span class="calm workstation-run">${esc(p.snapshot)}</span></td><td colspan="6"><span class="tag t">Offsite committed</span>${
      summary ? ` <span class="tag t">Verified roll-up</span><small class="workstation-lock-summary">${esc(summary)}</small>` : ""
    }</td></tr>`;
  }
  if (p.system) {
    const open=`<button class="g" data-pt="${esc(JSON.stringify({system:p.snapshot}))}">${p.files?"Restore":"Open in Inventory"}</button>`;
    return `<tr class="ptmain" data-snap="${esc(p.snapshot)}"><td>${name}</td><td></td><td class="m" title="${esc(p.snapshot)}">${esc(iso(p.time))}</td><td colspan="6">${esc([p.kind,p.address,gb(p.bytes)].filter(Boolean).join(" · "))} ${open}</td></tr>`;
  }
  if (p.media) {
    const mount=p.mounted?"unmount":"mount";
    const actions=[["verify","Verify"],[mount,p.mounted?"Unmount":"Mount read-only"],["restore","Stage file"]]
      .map(([op,label])=>`<button data-media="${op}" data-snapshot="${esc(p.snapshot)}">${label}</button>`).join("");
    const menu=rowActionMenu(`Actions for ${p.vm} recovery point ${p.snapshot}`,actions);
    return `<tr class="ptmain" data-snap="${esc(p.snapshot)}" data-menu-row="${esc(p.snapshot)}"><td><div class="row-menu-cell">${menu}${name}</div></td><td></td><td>${esc(iso(p.time))}</td><td colspan="6">${esc(p.transport || "Disk or file snapshot")} · ${esc(gb(p.stored_bytes))} stored</td></tr>`;
  }
  const boot=`<button class="g" data-eng="boot" data-vm="${esc(p.vm)}" data-snap="${esc(p.snapshot)}">Boot check</button>`;
  const rollup = engineRollupActionLabel(p,now);
  const actions=`<button class="g" data-eng="verify" data-snap="${esc(p.snapshot)}">Verify</button>
    <button class="g" data-eng="browse" data-snap="${esc(p.snapshot)}">Browse files</button>${boot}
    ${rollup ? `<button class="g" data-eng="rollup" data-snap="${esc(p.snapshot)}">${esc(rollup)}</button>` : ""}
    <button class="d" data-pt="${esc(JSON.stringify({ snapshot: p.snapshot }))}" title="Open this snapshot on the Restore page">Restore</button>`;
  const menu=rowActionMenu(`Actions for ${p.vm} recovery point ${p.snapshot}`,actions);
  const tagOk = (v) => (v === "pass" ? "t" : v === "fail" ? "x" : "g");
  return `<tr class="ptmain" data-snap="${esc(p.snapshot)}" data-menu-row="${esc(p.snapshot)}"><td><div class="row-menu-cell">${menu}${name}</div></td><td>${consistencyBadge(pointConsistency(p), true)}</td><td class="m" title="${esc(p.snapshot)}">${esc(iso(p.time))}${p.mounted ? ' <span class="tag a">mounted</span>' : ""}</td><td>${readBar(p.read_bytes, p.logical_bytes)}</td><td class="m">${p.new_bytes != null ? esc(gb(p.new_bytes)) : "-"} &rarr; ${p.stored_bytes != null ? esc(gb(p.stored_bytes)) : "-"}</td><td class="m">${esc(ratio(p.dedup_ratio))}</td><td class="m">${esc(ratio(p.compression_ratio))}</td><td class="m" title="${esc((p.transport || "transport not recorded") + "; hash backend " + (p.hash_backend || "?"))}">${p.ingest_mb_per_s != null ? mb(p.ingest_mb_per_s) + " MB/s" : "-"}${p.hash_backend ? " " + esc(p.hash_backend) : ""}</td><td>${p.bootcheck ? `<span class="tag ${tagOk(p.bootcheck)}">${esc(p.bootcheck)}</span>` : '<span class="calm">-</span>'}</td></tr>`;
}

function enginePointFocusKey(control) {
  if (control.matches("[data-menu-trigger]")) return JSON.stringify(["menu",control.closest("[data-menu-row]").dataset.menuRow]);
  if (control.dataset.pointSystem != null) return JSON.stringify(["history",control.dataset.pointSystem]);
  return null;
}

function renderEnginePoints(d) {
  const table = $("eng-points");
  table.tabIndex = -1;
  dismissRowActionMenu(table);
  irRefreshView(table, enginePointFocusKey, table, () => paintEnginePoints(table,d));
}

function paintEnginePoints(table,d) {
  const groups = new Map();
  const workstation = workstationRecoveryPoints(d).map(p =>
    ({...p,vm:p.host,snapshot:p.run,workstation:true}));
  const systems = systemPoints(d).map(p=>({...p,vm:p.name,system:true}));
  const points = [...enginePoints(d), ...workstation, ...systems].sort(newestPointFirst);
  for (const point of points) {
    const key = `${point.workstation ? "workstation" : point.system ? "system" : "vm"}:${point.slot || point.vm}`;
    if (!groups.has(key)) groups.set(key, []);
    groups.get(key).push(point);
  }
  table.innerHTML = groups.size
    ? `<thead><tr><th>VM / System</th><th>Consistency</th><th>Snapshot</th><th>Read / disk</th><th>New, stored</th><th title="disk size against what the run added to the store">Dedup and compression</th><th title="new chunk bytes against their stored size">Compression</th><th>Ingest</th><th>Boot check</th></tr></thead>` +
      [...groups].map(([key, [latest, ...history]], index) => {
        const {vm} = latest;
        const id = `engine-point-history-${index}`;
        const expanded = OPEN.has("engine-points:" + key);
        const name = history.length
          ? `<button type="button" class="point-disclosure" data-point-system="${esc(key)}" aria-expanded="${expanded}" aria-controls="${id}" aria-label="Recovery point history for ${esc(vm)}">${esc(vm)}</button>`
          : esc(vm);
        const label = `<span class="point-name${history.length ? "" : " single"}">${name}<span class="tag e">${latest.workstation ? "workstation" : latest.system ? "system" : "engine"}</span></span>`;
        const rows = history.length
          ? `<tbody id="${id}" class="point-history"${expanded ? "" : " hidden"}>${history.map(p => enginePointRows(p,"",d.now)).join("")}</tbody>`
          : "";
        return `<tbody>${enginePointRows(latest,label,d.now)}</tbody>${rows}`;
      }).join("")
    : `<tbody><tr><td class="calm">${d.engine?.present ? "No engine snapshot in the store yet." : "The engine has written no state on this VM."}</td></tr></tbody>`;
}

$("eng-points").addEventListener("click", (ev) => {
  const button = ev.target.closest("button[data-point-system]");
  if (!button) return;
  const key = "engine-points:" + button.dataset.pointSystem;
  const history = $(button.getAttribute("aria-controls"));
  const expanded = history.hidden;
  if (expanded) OPEN.add(key);
  else {
    OPEN.delete(key);
    dismissRowActionMenu(history);
    if (history.contains(document.activeElement)) button.focus({preventScroll: true});
  }
  history.hidden = !expanded;
  button.setAttribute("aria-expanded", expanded);
});

function renderEngine(d) {
  const E = d.engine || {};
  const st = E.store;
  $("eng-store").textContent = st ? `store ${gb(st.bytes || 0)} in ${st.packs ?? "?"} packs, ${st.chunks ?? "?"} chunks; ${st.compression} ${st.cipher}; keeps ${st.policy}${E.offsite ? "; " + E.offsite : ""}` : E.present ? "store state not written yet" : "engine not installed";
  keepSelect("eng-vm", (E.vms || []).map((v) => option(v, v)).join(""));
  $("eng-backup").disabled = !(E.vms || []).length;
  const tm = (E.timers || []).map((x) => `${x.unit.replace("airgap-engine-", "").replace(".timer", "")}: ${x.installed ? x.enabled + (x.next ? ", next " + when(x.next) : "") : "timer not installed"}`);
  $("eng-timers").textContent = tm.join("; ");
  renderEnginePoints(d);
  renderInstantRecovery(d);
  const runs = (E.runs || []).slice(0, 10);
  const historyRows = runs.length
    ? `<tr><th>Run</th><th>Started</th><th>Time</th><th>Result</th><th>VMs</th><th>Stored</th><th>Dedup and compression</th><th>Store after</th><th>Retention</th></tr>` +
      runs.map((r) => `<tr data-open="run:${esc(r.run)}" class="opens${OPEN.has("run:" + r.run) ? " on" : ""}"><td class="m">${detailButton("run:"+r.run,r.run)}</td><td class="m">${esc(iso(r.started))}</td><td class="m">${esc(dur(r.seconds != null ? Math.round(r.seconds) : null))}</td><td><span class="tag ${r.ok ? "t" : r.ok === false ? "x" : "g"}">${r.ok ? "ok" : r.ok === false ? "failed" : "?"}</span></td><td class="m" style="white-space:normal">${r.vms.map((v) => `<span title="${esc(v.error || v.snapshot || "")}" style="color:${v.ok === false ? "var(--red)" : "inherit"}">${esc(v.vm)}</span>`).join(", ")}</td><td class="m">${r.stored_bytes != null ? esc(gb(r.stored_bytes)) : "-"}</td><td class="m">${esc(ratio(r.dedup_ratio))}</td><td class="m">${r.repo_bytes != null ? esc(gb(r.repo_bytes)) : "-"}</td><td class="m" style="white-space:normal">${esc(runRetention(r))}</td></tr>` + (OPEN.has("run:" + r.run) ? detailRow(9, runDetail(r)) : "")).join("")
    : '<tr><td class="calm">No engine runs recorded.</td></tr>';
  // A VM a failed run left owed that is no longer configured: the debt ends, and says so here.
  const notOwed = (E.health && E.health.not_owed) || [];
  const latest = E.health?.gc?.summary;
  const caption = latest ? `<caption class="calm" style="text-align:left;white-space:normal">Latest cleanup. ${esc(latest)}</caption>` : "";
  refreshHistory("eng-runs",caption + historyRows + notOwed.map((n) => `<tr><td colspan="9" class="calm">${esc(n.vm)} is no longer configured, so it is no longer owed the backup that run ${esc(n.run)} did not make.</td></tr>`).join(""));
}

function renderBackends(d) {
  const B = (d.engine && d.engine.backends) || { rows: [] };
  $("hb-r").textContent = `selected ${B.selected || "-"}; ingest ${B.ingest_mb_per_s != null ? mb(B.ingest_mb_per_s) + " MB/s" : "-"}; CPU only for ${(B.local_only_vms || []).join(", ") || "-"}`;
  const dot = (b) => (b.alerts.length ? "bad" : b.status === "free" ? "ok" : b.status === "busy" ? "warn" : "off");
  const self = (b) => (b.self_test_ok === true ? '<span class="tag t">pass</span>' : b.self_test_ok === false ? '<span class="tag x">fail</span>' : b.self_test_time ? '<span class="tag g">skipped</span>' : '<span class="calm">none</span>');
  $("hb").innerHTML = B.rows.length
    ? `<tr><th>Backend</th><th>Availability</th><th>Hash</th><th>Network</th><th>End to end</th><th>Trend</th><th>Last run</th><th>Sample checks</th><th>Self-test</th></tr>` +
      B.rows.map((b) => `<tr><td>${esc(b.id)} <span class="tag ${b.kind === "cpu" ? "t" : "v"}">${esc(b.kind)}</span><div class="calm" style="font-size:11px">${esc(b.host)}${b.gpu ? ", " + esc(b.gpu) : ""}</div></td><td title="${esc(b.alerts.join(" / "))}"><span class="dot d-${dot(b)}"></span> ${esc(b.status)}<div class="calm" style="font-size:11px">${esc(b.reason)}</div></td><td class="m">${gbps(b.hash_gb_per_s)} GB/s</td><td class="m">${b.network_mb_per_s != null ? mb(b.network_mb_per_s) + " MB/s" : b.kind === "cpu" ? "local" : "-"}</td><td class="m" title="measured ${esc(iso(b.measured))}">${gbps(b.end_to_end_gb_per_s)} GB/s</td><td>${lineSpark(b.trend.map((x) => x.end_to_end_gb_per_s), "#3fd8ff", `end to end GB/s, ${b.trend.length} benchmarks`)}</td><td class="m">${b.last_run ? (b.last_run_used ? "used, " : "not used, ") + (b.last_run_chunks ?? 0) + " chunks" : "-"}</td><td class="m">${b.sample_checked != null ? `${b.sample_checked} checked, <span style="color:${b.sample_mismatched ? "var(--red)" : "inherit"}">${b.sample_mismatched || 0} mismatched</span>` : "-"}</td><td class="m" title="${esc(b.self_test_detail)}">${self(b)} ${esc(b.self_test_time ? when(b.self_test_time) : "")}</td></tr>`).join("")
    : '<tr><td class="calm">workers.json not written yet.</td></tr>';
  const remote = (d.engine && d.engine.workers) || [];
  keepSelect("hb-pick", remote.length ? [option("all", "all remote workers")].concat(remote.map((w) => option(w, w))).join("") : option("", "no remote worker deployed"));
  $("hb-test").disabled = !remote.length;
  $("hb-note").textContent = B.remote_deployed ? "Busy workers are skipped, never an alert; a failed self-test or an unreachable free host is." : "Remote GPU workers: " + (B.remote_note || "not deployed");
}

function renderTransports(d) {
  const T = (d.engine && d.engine.transports) || { rows: [] };
  $("tr-r").textContent = T.default ? "default " + T.default : "";
  const max = Math.max(1, ...T.rows.map((r) => r.mb_per_s || 0));
  $("tr").innerHTML = T.rows.length
    ? T.rows.map((r) => `<div class="tgt" style="grid-template-columns:1fr auto"><div><b>${esc(r.name)} ${r.is_default ? '<span class="tag t">default</span>' : ""} <span class="tag ${r.status === "works" ? "t" : "g"}">${esc(r.status)}</span></b><span>${esc(r.detail)}</span>${r.mb_per_s != null ? `<div class="meter"><b style="width:${(100 * r.mb_per_s) / max}%"></b></div>` : ""}</div><div class="u">${r.mb_per_s != null ? mb(r.mb_per_s) : "-"}<small>${r.mb_per_s != null ? "MB/s" : ""}${r.last_vm ? ", " + esc(r.last_vm) + " " + esc(when(r.last_time)) : ""}</small></div></div>`).join("")
    : '<div class="calm">transports.json not written yet.</div>';
}

function renderProxies(d) {
  const P = (d.engine && d.engine.proxies) || { rows: [] };
  $("px").innerHTML = !P.deployed
    ? `<div class="calm">${esc(P.note || "not deployed")}</div>`
    : `<div class="tw"><table><tr><th>Host</th><th>State</th><th>Version</th><th>Last run</th><th>Read</th><th>Errors</th></tr>` +
      P.rows.map((p) => `<tr><td class="m" title="${esc(p.vm)}">${esc(p.host)}</td><td><span class="tag ${p.errors.length || /broken|fail|error/.test(p.state) ? "x" : "t"}">${esc(p.state)}</span></td><td class="m">${esc(p.version || "-")}</td><td class="m">${esc(p.last_run || "-")}${p.last_run_time ? " " + esc(when(p.last_run_time)) : ""}</td><td class="m">${p.read_mb_per_s != null ? mb(p.read_mb_per_s) + " MB/s" : "-"}</td><td class="m" style="white-space:normal;color:${p.errors.length ? "var(--red)" : "inherit"}">${esc(p.errors.join(" / ") || "none")}</td></tr>`).join("") +
      "</table></div>";
}

function renderBootchecks(d) {
  const C = (d.engine && d.engine.bootchecks) || { rows: [] };
  $("bc-r").textContent = C.port_group ? `network ${C.port_group} (no uplink); heartbeat limit ${C.heartbeat_limit_s ?? "?"} s` : "";
  $("bc").innerHTML = C.rows.length
    ? `<tr><th>VM</th><th>Snapshot</th><th>Result</th><th>Heartbeat</th><th>Restore</th><th>Host, datastore</th><th>Network</th><th>Checked</th></tr>` +
      C.rows.map((c) => `<tr><td>${esc(c.vm)}</td><td class="m">${esc(c.run || "-")}</td><td title="${esc(c.reason || "")}"><span class="tag ${c.result === "pass" ? "t" : c.result === "fail" ? "x" : "g"}">${esc(c.result)}</span>${c.reason ? `<div class="calm" style="font-size:11px;white-space:normal">${esc(c.reason)}</div>` : ""}</td><td class="m">${c.heartbeat_seconds != null ? c.heartbeat_seconds + " s" : "-"}</td><td class="m">${c.restore_seconds != null ? dur(Math.round(c.restore_seconds)) : "-"}${c.restored_bytes ? ", " + esc(gb(c.restored_bytes)) : ""}</td><td class="m" style="white-space:normal">${esc((c.host || "-").split("/").pop())}, ${esc(c.datastore || "-")}</td><td class="m">${esc(C.port_group || "-")}</td><td class="m">${esc(iso(c.started))}</td></tr>`).join("")
    : '<tr><td class="calm">No boot check has run.</td></tr>';
  const vms = [...new Set(enginePoints(d).filter(p=>!p.media).map((p) => p.vm))];
  keepSelect("bc-pick", vms.length ? vms.map((v) => option(v, v + ", newest snapshot")).join("") : option("", "no engine snapshot"));
  $("bc-run").disabled = !vms.length;
}

function renderReadiness(d) {
  const R = (d.engine && d.engine.readiness) || { rows: [] };
  $("rd-r").textContent = (R.target || "") + (R.updated ? ", read " + when(R.updated) : "");
  $("rd").innerHTML = R.rows.length
    ? R.rows.map((r) => `<div class="tgt" style="grid-template-columns:1fr auto;align-items:start;margin-bottom:8px"><div><b>${esc(r.vm)}</b><span>${esc([r.os, r.firmware, r.kernel, r.snapshot].filter(Boolean).join(", ") || (r.inspected ? "" : "no report"))}</span>${r.missing.map((m) => `<div class="miss"><b>Missing:</b> ${esc(m.item)}</div>${m.fix ? `<div class="fix">${esc(m.fix)}</div>` : ""}`).join("")}${r.notes.length ? `<div class="calm" style="font-size:11px;margin-top:4px">${esc(r.notes.join("; "))}</div>` : ""}${liveLine(r)}${r.inspected && (r.state === "not ready" || r.state === "ready by conversion") && OPEN.has("rdy:" + r.vm) ? readyBox(d, r) : ""}</div><div>${readyBadge(d, r)}</div></div>`).join("") +
      '<div class="calm" style="font-size:11px">Make ready fixes a VM live in its guest, under a vCenter snapshot it reverts to if a step fails, or marks it for conversion by virt-v2v-in-place when it is restored for KVM.</div>'
    : '<div class="calm">readiness.json not written yet.</div>';
}

// The newest live fix of a VM, in one line under its findings.
function liveLine(r) {
  const l = r.live;
  if (!l) return "";
  const at = l.at ? when(l.at) : "";
  if (l.status === "fixed") return `<div class="fix">Fixed live ${esc(at)}: ${esc(l.steps.join("; "))}${l.left.length ? `. Left for a person or the conversion: ${esc(l.left.join("; "))}` : ""}${l.note ? `. ${esc(l.note)}` : ""}</div>`;
  if (l.status === "failed") return `<div class="miss"><b>Live fix failed</b> ${esc(at)}${l.step ? " at " + esc(l.step) : ""}: ${esc(l.error || "")}. ${l.pending ? "Reconcile is still undoing it and tries again each pass; the fix snapshot stays until then." : l.snapshot_kept ? "The fix snapshot is kept for a person to revert or remove." : l.reverted ? "The VM was reverted to the fix snapshot." : ""}</div>`;
  return "";
}

// The two routes, in a box under the card while Make ready is open.
function readyBox(d, r) {
  const busy = d.actions.some((a) => /^engine-ready-/.test(a.kind) && (a.state === "running" || a.state === "queued") && (a.summary || "").includes(r.vm));
  const live = !r.live_fix_login
    ? `<div class="calm" style="font-size:11px">${!r.login_keys.length ? `No guest login is configured for ${esc(r.vm)}` : `${esc(r.vm)}'s guest login needs ${esc(r.login_keys.join(" and "))} in creds.env, from the vault delivery, and the last inspection found none`}, so only conversion at restore is offered.</div>`
    : `<button class="g" data-fix="${esc(r.vm)}"${busy ? " disabled" : ""}>Fix live</button>`;
  const conv = r.mark === "convert"
    ? `<button class="g" data-mark="${esc(r.vm)}" data-v="none"${busy ? " disabled" : ""}>Clear the mark</button>`
    : `<button class="g" data-mark="${esc(r.vm)}" data-v="convert"${busy ? " disabled" : ""}>Mark for conversion</button>`;
  const again = `<button class="g" data-inspect="${esc(r.vm)}" title="Read the newest snapshot again (read-only): a report from before Make ready existed must be read again before a live fix.">Inspect again</button>`;
  return `<div class="mkready" data-ready-box="${esc(r.vm)}"><div><b>a. Fix it live.</b> The engine first checks that its guest login can act as root (passwordless sudo, or sudo with the login's password), then snapshots ${esc(r.vm)} with its memory, applies each fix above in the running guest through VMware Tools, reverts to the snapshot if any step fails, and removes the snapshot once the guest answers. The card turns ready after the next backup is inspected.${r.confirm ? ` Asks you to type ${esc(r.confirm)}.` : ""}</div>${live} ${again}<div style="margin-top:8px"><b>b. Convert at restore.</b> Marks ${esc(r.vm)}; nothing changes in the VM now. <code>airgap-engine restore-kvm</code> then writes its disks as raw images with a libvirt XML and runs virt-v2v-in-place on them before any boot. The images take their final name only after a clean conversion; a failed one is kept under a .failed name with an alert, and the backup is never touched. Importing into Proxmox (qm importdisk) is a manual step.</div>${conv}</div>`;
}

// A VM with no report gets an Inspect button: a read-only look at its newest snapshot, no dialog.
// One that is not ready gets Make ready, which opens the two routes under its card.
const INSPECTING = new Set();
const READY_TAG = { "ready": "t", "ready by conversion": "t", "fixed, waiting for the next backup": "a", "fixing": "a", "not ready": "x" };
function readyBadge(d, r) {
  const busy = INSPECTING.has(r.vm) || d.actions.some((a) => a.kind === "engine-readiness" && (a.state === "running" || a.state === "queued") && a.summary === `readiness of ${r.vm}`);
  if (busy) return '<span class="tag a" title="reading the newest snapshot with libguestfs">inspecting</span>';
  if (r.inspected) {
    const tag = `<span class="tag ${READY_TAG[r.state] || "x"}">${esc(r.state)}</span>`;
    // A live fix waits for a snapshot taken after it; Inspect again reads the newest one.
    if (r.state === "ready" || r.state === "fixed, waiting for the next backup") return `${tag}<br><button class="tag a" style="margin-top:6px" data-inspect="${esc(r.vm)}">Inspect again</button>`;
    if (r.state === "not ready" || r.state === "ready by conversion") return `${tag}<br><button class="tag a" style="margin-top:6px" data-mkready="${esc(r.vm)}">${OPEN.has("rdy:" + r.vm) ? "Close" : r.state === "not ready" ? "Make ready" : "Change"}</button>`;
    return tag;
  }
  return `<button class="tag a" data-inspect="${esc(r.vm)}" title="Read ${esc(r.vm)}'s newest snapshot for a Proxmox move. Read-only; about a minute.">Inspect</button>`;
}

document.addEventListener("click", (ev) => {
  const t = ev.target.closest("button[data-mkready],button[data-fix],button[data-mark]");
  if (!t || t.disabled || !D) return;
  const rows = ((D.engine && D.engine.readiness) || { rows: [] }).rows;
  if (t.dataset.mkready) {
    const k = "rdy:" + t.dataset.mkready;
    if (OPEN.has(k)) OPEN.delete(k);
    else OPEN.add(k);
    return renderReadiness(D);
  }
  if (t.dataset.fix) {
    const r = rows.find((x) => x.vm === t.dataset.fix);
    if (!r) return;
    // A listed VM's live fix waits for its name typed; the engine refuses without it as well.
    return act({ kind: "engine-ready-fix", vm: r.vm }, `Fix ${r.vm} live`, `Snapshot ${r.vm} with its memory, then in the running guest: ${r.missing.map((m) => m.item).join("; ")}. A failed step reverts the VM to the snapshot, which loses what the guest wrote since; the snapshot is removed once the guest answers.`, r.confirm || null, { ok: "Fix it", no: "Cancel" });
  }
  if (t.dataset.mark) {
    const convert = t.dataset.v === "convert";
    return act({ kind: "engine-ready-mark", vm: t.dataset.mark, mark: t.dataset.v }, convert ? `Convert ${t.dataset.mark} at restore` : `Clear ${t.dataset.mark}'s mark`, convert ? `Mark ${t.dataset.mark} so restore-kvm runs virt-v2v-in-place on its restored images before any boot. Nothing changes in the VM now.` : `Clear the conversion mark of ${t.dataset.mark}.`);
  }
});

document.addEventListener("click", async (ev) => {
  const t = ev.target.closest("button[data-inspect]");
  if (!t || t.disabled) return;
  const vm = t.dataset.inspect;
  INSPECTING.add(vm);
  renderReadiness(D);
  try {
    const res = await runAndWait({ kind: "engine-readiness", vm });
    toast(res.message || res.state, res.state !== "ok");
  } catch (e) {
    toast(e.message, true);
  } finally {
    INSPECTING.delete(vm);
    load();
  }
});

// Instant recovery: start from a snapshot, keep (moved onto a host datastore while it runs), or
// stop. While a keep is moving the VM, only Keep shows (it waits for the move); Stop is refused.
function instantOf(d, vm) {
  return ((d.engine && d.engine.instant) || []).find((i) => i.vm === vm && i.status !== "kept");
}
function instantBusy(d, vm) {
  return d.actions.some(a=>{
    if (!["running","queued"].includes(a.state)) return false;
    if (a.kind==="engine-instant") return a.recovery_point?.kind==="engine"
      ? enginePoints(d).some(p=>p.vm===vm && p.snapshot===a.recovery_point.key)
      : (a.summary||"").endsWith("_"+vm);
    return (a.kind==="engine-instant-keep" || a.kind==="engine-instant-stop") && (a.summary||"").endsWith(" of "+vm);
  });
}
function instantDescription(i) {
  const machine=i.name || i.vm;
  if (i.status==="kept") return machine+" was kept on "+(i.datastore || "a host datastore")+" from "+i.vm+" · "+i.run+".";
  if (i.status==="starting") return machine+" is starting from "+i.run+". Waiting for the engine to confirm startup.";
  if (i.status==="keeping") return machine+" is moving to a host datastore. Finish keeping resumes an interrupted move.";
  return machine+" is running from "+i.run+" on "+i.host+" with an isolated network. Keep it to move it onto a host datastore.";
}
function renderInstantRecovery(d) {
  const all=d.engine?.instant || [];
  const live=all.filter(i=>i.status!=="kept");
  const kept=all.filter(i=>i.status==="kept").sort((a,b)=>(b.since||0)-(a.since||0));
  const area=$("eng-restore"), open=area.querySelector("details")?.open;
  const identify=b=>b.dataset.inst?JSON.stringify([b.dataset.inst,b.dataset.vm]):b.tagName==="SUMMARY"?"history":null;
  irRefreshView(area,identify,$("eng-vm"),()=>{
    area.innerHTML=live.map(i=>`<div class="notice inst-live"><span>${esc(instantDescription(i))}</span>${instantButtons(d,i.vm)}</div>`).join("")+
      (kept.length?`<details${open?" open":""}><summary>Kept recoveries (${kept.length})</summary>${kept.map(i=>"<p>"+esc(instantDescription(i))+" "+esc(when(i.since))+"</p>").join("")}</details>`:"");
  });
}
function instantButtons(d, vm) {
  const off = instantBusy(d, vm) ? " disabled" : "";
  const i = instantOf(d, vm);
  if (!i) return "";
  if (i.status === "keeping") return `<button data-inst="keep" data-vm="${esc(vm)}"${off}>Finish keeping</button>`;
  const stop=`<button class="d" data-inst="stop" data-vm="${esc(vm)}"${off}>Stop</button>`;
  if (i.status === "starting") return stop;
  if (i.status !== "running") return "";
  return `<button data-inst="keep" data-vm="${esc(vm)}"${off}>Keep it</button>`+stop;
}
function instantAct(op, vm, snapshot) {
  const i = instantOf(D, vm);
  if (op === "start") return chooseInstantHost(vm,snapshot);
  if (!i || instantBusy(D,vm) || (op==="stop" && i.status==="keeping") || (op==="keep" && i.status==="starting")) return;
  if (op === "keep") return act({ kind: "engine-instant-keep", vm }, "Keep the instant VM", `Move ${i ? i.name : "zz-instant-" + vm} onto the host's roomiest datastore with Storage vMotion while it runs, every disk consolidated into one, about 8 minutes per 40 GB. Then the NFS mount is released and the VM is renamed ${vm}-restored-<time>. It stays on airgap-isolated; moving it onto a real network is yours to do in vCenter.`, null, { ok: "Keep it", no: "Cancel" });
  if (op === "stop") return act({ kind: "engine-instant-stop", vm }, "Stop the instant VM", `Power off and destroy ${i ? i.name : "zz-instant-" + vm}. What the guest wrote since it started is lost; the backup is unchanged.`, null, { ok: "Stop it", no: "Cancel" });
}
document.addEventListener("click", (ev) => {
  const t = ev.target.closest("button[data-inst]");
  if (!t || t.disabled) return;
  instantAct(t.dataset.inst, t.dataset.vm, t.dataset.snap);
});

function renderVcenter(d) {
  const V = (d.engine && d.engine.vcenter) || { notices: [], datastores: [], vms: [] };
  $("vc-r").textContent = V.updated ? "read " + when(V.updated) : "";
  $("vcn").innerHTML = V.notices.length ? V.notices.map((n) => `<div class="notice">${esc(n)}</div>`).join("") : '<div class="calm">No change since the previous read: no VM moved, no datastore or host appeared or went.</div>';
  $("vcds").innerHTML = V.datastores.length
    ? `<tr><th>Datastore</th><th>Type</th><th>Free</th></tr>` + V.datastores.map((s) => `<tr><td class="m">${esc(s.name)}</td><td class="m">${esc(s.kind)}</td><td>${s.capacity ? `<div class="rb"><div class="meter"><b style="width:${(100 * (s.capacity - (s.free || 0))) / s.capacity}%"></b></div><span>${esc(gb(s.free || 0))} free of ${esc(gb(s.capacity))}</span></div>` : "-"}</td></tr>`).join("") +
      V.vms.map((v) => `<tr><td class="m">${esc(v.vm)}</td><td class="m">${esc(v.host.split("/").pop())}, ${esc(v.datastore || "-")}, ${esc(v.power || "-")}</td><td>${cbtControl(d, v.vm, v.cbt)}</td></tr>`).join("")
    : "";
}



const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function runAndWait(action, options = {}) {
  const r = await api("/api/actions", { method: "POST", headers: { "content-type": "application/json", "x-airgap-request": "1" }, body: JSON.stringify({ action }) });
  options.onStart?.(r.id);
  return waitForAction(r.id, options);
}

async function waitForAction(id, {active, onStart, location="Archive activity"} = {}) {
  for (let i = 0; i < 300; i++) {
    await sleep(i < 5 ? 800 : 1500);
    if (active && !active()) return null;
    const res = await api(`/api/actions/${encodeURIComponent(id)}`);
    if (["ok", "failed", "pending-approval"].includes(res.state)) return res;
  }
  throw new Error(onStart ? `Still running. Follow request ${id} in ${location}.` : "Still running. See the action log.");
}

function engineClick(t) {
  const s = t.dataset.snap, vm = t.dataset.vm;
  if (t.dataset.eng === "rollup") return engineRollupDialog(s);
  if (t.dataset.eng === "verify") act({ kind: "engine-verify", snapshot: s }, "Verify engine snapshot", `Restore every file of ${s} to a hash and compare it with the hash recorded when it was read; every chunk is authenticated and re-hashed. About a minute per 40 GB.`);
  else if (t.dataset.eng === "browse") {
    if (!currentSource(D,s)) return toast("This snapshot is no longer available.",true);
    openGuestFiles(s);
    return readGuest("/");
  } else if (t.dataset.eng==="boot" && s) {
    if (!enginePoints(D).some(p=>p.snapshot===s && p.vm===vm && !p.media)) return toast("This point is no longer available. Select another snapshot.",true);
    act({kind:"engine-bootcheck-point",snapshot:s},"Boot check for "+vm,
      "Test "+s+" on the isolated network, wait for a VMware Tools heartbeat, then remove the temporary VM. Scheduled check results stay separate.");
  } else if (t.dataset.eng === "boot") act({ kind: "engine-bootcheck", vm }, "Boot check", `Restore ${vm}'s newest engine snapshot as zz-bootcheck-${vm} on the airgap-isolated port group (no uplink), power it on through the isolation guard, pass on a VMware Tools heartbeat, then destroy it.`);
  else if (t.dataset.eng === "unmount") act({ kind: "engine-unmount", snapshot: s }, "Unmount snapshot", `Close the guest file systems of ${s} and unmount it.`);
}


$("eng-backup").onclick = () => {
  const vm=$("eng-vm").value;
  if (vm) manualVmBackup(vm,{kind:"engine-backup", vm});
};
$("bc-run").onclick = () => { const vm = $("bc-pick").value; if (vm) engineClick({ dataset: { eng: "boot", vm } }); };
$("hb-test").onclick = () => { const w = $("hb-pick").value; if (w) act({ kind: "worker-test", worker: w }, "Worker self-test", `Run the reference vectors, random chunks against the CPU and a corrupted answer on ${w}. A busy worker is skipped.`); };

tick();
setInterval(tick, 1000);
load();
setInterval(load, 30000);
