// Protect and Restore: a tabbed page beside the dashboard, reached by the header buttons or
// #/protect and #/restore. The Backblaze (#/backblaze) and recovery points (#/points) pages are
// switched here too; metrics.js draws them. Every action goes through act(), so it is the same request, unit run
// and typed confirmation as on the dashboard.

const W = {
  view: "home",
  kind: "vm",
  vm: "", // Empty means every VM. A real VM can be named "all".
  sel: {}, // kind -> selected point key
  haFiles: {}, // rev -> file list
  haFile: {}, // rev -> chosen file
  chosen: false, // whether the person, and not the page, picked the kind
  others: false, // the kinds this server has nothing of are shown too
};

const KINDS = [
  { id: "vm", ic: "OVF", name: "VM image", sub: "full export in B2, encrypted" },
  { id: "engine", ic: "VM", name: "VM backup", sub: "the whole VM, saved by the engine" },
  { id: "files", ic: "FIL", name: "Single files", sub: "from a server, a VM backup or a staged VM image" },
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
    gbCard.hidden = false;
    $("rs-files").appendChild(gbCard);
  } else if (!on && gbHome) {
    clearGuestFiles();
    gbHome.replaceWith(gbCard);
    gbHome = null;
  }
}

const VIEWS = ["start", "inventory", "jobs", "storage", "operations", "protect", "restore", "backblaze", "points", "configuration", "reports", "cleanup"];

function currentRoute() {
  const [name,panel] = location.hash.replace(/^#\/?/, "").split("/");
  if (name==="home" && BOARD.has(panel)) return ["home", panel];
  return [VIEWS.includes(name)?name:"home", "summary"];
}

function setView(v, panel="summary") {
  dismissRowActionMenu();
  closeNavigation();
  const previous = W.view;
  W.view = v;
  if (v === "configuration" && previous !== v) refreshApprovalQueue();
  if (v === "reports" && previous !== v) activateReports();
  document.body.dataset.view = v;
  const home = v === "home";
  $("dashboard").hidden = !home;
  $("board-bar").hidden = !home;
  $("ws").hidden = v !== "protect" && v !== "restore";
  for (const view of ["start","backblaze","points","inventory","jobs","storage","operations","configuration","reports","cleanup"]) {
    $(`v-${view}`).hidden = v !== view;
  }
  if (v === "cleanup" && previous !== v) loadCleanup();
  // The VMware options are a page behind "Back up", so that entry stays marked.
  const nav = $(v === "protect" ? "nav-start" : `nav-${v}`);
  for (const link of $("main-nav").querySelectorAll("a")) {
    if (link===nav) link.setAttribute("aria-current","page");
    else link.removeAttribute("aria-current");
  }
  document.title = nav.textContent+" · Airgap";
  $("workspace-title").textContent = v==="protect" ? "Back up VMware VMs" : "Restore";
  $("workspace-help").textContent = v==="protect" ? "Run a backup now or review the next scheduled run." : "Select a source, a recovery point and an action.";
  $("pane-protect").hidden = v !== "protect";
  $("pane-restore").hidden = v !== "restore";
  lendGuestFiles(v === "restore" && W.kind === "files");
  if (home) showBoard(panel);
  if (D) renderWorkspace(D);
  window.scrollTo(0, 0);
}

function go(v,panel=lastPanel) {
  const h = v!=="home" ? "#/"+v : panel==="summary" ? "" : "#/home/"+panel;
  if (location.hash !== h) history.pushState(null, "", location.pathname+location.search+h);
  setView(v,panel);
}

// Preserve an open log or form when the browser sends both navigation events.
function followNavigation() {
  const [view,panel]=currentRoute();
  if (W.view!==view || view==="home" && panel!==lastPanel) setView(view,panel);
}
window.addEventListener("hashchange", followNavigation);
window.addEventListener("popstate", followNavigation);
for (const link of document.querySelectorAll("a[data-view],a[data-panel],a.logo,#skip")) {
  link.addEventListener("click", event=>{
    if (event.button || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    if (link.id==="skip") {
      $("main").focus();
      return;
    }
    const section=link.dataset.panel;
    go(link.dataset.view || "home",section || "summary");
    if (!section) $("main").focus({preventScroll:true});
  });
}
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
  if (e.key!=="Escape" || e.defaultPrevented || W.view==="home" || document.querySelector("dialog[open],:popover-open")) return;
  if (!e.target.closest("input,select,textarea,[contenteditable]")) go("home");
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
    else if (p.system) {
      const point=systemPoints(D).find(x=>x.snapshot===p.system);
      if (!point) return go("points");
      if (!point.files) {
        IV.scope="";
        IV.selected=point.source+"|"+point.object;
        return go("inventory");
      }
      pick("files",point.snapshot,point.name);
    }
    else if (p.tree) pick("tree", p.tree);
    // A workstation point its report cannot restore right now has no Restore target to open.
    else if (p.run) return go("points");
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
  W.chosen = true;
  W.sel[kind] = key;
  W.vm = vm || "";
  $("rs-search").value="";
  historyPending=null;
  if (kind==="ha") resetHistory();
}

// ---------- shared pieces ----------

function agoText(t, now) {
  if (!t) return "never";
  return ago(t, now).join(" ");
}

const vmInfo = (d, name) => (((d.engine && d.engine.vcenter) || {}).vms || []).find((v) => v.vm === name);
const vmNames = (d) => [...new Set([...((d.engine && d.engine.vms) || []), ...d.inventory.b2.vms.map((v) => v.name)])].sort((a, b) => a.localeCompare(b));

function renderWorkspace(d) {
  renderFirstBackup(d);
  if (W.view === "start") renderStart(d);
  else if (W.view === "inventory") renderInventory(d);
  else if (W.view === "operations") renderOperations(d);
  else if (W.view === "jobs") renderJobs(d);
  else if (W.view === "storage") renderStorage(d);
  else if (W.view === "protect") renderProtect(d);
  else if (W.view === "restore") renderRestore(d);
  else if (W.view === "backblaze") renderBackblaze(d);
  else if (W.view === "points") renderPoints(d);
  else if (W.view === "configuration") {renderRepositoryTargets(d);renderUpdates(d);}
}

const CBT_HELP = "A VM can keep a list of what changed on its disks, so later backups read only that. VMware calls it changed block tracking (CBT). A quiesced copy is one where the VM finished its writes first.";

function cbtControl(d, name, cbt) {
  if (cbt == null) return "";
  if (cbt) return '<span class="tag t" title="Changed block tracking (CBT) is on">Reads only changes</span>';
  const enabling = d.actions.some((a) => a.kind === "enable-cbt" && (a.state === "running" || a.state === "queued") && a.summary === `enable CBT on ${name}`);
  if (enabling) return '<span class="tag a" title="Changed block tracking (CBT) is being turned on">Turning on</span>';
  return `<button type="button" class="cbt" data-cbt="${esc(name)}" title="Turn on changed block tracking (CBT)">Read only changes</button>`;
}

document.addEventListener("click", (ev) => {
  const t = ev.target.closest("button[data-cbt]");
  if (!t || t.disabled) return;
  const vm = t.dataset.cbt;
  act({ kind: "enable-cbt", vm }, `Read only changes on ${vm}`, `${CBT_HELP} The guest system may need to be powered on or restarted to complete this action.`, null, { ok: "Yes", no: "No" });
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
        <span>VM backup</span><b${old(ep && ep.time, 2)}>${ep ? `${esc(agoText(ep.time, now))} ${consistencyBadge(pointConsistency(ep), true)}` : "none yet"}</b>
        <span>Full image</span><b${old(ov && ov.time, 8)}>${ov ? esc(agoText(ov.time, now)) + ", " + esc(gb(ov.bytes)) : "none complete"}</b>
        <span>Host</span><b>${esc(info.host ? info.host.split("/").pop() + ", " + (info.datastore || "-") : "-")}</b>
      </div>
      <div class="btns"><button data-wsb="engine" data-vm="${esc(name)}"${eng.has(name) ? "" : ` disabled title="${esc(name)} is not set up for VM backups"`}>Back up now</button></div></div>`;
  });
  const timers = (E.timers || []).map((x) => `${x.unit.replace("airgap-engine-", "").replace(".timer", "")} ${x.installed ? x.enabled + (x.next ? ", next " + when(x.next) : "") : "not installed"}`).join("; ");
  const st = E.store;
  // systemd describes a unit that is not installed by its own file name.
  const jobs = d.units.filter((u) => u.enabled !== "" || !/^$|\.service$/.test(u.description || "")).map((u) => {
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
    <div class="card s12"><h2><i></i>Back up a VM now<span class="r">${esc(st ? `${gb(st.bytes || 0)} stored, keeps ${st.policy}` : "nothing stored yet")}</span></h2>
      <p class="calm cbt-help">${CBT_HELP}</p>
      <div class="vmgrid">${tiles.join("")}</div>
      <div class="calm" style="font-size:11px;margin-top:10px">A VM backup takes a snapshot, reads what changed and removes the snapshot. If another VM backup is running, it waits its turn.${timers ? " Scheduled: " + esc(timers) + "." : ""}</div></div>
    <div class="card s7"><h2><i></i>Backup jobs<span class="r">run any job now; it also runs on its timer</span></h2><div class="tw"><table class="jobs"><tr><th>Job</th><th>Last run</th><th>Result</th><th>Next</th><th>Action</th></tr>${jobs.join("") || '<tr><td colspan="5" class="calm">No service jobs are installed.</td></tr>'}</table></div></div>
    <div class="card s5"><h2><i></i>Recent backup requests</h2><div class="tw"><table>${recent.length ? `<tr><th>Requested</th><th>What</th><th>State</th></tr>` + recent.map((a) => `<tr><td class="m">${esc(when(a.requested_at))}</td><td style="white-space:normal">${esc(a.summary)}<div class="calm" style="font-size:11px">${esc(a.message || "")}</div></td><td><span class="tag ${tagOf[a.state] || "g"}">${esc(a.state)}</span></td></tr>`).join("") : '<tr><td class="calm">No backup started from the console yet.</td></tr>'}</table></div></div>
  </div>`;
}

// ---------- Restore ----------

// The points of one kind, newest first: {key, vm, title, sub, size, tags, raw}.
function pointsOf(d, kind) {
  const inv = d.inventory;
  const tag = (cls, text) => `<span class="tag ${cls}">${esc(text)}</span>`;
  if (kind === "vm")
    return inv.b2.vms.flatMap((v) => v.points.map((p) => ({ key: v.name + "|" + p.stamp, vm: v.name, time: p.time, title: v.name, sub: when(p.time) + "  " + p.stamp, size: gb(p.bytes), tags: vmTransferLabel(p) ? tag("pending", vmTransferLabel(p)) : p.complete ? tag("t", "complete") : tag("a", p.complete===false?"incomplete":"unknown"), raw: { vm: v.name, point: p.stamp, complete: p.complete, export_status: p.export_status, ratio: p.ratio } })));
  if (kind==="media") return enginePoints(d).filter(p=>p.media).map(p=>({key:p.snapshot,time:p.time,title:p.vm,sub:p.snapshot,size:gb(p.stored_bytes),tags:"",raw:p}));
  if (kind==="tree") {
    const merged = new Map(workstationRecoveryPoints(d).map(p=>[JSON.stringify([p.host,p.run]),p]));
    return (d.infrastructure?.sources || []).filter(s=>s.report).flatMap(source=>
      (source.status?.points || []).map(p=>{
        const report=merged.get(JSON.stringify([source.report,p.run]));
        const rollup=report && report.reason!=="Multiple sources" ? report.rollup : p.rollup;
        const point={...p,rollup};
        const time=workstationRunTime(p.run);
        const capture=time===null ? "Capture time unknown" : retentionDate(time);
        return {key:source.id+"|"+p.run,time,title:source.label,sub:`${capture} · ${p.run}`,
          size:rollup?.bytes==null ? "Size unknown" : `${gb(rollup.bytes)} referenced`,tags:"",
          raw:{source,point}};
      }));
  }
  if (kind === "engine" || kind === "files") {
    const local=enginePoints(d).filter((p) => !p.media).map((p) => {
      const consistency = pointConsistency(p);
      const bootcheck = p.bootcheck ? tag(p.bootcheck === "pass" ? "t" : p.bootcheck === "fail" ? "x" : "g", "boot " + p.bootcheck) : "";
      const mounted = p.mounted ? tag("a", "mounted") : "";
      return { key: p.snapshot, vm: p.vm, time: p.time, run: p.run, title: p.vm, sub: when(p.time) + "  " + p.run,
        size: gb(p.logical_bytes || 0), tags: [consistencyBadge(consistency), bootcheck, mounted].join(" "), consistency, raw: p };
    });
    if (kind==="engine") return local;
    const servers=ivNativePoints(d).filter(p=>p.server).map(p=>({
      key:p.key, vm:p.name, time:p.time, title:p.name, sub:[when(p.time),p.address,"All files"].filter(Boolean).join(" · "),
      size:gb(p.bytes), tags:tag("t","Linux server"), raw:p
    }));
    return local.concat(servers,stagedImages(d).map(s=>({
      key:s.key, vm:s.vm, time:s.time, title:s.vm, sub:s.point+" · "+s.stage,
      size:gb(s.bytes), tags:tag("t","Staged VM export"), raw:s
    })));
  }
  if (kind === "vcenter") return inv.b2.vcenter.map((a) => ({ key: a.name, time: a.time, title: "vCenter " + (a.version || ""), sub: when(a.time) + "  " + a.name, size: gb(a.bytes), tags: "", raw: a }));
  if (kind === "repo")
    return inv.mirrors.groups.flatMap((g) => g.repos.map((m) => ({ key: m.path, time: m.fetched || m.last_change || 0, group: g.key, title: m.name, sub: `${g.key} (${g.source}); fetched ${when(m.fetched)}`, size: gb(m.stored_bytes), tags: "", raw: m })));
  if (kind === "ha") return haCommits(d).map((c) => ({ key: c.rev, time: c.time, title: c.rev.slice(0, 8), sub: when(c.time) + "  " + c.subject, size: "", tags: "", raw: c }));
  if (kind === "ca") return inv.ca.map((c) => ({ key: c.file, time: c.time || 0, title: c.file, sub: c.time ? when(c.time) : "", size: gb(c.bytes), tags: "", raw: c }));
  return [];
}

// The latest 400 revisions travel with the inventory. Each earlier page is
// anchored to that same HEAD, including across refreshes and new backups.
let historyPage=null, historyPending=null, historyError="";
const haPending=new Set();
const haFailures=new Map();
function resetHistory() {
  historyPage=null;
  historyPending=null;
  historyError="";
}

function haCommits(d) {
  return historyPage?.commits || d.inventory.ha.commits;
}

async function changeHistory(direction) {
  if (!D || W.kind!=="ha") return;
  const first=historyPage?.first || D.inventory.ha.commits;
  const previous=historyPage?.trail || [];
  if (direction==="first" || (direction==="prev" && previous.length===0)) {
    // The saved preview remains adjacent to older pages if a backup landed in
    // the meantime. Only Latest moves to the new head.
    const pinned=direction==="prev" && first[0]?.rev!==D.inventory.ha.commits[0]?.rev;
    resetHistory();
    if (pinned) historyPage={anchor:first[0].rev,first,commits:first,offset:0,trail:[],next_offset:first.length};
    $("rs-search").value="";
    W.sel.ha=null;
    renderRestore(D);
    $("rs-search").focus();
    return;
  }
  if (historyPending) return;
  const anchor=historyPage?.anchor ?? first[0]?.rev;
  const offset=direction==="prev" ? previous.at(-1) : historyPage ? historyPage.next_offset : first.length;
  if (!anchor || offset==null) return;
  const trail=direction==="prev" ? previous.slice(0,-1) : historyPage?.offset ? [...previous,historyPage.offset] : [];
  const token={};
  historyPending=token;
  historyError="";
  renderRestore(D);
  try {
    const page=await api("/api/ha/history?"+new URLSearchParams({anchor,offset}));
    if (token!==historyPending) return;
    if (page.anchor!==anchor || !Array.isArray(page.commits) || !page.commits.length)
      throw new Error("This page is unavailable. Return to the latest versions.");
    historyPage={...page,first,offset,trail};
    W.sel.ha=page.commits[0].rev;
    $("rs-search").value="";
  } catch(err) {
    if (token===historyPending) historyError=err.message;
  } finally {
    if (token===historyPending) {
      historyPending=null;
      if (W.view==="restore" && W.kind==="ha") {
        renderRestore(D);
        if (!historyError) $("rs-search").focus({preventScroll:true});
      }
    }
  }
}

function paintHistory(d) {
  const ha=d.inventory.ha;
  const pane=$("rs-history");
  pane.hidden=W.kind!=="ha" || (!historyPage && ha.count<=ha.commits.length && !historyError);
  if (pane.hidden) return;
  const position=historyPage?.offset || 0;
  const page=haCommits(d);
  const changed=historyPage && ha.commits[0]?.rev!==historyPage.anchor;
  $("rs-history-first").disabled=!historyPage && !historyPending && !historyError;
  $("rs-history-prev").disabled=!!historyPending || !position;
  $("rs-history-next").disabled=!!historyPending || (historyPage?historyPage.next_offset==null:!ha.commits.length);
  $("rs-page").textContent=historyError || (historyPending ? "Loading versions…" :
    !page.length ? "No versions available." : "Versions "+n0(position+1)+"–"+n0(position+page.length)+(changed ? " · Inventory changed. Latest opens current history." : " of "+n0(ha.count)));
}

function restoreFocus(control) {
  if (control.id) return control.id;
  const item=control.dataset;
  if (item.filesStage) return JSON.stringify(["stage",item.filesStage,item.filesVm,item.filesPoint]);
  if (item.rk!=null) return "kind:"+item.rk;
  if (item.rp!=null) return "point:"+item.rp;
  const action=item.ra || item.inst || item.media;
  if (action) return JSON.stringify([action,control.closest("#rs-act")?.dataset.identity]);
  return null;
}

// A server that finds out by itself what it backs up shows the kinds it has something of. One
// whose inventory is written by hand has said what it wants, so there everything stays.
function restoreKindUsed(d,id) {
  const set=d.inventory.monitored, sources=d.infrastructure?.sources || [];
  if (!set || id==="files" || pointsOf(d,id).length) return true;
  const engine=(d.engine?.vms || []).length>0 || sources.some(s=>s.primary);
  return {vm:set.exports,engine,media:engine || sources.some(s=>s.objects?.some(o=>o.job_type==="media" || o.storage_slot)),
    tree:sources.some(s=>s.report),vcenter:set.vcenter,repo:set.mirrors,ha:set.ha,ca:set.ca}[id];
}

function renderRestore(d) {
  if (!W.chosen && d.inventory.monitored && !pointsOf(d,W.kind).length) {
    W.kind=KINDS.find(k=>pointsOf(d,k.id).length)?.id || "files";
    lendGuestFiles(W.kind==="files");
  }
  irRefreshView($("pane-restore"),restoreFocus,$("rs-search"),()=>paintRestore(d));
}

function paintRestore(d) {
  const pane=$("rs-points"), actions=$("rs-act");
  const previous=pane.querySelector(".plist");
  const oldScroll=previous?.scrollTop||0;
  const oldIdentity=actions.dataset.identity;
  const byVm=["engine","files","vm"].includes(W.kind);
  const all=pointsOf(d,W.kind).sort(newestPointFirst);
  const used=KINDS.filter(k=>k.id===W.kind || restoreKindUsed(d,k.id));
  const plans=d.infrastructure?.replication?.plans?.length;
  const quiet=!!d.inventory.monitored && !plans;
  const shown=W.others ? KINDS : used;
  $("rs-others").hidden=used.length===KINDS.length && !quiet;
  $("rs-others").textContent=W.others ? "Show fewer kinds" : "Show other kinds";
  $("rs-others").setAttribute("aria-expanded",String(W.others));
  $("cleanroom").hidden=quiet && !W.others && !$("cleanroom").open;
  const count=k=>k==="ha"?d.inventory.ha.count:k===W.kind?all.length:pointsOf(d,k).length;
  const counts=Object.fromEntries(shown.map(k=>[k.id,n0(count(k.id))]));
  $("rs-kinds").innerHTML=shown.map(k=>`<button type="button" class="kind${W.kind===k.id?" on":""}" aria-pressed="${W.kind===k.id}" data-rk="${k.id}"><span class="ic" aria-hidden="true">${k.ic}</span><span>${esc(k.name)}<small>${esc(k.sub)}</small></span><span class="n">${counts[k.id]}</span></button>`).join("");
  keepSelect("rs-compact", shown.map(k=>option(k.id,k.name+" ("+counts[k.id]+")")).join(""));
  $("rs-compact").value=W.kind;
  const machine=$("rs-machine");
  machine.hidden=!byVm;
  if (byVm) {
    const vms=[...new Set(all.map(p=>p.vm))].sort((a,b)=>a.localeCompare(b));
    if (W.vm && !vms.includes(W.vm)) W.vm="";
    keepSelect("rs-machine",option("",systemPoints(d).length?"All systems":"All VMs")+vms.map(v=>option(v,v)).join(""));
    machine.value=W.vm;
  }
  const search=$("rs-search");
  search.placeholder=W.kind==="ha"?"Search this page":"Search points";
  const query=search.value.trim().toLowerCase();
  const pts=all.filter(p=>(!byVm || !W.vm || W.vm===p.vm) && (!query ||
    [p.title,p.sub,p.key,p.consistency?.label].some(v=>v?.toLowerCase().includes(query))));
  paintHistory(d);
  const key=W.sel[W.kind];
  // Only a deliberate selection or filter change can choose a different
  // recovery point. Losing one during a live refresh clears its actions.
  if (key==null && pts.length) W.sel[W.kind]=pts[0].key;
  const matches=pts.filter(p=>p.key===W.sel[W.kind]);
  const sel=matches.length===1 ? matches[0] : null;
  $("rs-count").textContent=pts.length===all.length?n0(all.length)+" available":n0(pts.length)+" of "+n0(all.length);
  pane.innerHTML=pts.length ? `<div class="plist">${pts.map(p=>`<button type="button" class="prow${p===sel?" on":""}" aria-pressed="${p===sel}" data-rp="${esc(p.key)}">
    <span class="rd" aria-hidden="true"></span>
    <span><b>${esc(p.title)}</b><span>${esc(p.sub)}</span>${p.tags?`<span class="tags">${p.tags}</span>`:""}</span>
    <span class="s">${esc(p.size)}</span></button>`).join("")}</div>`
    : `<div class="calm">${all.length?"No matching recovery points.":"No points available for this type."}</div>`;
  actions.dataset.identity=JSON.stringify([W.kind,sel?.key]);
  actions.innerHTML=sel?actionsFor(d,W.kind,sel):matches.length>1?
    '<p class="ir-warn" role="alert">Multiple records use this identifier. Check the source before proceeding.</p>':
    key!=null?'<p class="ir-warn" role="status">The selected point is no longer available. Choose a recovery point.</p>':
      '<p class="calm">Choose a recovery point.</p>';
  const list=pane.querySelector(".plist");
  if (list) {
    list.scrollTop=oldScroll;
    const row=list.querySelector(".on");
    if (row && (!previous || oldIdentity!==actions.dataset.identity)) {
      list.scrollTop+=row.getBoundingClientRect().top-list.getBoundingClientRect().top;
    }
  }
  if (W.kind==="ha" && !historyPending && sel && !W.haFiles[sel.key] && !haFailures.has(sel.key)) loadHaList(sel.key);
  if (W.kind==="files") {
    $("rs-files").hidden=!sel;
    renderBrowser(d,sel?.key ?? "");
  }
}

function selectRestoreType(kind) {
  if (!D || W.kind===kind) return;
  W.kind=kind;
  W.chosen=true;
  historyPending=null;
  W.vm="";
  $("rs-search").value="";
  lendGuestFiles(W.kind==="files");
  renderRestore(D);
}

$("rs-others").onclick=()=>{
  if (!D) return;
  W.others=!W.others;
  renderRestore(D);
};
$("rs-compact").onchange=e=>selectRestoreType(e.target.value);
$("rs-machine").onchange=e=>{
  W.vm=e.target.value;
  W.sel[W.kind]=null;
  $("rs-search").value="";
  renderRestore(D);
};
$("rs-search").oninput=()=>{
  if (!D) return;
  W.sel[W.kind]=null;
  renderRestore(D);
};
$("rs-history-first").onclick=()=>changeHistory("first");
$("rs-history-prev").onclick=()=>changeHistory("prev");
$("rs-history-next").onclick=()=>changeHistory("next");
$("rp-older").onclick=()=>{
  pick("ha",null);
  go("restore");
  changeHistory("next");
};

function actx(title, text, button, why) {
  return `<div class="actx"><b>${esc(title)}</b><p>${esc(text)}</p>${button}${why ? `<div class="why">${esc(why)}</div>` : ""}</div>`;
}

function ociTargets(d, point) {
  if (!point.in_store) return [];
  return (d.engine?.oci_restore_targets || []).filter(target => target.approved_vms.includes(point.vm));
}

function ociRestoreCard(d, point) {
  const targets = ociTargets(d, point);
  if (!targets.length) return "";
  const existing = $("oci-restore-fields");
  const samePoint = existing?.dataset.snapshot === point.snapshot;
  const priorTarget = samePoint ? $("oci-restore-target")?.value : "";
  const chosen = targets.find(target => target.id === priorTarget) || targets[0];
  const priorName = samePoint ? $("oci-restore-name")?.value || "" : "";
  const choices = targets.map(target => option(target.id, target.label + ", " + target.region, target.id === chosen.id)).join("");
  const fields = `<div id="oci-restore-fields" data-snapshot="${esc(point.snapshot)}"><label>OCI recovery target <select id="oci-restore-target">${choices}</select></label><label>New instance name <input id="oci-restore-name" maxlength="63" value="${esc(priorName)}" placeholder="${esc(chosen.name_prefix)}-vm" autocomplete="off"></label><button class="d" data-ra="oci-restore">Review OCI restore</button></div>`;
  return actx("Restore to Oracle Cloud", "A verified single-disk BIOS Linux image is transferred to OCI and launched on the private recovery subnet. Transfer, storage, and compute can incur charges.", fields);
}

function actionsFor(d, kind, p) {
  const note = p.consistency ? `<span class="point-note">${esc(p.consistency.note)}</span>` : "";
  const head = `<div class="selbox"><b>${esc(p.title)}</b><span>${esc(p.sub)}${p.size ? ", " + esc(p.size) : ""}</span>${note}</div>`;
  const r = p.raw;
  const btn = (a, label, cls, off) => `<button class="${cls || ""}" data-ra="${a}"${off ? ` disabled title="${esc(off)}"` : ""}>${esc(label)}</button>`;
  let body = "";
  if (kind === "vm") {
    if (vmTransferLabel(r)) return head + `<p class="calm" role="status">${esc(vmTransferLabel(r))}. Recovery actions become available after inventory confirms the export.</p>`;
    const inc = r.complete ? "" : "Only complete points can be staged or deployed.";
    const copies=stagedImages(d).filter(s=>s.vm===r.vm && s.point===r.point);
    body =
      actx("Verify", "Check every file the .ovf names is in B2 with a size, and that each disk decrypts to a VMDK header. Changes nothing.", btn("verify", "Verify point", "g")) +
      actx("Stage to the backup disk", "Download and verify the encrypted VM export from B2. Browse individual files from the staged copy without deploying the VM.", btn("stage", "Stage", "", inc || null), inc) +
      copies.map(s=>actx("Browse staged copy",s.stage+" · "+s.disks.length+" "+(s.disks.length===1?"disk":"disks")+" · Read-only",stageButton(s))).join("") +
      actx("Deploy to ESXi", `Import as a new, powered-off VM named ${r.vm}-restored-${r.point} beside the original, on its host and datastore. The original is not touched. You type the new name to confirm.`, btn("deploy", "Deploy to ESXi", "d", d.deploy_disabled || inc || null), d.deploy_disabled ? "Deploy is off: " + d.deploy_disabled : inc);
  } else if (kind==="media") {
    body=snapshotTools(r);
  } else if (kind==="tree") {
    const s=r.source;
    const disabled=!s.control?"A workstation control channel is required.":!s.status?.fresh || s.status.busy?"Wait for a current, idle workstation report.":null;
    const rollup=workstationRollupReady(s,r.point.run) ? btn("tree-rollup","Roll up","g") : "";
    body=`<div class="actx rollup-facts">${ivFacts(workstationRollupFacts(r.point,d.now))}${rollup}</div>`+
      actx("Stage files","Restore selected files into a separate private directory on this workstation.",btn("tree","Choose files","",disabled),disabled);
  } else if (kind === "engine") {
    const inst = instantOf(d, r.vm);
    const busy = instantBusy(d, r.vm);
    const rollup = engineRollupActionLabel(r,d.now);
    const rollupBody = rollup ? `<div class="actx rollup-facts">${ivFacts(engineRollupFacts(r,d.now))}${btn("rollup",rollup,"g")}</div>` : "";
    const instBody = inst
      ? actx("Instant recovery", instantDescription(inst), inst.run===r.run ? instantButtons(d,r.vm) : '<p class="calm">Open that run in VM backups to manage its recovery.</p>')
      : actx("Instant recovery", `Run ${r.vm} straight from this snapshot in about half a minute, isolated, while the backup stays read-only. Keep it afterwards to move it onto a host datastore while it runs.`, `<button data-inst="start" data-vm="${esc(r.vm)}" data-snap="${esc(r.snapshot)}"${busy ? " disabled" : ""}>Run from backup</button>`);
    body =
      actx("Verify", "Restore every file of the snapshot to a hash and compare it with the hash recorded when it was read. About a minute per 40 GB. Changes nothing.", btn("everify", "Verify snapshot", "g")) +
      actx("Boot check", `Test ${r.snapshot} on the isolated network. Check for a VMware Tools heartbeat, then remove the temporary VM.`, btn("boot", "Boot check", "")) +
      actx("Single files", "Mount this snapshot read-only and browse its guest file system.", `<button data-ra="files">Browse files</button>`) +
      rollupBody + instBody + snapshotTools(r) + ociRestoreCard(d, r) +
      actx("Restore to ESXi", `Write this snapshot to the host's datastore as a new VM named ${r.vm}-restored-<time>, powered off, its network card on airgap-isolated. Every disk is read back against the snapshot. The original is not touched. About a minute per 40 GB.`, btn("erestore", "Restore to ESXi", "d"));
  } else if (kind === "files") {
    const note=r.server ? "Open its folders below, then download the files you need."
      : r.stage
      ? "Choose a disk below. Each request opens the staged copy read-only and releases it automatically."
      : "Choose a disk below. Mounting can take 30 seconds. Unmount when finished so cleanup can run.";
    body=actx(r.server?"Files of this server":"Guest file system",note,`<button data-ra="browse" class="g">${r.server?"Browse files":"Choose disk"}</button>`);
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
    const files=W.haFiles[p.key], failure=!historyPending && haFailures.get(p.key);
    const cur=W.haFile[p.key] || "";
    const reason=historyPending ? "Loading versions…" : failure || (files ? (files.length ? "" : "No eligible files in this version.") : "Loading file list…");
    const list=reason ? '<p class="calm" role="status">'+esc(reason)+'</p>'+(failure?btn("retry","Retry file list","g"):"")
      : `<select id="rs-hafile" aria-label="File from this version">${files.map(f=>option(f,f,f===cur)).join("")}</select>`;
    body =
      `<div class="actx"><b>File</b>${list}</div>` +
      actx("Diff with live", "Compare this version with the live file in Home Assistant. Changes nothing.", btn("hdiff","Diff with live","g",reason)) +
      actx("Roll back the file", "Airgap copies the live file to /homeassistant/.airgap-rollback/ first and runs ha core check after replacement. Type the path to confirm.",btn("hroll","Roll back file","d",reason));
  } else if (kind === "ca") {
    body = actx("Download", "Prepare the certificate manager backup for download; the link appears when it is ready.", btn("ca", "Download", ""));
  }
  const type=kind==="files"?(r.server?"native":r.stage?"vm":"engine"):kind;
  const key=kind==="files" && r.stage ? r.vm+"|"+r.point : p.key;
  const mine=d.actions.filter(a=>a.recovery_point?.kind===type && a.recovery_point.key===key).slice(0,4);
  const tagOf = { ok: "t", failed: "x", running: "a", queued: "g" };
  const recent = mine.length
    ? `<h3>Recent requests for this point</h3>` + mine.map((a) => `<div style="font-size:12px;margin-bottom:6px"><span class="tag ${tagOf[a.state] || "g"}">${esc(a.state)}</span> ${esc(a.summary)} <span class="calm" style="font-size:11px">${esc(when(a.requested_at))}</span>${a.download && a.state === "ok" ? ` <a class="dl" href="/api/download/${esc(a.id)}">download</a>` : ""}<div class="calm" style="font-size:11px">${esc(a.message || "")}</div></div>`).join("")
    : "";
  return head + `<div class="acts">${body}</div>` + recent;
}

async function loadHaList(rev) {
  if (haPending.has(rev)) return;
  haPending.add(rev);
  haFailures.delete(rev);
  try {
    const files=await api("/api/ha/files?rev="+encodeURIComponent(rev));
    if (!Array.isArray(files) || files.some(f=>typeof f!=="string")) throw new Error("The file list could not be read.");
    W.haFiles[rev]=files;
    if (!files.includes(W.haFile[rev])) W.haFile[rev]=files.includes("configuration.yaml") ? "configuration.yaml" : files[0] || "";
    // Keep file lists for recent choices only. They may contain thousands of paths.
    const older=Object.keys(W.haFiles).filter(id=>id!==W.sel.ha);
    for (const id of older.slice(0,-4)) { delete W.haFiles[id]; delete W.haFile[id]; }
  } catch(e) {
    haFailures.set(rev,e.message);
  } finally {
    haPending.delete(rev);
  }
  if (W.view==="restore" && W.kind==="ha" && W.sel.ha===rev) renderRestore(D);
}

function restoreAction(a) {
  if (W.kind==="ha" && historyPending) return;
  const matching=pointsOf(D, W.kind).filter(x=>x.key===W.sel[W.kind]);
  if (matching.length!==1 || $("rs-act").dataset.identity!==JSON.stringify([W.kind,W.sel[W.kind]])) {
    toast("The selection changed. Choose a recovery point again.",true);
    return;
  }
  const p=matching[0];
  if (a==="retry" && W.kind==="ha") return loadHaList(p.key);
  const r = p.raw;
  if (a === "verify" || a === "stage" || a === "deploy") return vmActions(r.vm, r.point)[a]();
  if (a === "everify") return engineClick({ dataset: { eng: "verify", snap: r.snapshot } });
  if (a === "rollup" && W.kind==="engine") return engineRollupDialog(r.snapshot);
  if(a==="tree")return workstationAction(r.source,"restore",r.point);
  if(a==="tree-rollup" && W.kind==="tree") return workstationRollup(r.source,r.point.run);
  if (a === "oci-restore" && W.kind === "engine") {
    const selection = $("oci-restore-target")?.value;
    const target = ociTargets(D, r).find(choice => choice.id === selection);
    const name = $("oci-restore-name")?.value.trim() || "";
    if (!target || !/^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/.test(name) ||
        !name.startsWith(target.name_prefix + "-") || name === r.vm.toLowerCase()) {
      toast("Choose an enabled target and a distinct instance name with its recovery prefix.", true);
      return;
    }
    return act({kind: "engine-restore-oci", snapshot: r.snapshot, target: target.id, name, revision: target.revision},
      "Restore to Oracle Cloud",
      `Transfer ${r.snapshot} to ${target.label} in ${target.region} and start ${name} on its private recovery subnet. Transfer, storage, and compute can incur charges.`,
      `RESTORE ${name} TO ${target.id}`, {ok: "Restore to OCI", no: "Cancel"});
  }
  if (a === "erestore") return act({ kind: "engine-restore", snapshot: r.snapshot }, "Restore to ESXi", `Restore ${r.snapshot} as a new VM ${r.vm}-restored-<time>: powered off, its network card on airgap-isolated, beside the original, which is not touched. Every disk is read back against the snapshot.`, null, { ok: "Restore", no: "Cancel" });
  if (a === "boot") return engineClick({ dataset: { eng: "boot", vm: r.vm, snap:r.snapshot } });
  if (a === "files") {
    pick("files", r.snapshot, r.vm);
    setView("restore");
    return;
  }
  if (a === "browse") {
    renderBrowser(D,p.key);
    showBrowser(r);
    return;
  }
  if (a === "vverify") return act({ kind: "verify-vcenter", archive: r.name }, "Verify vCenter archive", `Check ${r.name} is in B2 and decrypts.`);
  if (a === "vstage") return act({ kind: "stage-vcenter", archive: r.name }, "Stage vCenter archive", `Pull ${r.name} and decrypt it to the backup disk with the restore steps.`);
  if (a === "bundle") return act({ kind: "bundle", mirror: r.path }, "Repository bundle", `Make a git bundle of ${r.path}; a download link appears when it is ready.`);
  if (a === "fsck") return act({ kind: "verify-mirror", mirror: r.path }, "Check mirror", `Run git fsck on ${r.path}.`);
  if (a === "push") return pushForge(r.path);
  const file = W.haFile[r.rev];
  if (W.kind==="ha" && (!W.haFiles[r.rev]?.includes(file) || file!==$("rs-hafile")?.value)) {
    toast("Choose a file from the selected version.",true);
    return;
  }
  if (a === "hdiff" && file) return act({ kind: "ha-diff", rev: r.rev, path: file }, "Diff with live", `Compare ${file} at ${r.rev.slice(0, 8)} with the live file on Home Assistant.`);
  if (a === "hroll" && file) return act({ kind: "ha-rollback", rev: r.rev, path: file }, "Roll back a Home Assistant file", `Replace /homeassistant/${file} with version ${r.rev.slice(0, 8)}. The live file is copied to /homeassistant/.airgap-rollback/ first, then ha core check runs.`, file);
  if (a === "ca") return act({ kind: "ca-download", file: r.file }, "Root CA backup", `Prepare ${r.file} for download.`);
}

$("ws").addEventListener("click", (ev) => {
  const t = ev.target.closest("button");
  if (!t || t.disabled) return;
  if (t.dataset.rk) {
    selectRestoreType(t.dataset.rk);
  } else if (t.dataset.rp) {
    W.sel[W.kind]=t.dataset.rp;
    renderRestore(D);
    if (window.matchMedia("(max-width:1100px)").matches) {
      $("rs-how").focus({preventScroll:true});
      $("rs-how").scrollIntoView({block:"start"});
    }
  } else if (t.dataset.ra) restoreAction(t.dataset.ra);
  else if (t.dataset.wsb === "engine") {
    const vm = t.dataset.vm;
    manualVmBackup(vm,{kind:"engine-backup",vm});
  }
});
$("ws").addEventListener("change", (ev) => {
  if (ev.target.id === "rs-hafile") W.haFile[W.sel.ha] = ev.target.value;
});

setView(...currentRoute());
