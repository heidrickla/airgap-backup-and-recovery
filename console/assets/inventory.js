// Infrastructure is independent of the recovery-point index. Source-scoped IDs
// keep imported names from being used as authority for a backup.
const IV = { scope: "", selected: "", folded: new Set(), page: 0, point: "", detailFromButton: false, busy: false, rows: [], tree: new Map() };
const PLATFORMS = {vcenter:"VMware vCenter", esxi:"Standalone ESXi", server:"Physical server or workstation", docker:"Docker", proxmox:"Proxmox VE", hyperv:"Microsoft Hyper-V", storage:"Storage", cloud:"AWS, Azure and Google Cloud", tenant:"Cloud Director, Morpheus and VCF", export:"Vendor exports and file shares"};
const OBJECTS = {vm:"Virtual machine", template:"Template", datacenter:"Datacenter", cluster:"Cluster", node:"Node", host:"Host", server:"Server", container:"Container", volume:"Storage volume", database:"Database", application:"Application", share:"File share or object store"};
const WORKLOADS = new Set(["vm", "server", "container", "template", "volume", "database", "application", "share"]);
const managedPlatform = platform => ["cloud","export","tenant"].includes(platform);
const PAGE_SIZE = 8;
const LIST_LIMIT = 50;
const KUBERNETES_POINT_FORMAT = "Kubernetes configuration and CSI snapshot references";
const irOptions = (pairs) => pairs.map(([v,t]) => `<option value="${esc(v)}">${esc(t)}</option>`).join("");
const irField = (id,label,options) => `<label>${esc(label)}<select id="${id}" required>${irOptions(options)}</select></label>`;
const irIcon = (kind) => {
  const paths = {
    vm:"M3 4h18v13H3zM8 21h8m-4-4v4M8 8h8v5H8z", template:"M6 3h8l5 5v13H6zM14 3v6h5M9 13h6m-6 4h4",
    container:"M3 7l9-5 9 5v10l-9 5-9-5zM3 7l9 5 9-5M12 12v10M7.5 4.5l9 5",
    more:"M9 5l7 7-7 7", cluster:"M9 2h6v6H9zM2 16h6v6H2zM16 16h6v6h-6zM12 8v4M5 16v-4h14v4",
    host:"M3 4h18v6H3zM3 14h18v6H3zM6 7h1m-1 10h1M12 7h6m-6 10h6",
    datacenter:"M4 21V3h10v18m0-12h6v12M2 21h20M8 7h2m-2 4h2m-2 4h2", all:"M3 3h7v7H3zM14 3h7v7h-7zM3 14h7v7H3zM14 14h7v7h-7z"
  };
  return `<svg class="ir-icon" viewBox="0 0 24 24" stroke="currentColor" fill="none" stroke-width="1.6" stroke-linejoin="round" stroke-linecap="round" aria-hidden="true"><path d="${paths[kind] || paths.host}"/></svg>`;
};

// Keep in-progress forms outside the polling regions. Hand each submitter its
// exact selection rather than looking up the newly focused row on submit.
function irDialog(title, fields, label, submit) {
  const dlg = $("ir-dialog");
  $("ir-title").textContent = title;
  $("ir-fields").innerHTML = fields;
  $("ir-error").replaceChildren();
  $("ir-ok").textContent = label;
  $("ir-ok").disabled = false;
  $("ir-ok").hidden = !submit;
  $("ir-cancel").textContent = submit ? "Cancel" : "Close";
  if (!("commandForElement" in HTMLButtonElement.prototype)) {
    $("ir-cancel").onclick = () => dlg.close();
  }
  $("ir-form").onsubmit = (e) => {
    e.preventDefault();
    if (!submit || $("ir-ok").disabled) return;
    try {
      const next = submit();
      dlg.close();
      if (next) next();
    } catch(err) {
      $("ir-error").textContent = err.message;
    }
  };
  dlg.showModal();
}

const IR_REFRESH = new WeakMap();

function irRefreshView(view, keyFor, fallback, paint) {
  const dialog = document.querySelector("dialog[open]");
  if (dialog) {
    // An open dialog's focus return target belongs to the existing view.
    const pending = IR_REFRESH.get(view);
    if (pending?.dialog === dialog) {
      pending.paint = paint;
      return;
    }
    const refresh = {dialog,paint};
    IR_REFRESH.set(view,refresh);
    dialog.addEventListener("close", () => {
      if (IR_REFRESH.get(view) !== refresh) return;
      IR_REFRESH.delete(view);
      if (!view.hidden) irRefreshView(view,keyFor,fallback,refresh.paint);
    }, {once:true});
    return;
  }
  IR_REFRESH.delete(view);
  const active = document.activeElement;
  const key = view.contains(active) ? keyFor(active) : null;
  paint();
  if (key == null || document.activeElement === active) return;
  const controls = [...view.querySelectorAll("button:not(:disabled),a[href],input:not(:disabled),select:not(:disabled),summary,[tabindex]")];
  const next = controls.find(control => keyFor(control) === key && control.getClientRects().length);
  (next || fallback).focus({preventScroll:true});
}

function manualVmBackup(vm, action, source) {
  const transport = [["auto","Automatic"],["vadp","VMware snapshot (VADP)"],["clone","Clone"]];
  const via = [["auto","Automatic"],["hotadd","HotAdd proxy"],["nbdssl","NBDSSL"],["http","HTTP reader"]];
  irDialog("Back up " + vm,
    `<p>${esc(source || "Main vCenter")} · Run once with the selected settings. Scheduled backups stay unchanged.</p>` +
    irField("ir-transport","Backup transport",transport) + irField("ir-via","Disk reader",via) +
    '<label><input id="ir-full" type="checkbox"> Record whole-disk hashes for a later verification</label>',
    "Review backup", () => {
      const options={transport:$("ir-transport").value, read:$("ir-via").value, verify_full:$("ir-full").checked};
      const summary=`Back up ${vm} on ${source || "the main vCenter"} using ${options.transport} transport${options.transport==="clone"?"":" and the "+options.read+" reader"}${options.verify_full?" with full verification":""}. This starts a single backup.`;
      return () => act({...action,options}, "Back up now", summary, null, {ok:"Start backup"});
    });
  $("ir-transport").onchange = () => {
    $("ir-via").disabled = $("ir-transport").value === "clone";
    $("ir-full").disabled=$("ir-via").disabled;
    if ($("ir-via").disabled) { $("ir-via").value = "auto"; $("ir-full").checked=false; }
  };
}

function inventoryAdd() {
  const choices = D.infrastructure?.choices || [];
  irDialog("Add server",
    irField("iv-platform","Platform",Object.entries(PLATFORMS).filter(([id])=>id!=="storage")) +
    irField("iv-connection","Connection",[]) +
    '<div id="iv-new"><label>Hostname or IP address<input required id="iv-address" type="text" maxlength="255" placeholder="server.example.org"></label>' +
    '<label>Short name<input required id="iv-id" type="text" maxlength="64" placeholder="east-office" aria-describedby="iv-id-help"></label>' +
    '<small id="iv-id-help">What the settings on the backup server call this connection, such as east-office (its connection ID). Airgap suggests one from the address.</small></div>' +
    '<label>Display name<input required id="iv-label" type="text" maxlength="96" placeholder="Office desktop"></label><p id="iv-help"></p>' +
    '<div><button id="iv-probe" class="g" type="button" hidden>Check connection</button><p id="iv-probe-status" role="status" hidden></p></div>',
    "Import inventory", () => {
      const label = $("iv-label").value.trim(), choice=$("iv-connection").value;
      const action = choice === "@new"
        ? {kind:"inventory-register",connection:$("iv-id").value.trim(),platform:$("iv-platform").value,address:$("iv-address").value.trim(),label}
        : {kind:"inventory-add",connection:choice,label};
      if (!label) throw new Error("Choose a display name.");
      return () => inventoryChange(action);
    });
  const connection = $("iv-connection"), probe = $("iv-probe"), status = $("iv-probe-status");
  const current = () => choices.find(choice=>choice.id===connection.value);
  const update = () => {
    const selected = current();
    const provisioned = managedPlatform($("iv-platform").value);
    $("iv-new").hidden = !!selected || provisioned;
    $("iv-id").disabled = $("iv-address").disabled = !!selected || provisioned;
    $("ir-ok").disabled = provisioned && !selected;
    $("iv-label").value = selected?.label || "";
    $("ir-ok").textContent = selected || provisioned ? "Import inventory" : "Register server";
    $("iv-help").textContent = selected
      ? selected.protection_hint || "Imported workloads need a compatible backup route before they can be protected."
      : provisioned ? "No unused connection is ready. Configure an account and its workload IDs under console.inventory_connections on the backup server. Keep credentials there."
      : "This saves the address. Discovery waits for a matching connection in the backup server’s site configuration. Keep credentials on that server.";
    probe.hidden = !selected;
    status.hidden = true;
    status.textContent = "";
  };
  const change = () => {
    const ready = choices.filter(c=>c.platform===$("iv-platform").value);
    const managed=managedPlatform($("iv-platform").value);
    const options=ready.map(c=>[c.id, c.scope ? c.address+" · "+c.scope : c.address]);
    if (!managed) options.push(["@new","New address"]);
    $("iv-connection").innerHTML = irOptions(options.length ? options : [["","No available connections"]]);
    $("iv-connection").disabled=!options.length;
    update();
  };
  $("iv-platform").onchange=change;
  $("iv-connection").onchange=update;
  $("iv-platform").value=choices[0]?.platform || "server";
  $("iv-address").onchange=()=>{
    const host=$("iv-address").value.trim();
    if (!$("iv-id").value) $("iv-id").value=(host.replace(/[^a-z0-9.-]+/gi,"-").replace(/^[^a-z0-9]+/i,"")).slice(0,64);
    if (!$("iv-label").value) $("iv-label").value=host.slice(0,96);
  };
  probe.onclick = async () => {
    const selected = current();
    if (!selected || probe.getAttribute("aria-disabled") === "true") return;
    probe.setAttribute("aria-disabled","true");
    try {
      const closed = new Promise(resolve=>$("dlg").addEventListener("close",resolve,{once:true}));
      const agreed = await ask("Check inventory connection",
        `Read inventory from ${selected.address} using the configured connection. This checks discovery and backup mappings without importing or running a backup.`,
        null,{ok:"Check connection"});
      await closed;
      if (!agreed || !connection.isConnected || !$("ir-dialog").open || current() !== selected) return;
      status.hidden = false;
      status.textContent = "Checking connection…";
      const result = await runAndWait({kind:"inventory-probe",connection:selected.id});
      if (current() === selected && status.isConnected) {
        status.textContent = result.message || (result.state === "ok" ? "Connection check completed." : "Connection check failed.");
      }
    } catch (error) {
      if (current() === selected && status.isConnected) status.textContent = error.message;
    } finally {
      probe.removeAttribute("aria-disabled");
    }
  };
  change();
}

function ivNotice(message,bad=false) {
  const note=$("iv-notice");
  note.textContent=message;
  note.classList.toggle("ir-warn",bad);
  note.hidden=!message;
}

async function inventoryChange(action) {
  if (IV.busy) return;
  if (action.kind==="inventory-remove") {
    const typed = await ask("Remove server",`Remove ${action.confirm} and its inventory entries? Existing backups, schedules and site settings will remain.`,action.confirm,{ok:"Remove"});
    if (typed!==action.confirm) return;
  }
  IV.busy=true;
  $("iv-add").disabled=true;
  ivNotice(action.kind==="inventory-remove"?"Removing the inventory entry…":"Updating inventory…");
  try {
    const result = await runAndWait(action);
    if (result.state!=="ok") throw new Error(result.message || "Inventory update failed.");
    if (action.connection || action.kind==="storage-add") {
      IV.scope=result.id;
      $("iv-search").value="";
      $("iv-filter").value="all";
    }
    if (action.kind==="inventory-remove") IV.scope="";
    if (action.kind!=="inventory-rescan") { IV.selected=""; IV.page=0; }
    ivNotice(result.message || "Inventory updated.");
  } catch(e) {
    ivNotice(e.message,true);
  } finally {
    IV.busy=false;
    $("iv-add").disabled=false;
    await load();
  }
}

function ivState(src,obj) {
  if (src.report) return !src.status?.fresh?"No recent status":src.status.busy?"Backing up":"Idle";
  if (!src.current) return "Stale";
  const value=obj.state;
  if (value==="available") return "Available";
  if (value==="missing") return "Missing";
  return ({poweredOn:"Powered on",poweredOff:"Powered off",running:"Running",connected:"Connected",stopped:"Stopped",suspended:"Suspended",inaccessible:"Inaccessible"})[value] || value || "Unknown";
}

function ivIndex(d) {
  const tree=new Map(), rows=[], points=new Map();
  const protection=ivProtectionIndex(d);
  const native=new Map();
  for (const p of ivNativePoints(d)) {
    const key=jobKey(p.source,p.object);
    if (!native.has(key)) native.set(key,[]);
    native.get(key).push(p);
  }
  for (const point of pointsOf(d,"engine")) {
    const identity = point.raw.vmware_identity;
    if (!identity?.instance || !identity.object || !identity.identity) continue;
    const key = JSON.stringify([identity.instance,identity.object,identity.identity]);
    if (!points.has(key)) points.set(key,[]);
    points.get(key).push({...point,kind:"engine"});
  }
  for (const group of points.values()) group.sort((a,b)=>b.time-a.time);
  const media=pointsOf(d,"media");
  const sources=(d.infrastructure?.sources || []).toSorted((a,b)=>a.label.localeCompare(b.label));
  for (const src of sources) {
    const parent = {key:src.id, name:src.label,src,children:[],count:0,kind:"source"};
    tree.set(src.id,parent);
    for (const o of src.objects) {
      const key=src.id+"|"+o.id, workload=WORKLOADS.has(o.kind);
      // The reporter timestamps the commit. Recovery and retention use the original capture.
      const ordinary = src.report ? (src.status?.points || [])
        .map(pt=>({...pt,key:pt.run,kind:"tree",time:workstationRunTime(pt.run)})).sort(newestPointFirst)
        : o.storage_slot ? media.filter(pt=>pt.title===o.storage_slot || src.previous_slots?.includes(pt.title)).map(pt=>({...pt,kind:"media",prior:pt.title!==o.storage_slot}))
        : src.platform === "vcenter" && src.primary && src.instance && o.identity
          ? points.get(JSON.stringify([src.instance.toLowerCase(),o.id,o.identity.toLowerCase()])) || []
          : [];
      const identity=o.identity || (src.platform==="docker" ? o.id : null);
      const nativeHistory=identity
        ? (native.get(jobKey(src.id,o.id)) || []).filter(p=>p.platform===src.platform && p.identity===identity && p.instance===(src.instance ?? null))
        : [];
      const history=nativeHistory.length ? ordinary.concat(nativeHistory).sort(newestPointFirst) : ordinary;
      const displayName=o.display_name || o.name;
      const row={key,obj:o,src,kind:o.kind,name:o.name,displayName,history,workload,state:ivState(src,o),children:[],count:0};
      protection(row);
      tree.set(key,row);
      rows.push(row);
    }
    for (const o of src.objects) {
      const row=tree.get(src.id+"|"+o.id);
      row.up=tree.get(src.id+"|"+o.parent) || parent;
      row.up.children.push(row);
    }
  }
  for (const r of rows) {
    r.ancestors=[];
    for(let p=r.up;p && r.ancestors.length<10;p=p.up) {
      r.ancestors.unshift(p);
      if(r.workload && r.kind!=="template") p.count++;
    }
  }
  IV.tree=tree;
  IV.rows=rows.sort((a,b)=>a.displayName.localeCompare(b.displayName,undefined,{numeric:true}) || a.key.localeCompare(b.key));
  return sources;
}

function ivBranch(node,depth=0) {
  const {key,name,children,kind,count,src}=node;
  const group=children.filter(n=>!n.workload),open=!IV.folded.has(key);
  const opt=group.length
    ? `<button class="iv-exp" data-fold="${esc(key)}" aria-label="${open?"Collapse":"Expand"} ${esc(name)}" aria-expanded="${open}">${irIcon("more")}</button>`
    : '<span class="iv-exp"></span>';
  const warn=kind==="source" && (!src.current || (src.report && !src.status?.fresh));
  return `<div class="iv-branch${key===IV.scope?" current":""}" style="padding-left:${depth*10}px">
    ${opt}<button data-scope="${esc(key)}" title="${esc(name)}" aria-pressed="${key===IV.scope}">${irIcon(kind)}<span>${esc(name)}</span>
    <small${warn?' class="ir-amber" title="Check source status"':""}>${warn?"Check":count}</small></button></div>`+
    (open ? group.map(n=>ivBranch(n,depth+1)).join("") : "");
}

function ivConnectionHelp(s) {
  if (managedPlatform(s.platform)) return "<p>Check the account, tenant and workload IDs under console.inventory_connections on the backup server. Then rescan.</p>";
  const vmware=s.platform==="vcenter"||s.platform==="esxi";
  const example={platform:s.platform,address:s.address,...(vmware?{credential:"VCENTER_SITE",ca_bundle:"/etc/airgap/site-ca.pem"}:{ssh:s.connection})};
  return `<details><summary>Connection setup</summary><p>On the backup server, add this example under <code>console.inventory_connections</code> in <code>/etc/airgap/site.json</code>. ${vmware?"Use a dedicated VMware account and trusted certificates.":"Set the SSH name to a host entry in <code>/etc/airgap/inventory_ssh_config</code> with a verified host key."} Then choose Rescan.</p><pre>${esc(JSON.stringify({[s.connection]:example},null,2))}</pre></details>`;
}

function ivSource(scope, sources) {
  const s=scope?.src;
  if (!s) {
    const issues=sources.filter(src=>!src.current || (src.report && !src.status?.fresh));
    const note=issues.length
      ? `<span class="ir-amber">Check ${issues.map(src=>esc(src.label)).join(", ")}</span>`
      : sources.length ? "" : "Add a server to begin discovery.";
    return `<h2>All sources</h2>${note?`<small>${note}</small>`:""}`;
  }
  return `<div class="ir-row"><h2>${esc(scope.name)}</h2>
    <div class="infra-tools"><button data-iv="scan" class="g"${!s.available || IV.busy?" disabled":""}>Rescan</button>
    ${scope.obj?"":'<button data-iv="remove" class="g">Remove</button>'}</div></div>
    <small>${esc(PLATFORMS[s.platform])} · ${esc(s.address)} · ${s.report ? "Reported "+esc(when(s.status?.observed_at)) : "Imported "+esc(when(s.scanned))}</small>
    ${!scope.obj && s.coverage?.workloads ? `<p>${esc(s.coverage.bound)} of ${esc(s.coverage.workloads)} systems have a backup route.${s.current && s.coverage.available < s.coverage.bound ? ` ${esc(s.coverage.available)} currently available.` : ""}</p>` : ""}
    ${s.current?"":`<p class="ir-warn">${esc(s.error || (s.scanned?"Inventory is stale. Rescan before running a backup.":"Ready for first scan."))}</p>`}
    ${s.warning?`<p class="ir-warn">${esc(s.warning.text)}</p>`:""}
    ${s.available?"":ivConnectionHelp(s)}`;
}

function ivSearchRows() {
  const search=$("iv-search").value.trim().toLowerCase(), filter=$("iv-filter").value;
  return IV.rows.filter(r=>{
    if (IV.scope && !r.ancestors.some(p=>p.key===IV.scope)) return false;
    if (!r.workload && filter!=="objects") return false;
    if (r.kind==="template" && !["objects","template"].includes(filter)) return false;
    if (OBJECTS[filter] && r.kind!==filter) return false;
    const b=r.backup;
    if (filter==="with" && !b.knownPoint || filter==="without" && (b.knownPoint || r.kind==="template")) return false;
    if (filter==="limited" && !b.limited || filter==="assigned" && (!b.assigned || b.knownPoint)) return false;
    if (filter==="check" && b.tone!=="ir-amber") return false;
    if (filter==="inaccessible" && r.obj.state!=="inaccessible") return false;
    return !search || b.search.includes(search) || [r.displayName,r.name,r.obj.id,r.obj.address,r.obj.os,r.src.address,r.state,...r.ancestors.map(p=>p.name)].some(v=>v && v.toLowerCase().includes(search));
  });
}

function ivPointTime(point, seconds=point.time) {
  if (seconds===null || !Number.isFinite(seconds)) return "Capture time unknown";
  if (point.platform!=="cloud") return when(seconds);
  // Show the same date as the provider, even across local midnight.
  const date=new Date(seconds*1000);
  return Number.isFinite(date.getTime())
    ? date.toISOString().slice(0,19).replace("T"," ")+" UTC" : "Capture time unknown";
}

function ivTableRow(r) {
  const current=IV.selected===r.key;
  const good=["Powered on","Running","Idle","Connected","Backing up","Available"].includes(r.state);
  const tone=good?"ir-good":["Inaccessible","Missing"].includes(r.state)?"ir-amber":"";
  const recent=r.history[0];
  const location=r.up?.name || r.src.label;
  const {buttons}=ivActions(r);
  const menu=rowActionMenu("Actions for "+r.displayName, buttons+ivRecoveryButtons(r,recent,true));
  return `<div data-menu-row="${esc(r.key)}" data-menu-point="${esc(recent?.key)}" data-menu-point-kind="${esc(recent?.kind)}">
    <button class="${current?"current":""}" data-row="${esc(r.key)}" aria-pressed="${current}">
    <span class="iv-id">${irIcon(r.kind)}<span><b>${esc(r.displayName)}</b><small>${esc(OBJECTS[r.kind])} · ${esc(location)}</small></span></span>
    <span class="ir-state ${tone}">${esc(r.state)}</span>
    ${ivBackupCells(r)}
    </button>${menu}</div>`;
}

function ivFacts(pairs) {
  return `<dl>${pairs.filter(([,value])=>value!=null && value!=="").map(([k,v])=>`<dt>${esc(k)}</dt><dd>${esc(v)}</dd>`).join("")}</dl>`;
}

function ivActions(r) {
  const s=r.src,o=r.obj;
  const busy = D.actions.some(a=>["queued","running"].includes(a.state) && a.kind==="inventory-backup" && a.summary==="back up inventory object "+o.id);
  const info=o.engine_vm && vmInfo(D,o.engine_vm);
  const btn=(id,title,disabled=false,style="")=>`<button data-iv="${id}" class="${style}"${disabled?" disabled":""}>${title}</button>`;
  let buttons="", note="";
  if (!r.workload) buttons+=btn("children","View workloads");
  if (s.report) {
    const locked = !s.control || !s.status?.fresh || s.status.busy;
    buttons+=btn("tree-backup","Back up now",locked,"ir-primary")+
      btn("tree-full","Start independent backup",!workstationFullReady(s,s.status?.full_after))+
      btn("tree-scrub","Scrub latest",locked);
    if (!s.control) note="Status only. Enroll a workstation control channel to start backups, scrub data and stage restores.";
    else if (locked) note="Waiting for a current, idle workstation report.";
    else if (!s.status?.full_requests) note="Upgrade the workstation receiver to start an independent backup.";
    else if (!s.status.full_after) note="An independent backup needs a reported committed recovery point.";
  } else if (o.backup_token) {
    buttons+=btn("backup",busy?"Requested":o.records_existing?"Record point":"Back up now",busy,"ir-primary");
  } else if (!s.current) note="Rescan this source before starting a backup.";
  else if (o.job_type && o.job_available === false) note="This workload or its host is offline. Its backup route remains assigned.";
  else if (r.workload) note=r.kind==="template"?"This template is listed for reference.":o.access?.message || (s.primary
      ?"A VM needs a name of its own, with ordinary characters, before Airgap can back it up."
      :"Register a backup service for this workload on the backup server.");
  if (o.selection && D.protection?.admin) {
    buttons+=btn("access","Backup access");
    if (o.job_type) buttons+=btn("membership","Manage jobs");
    if (o.volume_revision) buttons+=btn("replace","Replace source");
  }
  if (o.engine_vm && s.current && r.history.some(p=>p.kind==="engine")) {
    buttons+=btn("boot","Boot check")+btn("ready","KVM readiness");
  }
  if (info && s.current && (D.engine?.vms || []).includes(o.engine_vm)) buttons+=cbtControl(D,o.engine_vm,info.cbt);
  if (D.maintenance?.some(m=>m.task.vm===o.engine_vm && o.engine_vm)) buttons+=btn("guard","Check restore guard");
  const host=r.obj.name;
  if (s.primary && o.kind==="host" && D.maintenance?.some(m=>m.task.host===host)) buttons+=btn("proxy","Manage proxy");
  const hide=o.remove_token ? btn("hide","Remove from this list",IV.busy) : "";
  // Why it looks wrong matters more than what else could be done with it.
  buttons=o.notice ? hide+buttons : buttons+hide;
  if (o.notice) note=o.notice;
  return {buttons,note};
}

function ivDetails(r) {
  if (!r) return '<h2>Object details</h2><p>Select an object to view its identity, backup status and available actions.</p>';
  const o=r.obj,s=r.src;
  const data=ivFacts([["Source",s.label],["Account or tenant",managedPlatform(s.platform)?s.instance:null],["Location",r.up?.kind!=="source"?r.up?.name:null],["Address",o.address],["CPU",o.cpu],
    ["Memory",o.memory_bytes? (o.memory_bytes/(2**30)).toFixed(1)+" GiB":null],["Disk",o.disk_bytes?gb(o.disk_bytes):null],[s.platform==="export"?"Export format":"OS",o.os]]);
  const memberships=r.jobs;
  const protection=o.selection ? `<div class="ir-cut"><div class="ir-cap">Backup access</div><p>${esc(o.access?.choices?.find(c=>c.id===o.access.assigned)?.label||"No service binding")} · ${esc(JOB_ACCESS_STATES[o.access?.status]||"Not tested")}</p>
  <div class="ir-cap">${s.platform==="vcenter"?"VM backup jobs":"Job membership"}</div><div class="infra-tools">${memberships.map(j=>`<button class="g" data-iv="job-open" data-job-id="${esc(j.id)}">${esc(j.name)} · ${esc(jobState(j)[0])}</button>`).join("") || '<small>No assigned job</small>'}</div></div>`:"";
  const points = r.history;
  if (!points.some(p=>p.key===IV.point)) IV.point=points[0]?.key || "";
  const image=r.coverage?.image_recovery;
  const imageInfo=!image ? "" : image.status==="confirmed" && image.latest ?
    `<div class="ir-cut"><div class="ir-cap">VM image export</div>${ivCoveragePoint(image.latest)}</div>` :
    `<p class="ir-amber">${esc(ivImageNote(image.reason))}. Check the archive in Recovery points.</p>`;
  const recovery=points.length ? irField("iv-point","Recovery point",points.map(p=>[p.key,ivPointTime(p)+" · "+({tree:"Workstation",engine:"VM backup",vm:"VM image",media:p.prior?"Previous volume":"Storage snapshot",native:PLATFORMS[p.platform]})[p.kind]]))+
    '<div class="infra-tools" id="iv-recover"></div><div id="iv-point-info"></div>' :
    image?.status==="confirmed" ? "" :
    r.services.length ? '<p>No VM disk recovery point is linked to this guest.</p>' :
    r.workload?'<p>Airgap has no recovery point linked to this object.</p>':`<p>${r.count} workloads in this group.</p>`;
  const {buttons,note}=ivActions(r);
  const original=r.displayName===o.name?"":`<p>Original name</p><p><code id="iv-original-name">${esc(o.name)}</code></p>
    <button class="g" data-iv="copy-name">Copy original name</button>`;
  return `<button class="g ir-back" data-iv="back">Back to list</button>
    <div class="iv-id">${irIcon(r.kind)}<div><div class="ir-cap">${esc(OBJECTS[r.kind])}</div><h2>${esc(r.displayName)}</h2>
  <p class="ir-state${r.state==="Inaccessible"?" ir-amber":""}">${esc(r.state)}</p></div></div>
    <div class="infra-tools">${buttons}</div>${note?`<p>${esc(note)}</p>`:""}${r.services.map(ivServiceInfo).join("")}
    ${imageInfo}${recovery ? `<div class="ir-cut">${recovery}</div>` : ""}${protection}<div class="ir-cut">${data}</div>
    <details><summary>Identity and connection</summary>${ivFacts([["Connection",s.connection],["Endpoint",s.address],["Object",o.id],["Identity",o.identity],["Last scan",when(s.scanned)]])}
    ${original}<button class="g" data-iv="source">Open source</button></details>`;
}

function ivRecoveryButtons(r,p,latest=false) {
  if (!p) return "";
  if (p.kind==="native") return `<button data-iv="native-recover">${latest?"Latest recovery options":"Recovery options"}</button>`;
  if (p.kind==="tree") {
    const ready=r.src.control && r.src.status?.fresh && !r.src.status.busy;
    const restore=`<button data-iv="tree-restore"${ready?"":" disabled"}>${latest?"Restore files from latest point":"Restore files"}</button>`;
    if (latest) return restore;
    const blocked=workstationRollupUnavailable(r.src,p.run);
    return restore+`<button type="button" class="g" data-iv="tree-rollup"${blocked?' disabled aria-describedby="iv-rollup-unavailable"':""}>Roll up</button>`;
  }
  const rollup=p.kind==="engine" && !latest ? engineRollupActionLabel(p.raw,D?.now) : "";
  return `<button data-iv="recover">${latest?"Latest recovery options":"Recovery options"}</button>`+
    (p.kind==="engine"?`<button class="g" data-iv="verify">${latest?"Verify latest point":"Verify"}</button>
      <button class="g" data-iv="files">${latest?"Browse latest point":"Browse files"}</button>`:"")+
    (rollup ? `<button type="button" class="g" data-iv="engine-rollup">${esc(rollup)}</button>` : "");
}

function ivRecovery() {
  const r=IV.tree.get(IV.selected);
  const p=r?.history.find(p=>p.key===IV.point);
  if (!p || !$("iv-recover")) return;
  $("iv-point").value=IV.point;
  $("iv-recover").innerHTML=ivRecoveryButtons(r,p);
  const unavailable=p.kind==="tree" && workstationRollupUnavailable(r.src,p.run);
  const vmRollup=p.kind==="engine" ? engineRollupFacts(p.raw,D?.now) : [];
  $("iv-point-info").innerHTML=p.kind==="tree" ? (
    ivFacts([["Run",p.run],...workstationRollupFacts(p)])+
    (unavailable ? `<p id="iv-rollup-unavailable">${esc(unavailable)}</p>` : "")
  ) : vmRollup.length ? `<div class="rollup-facts">${ivFacts(vmRollup)}</div>` : "";
}

function ivRemoved(sources) {
  const scope=IV.tree.get(IV.scope)?.src;
  const rows=sources.filter(s=>!scope || s===scope).flatMap(s=>(s.removed || []).map(o=>({s,o})));
  const root=$("iv-removed"), open=root.querySelector("details")?.open;
  root.innerHTML=rows.length ? `<details${open?" open":""}><summary id="iv-removed-toggle">Show removed systems (${rows.length})</summary>
    <p>These are left out of the list, the counts and the reports. Their backups are still there. <a href="#/cleanup">Clean up old backups</a></p>
    <ul>${rows.map(({s,o})=>`<li><span><b>${esc(o.name)}</b><small>${esc(OBJECTS[o.kind] || o.kind)} · ${esc(s.label)} · removed ${esc(when(o.at))}</small>${ivBackupsLeft(o.name,"small")}</span>
      <button type="button" class="g" id="iv-unhide-${esc(s.id)}-${esc(o.id)}" data-iv="unhide" data-source="${esc(s.id)}" data-object="${esc(o.id)}" aria-label="Put ${esc(o.name)} back on the list"${IV.busy?" disabled":""}>Put back</button></li>`).join("")}</ul></details>` : "";
  root.querySelector("details")?.addEventListener("toggle",async ev=>{
    if (!ev.target.open || Cleanup.asked) return;
    await loadCleanup();
    renderInventory(D);
  });
}

// What Clean up last found of a VM that is off the list. Backups know a VM by its name, so a
// name that another listed VM has now says nothing.
function ivBackupsLeft(name,tag="span") {
  const same=other=>other.toLowerCase()===name.toLowerCase();
  if (D.infrastructure.sources.some(s=>(s.objects || []).some(o=>["vm","template"].includes(o.kind) && same(o.display_name || o.name)))) return "";
  // Systems that share a name carry an ID behind it. Which of them this was is not known here.
  const all=Cleanup.data?.survey?.systems.filter(s=>same(s.name.replace(/ \((ID \w+|no ID)\)$/,"")) && s.points.some(p=>p.kind==="engine" || p.kind==="image"));
  const system=all?.length===1 ? all[0] : null;
  return system ? `<${tag}>It still has ${esc(clBackups(system.points.length)+" "+clWhere(system.places))}. <a href="#/cleanup" data-cl-system="${esc(system.id)}">Clean them up</a></${tag}>` : "";
}

async function ivHide(action,name) {
  // A job that Back up made for this system alone goes with it. The server refuses any other.
  // A deleted VM may have lost its name, so only its place in the inventory counts.
  const jobs=action.kind!=="inventory-hide" ? [] : (D.protection?.jobs || []).filter(j=>(j.effective_members || j.members || []).some(m=>m.source===action.source && m.object===action.object));
  const along=jobs.length===1 && jobs[0].only_this ? jobs[0] : null;
  if (action.kind==="inventory-hide" && !await ask("Remove from this list",
    `${name} leaves this list, the counts and the reports. The system itself and its backups are not touched. Show removed systems brings it back.`+
      (along ? ` The job “${along.name}” backs up only this system, so it is stopped and deleted too.${jobUncopied(along)}` : ""),
    null,{ok:along ? "Remove it and its job" : "Remove from this list"})) return;
  if (along) action={...action,job:along.id};
  await inventoryChange(action);
  // The button that was pressed is gone, so the outcome takes the focus.
  const note=$("iv-notice"), said=note.textContent;
  note.focus();
  if (!along && note.classList.contains("ir-warn")) note.insertAdjacentHTML("beforeend",jobs.map(j=>` <button type="button" class="g" data-iv="job-open" data-job-id="${esc(j.id)}">Open “${esc(j.name)}”</button>`).join(""));
  if (action.kind!=="inventory-hide" || note.classList.contains("ir-warn")) return;
  await loadCleanup();
  if (note.textContent===said) note.insertAdjacentHTML("beforeend"," "+ivBackupsLeft(name));
}

function ivPreferredRow(rows) {
  const current=rows.filter(r=>r.workload && r.src.current && r.obj.state!=="inaccessible");
  return current.find(r=>r.history.length) ||
    current.find(r=>r.obj.backup_token || r.src.control) ||
    current[0] || rows.find(r=>r.workload && r.obj.state!=="inaccessible") || rows[0];
}

function ivPaintDetails(details) {
  const detail=$("iv-detail"), open=$("iv-open-detail");
  const key=details?.key || "";
  const expanded=detail.dataset.object===key && detail.querySelector("details")?.open;
  if (IV.selected!==key) IV.point="";
  IV.selected=key;
  detail.dataset.object=key;
  detail.innerHTML=ivDetails(details);
  detail.setAttribute("aria-label",details ? "Details for "+details.displayName : "Object details");
  open.hidden=!details;
  if (details) open.setAttribute("aria-label","View details for "+details.displayName);
  if (expanded) detail.querySelector("details").open=true;
  ivRecovery();
}

function ivRefreshTable(onPage=false) {
  const list=$("iv-list");
  dismissRowActionMenu(list);
  const rows=ivSearchRows();
  const size=$("iv-size").value;
  const showAll=size==="all" || (size==="auto" && rows.length<=LIST_LIMIT);
  const pageSize=showAll ? Math.max(rows.length,1) : PAGE_SIZE;
  IV.page=Math.min(Math.max(0,IV.page),Math.max(0,Math.ceil(rows.length/pageSize)-1));
  const selected=rows.find(r=>r.key===IV.selected);
  const preferred=onPage ? null : selected || ivPreferredRow(rows);
  if (preferred) IV.page=Math.floor(rows.indexOf(preferred)/pageSize);
  const start=IV.page*pageSize, page=rows.slice(start,start+pageSize);
  const scope=IV.tree.get(IV.scope);
  const details=preferred || (page.includes(selected) ? selected : ivPreferredRow(page)) ||
    (scope?.obj && !rows.length ? scope : null);
  if ((details?.key || "")!==IV.selected) delete $("iv-detail").parentElement.dataset.detail;
  ivPaintDetails(details);
  list.innerHTML=rows.length
    ? `<div class="iv-table"><div class="iv-col"><span>System / location</span><span>State</span><span>Backup coverage</span><span>Latest point</span></div>${page.map(ivTableRow).join("")}</div>`
    : `<div class="ir-empty"><h3>${IV.tree.size?"No matching objects":"Import your first server"}</h3>
      ${IV.tree.size?'<p>Change the source, search, or filter.</p><button data-iv="clear">Show all workloads</button>'
        :'<p>Add a computer or server, or import systems from Docker, Proxmox, Hyper-V, vCenter or ESXi.</p><button data-iv="add">Add server</button>'}</div>`;
  const range=page.length===1 ? start+1 : `${start+1}–${start+page.length}`;
  const unit=["objects","template"].includes($("iv-filter").value) ? "object" : "system";
  const count=`${rows.length>pageSize ? range+" of " : ""}${rows.length} ${unit}${rows.length===1?"":"s"}`;
  if ($("iv-count").textContent!==count) $("iv-count").textContent=count;
  $("iv-paging").hidden=rows.length<=pageSize;
  $("iv-size").hidden=rows.length<=PAGE_SIZE;
  $("iv-prev").disabled=start===0;
  $("iv-next").disabled=start+page.length>=rows.length;
}

function ivOpenDetails(fromButton=false) {
  if (!$("iv-open-detail").getClientRects().length) return;
  const detail=$("iv-detail");
  detail.parentElement.dataset.detail="true";
  IV.detailFromButton=fromButton;
  detail.focus({preventScroll:true});
  detail.scrollIntoView({block:"start"});
}

function ivCloseDetails() {
  delete $("iv-detail").parentElement.dataset.detail;
  const row=$("iv-list").querySelector("[data-row].current");
  const target=(IV.detailFromButton ? $("iv-open-detail") : row) || $("iv-search");
  target.focus({preventScroll:true});
  target.scrollIntoView({block:"nearest"});
}

async function ivCopyOriginalName() {
  const original=$("iv-original-name");
  try {
    await navigator.clipboard.writeText(original.textContent);
    toast("Original name copied.");
  } catch {
    if (!original.isConnected) return;
    getSelection().selectAllChildren(original);
    toast("Original name selected. Use your device’s copy command.");
  }
}

function ivFocusKey(control) {
  const {row,scope,fold,iv,jobId,coverageJob,coveragePoint,coveragePage}=control.dataset;
  if (control.dataset.linkService) return "link:" + control.dataset.linkService;
  const forest = control.closest("[data-forest]")?.dataset.forest;
  if (coverageJob || coveragePoint || coveragePage) return JSON.stringify([forest,coverageJob,coveragePoint,coveragePage]);
  if (forest && control.tagName === "SUMMARY") return JSON.stringify(["forest",forest]);
  if (row != null) return JSON.stringify(["row",row]);
  if (control.matches("[data-menu-trigger]")) return JSON.stringify(["menu",control.closest("[data-menu-row]").dataset.menuRow]);
  if (scope != null) return JSON.stringify(["scope",scope]);
  if (fold != null) return JSON.stringify(["fold",fold]);
  const detail=control.closest("#iv-detail");
  const detailControl=iv || control.id || (control.tagName === "SUMMARY" ? "identity" : null);
  if (detail && detailControl) return JSON.stringify(["detail",detail.dataset.object,detailControl,jobId]);
  if (iv && control.closest("#iv-source")) return JSON.stringify(["source",IV.scope,iv]);
  return control.id || null;
}

function renderInventory(d) {
  const view=$("v-inventory");
  dismissRowActionMenu(view);
  irRefreshView(view,ivFocusKey,$("iv-search"),()=>paintInventory(d));
}

function paintInventory(d) {
  renderWorkloadCoverage(d.workload_protection);
  const sources=ivIndex(d), loads=IV.rows.filter(r=>r.workload);
  const systems=loads.filter(r=>r.kind!=="template");
  const points=systems.filter(r=>r.backup.knownPoint).length;
  const limited=systems.filter(r=>r.backup.limited).length;
  ivOtherBackups(d,systems);
  if (!IV.tree.has(IV.scope)) IV.scope="";
  $("iv-summary").textContent=`${systems.length} systems · ${points-limited} backed up · ${limited} service or configuration only · ${systems.length-points} without a confirmed point`;
  if (d.infrastructure?.error) ivNotice(d.infrastructure.error,true);
  const tree=$("iv-tree"),scroll=tree.parentElement.scrollTop;
  tree.innerHTML=ivBranch({key:"",kind:"all",name:"All sources",count:systems.length,children:[]})+
    Object.entries(PLATFORMS).map(([kind,name])=>{
      const group=sources.filter(s=>s.platform===kind);
      return group.length?`<div class="iv-group"><div class="ir-cap">${esc(name)}</div>${group.map(src=>ivBranch(IV.tree.get(src.id))).join("")}</div>`:"";
    }).join("");
  const mobile=[["","All sources"]];
  const list=(n,depth)=>{
    if(n.workload) return;
    mobile.push([n.key,"  ".repeat(depth)+(depth?"› ":"")+n.name+" ("+n.count+")"]);
    for(const child of n.children)list(child,depth+1);
  };
  for(const src of sources)list(IV.tree.get(src.id),0);
  $("iv-scope-select").innerHTML=irOptions(mobile);
  $("iv-scope-select").value=IV.scope;
  tree.parentElement.scrollTop=scroll;
  $("iv-source").innerHTML=ivSource(IV.tree.get(IV.scope),sources);
  ivRemoved(sources);
  $("iv-export").disabled=!IV.rows.length;
  $("iv-native").hidden=!ivNativePoints(d).length;
  ivRefreshTable();
}

function ivNavigate(scope) {
  IV.scope=scope;
  IV.page=0;
  IV.selected="";
  IV.point="";
  delete $("iv-detail").parentElement.dataset.detail;
  $("iv-search").value="";
  $("iv-filter").value="all";
  renderInventory(D);
}

function ivExport() {
  const data=ivSearchRows().map(r=>{
    const {backup_token, remove_token, ...object}=r.obj;
    return {source:r.src.label,connection:r.src.connection,platform:r.src.platform,server:r.src.address,
      scanned:r.src.scanned,current:r.src.current,object,latest_point:r.history[0]?.time || null,recovery_points:r.history.length,
      backup:r.workload ? {status:r.backup.status,latest:r.backup.latest,methods:r.backup.records,
        jobs:[...r.jobs.map(j=>j.name),...r.services.map(e=>e.job)]} : null};
  });
  const a=document.createElement("a");
  a.href=URL.createObjectURL(new Blob([JSON.stringify({time:D.now,objects:data},null,2)],{type:"application/json"}));
  a.download="airgap-inventory.json";
  a.click();
  setTimeout(()=>URL.revokeObjectURL(a.href),1000);
}

function workstationFullReady(source,after) {
  const status = source?.status;
  return !!(source?.control && status?.fresh && !status.busy && status.full_requests &&
    typeof after === "string" && /^\d{8}-\d{6}-[0-9a-f]{8}$/.test(after) && status.full_after === after);
}

const workstationRollupDate=retentionDate;

function workstationRunTime(run) {
  const match=/^(\d{8}-\d{6})-[0-9a-f]{8}$/.exec(run);
  return match ? backupCaptureTime(match[1]) : null;
}

function workstationRollupFacts(point,now=D?.now) {
  const proof=point.rollup;
  if (!proof) return [["Roll-up","No verified roll-up reported"]];
  const count=(n)=>`${n.toLocaleString()} pack${n===1?"":"s"}`;
  const inherited=[
    proof.inherited!=null ? count(proof.inherited) : null,
    proof.inherited_bytes!=null ? gb(proof.inherited_bytes) : null
  ].filter(Boolean);
  const capture=workstationRunTime(point.run);
  const days=capture===null ? null : (proof.until-capture)/DAY;
  const duration=Number.isInteger(days) && days>0 ? ` · ${days} days from capture` : "";
  const pointLock=proof.until>now ? "Point locked through" : "Point lock expired";
  const packLock=proof.pack_until>now ? "Packs locked through" : "Pack lock expired";
  return [
    ["Roll-up","Verified"],
    ["Referenced packs",`${count(proof.packs)} · ${gb(proof.bytes)}`],
    ["Inherited from earlier points",inherited.join(" · ") || "Unreported"],
    [pointLock,workstationRollupDate(proof.until)+duration],
    [packLock,workstationRollupDate(proof.pack_until)]
  ];
}

function workstationRollupOptions(run) {
  return retentionOptions(workstationRunTime(run),D?.now);
}

function workstationRollupUnavailable(source,run,days) {
  const status=source?.status;
  if (!source?.control) return "Enroll a workstation control channel to request a roll-up.";
  if (source.available===false || status?.fresh!==true || status.busy!==false) return "Wait for a current, idle workstation report to request a roll-up.";
  if (status.rollup_requests!==true) return "Upgrade the workstation receiver and engine to enable roll-up requests.";
  if (workstationRunTime(run)===null || status.points?.filter(point=>point.run===run).length!==1) return "This recovery point is unavailable for roll-up.";
  const matching=(D?.infrastructure?.sources || []).filter(item=>item.report && item.report===source.report &&
    item.status?.points?.some(point=>point.run===run));
  if (matching.length>1) return "Multiple workstation sources reported this recovery point.";
  const options=workstationRollupOptions(run);
  if (!options.length) return "The available roll-up periods have elapsed for this capture.";
  if (days!==undefined && !options.some(option=>option.days===days)) return "Choose a roll-up period that still extends past today.";
  return "";
}

function workstationRollupReady(source,run,days) {
  return !workstationRollupUnavailable(source,run,days);
}

function workstationRollup(source,run) {
  const unavailable=workstationRollupUnavailable(source,run);
  if (unavailable) return toast(unavailable,true);
  const options=workstationRollupOptions(run);
  const title="Roll up recovery point on "+source.label;
  const warning="Longer existing locks are kept. A roll-up cannot be undone and may increase storage costs.";
  irDialog(title,
    ivFacts([["Recovery point",run],["Original capture",workstationRollupDate(workstationRunTime(run))]])+
    irField("iv-rollup-days","Retention from original capture",options.map(({days,until})=>[days,`${days} days · ${workstationRollupDate(until)}`]))+
    `<p>${warning}</p>`,
    "Review roll-up",()=>{
      const days=Number($("iv-rollup-days").value);
      const option=options.find(option=>option.days===days);
      const current=D.infrastructure?.sources?.find(s=>s.id===source.id);
      const unavailable=workstationRollupUnavailable(current,run,days);
      if (unavailable) throw new Error(unavailable);
      const action={kind:"workstation",source:source.id,task:{op:"rollup",run,days}};
      return ()=>act(action,title,
        `Keep recovery point ${run} on ${current.label} for ${days} days from capture, through ${workstationRollupDate(option.until)}. ${warning}`,
        run,{ok:"Queue roll-up"});
    });
  $("iv-rollup-days").focus();
}

function workstationAction(s,op,point) {
  const action={kind:"workstation",source:s.id,task:{op}};
  if (op==="rollup") return workstationRollup(s,point?.run);
  if (op === "full") {
    const after = s.status?.full_after;
    if (!workstationFullReady(s,after)) return toast("Wait for a current, idle workstation report with a committed point.",true);
    action.task.after = after;
    return act(action, "Start independent backup on "+s.label,
      "Latest committed point "+after+". Airgap will read the source again and store a fresh set of packs. Allow extra storage and transfer time. Existing recovery points keep their retention, and scheduled backups stay enabled.",
      after, {ok:"Queue independent backup"});
  }
  if(op==="restore") return irDialog("Restore files on "+s.label,
    `<p>Recovery point ${esc(point.run)}. Each selection is staged in a new private directory on this host. Originals stay unchanged.</p>
      <label>One path per line, including the backup root<textarea rows="5" id="ir-paths" required placeholder="home/owner/Documents/report.pdf"></textarea></label><p>Use up to 16 relative paths. Select a root by entering its name alone.</p>`,
    "Review restore", ()=>{
      const paths=$("ir-paths").value.split("\n").filter(Boolean);
      if(!paths.length || paths.length>16 || new Set(paths).size!==paths.length || paths.some(p=>p.split("/").some(c=>!c || c==="." || c===".."))) throw new Error("Choose one to sixteen distinct, relative paths.");
      action.task={op,run:point.run,paths};
      return ()=>act(action,"Stage workstation files",`Restore ${paths.length} selection(s) from ${point.run} to a private directory on ${s.label}. This can download data from offsite storage.`,null,{ok:"Stage files"});
    });
  const backup=op==="backup";
  act(action, backup?"Start workstation backup":"Scrub latest backup",
    backup?`Start the configured backup on ${s.label}. Follow its progress on the dashboard.`
      :`Read and verify every pack of the latest backup on ${s.label}. This can download a large amount of data.`,null,{ok:"Queue request"});
}

$("iv-add").onclick=()=>{ if(D) inventoryAdd(); };
function storageDialog(source,object) {
  const options=[["rbd","Ceph RBD"],["cephfs","CephFS"],["lvm","LVM thin"],["zfs","ZFS filesystem"]];
  irDialog(source?"Replace storage source":"Add storage",
    irField("iv-driver","Storage API",options)+
    `<label>Backup name<input id="iv-volume-name" maxlength="56" pattern="[A-Za-z0-9][A-Za-z0-9_.\\-]*" value="${esc(source?.label || "")}" required></label>
    <label>Live volume or dataset<input id="iv-target" required maxlength="480" value="${esc(source?.storage.target || "")}"></label>
    <p id="iv-storage-hint"></p>${source?"<p>Use this only for a new logical volume. Replacing a drive within the same array needs no change.</p>":""}
    <p>Airgap checks the source on the backup host. No backup or schedule starts during enrollment.</p>`,
    source?"Inspect replacement":"Add storage",()=>{
      const target={driver:$("iv-driver").value,name:$("iv-volume-name").value.trim(),target:$("iv-target").value.trim()};
      return source ? ()=>replaceVolume(source,object,target.target) : ()=>inventoryChange({kind:"storage-add",target});
    });
  const driver=$("iv-driver");
  if(source){driver.value=source.storage.driver;driver.disabled=true;$("iv-volume-name").readOnly=true;}
  driver.onchange=()=>{
    const [example,info]={
      rbd:["vm-rbd/vm-101-disk-0","Pool and image. One crash-consistent image per snapshot."],
      cephfs:["/mnt/cephfs/templates","Mounted subtree. Regular file contents only."],
      zfs:["tank/documents","Mounted filesystem dataset. Regular file contents only. Use a workstation backup for full system metadata."],
      lvm:["vg01/guest-101","Active thin logical volume. One crash-consistent volume per snapshot."]
    }[driver.value];
    $("iv-target").placeholder=example;
    $("iv-storage-hint").textContent=info;
  };
  driver.onchange();
}
async function replaceVolume(source,object,target) {
  const change={source:source.id,revision:object.volume_revision,target};
  ivNotice("Checking replacement identity…");
  try{
    const res=await runAndWait({kind:"storage-change",change});
    if(res.state!=="ok")throw new Error(res.message);
    const confirm=await ask("Replace storage source",`Keep ${source.label}'s job memberships. Change ${source.storage.target} (${source.instance}) to ${target} (${res.message}). A new volume gets a full first backup. Prior points remain available.`,source.label,{ok:"Replace"});
    if(!confirm)return ivNotice("No storage changes made.");
    await inventoryChange({kind:"storage-change",change:{...change,expected:res.message,confirm}});
  }catch(e){ivNotice(e.message,true);}
}
function ivNativePoints(d) {
  // A server goes by one name on every page. Other systems keep the name in their backup, which
  // the restore checks a new name against.
  const names=new Map((d?.engine?.systems || []).map(p=>[p.snapshot,p]));
  return (d?.infrastructure?.native_points || []).map(p=>({
    ...p,...(p.server && names.has(p.snapshot) ? {name:names.get(p.snapshot).name,address:names.get(p.snapshot).address} : {}),
    key:p.snapshot,kind:"native",time:Date.parse(p.time)/1000
  }));
}

function ivRecoveryScope(p) {
  const fallback=[["Platform",PLATFORMS[p.platform]],["Account or tenant",managedPlatform(p.platform) ? p.instance : null]];
  if (p.platform!=="cloud") return fallback;
  const parts=String(p.instance || "").split(":");
  if (parts.some(part=>!part)) return fallback;
  const [provider,account,resource,region]=parts;
  if (provider==="azure" && parts.length===4)
    return [["Platform","Microsoft Azure"],["Tenant",account],["Subscription",resource],["Region",region]];
  if (provider==="gcp" && parts.length===3)
    return [["Platform","Google Cloud"],["Project ID",account],["Project number",resource]];
  if (provider==="aws" && parts.length===3)
    return [["Platform","Amazon Web Services"],["Account",account],["Region",resource]];
  return fallback;
}

function ivManualRecovery(p) {
  if(p.platform!=="cloud" || p.restore) return [];
  const r=p.provider_check?.passed ? p.provider_check.recovery : null;
  switch(r?.kind) {
    case "cloud-sql": return [
      ["Cloud SQL backup ID",r.backup_id],["Backup description",r.description],
      ["Manual recovery","In Cloud SQL, match this backup ID and description. Restore to a new private instance. Check the database before reconnecting clients."]
    ];
    case "azure-files": return [
      ["Storage account",r.account],["Share snapshot (UTC)",r.snapshot],
      ["Manual recovery","In Azure Files, open this share snapshot and copy the selected files to a separate recovery share. Check their contents and permissions."]
    ];
    case "aws-backup": return [
      ["Backup vault",r.vault],["Recovery point ARN",r.recovery_point_arn],
      ["Manual recovery","In AWS Backup, match the vault and recovery point ARN. Restore to a new isolated file system. Check access and file contents before mounting it for clients."]
    ];
    case "redshift": return [
      [r.serverless?"Serverless snapshot":"Cluster snapshot",r.snapshot],
      ["Manual recovery",r.serverless
        ? "In Redshift Serverless, use a new empty namespace. Restoring overwrites the target namespace. Check the data before reconnecting clients."
        : "In Amazon Redshift, restore this manual snapshot to a new private cluster. Verify the databases and access before reconnecting clients."]
    ];
    case "azure-sql": return [
      ["Logical server",r.server],["SQL database",r.database],["Long-term backup",r.backup_name],
      ["Manual recovery","In Azure SQL, match this long-term retention backup. Restore as a new database on a private logical server and check the data."]
    ];
    case "cosmos": return [
      ["Restorable account ID",r.instance_id],["Restore time (UTC)",r.restore_time],
      ["Manual recovery","In Azure Cosmos DB, select the recorded region, account and time. Restore this NoSQL container to a new private account before the restore window closes."]
    ];
    case "spanner": return [
      ["Spanner instance",r.instance],["Database backup",r.backup],
      ["Manual recovery","In Spanner, match this backup and instance. Restore to a new database on a compatible instance. Check access and data before routing traffic."]
    ];
    default: return [["Manual recovery","Check the provider snapshot for this point before starting recovery in the provider console."]];
  }
}

function ivNativeRecovery(points, selected) {
  if (!points.length) return;
  const labels=points.map(p=>[p.key,`${p.name} · ${p.source_label} · ${ivPointTime(p)}`]);
  irDialog("Native recovery points",
    (labels.length>1 ? irField("iv-native-point","Recovery point",labels) : "") +
    '<div id="iv-native-details"></div><div class="infra-tools"><button type="button" class="g" id="iv-native-verify">Verify point</button><button type="button" id="iv-native-files" hidden>Browse files</button><button type="button" id="iv-native-restore" hidden>Restore as copy</button></div>');
  const selector=$("iv-native-point");
  if (selector && selected) selector.value=selected;
  const point=()=>points.find(p=>p.key===selector?.value) || points[0];
  const repaint=()=>{
    const p=point();
    const storage=p.coordinated_storage;
    const postgres=p.platform==="export" && p.origin?.format==="PostgreSQL custom archive";
    const kubernetes=p.platform==="export" && p.origin?.format===KUBERNETES_POINT_FORMAT;
    const drivers={"ceph-rbd":"Ceph RBD","lvm-thin":"LVM-thin","zfs":"ZFS"};
    const media=storage?.drivers?.map(driver=>drivers[driver]).filter(Boolean).join(", ");
    const consistency={"powered-off":"Powered off","quiesced":storage?"Guest filesystems quiesced":"Guest-quiesced",
      "crash-consistent":"Crash-consistent","provider-snapshot":"Provider snapshot","read-while-running":"Read while running"}[p.consistency];
    const stored=p.platform==="cloud" ? "Encrypted receipt only. Recovery requires the provider snapshot and its encryption keys."
      : postgres ? "Encrypted PostgreSQL schema and data. Recover a .dump file for pg_restore."
      : kubernetes ? "Encrypted configuration and CSI references. Volume recovery depends on the original provider snapshots."
      : p.platform==="export" ? "Encrypted data. Recovery writes a new file for the original application or archive tool." : null;
    $("iv-native-details").innerHTML=ivFacts([
      ["Workload",p.name],["Source",p.source_label],...ivRecoveryScope(p),
      ["Object ID",p.object],
      ["Captured",ivPointTime(p)],[p.platform==="cloud"?"Receipt size":"Bundle size",gb(p.bytes)],
      ["Format",p.origin?.format],
      ["Last provider check",p.platform==="cloud"?(p.provider_check ? (p.provider_check.passed?"Passed":"Failed")+" · "+ivPointTime(p,p.provider_check.at) : "No recent evidence"):null],
      ["Consistency",consistency],
      ...ivServerFacts(p.server),
      ["Stored in Airgap",stored],
      ...ivManualRecovery(p),
      ["Capture method",postgres?"PostgreSQL logical snapshot":storage?"Coordinated storage snapshots":null],
      ["Captured disks",storage&&String(storage.disks)],
      ["Disk storage",media],
      ["Restore destination",p.restore?.label],
      ["Restore unavailable",p.restore_error]
    ]);
    $("iv-native-restore").hidden=!p.restore;
    $("iv-native-restore").textContent=p.platform==="cloud"?"Restore in cloud":postgres?"Recover PostgreSQL archive":kubernetes?"Stage recovery files":p.platform==="export"?"Recover file":p.server?"Restore all files":"Restore as copy";
    $("iv-native-files").hidden=!p.server;
    $("iv-native-verify").textContent=p.platform==="cloud"?"Check provider snapshot":postgres?"Verify PostgreSQL archive":kubernetes?"Verify stored configuration":"Verify point";
  };
  if (selector) selector.onchange=repaint;
  $("iv-native-verify").onclick=()=>{
    const p=point();
    $("ir-dialog").close();
    act({kind:"native-recovery",task:{op:"verify",snapshot:p.key}},
      "Verify native recovery point",p.platform==="cloud" ? `Verify the encrypted receipt and check that the provider still has the recorded snapshot for ${p.name}.` : `Read and verify the complete bundle for ${p.name}, captured ${ivPointTime(p)}.`,null,{ok:"Verify"});
  };
  $("iv-native-files").onclick=()=>{
    const p=point();
    $("ir-dialog").close();
    openGuestFiles(p.key);
  };
  $("iv-native-restore").onclick=()=>{
    const p=point();
    if (!p.restore) return;
    $("ir-dialog").close();
    if (p.server) return ivServerRestore(p);
    ivNativeRestore(p);
  };
  repaint();
  (selector || $("iv-native-verify")).focus();
}

// What a person should know before trusting a server's backup: how each disk was read, and what
// is not in it.
function ivServerFacts(server) {
  if (!server) return [];
  const how={btrfs:"Btrfs snapshot",zfs:"ZFS snapshot",lvm:"LVM snapshot","lvm-thin":"LVM snapshot",live:"Read while running"};
  const why={network:"on the network, so it belongs to another machine",removable:"removable disk",container:"container storage",
    unsupported:"a kind Airgap does not read",hidden:"covered by another disk"};
  const moved=server.changed+server.vanished;
  return [
    ["Folders",server.filesystems.map(f=>`${f.mount} (${how[f.read] || "Read while running"})`).join(", ")],
    ["Not in this backup",server.left_out.map(l=>`${l.mount} (${why[l.why] || l.why})`).join(", ")],
    ["Changed while it was read",moved ? `${n0(moved)} ${moved===1?"file":"files"}, such as ${server.named.slice(0,3).join(", ")}` : null],
    ["Databases that were running",server.databases.length ? server.databases.join(", ")+". Also make a dump with the database's own tool. Its files alone may not open." : null]
  ];
}

function ivServerRestore(p) {
  irDialog("Restore " + p.name,
    `<p>${esc(p.restore.label)} · ${esc(ivPointTime(p))}</p>
     <p>Airgap puts every file back with its owner and permissions, in a new folder on this backup server. The server itself is not touched.</p>
     <label>New or empty folder<input id="iv-native-destination" required autofocus maxlength="1024" placeholder="/srv/restore"></label>`,
    "Review restore",()=>{
      const destination=$("iv-native-destination").value.trim();
      if (!/^(?:\/[^/]+)+$/.test(destination) || destination.split("/").some(part=>part==="." || part===".."))
        throw new Error("Enter the full path of a new or empty folder, for example /srv/restore.");
      const task={op:"restore",snapshot:p.key,destination,revision:p.restore.revision};
      return ()=>act({kind:"native-recovery",task},"Restore all files",
        `Restore every file of ${p.name} from ${ivPointTime(p)} to ${destination} on this backup server.`,destination,{ok:"Restore files"});
    });
}

function ivNativeRestore(p) {
  const pve=p.platform==="proxmox";
  const hyperv=p.platform==="hyperv";
  const cloud=p.platform==="cloud", file=p.platform==="export";
  const postgres=file && p.origin?.format==="PostgreSQL custom archive";
  const kubernetes=file && p.origin?.format===KUBERNETES_POINT_FORMAT;
  const field=cloud?"New resource name":file?"New export name":pve?"New VMID":p.platform==="docker"?"New container name":"New VM name";
  const limit=pve?9:cloud?63:(hyperv || file)?64:p.platform==="docker"?128:80;
  const notice=cloud ? "The provider will create a private recovery resource. It may start immediately and incur charges."
    : postgres ? "Airgap will verify the archive and save a new .dump file in private staging. Use pg_restore with an isolated PostgreSQL database."
    : kubernetes ? "Airgap will stage a private .json file with workload drafts and CSI references. Recheck the original cluster, namespace and snapshots before recovering any volume."
    : file ? "Airgap will verify the file and save a new copy in private staging. Check the copy with the producer's recovery tool."
    : "Airgap verifies the point before creating a stopped, isolated copy.";
  irDialog("Restore " + p.name,
    `<p>${esc(p.restore.label)} · ${esc(ivPointTime(p))}</p>
     <p>${notice}</p>
     <label>${field}<input id="iv-native-destination" required autofocus maxlength="${limit}" inputmode="${pve?"numeric":"text"}"></label>`,
    "Review restore",()=>{
      const destination=$("iv-native-destination").value.trim();
      if (cloud && !/^[a-z](?:[a-z0-9-]*[a-z0-9])?$/.test(destination)) throw new Error("Start with a lowercase letter. Use lowercase letters, digits and internal hyphens only.");
      const valid=pve ? /^[1-9][0-9]{2,8}$/.test(destination) && !p.object.endsWith(":"+destination)
        : destination.length<=limit && /^[a-zA-Z0-9][a-zA-Z0-9_.-]*$/.test(destination) &&
          (!(hyperv || cloud || file) || destination.toLowerCase()!==p.name.toLowerCase());
      if (!valid) throw new Error(hyperv ? "Enter a new VM name up to 64 characters that differs from the original." : `Enter a valid ${field.toLowerCase()} for the copy.`);
      const task={op:"restore",snapshot:p.key,destination,revision:p.restore.revision};
      return ()=>act({kind:"native-recovery",task},cloud?"Create cloud resource":kubernetes?"Stage Kubernetes recovery":file?"Recover export":"Restore stopped copy",
        `Restore ${p.name} from ${ivPointTime(p)} as ${destination} at ${p.restore.label}.${cloud?" Provider charges may apply.":""}`,destination,{ok:cloud?"Create resource":kubernetes?"Stage files":file?"Recover file":"Restore copy"});
    });
}

const REPLICA_ACTIONS={replicate:"Prepare replica",drill:"Start isolated drill",
  "stop-drill":"Stop isolated drill",cutover:"Cut over",return:"Return with changes"};

const replicaPlatform=site=>site.platform || "proxmox";
const replicaFamily=site=>({proxmox:"proxmox",vcenter:"vmware",esxi:"vmware"})[replicaPlatform(site)];
const replicaSiteLabel=site=>`${site.label} · ${PLATFORMS[replicaPlatform(site)]}`;
const replicaGuestLabel=(site,guest)=>replicaFamily(site)==="vmware"
  ? [guest.name,guest.name!==guest.vmid && guest.vmid].filter(Boolean).join(" · ") : `VM ${guest.vmid}`;

function replicaTargets(sites, source) {
  const family=replicaFamily(source);
  return sites.filter(target=>family && target.id!==source.id && replicaFamily(target)===family);
}

function ivReplication() {
  const data=D.infrastructure?.replication || {sites:[],plans:[]};
  const sites=data.sites;
  const origins=sites.filter(site=>site.vms.length && replicaTargets(sites,site).length);
  irDialog("Cross-site replication",
    (data.error ? `<p role="status">${esc(data.error)}</p>` : "") +
    (data.plans.length ? irField("rp-plan","Replica plan",data.plans.map(p=>[p.id,p.label])) :
      "<p>No replica plans are saved.</p>") +
    '<div id="rp-details"></div>' +
    (origins.length ? '<button type="button" class="g" id="rp-add">New replica plan</button>' :
      '<p>Enroll two distinct Proxmox VE sites or two distinct VMware sites with replica access. Import a VM at the origin site.</p>'));
  if ($("rp-add")) $("rp-add").onclick=()=>{
    $("ir-dialog").close();
    ivReplicaCreate(sites,origins);
  };
  const picker=$("rp-plan");
  if (!picker) return;
  const paint=()=>ivReplicaPlan(data.plans.find(p=>p.id===picker.value));
  picker.onchange=paint;
  paint();
}

function ivReplicaCreate(sites, origins) {
  const options=groups=>groups.map(s=>[s.id,replicaSiteLabel(s)]);
  irDialog("New replica plan",
    '<label>Plan name<input id="rp-name" maxlength="96" required autofocus></label>' +
    irField("rp-origin","Origin site",options(origins)) +
    irField("rp-object","Original virtual machine",[]) +
    irField("rp-recovery","Recovery site",[]) +
    '<p id="rp-site-help" hidden>VMware sites must use separate management endpoints and physical hosts.</p>',
    "Review plan",()=>{
      const label=$("rp-name").value.trim(), origin=$("rp-origin").value, recovery=$("rp-recovery").value;
      if (!label) throw new Error("Enter a plan name.");
      const object=$("rp-object").value;
      const source=origins.find(s=>s.id===origin);
      const vm=source.vms.find(v=>v.id===object);
      const target=sites.find(s=>s.id===recovery);
      return ()=>act({kind:"replica",task:{op:"create",label,origin,object,recovery,
        origin_selection:vm.selection,recovery_selection:target.selection}},
        "Save replica plan",`Check both site identities and save a plan for ${vm.name} at ${source.label} with recovery at ${target.label}.`,
        null,{ok:"Save plan"});
    });
  const paint=()=>{
    const source=origins.find(s=>s.id===$("rp-origin").value);
    const vmware=replicaFamily(source)==="vmware";
    $("rp-object").innerHTML=irOptions(source.vms.map(vm=>[vm.id,`${vm.name} · ${vm.id}`]));
    const recovery=$("rp-recovery");
    recovery.innerHTML=irOptions(options(replicaTargets(sites,source)));
    if (vmware) recovery.setAttribute("aria-describedby","rp-site-help");
    else recovery.removeAttribute("aria-describedby");
    $("rp-site-help").hidden=!vmware;
  };
  $("rp-origin").onchange=paint;
  paint();
  $("rp-name").focus();
}

function ivReplicaPlan(plan) {
  const site=loc=>plan[loc.side];
  const last=plan.copies.at(-1);
  const point=last?.point;
  const active=plan.active;
  const candidate=active.side==="origin" && last?.location.side==="recovery" &&
    replicaMatchesPoint(plan.origin,active.guest,point.workload.lineage);
  const pending=plan.pending;
  const guest=loc=>replicaGuestLabel(site(loc),loc.guest);
  const button=(op,label)=>`<button type="button" class="g" data-rp-action="${op}">${esc(label)}</button>`;
  const history=plan.copies.slice().reverse().map(c=>`<li>${esc(site(c.location).label)} · ${esc(guest(c.location))} ·
    ${esc(when(Date.parse(c.point.time)/1000))} · ${esc(c.point.snapshot)}</li>`).join("");
  const drills=plan.drills.slice().reverse().map(d=>{
    const name=guest(d.copy.location);
    return `<li>${esc(name)} · ${d.running?"Running isolated":"Stopped"}
      ${d.running && !pending ? `<button type="button" class="g" data-rp-drill="${esc(d.copy.operation)}" aria-label="Stop drill for ${esc(name)}">Stop drill</button>` : ""}</li>`;
  }).join("");
  const fenced=plan.fenced.map(loc=>`<li>${esc(site(loc).label)} · ${esc(guest(loc))}</li>`).join("");
  const ops=active.side==="origin" ? ["replicate",...(candidate ? ["drill","cutover"] : [])] : ["return"];
  const buttons=pending ? button("resume","Resume operation") : ops.map(op=>button(op,REPLICA_ACTIONS[op])).join("");
  $("rp-details").innerHTML=ivFacts([
    ["Origin",replicaSiteLabel(plan.origin)],["Recovery site",replicaSiteLabel(plan.recovery)],
    [pending?"Last confirmed serving VM":"Serving VM",`${site(active).label} · ${guest(active)}`],
    ["Prepared recovery VM",candidate ? `${guest(last.location)} · ${when(Date.parse(point.time)/1000)}` : ""],
    ["Pending operation",pending ? REPLICA_ACTIONS[pending.step.op] : ""],
    ["Final captured point",pending?.point?.snapshot]
  ])+
    (pending?.error ? `<p role="status">${esc(pending.error)}</p>` : "") +
    (pending?.activation_authorized ? "<p>The source fence was checked before activation. Resume to verify which VM is serving.</p>" : "") +
    `<div class="infra-tools">${buttons}</div>`+
    (drills ? `<details open><summary>Isolated drills</summary><ul>${drills}</ul></details>` : "")+
    (history ? `<details><summary>Verified copies (${plan.copies.length})</summary><ul>${history}</ul></details>` : "")+
    (fenced ? `<details><summary>Stopped and fenced VMs (${plan.fenced.length})</summary><ul>${fenced}</ul></details>` : "");
  for (const control of $("rp-details").querySelectorAll("[data-rp-action],[data-rp-drill]")) {
    control.onclick=()=>{
      $("ir-dialog").close();
      ivReplicaAction(plan,control.dataset.rpAction || "stop-drill",last,control.dataset.rpDrill);
    };
  }
}

function replicaMatchesPoint(site, guest, point) {
  const platform=replicaPlatform(site);
  const object=platform==="proxmox" ? "qemu:"+guest.vmid : guest.vmware?.object;
  return point.source===site.source && point.instance===site.instance &&
    (point.platform || "proxmox")===platform && point.object===object && point.identity===guest.uid;
}

function replicaDestination(site, current="") {
  const vmware=replicaFamily(site)==="vmware";
  const label=vmware ? "Unused VMware VM name" : "Unused Proxmox VMID";
  const hint=vmware ? "Use up to 80 letters, digits, periods, underscores, or hyphens. Start with a letter or digit."
    : "Enter an unused VMID from 100 through 999999999.";
  return {
    field:`<div><label for="rp-vmid">${label}<input id="rp-vmid" value="${esc(current)}" required autofocus
      maxlength="${vmware?80:9}" inputmode="${vmware?"text":"numeric"}"${vmware?' spellcheck="false" autocapitalize="off"':""}
      aria-describedby="rp-destination-hint"></label><p id="rp-destination-hint">${hint}</p></div>`,
    value:()=>{
      const name=$("rp-vmid").value.trim();
      const valid=vmware ? /^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,79}$/.test(name) : /^[1-9][0-9]{2,8}$/.test(name);
      if (!valid) {
        const field=$("rp-vmid");
        field.setAttribute("aria-invalid","true");
        field.setAttribute("aria-describedby","rp-destination-hint ir-error");
        field.oninput=()=>{
          field.removeAttribute("aria-invalid");
          field.setAttribute("aria-describedby","rp-destination-hint");
          $("ir-error").replaceChildren();
          field.oninput=null;
        };
        field.focus();
        throw new Error(hint);
      }
      return name;
    }
  };
}

function ivReplicaAction(plan, op, copy, drill) {
  const request=(step, title, body, expect=null)=>act({kind:"replica",task:{
    op:"run",plan:plan.id,revision:plan.revision,step}}, title, body, expect,{ok:title});
  const source=plan[plan.active.side];
  const serving=replicaGuestLabel(source,plan.active.guest);
  const vmware=replicaFamily(source)==="vmware";
  const shutdown=loc=>`Shut down ${replicaGuestLabel(plan[loc.side],loc.guest)} from inside the guest at ${plan[loc.side].label} before continuing. `;
  const drillLocation=id=>plan.drills.find(d=>d.copy.operation===id).copy.location;
  if (op==="resume") {
    const {step,materialized,activation_authorized}=plan.pending;
    const guest=step.op==="stop-drill" ? drillLocation(step.drill) :
      ["return","cutover"].includes(step.op) ? plan.active : null;
    const resumeHint=vmware && guest && !activation_authorized
      ? shutdown(guest)+"Airgap will verify that the VM is powered off and isolated. " : "";
    const submit=vmid=>act({kind:"replica",task:{op,plan:plan.id,revision:plan.revision,vmid}},
      "Resume replica operation",resumeHint+"Recheck both sites and continue the saved operation from its verified state.",
      "RESUME "+plan.id,{ok:"Resume operation"});
    if (materialized || activation_authorized || !step.vmid) return submit(null);
    const target=step.op==="return" ? plan.origin : plan.recovery;
    const destination=replicaDestination(target,step.vmid);
    return irDialog("Resume replica operation",destination.field+
      `<p>Keep the requested ${vmware?"VM name":"VMID"} or choose another unused one at ${esc(target.label)}. Airgap retains any previous copy.</p>`,
      "Review",()=>{
        const vmid=destination.value();
        return ()=>submit(vmid===step.vmid ? null : vmid);
      });
  }
  if (op==="stop-drill") {
    const location=drillLocation(drill);
    const site=plan[location.side];
    const name=replicaGuestLabel(site,location.guest);
    const body=vmware ? shutdown(location)+"Airgap will verify that the drill VM is powered off and isolated, then retain it."
      : `Request a graceful guest shutdown for ${name} at ${site.label} and retain the stopped VM.`;
    return request({op,drill},REPLICA_ACTIONS[op],body);
  }
  if (op==="cutover") {
    const name=replicaGuestLabel(plan.recovery,copy.location.guest);
    const prerequisite=vmware ? shutdown(plan.active)+"Airgap will verify that the origin VM is powered off and isolated."
      : `Shut down ${serving} at ${source.label} before continuing. Airgap will disconnect and fence it.`;
    return request({op,replica:copy.operation},REPLICA_ACTIONS[op],
      `${prerequisite} Airgap will start ${name} at ${plan.recovery.label} from the point captured ${when(Date.parse(copy.point.time)/1000)}. Changes after that point will stay on the fenced source.`,
      "CUTOVER "+plan.id);
  }
  const target=op==="return" ? plan.origin : plan.recovery;
  const destination=replicaDestination(target);
  const available=op==="replicate" ? ivNativePoints(D).filter(p=>replicaMatchesPoint(source,plan.active.guest,p)) : [];
  const hint={
    replicate:`Create a stopped, disconnected copy at ${target.label}.`,
    drill:`Boot a separate copy at ${target.label} with no network adapter. The prepared replica is retained.`,
    return:vmware ? shutdown(plan.active)+
      `Airgap verifies that the recovery VM is powered off and isolated, captures its final changes, and starts a fresh VM at ${target.label}. Previous VMs are retained.`
      : `Airgap disconnects and gracefully shuts down ${serving} at ${source.label}, captures its final changes, fences it, and starts a fresh VM at ${target.label}. Previous VMs are retained.`
  }[op];
  const label=REPLICA_ACTIONS[op];
  irDialog(label,`<p>${esc(hint)}</p>`+destination.field+
    (available.length ? irField("rp-snapshot","Recovery point",[["fresh","Capture a fresh point"],...available.map(p=>[p.key,when(p.time)+" · "+p.key])]) : ""),
    "Review",()=>{
      const vmid=destination.value();
      const step={op,vmid};
      const point=$("rp-snapshot")?.value;
      const selected=available.find(p=>p.key===point);
      if (op==="replicate") step.snapshot=selected?.key || null;
      if (op==="drill") step.replica=copy.operation;
      const capture=op==="replicate" ? (selected ? ` Use the point captured ${when(selected.time)}.` : " Capture a fresh point.") : "";
      return ()=>request(step,label,`${hint} The new VM will use ${vmware?"the name":"VMID"} ${vmid}.${capture}`,
        op==="return" ? "RETURN "+plan.id : null);
    });
}

$("iv-replication").onclick=ivReplication;
const IV_COVERAGE_STATES = {
  current:["Within objective","good"], overdue:["Overdue","bad"], missing:["Missing point","bad"],
  unknown:["Evidence unavailable","warn"], not_observed:["Identity absent","warn"]
};
const IV_COVERAGE_PAGE = 10;
let ivCoveragePage = 0;

function ivCoveragePoint(point) {
  if (!point) return "<span>—</span>";
  const check = ({vcenter:"Appliance archive",ha:"Configuration revision",tree:"Committed workstation point",vm:"VM image",media:"Storage snapshot"})[point.kind] ||
    (point.boot_check === "pass" ? "Boot check passed" : "Committed point");
  const key = JSON.stringify([point.kind, point.id]);
  return `<div><button type="button" class="g" data-coverage-point="${esc(key)}">${esc(jobDate(point.time))}</button><small>${check}</small></div>`;
}

function renderWorkloadCoverage(doc) {
  const panel = $("iv-coverage");
  panel.hidden = !doc;
  if (!doc) return;
  renderForestCoverage(doc);
  const counts = doc.counts || {};
  const gaps = (counts.overdue || 0) + (counts.missing || 0);
  const unknown = (counts.unknown || 0) + (counts.not_observed || 0);
  $("iv-coverage-count").textContent = [
    `${counts.current || 0} within objective`, `${gaps} missing or overdue`, `${unknown} unknown`
  ].join(" · ");
  const note = doc.source_error || doc.jobs_error || doc.roles_error ||
    (!doc.repository_available ? "The working repository needs a fresh, complete inventory." : "");
  $("iv-coverage-note").hidden = !note;
  $("iv-coverage-note").textContent = note || "";
  const filter = $("iv-coverage-status").value;
  const dc = $("iv-coverage-dc").checked;
  const query = $("iv-coverage-search").value.trim().toLowerCase();
  const rows = (doc.rows || []).filter(row =>
    (!dc || row.domain_controller) &&
    (filter === "all" || filter === row.status ||
      (filter === "attention" && (row.status !== "current" || row.retention_met === false))) &&
    (!query || [row.name,row.source_label,PLATFORMS[row.platform] || row.platform].some(text =>
      String(text || "").toLowerCase().includes(query)))
  ).toSorted((a,b) => Number(a.status === "current") - Number(b.status === "current") ||
     a.name.localeCompare(b.name) || String(a.source_label).localeCompare(String(b.source_label)));
  const pages = Math.max(1,Math.ceil(rows.length / IV_COVERAGE_PAGE));
  ivCoveragePage = Math.min(ivCoveragePage,pages-1);
  const display = rows.slice(ivCoveragePage * IV_COVERAGE_PAGE, (ivCoveragePage+1) * IV_COVERAGE_PAGE);
  const result = display.map(row => {
    const state = IV_COVERAGE_STATES[row.status] || IV_COVERAGE_STATES.unknown;
    const serviceJobs = (row.service_recovery || []).filter(e => D.protection?.jobs?.some(j => j.id === e.job))
      .map(e => ({id:e.job,name:e.name}));
    const jobs = [...row.jobs,...serviceJobs].map(job => `<button type="button" class="g" data-coverage-job="${esc(job.id)}">${esc(job.name)}</button>`).join("");
    const extra = ivAdditionalCoverage(row);
    const scope = row.service_recovery?.length ? "VM disk · " : row.workstation_recovery?.latest ? "Policy · " : "";
    const retention = row.retention_met == null ? "" :
      `<small>History ${row.retention_met ? "meets objective" : "below objective"} (${esc(row.policy.retention_days)} days)</small>`;
    return `<li class="iv-coverage-row">
      <div><strong>${esc(row.name)}</strong><small>${esc(row.source_label || row.source)} · ${esc(PLATFORMS[row.platform] || row.platform)}</small>
        ${row.domain_controller ? "<small>Domain controller · AD recovery evidence unavailable</small>" : ""}</div>
      <div>${jobStatus(scope + state[0],state[1])}<small>${esc(row.reason)}</small>${retention}</div>
      <div>${row.latest || !extra ? ivCoveragePoint(row.latest) : ""}${extra}</div>
      <div class="infra-tools iv-coverage-jobs">${jobs || "<small>No assigned job</small>"}</div>
    </li>`;
  }).join("");
  const body = result ? `<div class="iv-coverage-head" aria-hidden="true"><span>Workload</span><span>Objective</span><span>Latest points</span><span>Jobs</span></div><ul class="iv-coverage-list">${result}</ul>`
    : "<p>No workloads match these filters.</p>";
  const list = $("iv-coverage-rows");
  if (list.coverageHTML !== body) {
    list.innerHTML = body;
    list.coverageHTML = body;
  }
  $("iv-coverage-pages").hidden = pages === 1;
  $("iv-coverage-page").textContent = `Page ${ivCoveragePage+1} of ${pages}`;
  $("iv-coverage-pages").querySelector('[data-coverage-page="-1"]').disabled = ivCoveragePage === 0;
  $("iv-coverage-pages").querySelector('[data-coverage-page="1"]').disabled = ivCoveragePage >= pages-1;
}

function renderForestCoverage(doc) {
  const forests = doc.forests || [];
  $("iv-forests").hidden = !forests.length && !doc.forest_error;
  $("iv-forest-error").hidden = !doc.forest_error;
  $("iv-forest-error").textContent = doc.forest_error || "";
  const list = $("iv-forest-list");
  const expanded = new Set([...list.querySelectorAll("details[open]")].map(element => element.dataset.forest));
  const compliance = {
    compliant:["Backup policy met","good"], backup_gap:["Backup gap","bad"],
    inventory_unknown:["Directory inventory incomplete","warn"], evidence_unknown:["Backup evidence unavailable","warn"],
  };
  const enrollment = {
    audit: "Audit and alert", enrolled: "Enrolled in automatic job", discovery_required: "Refresh forest discovery",
    mapping_required: "Resolve controller mapping", job_unavailable: "Assigned job unavailable",
    job_inactive: "Enable the assigned automatic job", membership_unknown: "Review job membership",
    outside_job: "Controller outside the assigned job", workload_unavailable: "Check workload and backup access",
    evidence_unknown: "Refresh recovery evidence",
  };
  const body = forests.map(forest => {
    const policy = forest.policy;
    const state = compliance[forest.backup_compliance] || compliance.evidence_unknown;
    const domains = forest.domains.map(domain => {
      const rows = domain.controllers.map(dc => {
        const current = IV_COVERAGE_STATES[dc.status] || IV_COVERAGE_STATES.unknown;
        const history = dc.retention_met == null ? "History unknown" :
          dc.retention_met ? "History meets objective" : "History below objective";
        return `<li class="iv-coverage-row">
          <div><strong>${esc(dc.name)}</strong><small>${dc.read_only ? "Read-only controller" : "Writable controller"}</small></div>
          <div>${jobStatus(...current)}<small>${esc(dc.reason)}</small></div>
          ${ivCoveragePoint(dc.latest)}
          <div><small>${esc(history)}</small><small>${dc.mapped ? dc.powered_on ? "Running VM" : "VM stopped or unavailable" : "Unmapped"}</small>
            ${dc.automatic_enrollment ? "<small>" + esc(enrollment[dc.automatic_enrollment] || "Automatic enrollment unavailable") + "</small>" : ""}</div>
        </li>`;
      }).join("");
      const unresolved = domain.unresolved.map(name => `<li>${esc(name)} · Directory identity unavailable</li>`).join("");
      return `<section><h4>${esc(domain.dns_name)} ${domain.complete ? "" : jobStatus("Incomplete","warn")}</h4>
        ${domain.writable === 0 && domain.complete ? "<p>No writable controller in the discovery report.</p>" : ""}
        ${rows || unresolved ? `<ul class="iv-coverage-list">${rows}${unresolved}</ul>` : "<p>No controllers listed.</p>"}</section>`;
    }).join("");
    const mode = policy.automatic ? "Automatic" : "Audit and alert";
    const job = forest.job ? `<button type="button" class="g" data-coverage-job="${esc(forest.job)}">Open protection job</button>` : "";
    const review = forest.ad_recovery;
    const recovery = forest.ad_recovery_verified === true ? `Forest recovery scope verified on ${jobDate(review?.checked_at)}` :
      review?.state === "selected_scope_reviewed" ? `Selected recovery scope verified on ${jobDate(review.checked_at)}` : "AD recovery unverified";
    const error = forest.error ? `<p>${esc(forest.error)}</p>` : "";
    return `<details class="iv-forest" data-forest="${esc(forest.id)}"${expanded.has(forest.id) ? " open" : ""}>
      <summary><strong>${esc(forest.dns_name)}</strong> ${jobStatus(...state)}</summary>
      <p>${esc(forest.compliant)} of ${esc(forest.total)} controllers meet policy · ${esc(forest.mapped)} mapped</p>
      <p>${esc(mode)} · ${esc(policy.max_age_hours)} hours maximum age · ${esc(policy.retention_days)} days minimum history</p>
      <p>Directory report ${esc(jobDate(forest.observed_at))} · ${recovery}</p>
      ${job}${error}${domains || "<p>Import a discovery report for this forest.</p>"}
    </details>`;
  }).join("");
  if (list.forestHTML !== body) {
    list.innerHTML = body;
    list.forestHTML = body;
  }
}

$("iv-coverage").addEventListener("input", () => {
  ivCoveragePage = 0;
  renderWorkloadCoverage(D?.workload_protection);
});
$("v-inventory").addEventListener("click", event => {
  const control = event.target.closest("button");
  if (!control || control.disabled) return;
  const {coveragePage,coverageJob,coveragePoint} = control.dataset;
  if (coveragePage) {
    ivCoveragePage += Number(coveragePage);
    renderWorkloadCoverage(D?.workload_protection);
    if (control.disabled) $("iv-coverage-pages").querySelector("button:not(:disabled)")?.focus();
  } else if (coverageJob) {
    JOBS_UI.selected = coverageJob;
    go("jobs");
  } else if (coveragePoint) {
    const [kind,key] = JSON.parse(coveragePoint);
    if (kind === "native") {
      const point = ivNativePoints(D).find(point => point.key === key);
      return point ? ivNativeRecovery([point], key) : toast("The recovery point is unavailable.",true);
    }
    // A prior Restore visit can leave Home Assistant on an older history page.
    // Inventory links always point to a revision in the current inventory.
    const point = kind === "ha" ? D.inventory.ha.commits.find(c => c.rev === key) :
      pointsOf(D,kind).find(point => point.key === key);
    if (!point) return toast("The recovery point is unavailable.",true);
    pick(kind,key,point.vm);
    go("restore");
  }
});
$("iv-storage").onclick=()=>storageDialog();
$("iv-native").onclick=()=>ivNativeRecovery(ivNativePoints(D));
$("iv-export").onclick=ivExport;
$("iv-list").before($("iv-page"));
$("iv-list").insertAdjacentHTML("afterend",'<div id="iv-removed"></div>');
$("iv-notice").tabIndex=-1;
$("v-inventory").addEventListener("click",ev=>{
  const id=ev.target.closest("[data-cl-system]")?.dataset.clSystem;
  if (!id) return;
  Cleanup.open.add(id);
  // Clean up folds away the systems it does not call retired.
  if (Cleanup.data.survey.systems.find(s=>s.id===id)?.cover.state!=="retired") Cleanup.open.add("rest");
});
$("iv-page").innerHTML=`
  <small id="iv-count" role="status"></small>
  <select id="iv-size" aria-label="Rows per page" hidden><option value="auto">Auto</option><option value="page">${PAGE_SIZE} rows</option><option value="all">Show all</option></select>
  <nav class="infra-tools" id="iv-paging" aria-label="Inventory pages" hidden>
    <button type="button" class="g" id="iv-prev" data-iv="prev">Previous</button>
    <button type="button" class="g" id="iv-next" data-iv="next">Next</button>
  </nav>
  <button type="button" class="g" id="iv-open-detail" data-iv="show-details" aria-controls="iv-detail" hidden>View details</button>`;
$("iv-filter").add(new Option("Inaccessible","inaccessible"));
$("iv-scope-select").onchange=()=>ivNavigate($("iv-scope-select").value);
$("iv-search").oninput=$("iv-filter").onchange=$("iv-size").onchange=()=>{IV.page=0;ivRefreshTable(true);};
$("iv-detail").onchange=(e)=>{if(e.target.id==="iv-point"){ IV.point=e.target.value;ivRecovery(); }};
$("v-inventory").addEventListener("click",ev=>{
  const b=ev.target.closest("button");
  if(!b || b.disabled || !D) return;
  if(b.dataset.linkService) return ivLinkService(b.dataset.linkService);
  const {fold,scope,row,iv}=b.dataset;
  if(fold) {
    if(IV.folded.has(fold)) IV.folded.delete(fold); else IV.folded.add(fold);
    return renderInventory(D);
  }
  if(scope!=null) return ivNavigate(scope);
  if(row) {
    const previous=$("iv-list").querySelector("[data-row].current");
    previous?.classList.remove("current");
    previous?.setAttribute("aria-pressed","false");
    b.classList.add("current");
    b.setAttribute("aria-pressed","true");
    ivPaintDetails(IV.tree.get(row));
    return ivOpenDetails();
  }
  if(!iv) return;
  if(iv==="show-details") return ivOpenDetails(true);
  if(iv==="back") return ivCloseDetails();
  if(iv==="copy-name") return ivCopyOriginalName();
  if(iv==="clear") return ivNavigate("");
  if(iv==="add") return inventoryAdd();
  if(iv==="prev" || iv==="next") {
    IV.page+=iv==="next"?1:-1;
    ivRefreshTable(true);
    if (b.disabled) $(iv==="next" ? "iv-prev" : "iv-next").focus({preventScroll:true});
    return;
  }
  if(iv==="job-open") {JOBS_UI.selected=b.dataset.jobId; return go("jobs");}
  if(iv==="unhide") return ivHide({kind:"inventory-unhide",source:b.dataset.source,object:b.dataset.object});
  if(iv==="remove" || iv==="scan") {
    const s=IV.tree.get(IV.scope)?.src;
    if(!s || IV.busy) return;
    return inventoryChange(iv==="scan" ? {kind:"inventory-rescan",source:s.id}:{kind:"inventory-remove",source:s.id,confirm:s.label});
  }
  const context=b.closest("[data-menu-row]")?.dataset;
  const r=IV.tree.get(context?.menuRow ?? IV.selected);
  if(!r) return;
  const o=r.obj,s=r.src,vm=o.engine_vm;
  const point=context
    ? r.history.find(p=>p.key===context.menuPoint && p.kind===context.menuPointKind)
    : r.history.find(p=>p.key===IV.point);
  if(iv==="membership") return jobMembership(s,o);
  if(iv==="access") return jobPermissions(s,o);
  if(iv==="replace") return storageDialog(s,o);
  if(iv==="hide") return ivHide({kind:"inventory-hide",source:s.id,object:o.id,selection:o.remove_token},r.displayName);
  if(iv==="children") return ivNavigate(r.key);
  if(iv==="source") return ivNavigate(s.id);
  if(iv==="backup" && o.backup_token) {
    const action={kind:"inventory-backup",source:s.id,object:o.id,selection:o.backup_token};
    if(o.backup_type==="storage") return act(action,"Back up storage volume",`Create a temporary snapshot of ${o.name}, copy it to your backup storage, verify the point and clean up the temporary snapshot.`);
    if (s.platform==="cloud" && o.records_existing) return act(action,"Record provider recovery point",`Check the latest eligible point for ${o.name} in ${s.instance}. Airgap records its original capture time. Azure controls backup creation and expiry.`,null,{ok:"Record point"});
    if (s.platform==="cloud") return act(action,"Create provider snapshot",`Protect ${o.name} in ${s.instance}. The provider stores the data and may charge for storage or copies. Airgap saves an encrypted receipt.`,null,{ok:"Create snapshot"});
    if (s.platform==="export") return act(action,"Back up workload data",`Read ${o.name} from ${s.instance}, encrypt it in the Airgap repository and verify the saved bytes.`,null,{ok:"Start backup"});
    if(o.backup_type==="native") return act(action,"Back up native workload",`Capture the configuration and data of ${o.name} on ${s.label}, then verify the recovery point.`,null,{ok:"Start backup"});
    return o.backup_type==="engine" ? manualVmBackup(vm,action,s.label) :
      act(action,"Run backup job",`Rescan ${s.label} and request the configured job for ${o.name} once. Check the job history for its result.`,null,{ok:"Run job"});
  }
  if(iv.startsWith("tree-")) return workstationAction(s,iv.slice(5),point);
  if(iv==="engine-rollup" && point?.kind==="engine") return engineRollupDialog(point.key);
  if(iv==="native-recover" && point) return ivNativeRecovery(r.history.filter(p=>p.kind==="native"),point.key);
  if(iv==="recover" || iv==="files") {
    if(!point) return;
    pick(iv==="files"?"files":point.kind,point.key,vm);
    return go("restore");
  }
  if(iv==="verify" && point) return engineClick({dataset:{eng:"verify",snap:point.key}});
  if(iv==="boot") return engineClick({dataset:{eng:"boot",vm}});
  if(iv==="ready") return act({kind:"engine-readiness",vm},"Inspect KVM readiness",`Check the newest snapshot of ${vm} for a KVM migration. See the readiness report on the dashboard.`);
  if(iv==="guard" || iv==="proxy") {
    const entry=D.maintenance.find(m=>iv==="guard"?m.task.vm===vm:m.task.host===o.name);
    if(entry) runMaintenance(entry);
  }
});
