// Protect and Restore: a tabbed page beside the dashboard, reached by the header buttons or
// #/protect and #/restore. The Backblaze (#/backblaze) and recovery points (#/points) pages are
// switched here too; metrics.js draws them. Every action goes through act(), so it is the same request, unit run
// and typed confirmation as on the dashboard.

const W = {
  view: "home",
  kind: "vm",
  vm: "all", // VM filter for VM images, engine snapshots and single files
  sel: {}, // kind -> selected point key
  haFiles: {}, // rev -> file list
  haFile: {}, // rev -> chosen file
};

const KINDS = [
  { id: "vm", ic: "OVF", name: "VM image", sub: "full export in B2, encrypted" },
  { id: "engine", ic: "ENG", name: "Engine snapshot", sub: "changed-block snapshot in the engine store" },
  { id: "files", ic: "FIL", name: "Single files", sub: "files from inside an engine snapshot" },
  { id:"media", ic:"IMG", name:"Disk and file snapshots", sub:"QEMU, LVM, ZFS, Ceph RBD and CephFS" },
  { id:"tree", ic:"PC", name:"Workstation files", sub:"committed offsite recovery points" },
  { id: "vcenter", ic: "VC", name: "vCenter appliance", sub: "VAMI archive in B2" },
  { id: "repo", ic: "GIT", name: "Git repository", sub: "bare mirror on this VM" },
  { id: "ha", ic: "HA", name: "Home Assistant file", sub: "configuration version" },
  { id: "ca", ic: "CA", name: "Root CA backup", sub: "certificate manager backup" },
];

// ---------- view switching ----------

const gbCard = document.querySelector('[data-card="guest-files"]');
let gbHome = null; // where the guest file card sits on the dashboard while it is lent out

function lendGuestFiles(on) {
  if (!gbCard) return;
  if (on && !gbHome) {
    gbHome = document.createComment("guest-files");
    gbCard.before(gbHome);
    $("rs-files").appendChild(gbCard);
  } else if (!on && gbHome) {
    gbHome.replaceWith(gbCard);
    gbHome = null;
  }
}

const VIEWS = ["inventory", "jobs", "storage", "operations", "protect", "restore", "backblaze", "points"];

function viewFromHash() {
  const h = location.hash.replace(/^#\/?/, "");
  return VIEWS.includes(h) ? h : "home";
}

function setView(v) {
  dismissRowActionMenu();
  W.view = v;
  document.body.dataset.view = v;
  const home = v === "home";
  document.querySelector(".grid").hidden = !home;
  $("ws").hidden = v !== "protect" && v !== "restore";
  $("v-backblaze").hidden = v !== "backblaze";
  $("v-points").hidden = v !== "points";
  for (const view of ["inventory","jobs","storage","operations"]) {
    $(`v-${view}`).hidden = v !== view;
  }
  $("nav-home").hidden = home;
  for (const button of document.querySelectorAll("nav.views button[data-view]")) {
    const current = !button.hidden && v === button.dataset.view;
    button.classList.toggle("on", current);
    if (current) button.setAttribute("aria-current", "page");
    else button.removeAttribute("aria-current");
  }
  $("tab-protect").setAttribute("aria-selected", String(v === "protect"));
  $("tab-restore").setAttribute("aria-selected", String(v === "restore"));
  $("pane-protect").hidden = v !== "protect";
  $("pane-restore").hidden = v !== "restore";
  lendGuestFiles(v === "restore" && W.kind === "files");
  if (D) renderWorkspace(D);
  window.scrollTo(0, 0);
}

function go(v) {
  const h = v === "home" ? "" : "#/" + v;
  if (location.hash !== h) {
    if (h) location.hash = h;
    else history.pushState(null, "", location.pathname + location.search);
  }
  setView(v);
}

// go() renders immediately. Its subsequent hashchange must not re-create a just-opened log or form.
function followNavigation() {
  const view=viewFromHash();
  if (W.view!==view) setView(view);
}
window.addEventListener("hashchange", followNavigation);
window.addEventListener("popstate", followNavigation);
for (const b of document.querySelectorAll("[data-view]")) b.addEventListener("click", () => go(b.dataset.view));
// A card or tile with data-goto opens its page: the Offsite card and the B2 storage target the
// Backblaze page, the Recovery points card the recovery points page. A control inside it keeps
// its own click.
document.addEventListener("click", (ev) => {
  const t = ev.target.closest("[data-goto]");
  if (!t || ev.target.closest("button,a,select,input,label,[data-pt]")) return;
  go(t.dataset.goto);
});
document.addEventListener("keydown", (ev) => {
  const t = ev.target.closest && ev.target.closest("[data-goto]");
  if (!t || t !== ev.target || (ev.key !== "Enter" && ev.key !== " ")) return;
  ev.preventDefault();
  go(t.dataset.goto);
});
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && W.view !== "home" && !document.querySelector("dialog[open]")) go("home");
});

// A recovery point clicked on the dashboard's timeline opens it on the Restore tab.
document.addEventListener(
  "click",
  (ev) => {
    const t = ev.target.closest("[data-pt]");
    if (!t) return;
    ev.stopPropagation();
    const p = JSON.parse(t.dataset.pt);
    if (p.vm) pick("vm", p.vm + "|" + p.point, p.vm);
    else if (p.snapshot && enginePoints(D).some(x=>x.media && x.snapshot===p.snapshot)) pick("media",p.snapshot);
    else if (p.snapshot) pick("engine", p.snapshot, (enginePoints(D).find((x) => x.snapshot === p.snapshot) || {}).vm);
    else if (p.archive) pick("vcenter", p.archive);
    else if (p.rev) pick("ha", p.rev);
    else if (p.ca) pick("ca", p.ca);
    else if (p.mirror) pick("repo", p.mirror);
    go("restore");
  },
  true,
);

function pick(kind, key, vm) {
  W.kind = kind;
  W.sel[kind] = key;
  if (vm) W.vm = vm;
}

// ---------- shared pieces ----------

function agoText(t, now) {
  if (!t) return "never";
  const [n, u] = ago(t, now);
  return `${n} ${u} ago`;
}

const vmInfo = (d, name) => (((d.engine && d.engine.vcenter) || {}).vms || []).find((v) => v.vm === name);
const vmNames = (d) => [...new Set([...((d.engine && d.engine.vms) || []), ...d.inventory.b2.vms.map((v) => v.name)])].sort((a, b) => a.localeCompare(b));

function renderWorkspace(d) {
  if (W.view === "inventory") renderInventory(d);
  else if (W.view === "operations") renderOperations(d);
  else if (W.view === "jobs") renderJobs(d);
  else if (W.view === "storage") renderStorage(d);
  else if (W.view === "protect") renderProtect(d);
  else if (W.view === "restore") renderRestore(d);
  else if (W.view === "backblaze") renderBackblaze(d);
  else if (W.view === "points") renderPoints(d);
}

const CBT_HELP = "Changed block tracking (CBT) tracks disk changes for incremental backups. Quiescing asks the guest to flush writes before a snapshot.";

function cbtControl(d, name, cbt) {
  if (cbt == null) return "";
  if (cbt) return '<span class="tag t" title="changed block tracking">CBT on</span>';
  const enabling = d.actions.some((a) => a.kind === "enable-cbt" && (a.state === "running" || a.state === "queued") && a.summary === `enable CBT on ${name}`);
  if (enabling) return '<span class="tag a" title="changed block tracking is being turned on">CBT enabling</span>';
  return `<button type="button" class="cbt" data-cbt="${esc(name)}" title="Enable changed block tracking for incremental backups">Enable CBT</button>`;
}

document.addEventListener("click", (ev) => {
  const t = ev.target.closest("button[data-cbt]");
  if (!t || t.disabled) return;
  const vm = t.dataset.cbt;
  act({ kind: "enable-cbt", vm }, `Enable CBT on ${vm}`, `${CBT_HELP} The guest system may need to be powered on or restarted to complete this action.`, null, { ok: "Yes", no: "No" });
});

// ---------- Protect ----------

function renderProtect(d) {
  const now = d.now, E = d.engine || {};
  const eng = new Set(E.vms || []);
  const pts = enginePoints(d).filter((p) => !p.media).sort(newestPointFirst);
  const tiles = vmNames(d).map((name) => {
    const info = vmInfo(d, name) || {};
    const ep = pts.find((p) => p.vm === name);
    const ov = ((d.inventory.b2.vms.find((v) => v.name === name) || {}).points || []).filter((p) => p.complete).sort((a, b) => b.time - a.time)[0];
    const old = (t, days) => (!t || now - t > days * DAY ? ' class="old"' : "");
    const power = info.power ? `<span class="dot ${info.power === "poweredOn" ? "d-ok" : "d-off"}" title="${esc(info.power)}"></span>` : "";
    return `<div class="vmt"><h3>${power}<span>${esc(name)}</span>${cbtControl(d, name, info.cbt)}</h3>
      <div class="kv">
        <span>Engine</span><b${old(ep && ep.time, 2)}>${ep ? `${esc(agoText(ep.time, now))} ${consistencyBadge(pointConsistency(ep), true)}` : "no snapshot"}</b>
        <span>OVF image</span><b${old(ov && ov.time, 8)}>${ov ? esc(agoText(ov.time, now)) + ", " + esc(gb(ov.bytes)) : "none complete"}</b>
        <span>Host</span><b>${esc(info.host ? info.host.split("/").pop() + ", " + (info.datastore || "-") : "-")}</b>
      </div>
      <div class="btns"><button data-wsb="engine" data-vm="${esc(name)}"${eng.has(name) ? "" : ` disabled title="${esc(name)} is not in the engine's VM list"`}>Engine backup now</button></div></div>`;
  });
  const timers = (E.timers || []).map((x) => `${x.unit.replace("airgap-engine-", "").replace(".timer", "")} ${x.installed ? x.enabled + (x.next ? ", next " + when(x.next) : "") : "not installed"}`).join("; ");
  const st = E.store;
  const jobs = d.units.map((u) => {
    const jr = d.inventory.runs.find((r) => r.job === u.job) || { runs: [] };
    const last = jr.runs[jr.runs.length - 1];
    const ok = last && last.result === "success";
    const res = last ? (ok ? '<span class="tag t">success</span>' : `<span class="tag ${last.result === "running" ? "a" : "x"}">${esc(last.result === "running" ? "running" : last.exit && last.exit !== "0" ? "exit " + last.exit : last.result)}</span>`) : '<span class="tag g">no runs</span>';
    return `<tr><td><b style="font-weight:600">${esc(u.job)}</b><div class="calm" style="font-size:11px;white-space:normal">${esc(u.description || "")}</div></td><td class="m" data-l="Last run">${esc(last ? when(last.started) : "-")}</td><td>${res}</td><td class="m" data-l="Next">${esc(u.next ? when(u.next) : "-")}</td><td><button data-run="${esc(u.job)}">Run now</button></td></tr>`;
  });
  // Backups started from the console: a job in service, an engine backup or CBT turned on.
  // A request the console refused never ran, so it is not a backup; the action log keeps it.
  const isJob = (a) => d.jobs.some((j) => a.summary === "run " + j);
  const recent = d.actions.filter((a) => (a.kind === "run" && isJob(a)) || a.kind === "engine-backup" || a.kind === "enable-cbt").slice(0, 8);
  const tagOf = { ok: "t", failed: "x", running: "a", queued: "g" };
  $("pane-protect").innerHTML = `<div class="wsg">
    <div class="card s12"><h2><i></i>Back up a VM now<span class="r">${esc(st ? `engine store ${gb(st.bytes || 0)}, keeps ${st.policy}` : "engine store not written yet")}</span></h2>
      <p class="calm cbt-help">${CBT_HELP}</p>
      <div class="vmgrid">${tiles.join("")}</div>
      <div class="calm" style="font-size:11px;margin-top:10px">An engine backup takes a VADP snapshot, reads the changed blocks only and removes the snapshot. It waits if another engine job holds the lock.${timers ? " Scheduled: " + esc(timers) + "." : ""}</div></div>
    <div class="card s7"><h2><i></i>Backup jobs<span class="r">run any job now; it also runs on its timer</span></h2><div class="tw"><table class="jobs"><tr><th>Job</th><th>Last run</th><th>Result</th><th>Next</th><th></th></tr>${jobs.join("")}</table></div></div>
    <div class="card s5"><h2><i></i>Recent backup requests</h2><div class="tw"><table>${recent.length ? `<tr><th>Requested</th><th>What</th><th>State</th></tr>` + recent.map((a) => `<tr><td class="m">${esc(when(a.requested_at))}</td><td style="white-space:normal">${esc(a.summary)}<div class="calm" style="font-size:11px">${esc(a.message || "")}</div></td><td><span class="tag ${tagOf[a.state] || "g"}">${esc(a.state)}</span></td></tr>`).join("") : '<tr><td class="calm">No backup started from the console yet.</td></tr>'}</table></div></div>
  </div>`;
}

// ---------- Restore ----------

// The points of one kind, newest first: {key, vm, title, sub, size, tags, raw}.
function pointsOf(d, kind) {
  const inv = d.inventory;
  const tag = (cls, text) => `<span class="tag ${cls}">${esc(text)}</span>`;
  if (kind === "vm")
    return inv.b2.vms.flatMap((v) => v.points.map((p) => ({ key: v.name + "|" + p.stamp, vm: v.name, time: p.time, title: v.name, sub: when(p.time) + "  " + p.stamp, size: gb(p.bytes), tags: p.complete ? tag("t", "complete") : tag("a", "incomplete"), raw: { vm: v.name, point: p.stamp, complete: p.complete, ratio: p.ratio } })));
  if (kind==="media") return enginePoints(d).filter(p=>p.media).map(p=>({key:p.snapshot,time:p.time,title:p.vm,sub:p.snapshot,size:gb(p.stored_bytes),tags:"",raw:p}));
  if (kind==="tree") return (d.infrastructure?.sources || []).filter(s=>s.report).flatMap(s=>
    (s.status?.points || []).map(p=>({key:s.id+"|"+p.run,time:p.time,title:s.label,sub:p.run,size:"",tags:"",raw:{source:s,point:p}})));
  if (kind === "engine" || kind === "files")
    return enginePoints(d).filter((p) => !p.media).map((p) => {
      const consistency = pointConsistency(p);
      const bootcheck = p.bootcheck ? tag(p.bootcheck === "pass" ? "t" : p.bootcheck === "fail" ? "x" : "g", "boot " + p.bootcheck) : "";
      const mounted = p.mounted ? tag("a", "mounted") : "";
      return { key: p.snapshot, vm: p.vm, time: p.time, run: p.run, title: p.vm, sub: when(p.time) + "  " + p.run,
        size: gb(p.logical_bytes || 0), tags: [consistencyBadge(consistency), bootcheck, mounted].join(" "), consistency, raw: p };
    });
  if (kind === "vcenter") return inv.b2.vcenter.map((a) => ({ key: a.name, time: a.time, title: "vCenter " + (a.version || ""), sub: when(a.time) + "  " + a.name, size: gb(a.bytes), tags: "", raw: a }));
  if (kind === "repo")
    return inv.mirrors.groups.flatMap((g) => g.repos.map((m) => ({ key: m.path, time: m.fetched || m.last_change || 0, group: g.key, title: m.name, sub: `${g.key} (${g.source}); fetched ${when(m.fetched)}`, size: gb(m.stored_bytes), tags: "", raw: m })));
  if (kind === "ha") return inv.ha.commits.map((c) => ({ key: c.rev, time: c.time, title: c.rev.slice(0, 8), sub: when(c.time) + "  " + c.subject, size: "", tags: "", raw: c }));
  if (kind === "ca") return inv.ca.map((c) => ({ key: c.file, time: c.time || 0, title: c.file, sub: c.time ? when(c.time) : "", size: gb(c.bytes), tags: "", raw: c }));
  return [];
}

function renderRestore(d) {
  const counts = Object.fromEntries(KINDS.map((k) => [k.id, pointsOf(d, k.id).length]));
  $("rs-kinds").innerHTML = KINDS.map((k) => `<button class="kind${W.kind === k.id ? " on" : ""}" data-rk="${k.id}"><span class="ic">${k.ic}</span><span>${esc(k.name)}<small>${esc(k.sub)}</small></span><span class="n">${counts[k.id]}</span></button>`).join("");

  let pts = pointsOf(d, W.kind).sort(newestPointFirst);
  const byVm = W.kind === "vm" || W.kind === "engine" || W.kind === "files";
  let chips = "";
  if (byVm) {
    const vms = [...new Set(pts.map((p) => p.vm))].sort((a, b) => a.localeCompare(b));
    if (W.vm !== "all" && !vms.includes(W.vm)) W.vm = "all";
    chips = `<div class="chips">${["all", ...vms].map((v) => `<button class="chip${W.vm === v ? " on" : ""}" data-rvm="${esc(v)}">${esc(v === "all" ? "All VMs" : v)}</button>`).join("")}</div>`;
    if (W.vm !== "all") pts = pts.filter((p) => p.vm === W.vm);
  }
  if (!pts.some((p) => p.key === W.sel[W.kind])) W.sel[W.kind] = pts.length ? pts[0].key : null;
  $("rs-count").textContent = pts.length ? `${pts.length} available, newest first` : "";
  $("rs-points").innerHTML = chips + (pts.length
    ? `<div class="plist">${pts.map((p) => `<button class="prow${p.key === W.sel[W.kind] ? " on" : ""}" data-rp="${esc(p.key)}"><span class="rd"></span><span><b>${esc(p.title)}</b><span>${esc(p.sub)}</span>${p.tags ? `<span class="tags">${p.tags}</span>` : ""}</span><span class="s">${esc(p.size)}</span></button>`).join("")}</div>`
    : '<div class="calm">Nothing of this kind is available.</div>');

  const sel = pts.find((p) => p.key === W.sel[W.kind]);
  $("rs-act").innerHTML = sel ? actionsFor(d, W.kind, sel) : '<div class="calm">Pick a recovery point.</div>';
  if (W.kind === "ha" && sel && !W.haFiles[sel.key]) loadHaList(sel.key);
  if (W.kind === "files" && sel && $("gb-snap").value !== sel.key && !GB.busy) {
    $("gb-snap").value = sel.key;
    renderBrowser(d);
  }
}

function actx(title, text, button, why) {
  return `<div class="actx"><b style="font-size:13px">${esc(title)}</b><p>${esc(text)}</p>${button}${why ? `<div class="why">${esc(why)}</div>` : ""}</div>`;
}

function actionsFor(d, kind, p) {
  const note = p.consistency ? `<span class="point-note">${esc(p.consistency.note)}</span>` : "";
  const head = `<div class="selbox"><b>${esc(p.title)}</b><span>${esc(p.sub)}${p.size ? ", " + esc(p.size) : ""}</span>${note}</div>`;
  const r = p.raw;
  const btn = (a, label, cls, off) => `<button class="${cls || ""}" data-ra="${a}"${off ? ` disabled title="${esc(off)}"` : ""}>${esc(label)}</button>`;
  let body = "";
  if (kind === "vm") {
    const inc = r.complete ? "" : "This point is incomplete; only a complete point can be staged or deployed.";
    body =
      actx("Verify", "Check every file the .ovf names is in B2 with a size, and that each disk decrypts to a VMDK header. Changes nothing.", btn("verify", "Verify point", "g")) +
      actx("Stage to the backup disk", "Pull and decrypt the export to /var/backups/vmimages/restore on this VM, checked with rclone check.", btn("stage", "Stage", "", inc || null), inc) +
      actx("Deploy to ESXi", `Import as a new, powered-off VM named ${r.vm}-restored-${r.point} beside the original, on its host and datastore. The original is not touched. You type the new name to confirm.`, btn("deploy", "Deploy to ESXi", "d", d.deploy_disabled || inc || null), d.deploy_disabled ? "Deploy is off: " + d.deploy_disabled : inc);
  } else if (kind==="media") {
    body=snapshotTools(r);
  } else if (kind==="tree") {
    const s=r.source;
    const disabled=!s.control?"A workstation control channel is required.":!s.status?.fresh || s.status.busy?"Wait for a current, idle workstation report.":null;
    body=actx("Stage files","Restore selected files into a separate private directory on this workstation.",btn("tree","Choose files","",disabled),disabled);
  } else if (kind === "engine") {
    const inst = instantOf(d, r.vm);
    const busy = instantBusy(d, r.vm);
    const instBody = inst
      ? actx("Instant recovery", inst.status === "keeping" ? `${inst.name} is being moved onto a host datastore to keep it; it keeps running meanwhile.` : `${inst.name} is running from run ${inst.run} on ${inst.host}, isolated. Keep it to move it onto a host datastore while it runs, or stop it.`, instantButtons(d, r.vm))
      : actx("Instant recovery", `Run ${r.vm} straight from this snapshot in about half a minute, isolated, while the backup stays read-only. Keep it afterwards to move it onto a host datastore while it runs.`, `<button data-inst="start" data-vm="${esc(r.vm)}" data-snap="${esc(r.snapshot)}"${busy ? " disabled" : ""}>Run from backup</button>`);
    body =
      actx("Verify", "Restore every file of the snapshot to a hash and compare it with the hash recorded when it was read. About a minute per 40 GB. Changes nothing.", btn("everify", "Verify snapshot", "g")) +
      actx("Boot check", `Restore ${r.vm}'s newest engine snapshot as zz-bootcheck-${r.vm} on the isolated port group, power it on, pass on a VMware Tools heartbeat, then destroy it.`, btn("boot", "Boot check", "")) +
      actx("Single files", "Mount this snapshot read-only and browse its guest file system.", `<button data-ra="files">Browse files</button>`) +
      instBody + snapshotTools(r) +
      actx("Restore to ESXi", `Write this snapshot to the host's datastore as a new VM named ${r.vm}-restored-<time>, powered off, its network card on airgap-isolated. Every disk is read back against the snapshot. The original is not touched. About a minute per 40 GB.`, btn("erestore", "Restore to ESXi", "d"));
  } else if (kind === "files") {
    body = actx("Browse", "Mount the snapshot read-only and open its guest file system; the first open takes about half a minute. Files download one at a time. Unmount when done, since a mounted snapshot holds off garbage collection.", `<button data-ra="browse"${GB.busy ? " disabled" : ""}>Open file browser</button>`) + '<div class="calm" style="font-size:11px">The browser opens below.</div>';
  } else if (kind === "vcenter") {
    body =
      actx("Verify", "Check the archive is in B2 and decrypts. Changes nothing.", btn("vverify", "Verify", "g")) +
      actx("Stage archive", "Pull and decrypt the VAMI archive to the backup disk, with the appliance's restore steps beside it.", btn("vstage", "Stage archive", ""));
  } else if (kind === "repo") {
    body =
      actx("Download bundle", "Make a git bundle of this mirror; the download link appears in Recent requests and in the action log, kept two hours.", btn("bundle", "Download bundle", "")) +
      actx("Check", "Run git fsck on the mirror. Changes nothing.", btn("fsck", "git fsck", "g")) +
      actx("Push to the forge", "Push the mirror to a new forge repository named after it with -restored and the date.", btn("push", "Push to forge", "", d.forge_push_disabled || null), d.forge_push_disabled ? "Push to forge is off: " + d.forge_push_disabled : "");
  } else if (kind === "ha") {
    const files = W.haFiles[p.key];
    const cur = W.haFile[p.key] || "";
    const list = !files ? '<div class="calm">Reading the files of this version...</div>'
      : `<select id="rs-hafile">${files.map((f) => option(f, f, f === cur)).join("")}</select>`;
    body =
      `<div class="actx"><b style="font-size:13px">File</b>${list}</div>` +
      actx("Diff with live", "Compare the file at this version with the live file on Home Assistant. Changes nothing.", btn("hdiff", "Diff with live", "g", files ? null : "loading")) +
      actx("Roll back the file", "Replace the live file with this version. The live file is copied to /homeassistant/.airgap-rollback/ first, then ha core check runs. You type the file path to confirm.", btn("hroll", "Roll back file", "d", files ? null : "loading"));
  } else if (kind === "ca") {
    body = actx("Download", "Prepare the certificate manager backup for download; the link appears when it is ready.", btn("ca", "Download", ""));
  }
  const mine = d.actions.filter((a) => (a.summary || "").includes(kind === "vm" ? r.vm : kind === "engine" || kind === "files" ? r.snapshot : p.key)).slice(0, 4);
  const tagOf = { ok: "t", failed: "x", running: "a", queued: "g" };
  const recent = mine.length
    ? `<div class="sub">RECENT REQUESTS FOR THIS POINT</div>` + mine.map((a) => `<div style="font-size:12px;margin-bottom:6px"><span class="tag ${tagOf[a.state] || "g"}">${esc(a.state)}</span> ${esc(a.summary)} <span class="calm" style="font-size:11px">${esc(when(a.requested_at))}</span>${a.download && a.state === "ok" ? ` <a class="dl" href="/api/download/${esc(a.id)}">download</a>` : ""}<div class="calm" style="font-size:11px">${esc(a.message || "")}</div></div>`).join("")
    : "";
  return head + `<div class="acts">${body}</div>` + recent;
}

async function loadHaList(rev) {
  W.haFiles[rev] = W.haFiles[rev] || null;
  if (loadHaList.busy === rev) return;
  loadHaList.busy = rev;
  try {
    W.haFiles[rev] = await api("/api/ha/files?rev=" + encodeURIComponent(rev));
    if (!W.haFile[rev] && W.haFiles[rev].length) W.haFile[rev] = W.haFiles[rev].includes("configuration.yaml") ? "configuration.yaml" : W.haFiles[rev][0];
  } catch (e) {
    toast(e.message, true);
  } finally {
    loadHaList.busy = null;
  }
  if (W.view === "restore" && W.kind === "ha") renderRestore(D);
}

function restoreAction(a) {
  const p = pointsOf(D, W.kind).find((x) => x.key === W.sel[W.kind]);
  if (!p) return;
  const r = p.raw;
  if (a === "verify" || a === "stage" || a === "deploy") return vmActions(r.vm, r.point)[a]();
  if (a === "everify") return engineClick({ dataset: { eng: "verify", snap: r.snapshot } });
  if(a==="tree")return workstationAction(r.source,"restore",r.point);
  if (a === "erestore") return act({ kind: "engine-restore", snapshot: r.snapshot }, "Restore to ESXi", `Restore ${r.snapshot} as a new VM ${r.vm}-restored-<time>: powered off, its network card on airgap-isolated, beside the original, which is not touched. Every disk is read back against the snapshot.`, null, { ok: "Restore", no: "Cancel" });
  if (a === "boot") return engineClick({ dataset: { eng: "boot", vm: r.vm } });
  if (a === "files") {
    pick("files", r.snapshot, r.vm);
    setView("restore");
    return;
  }
  if (a === "browse") {
    $("gb-snap").value = r.snapshot;
    renderBrowser(D);
    browse(r.snapshot, $("gb-disk").value || "disk0", "/");
    gbCard && gbCard.scrollIntoView({ behavior: "smooth", block: "start" });
    return;
  }
  if (a === "vverify") return act({ kind: "verify-vcenter", archive: r.name }, "Verify vCenter archive", `Check ${r.name} is in B2 and decrypts.`);
  if (a === "vstage") return act({ kind: "stage-vcenter", archive: r.name }, "Stage vCenter archive", `Pull ${r.name} and decrypt it to the backup disk with the restore steps.`);
  if (a === "bundle") return act({ kind: "bundle", mirror: r.path }, "Repository bundle", `Make a git bundle of ${r.path}; a download link appears when it is ready.`);
  if (a === "fsck") return act({ kind: "verify-mirror", mirror: r.path }, "Check mirror", `Run git fsck on ${r.path}.`);
  if (a === "push") return pushForge(r.path);
  const file = W.haFile[r.rev] || ($("rs-hafile") && $("rs-hafile").value);
  if (a === "hdiff" && file) return act({ kind: "ha-diff", rev: r.rev, path: file }, "Diff with live", `Compare ${file} at ${r.rev.slice(0, 8)} with the live file on Home Assistant.`);
  if (a === "hroll" && file) return act({ kind: "ha-rollback", rev: r.rev, path: file }, "Roll back a Home Assistant file", `Replace /homeassistant/${file} with version ${r.rev.slice(0, 8)}. The live file is copied to /homeassistant/.airgap-rollback/ first, then ha core check runs.`, file);
  if (a === "ca") return act({ kind: "ca-download", file: r.file }, "Root CA backup", `Prepare ${r.file} for download.`);
}

$("ws").addEventListener("click", (ev) => {
  const t = ev.target.closest("button");
  if (!t || t.disabled) return;
  if (t.dataset.rk) {
    W.kind = t.dataset.rk;
    lendGuestFiles(W.kind === "files");
    renderRestore(D);
  } else if (t.dataset.rvm) {
    W.vm = t.dataset.rvm;
    renderRestore(D);
  } else if (t.dataset.rp) {
    W.sel[W.kind] = t.dataset.rp;
    renderRestore(D);
    // Stacked on a narrow screen, the actions are below the list.
    if (window.matchMedia("(max-width:1100px)").matches) $("rs-act").scrollIntoView({ behavior: "smooth", block: "start" });
  } else if (t.dataset.ra) restoreAction(t.dataset.ra);
  else if (t.dataset.wsb === "engine") {
    const vm = t.dataset.vm;
    manualVmBackup(vm,{kind:"engine-backup",vm});
  }
});
$("ws").addEventListener("change", (ev) => {
  if (ev.target.id === "rs-hafile") W.haFile[W.sel.ha] = ev.target.value;
});

setView(viewFromHash());
