// The operator menu is derived from validated engine tasks. The server
// reconstructs capabilities from the site, installed services and store.
const OPS = {open:new Set(), logs:new Map(), items:[], actions:[], taskPage:0, historyPage:0};
const OP_PAGE_SIZE = 6;
const MEDIA_ACTIONS = {
  "image-backup":["Back up a frozen disk","Capture a registered QEMU, LVM or Ceph RBD image. Optionally reuse a previous point for the same disk."],
  "image-online":["Capture a live LVM volume","Take a temporary thin snapshot of one live logical volume for a crash-consistent backup."],
  "cephfs-backup":["Back up a CephFS tree","Capture a registered subtree at a CephFS snapshot."],
  "ls-image":["List an offline image","Read a guest directory in a registered image. The listing appears in the action log."],
  "cp-image":["Copy from an offline image","Stage one guest file from a registered image in a new private restore directory."],
  "restore":["Stage a snapshot file","Recover a stored file, disk or captured path into a new private directory on the backup server."],
  "restore-kvm":["Export a VM for KVM","Stage raw disks, hardware details and KVM import notes. The engine converts a VM marked for conversion before publishing the result."],
  "mount":["Mount read-only","Expose the selected snapshot on the backup server. Unmount it before collecting garbage."],
  "unmount":["Unmount a snapshot","Close guest files and release a read-only snapshot mount."],
  "verify":["Verify a snapshot","Check all stored files against their recorded hashes without writing a restored copy."]
};
const OPENSTACK_ACTIONS = {
  backup:["Back up an OpenStack volume","Capture the registered volume. Active workloads are captured crash-consistently."],
  status:["Check an OpenStack recovery point","Look up the selected recovery point and its reported backup status."],
  restore:["Restore an OpenStack volume","Restore the selected point to a new detached Cinder volume. The operation reports its verification in the action log."]
};

function openstackDialog(op, choices) {
  const [label,detail]=OPENSTACK_ACTIONS[op];
  const sources=choices.map(s=>[s.id,s.label+" · "+s.provider]);
  const needPoint=op!=="backup";
  irDialog(label,`<p>${esc(detail)}</p>`+irField("op-openstack-source","Registered volume",sources)
    +(needPoint?'<div id="op-openstack-points"></div>':""),"Review",()=>{
    const source=$("op-openstack-source").value;
    const selected=choices.find(s=>s.id===source);
    const task={op:"openstack-"+op, source};
    if(needPoint) {
      task.point=$("op-openstack-point").value.trim();
      if(selected.managed && !/^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(task.point))
        throw new Error("Enter the complete backup UUID from the provider receipt.");
      if(!selected.managed && !selected.points.includes(task.point))
        throw new Error("Choose a recovery point for this volume.");
    }
    return ()=>act({kind:"media",task},label,
      `${selected.label} · ${selected.provider}${task.point?" · "+task.point:""}. ${detail}`,
      op==="restore"?source:null,{ok:op==="restore"?"Restore":"Run"});
  });
  if(needPoint) {
    const update=()=>{
      const selected=choices.find(s=>s.id===$("op-openstack-source").value);
      $("op-openstack-points").innerHTML=selected.managed
        ? '<label>Provider backup UUID<input id="op-openstack-point" type="text" required maxlength="36" autocomplete="off" spellcheck="false"></label><p>Use the backup UUID from the action log or the provider backup list.</p>'
        : irField("op-openstack-point","Airgap recovery point",selected.points.map(p=>[p,p]));
    };
    $("op-openstack-source").onchange=update;
    update();
  }
}
function runMaintenance(entry) {
  if(entry.disabled) return toast(entry.disabled,true);
  const {task,label,confirm,detail}=entry;
  const ok={"run-job":"Start job","test-alert-delivery":"Send test alert"}[task.op] || "Run";
  return act({kind:"maintenance",task},label,detail,confirm,{ok});
}

function snapshotTools(p) {
  const cta=(op,label)=>`<button data-media="${op}" data-snapshot="${esc(p.snapshot)}">${label}</button>`;
  const mount=p.mounted?"unmount":"mount";
  return (p.media ? actx("Verify",MEDIA_ACTIONS.verify[1],cta("verify","Verify snapshot")) :
    actx("Export to KVM",MEDIA_ACTIONS["restore-kvm"][1],cta("restore-kvm","Export for KVM"))) +
    actx("Snapshot mount",MEDIA_ACTIONS[mount][1],cta(mount,p.mounted?"Unmount":"Mount read-only")) +
    actx("Stage stored file",MEDIA_ACTIONS.restore[1],cta("restore","Choose file"));
}

function chooseInstantHost(vm,snapshot) {
  const hosts=(D.maintenance || []).map(m=>m.task.host).filter(h=>h && h!=="all");
  const fields=irField("ir-host","ESXi host",[["@auto","Automatic placement"],...hosts.map(h=>[h,h])]);
  irDialog("Instant recovery",`<p>Start ${esc(vm)} from ${esc(snapshot)} on the isolated network. Writes go to scratch space. The original VM stays in place.</p>`+fields,"Review",()=>{
    const target=$("ir-host").value;
    const action={kind:"engine-instant",snapshot};
    if(target!=="@auto") action.host=target;
    return ()=>act(action,"Run from backup",`Start zz-instant-${vm} from ${snapshot} ${action.host?"on "+target:"using automatic placement"}. Use Keep to move it onto a datastore or Stop to discard the changes.`,null,{ok:"Start"});
  });
}

function mediaChoices(d,op) {
  if(op==="restore-kvm") return d.media?.restore_kvm || [];
  if(op==="unmount") return [...new Set([...(d.inventory?.engine?.mounted || []),...(d.engine?.points || []).filter(p=>p.mounted).map(p=>p.snapshot)])];
  if(["mount","restore","verify"].includes(op)) return d.media?.restore || [];
  return (d.media?.sources || []).filter(s=>s.ops.includes(op));
}

function mediaDialog(op,fixed) {
  const [label,detail]=MEDIA_ACTIONS[op], choices=mediaChoices(D,op);
  const source=!["mount","unmount","restore","restore-kvm","verify"].includes(op);
  const picklist=choices.map(c=>source?[c.id,c.label+" · "+c.kind]:[c,c]);
  if(!picklist.length || (fixed && !choices.includes(fixed))) return toast("This operation has no matching source or snapshot.",true);
  let form=`<p>${esc(detail)}</p>`+irField("op-target",source?"Registered source":"Snapshot",picklist);
  if(op==="image-backup") form+=irField("op-base","Previous snapshot",[]);
  if(op==="image-online") form+='<p>Confirm the source ID on the next screen. A temporary thin snapshot requires free pool space.</p>';
  if(op==="restore") form+='<label>Relative path in the snapshot<input type="text" id="op-path" required placeholder="disk0.raw"></label><p>To recover a file inside a VM, use Browse files on the Restore page.</p>';
  if(op==="ls-image" || op==="cp-image") form+=`<label>Absolute path in the guest<input type="text" id="op-path" required value="${op==="ls-image"?"/":""}" placeholder="/etc/hostname"></label>`;
  irDialog(label,form,"Review",()=>{
    const target=$("op-target").value;
    const task=source?{op,source:target}:{op,snapshot:target};
    if(op==="image-backup" && $("op-base").value!=="@full") task.previous=$("op-base").value;
    if(op==="restore") task.file=$("op-path").value;
    if(op==="ls-image" || op==="cp-image") task.path=$("op-path").value;
    const action=["mount","unmount","verify"].includes(op) ? {kind:"engine-"+op,snapshot:target} : {kind:"media",task};
    return ()=>act(action,label,`${target}${task.file?" / "+task.file:task.path?" "+task.path:""}. ${detail}`,
      op==="image-online"?target:null,{ok:"Run"});
  });
  if(fixed) { $("op-target").value=fixed; $("op-target").disabled=true; }
  if(op==="image-backup") {
    const update=()=>{
      const src=choices.find(c=>c.id===$("op-target").value);
      $("op-base").innerHTML=irOptions([["@full","No previous point"],...src.previous.map(p=>[p,p])]);
    };
    $("op-target").onchange=update;
    update();
  }
}

function operationEntries(d) {
  const entries=[], targets=new Map();
  for(const item of d.maintenance || []) {
    const {task}=item;
    if(task.op==="restore-guard-check" || (task.op==="proxy-ensure" && task.host!=="all")) {
      if(!targets.has(task.op)) targets.set(task.op,[]);
      targets.get(task.op).push(item);
    } else {
      entries.push({...item,key:JSON.stringify(["maintenance",task.op,task.job,task.host]),
        action:"Review",run:()=>runMaintenance(item),search:[task.op,task.job,task.host].filter(Boolean).join(" ")});
    }
  }
  for(const [op,items] of targets) {
    const {group,detail}=items[0],guard=op==="restore-guard-check";
    const label=guard?"Check restore write guard":"Manage a host proxy";
    const choices=items.map((i,n)=>[n,i.task.vm || i.task.host]);
    entries.push({key:op,group,label,detail,action:guard?"Choose VM":"Choose host",
      search:choices.map(c=>c[1]).join(" "),disabled:items.every(i=>i.disabled)?items[0].disabled:null,
      run:()=>irDialog(label,`<p>${esc(detail)}</p>`+irField("op-binding",guard?"Virtual machine":"Host",choices),"Review",()=>{
        const item=items[Number($("op-binding").value)];
        if(item.disabled) throw new Error(item.disabled);
        return ()=>runMaintenance(item);
      })});
  }
  for(const [op,[label,detail]] of Object.entries(MEDIA_ACTIONS)) {
    const recovery=["restore","restore-kvm","mount","unmount","verify"].includes(op);
    const choices=mediaChoices(d,op);
    const disabled=choices.length?null:recovery?(op==="unmount"?"No active mounts.":"No matching snapshot in this store."):
      d.media?.error || "Register a matching source in console.media_sources.";
    entries.push({key:op,group:recovery?"Recovery":"Images and files",label,detail,disabled,
      action:recovery?"Choose snapshot":"Choose source",run:()=>mediaDialog(op),
      search:[op,...choices.map(c=>typeof c==="string"?c:[c.label,c.id,c.kind].join(" "))].join(" ")});
  }
  if(d.media?.openstack?.length || d.media?.openstack_error) {
    for(const [op,[label,detail]] of Object.entries(OPENSTACK_ACTIONS)) {
      const choices=(d.media.openstack || []).filter(s=>op==="backup" || s.managed || s.points.length);
      entries.push({key:"openstack-"+op,group:"OpenStack",label,detail,
        disabled:choices.length?null:d.media.openstack_error || "No OpenStack recovery points are available.",
        action:"Choose volume",run:()=>openstackDialog(op,choices),
        search:choices.map(s=>[s.label,s.id,s.provider].join(" ")).join(" ")});
    }
  }
  for(const s of d.infrastructure?.sources || []) {
    if(!s.report) continue;
    entries.push({key:JSON.stringify(["workstation",s.id]),group:"Jobs",label:s.label,action:"View in Inventory",
      detail:"Workstation backup, scrub and recovery",search:s.address+" independent baseline",
      run:()=>{go("inventory");ivNavigate(s.id);}});
  }
  return entries.toSorted((a,b)=>Number(b.group==="Jobs")-Number(a.group==="Jobs") || a.group.localeCompare(b.group));
}

function opFilter(text) {
  const words=text.toLowerCase().trim().split(/\s+/).filter(Boolean);
  return (...fields)=>{
    const value=fields.filter(Boolean).join(" ").toLowerCase();
    return words.every(word=>value.includes(word));
  };
}

function opPage(kind,rows,anchor) {
  const position=anchor ? rows.findIndex(item=>(item.key || item.id)===anchor) : -1;
  const limit=Math.max(0,Math.ceil(rows.length/OP_PAGE_SIZE)-1);
  const page=position<0 ? Math.max(0,Math.min(OPS[kind+"Page"],limit)) : Math.floor(position/OP_PAGE_SIZE);
  OPS[kind+"Page"]=page;
  const start=page*OP_PAGE_SIZE;
  const visible=rows.slice(start,start+OP_PAGE_SIZE);
  const last=start+visible.length;
  const counter=$(`op-${kind}-count`);
  const first=visible.length===1?last:`${start+1}–${last}`;
  const unit=kind==="task"?"task":"action";
  const count=rows.length?`${first} of ${rows.length} ${unit}${rows.length===1?"":"s"}`:`0 ${unit}s`;
  if(counter.textContent!==count) counter.textContent=count;
  $(`op-${kind}-paging`).hidden=rows.length<=OP_PAGE_SIZE;
  $(`op-${kind}-prev`).disabled=start===0;
  $(`op-${kind}-next`).disabled=last>=rows.length;
  return visible;
}

function opTaskRow({key,label,disabled,confirm,action}) {
  return `<li class="op-task">
    <div><p>${esc(label)}</p>${disabled?`<small class="ir-amber">${esc(disabled)}</small>`:""}</div>
    <button type="button" class="${confirm?"d":"g"}" data-operation="${esc(key)}"
      aria-label="${esc((disabled?"Unavailable":action)+" · "+label)}"${disabled?" disabled":""}>${disabled?"Unavailable":esc(action)}</button>
  </li>`;
}

function renderOperationTasks(anchor) {
  const group=$("op-group").value, availability=$("op-availability").value;
  const match=opFilter($("op-search").value);
  const filtered=OPS.items.filter(item=>
    (!group || item.group===group) &&
    (!availability || (availability==="available")===!item.disabled) &&
    match(item.label,item.detail,item.group,item.search,item.disabled));
  const visible=opPage("task",filtered,anchor);
  const groups=Map.groupBy(visible,item=>item.group);
  $("op-tools").innerHTML=[...groups].map(([name,items])=>
    `${group?"":`<h3 class="op-group-title">${esc(name)}</h3>`}<ul class="op-task-list">${items.map(opTaskRow).join("")}</ul>`
  ).join("") || '<p class="op-empty">No matching tasks.</p>';
}

function opActionState(action) {
  if (action.state==="ok") return /queued|requested|submitted/i.test(action.message) ? "Accepted" : "Completed";
  return ({queued:"Queued",running:"Running",failed:"Failed","pending-approval":"Awaiting approval"})[action.state] || action.state;
}

async function operationLog(details) {
  if (!details.isConnected) return;
  const id=details.dataset.log;
  const box=details.querySelector("pre");
  if (!details.open) {
    OPS.open.delete(id);
    OPS.logs.delete(id);
    return;
  }
  OPS.open.add(id);
  let text;
  try {
    text=(await api("/api/actions/"+encodeURIComponent(id)+"/log")) || "Waiting for output.";
  } catch (e) {
    text=e.message;
  }
  if (!details.isConnected || !details.open) return;
  OPS.logs.set(id,text);
  if (text!==box.textContent) box.textContent=text;
}

function opHistoryRow(a) {
  const state=opActionState(a);
  const time=when(a.requested_at);
  const tone=a.state==="ok"?"ir-good":a.state==="failed"?"ir-alert":"ir-amber";
  return `<details class="op-history-entry" data-log="${esc(a.id)}"${OPS.open.has(a.id)?" open":""}>
    <summary>${irIcon("more")}<b>${esc(a.summary)}</b><span class="op-history-state ${tone}">${esc(state)}</span>
      <span class="op-history-time">${esc(time)}</span></summary>
    <div class="op-history-detail"><p>${esc(a.requested_by)} · ${esc(a.id)}</p><p>${esc(a.message)}</p>
    ${a.download?`<a href="/api/download/${encodeURIComponent(a.id)}">Download file</a>`:""}
    <pre>${esc(OPS.logs.get(a.id) || "Loading output…")}</pre></div></details>`;
}

function renderOperationHistory(anchor) {
  const filter=$("op-history-state").value;
  const match=opFilter($("op-history-search").value);
  const filtered=OPS.actions.filter(a=>{
    const state=opActionState(a);
    const stateMatch=filter==="Active" ? state==="Queued" || state==="Running" : !filter || state===filter;
    return stateMatch && match(a.summary,a.id,a.requested_by,a.message,state);
  });
  const visible=opPage("history",filtered,anchor);
  const history=$("op-history");
  history.innerHTML=visible.map(opHistoryRow).join("") ||
    `<p class="op-empty">${OPS.actions.length?"No matching actions.":"No actions yet."}</p>`;
  for (const details of history.querySelectorAll("details")) details.ontoggle=()=>operationLog(details);
}

function opFocusKey(control) {
  if (control.id) return control.id;
  const {operation}=control.dataset;
  if (operation != null) return operation;
  const id=control.closest("[data-log]")?.dataset.log;
  return id ? JSON.stringify(["log",id,control.tagName,control.getAttribute("href")]) : null;
}

function renderOperations(d) {
  irRefreshView($("v-operations"),opFocusKey,$("op-search"),()=>paintOperations(d));
}

function paintOperations(d) {
  const active=document.activeElement;
  const task=active.dataset.operation || (OPS.taskPage && $("op-tools").querySelector("[data-operation]")?.dataset.operation);
  const history=$("op-history");
  const action=active.closest("[data-log]")?.dataset.log || history.querySelector("details[open]")?.dataset.log ||
    (OPS.historyPage && history.firstElementChild?.dataset.log);
  OPS.items=operationEntries(d);
  OPS.actions=d.actions;
  const current=new Set(OPS.actions.map(a=>a.id));
  for (const id of OPS.open) {
    if (current.has(id)) continue;
    OPS.open.delete(id);
    OPS.logs.delete(id);
  }
  const groups=[...new Set(OPS.items.map(i=>i.group))];
  const group=$("op-group");
  const selected=group.value;
  const options=irOptions([["","All groups"],...groups.map(name=>[name,name])]);
  if (group.innerHTML!==options) {
    group.innerHTML=options;
    group.value=groups.includes(selected)?selected:"";
  }
  renderOperationTasks(task);
  renderOperationHistory(action);
}

function opInitPager(kind,noun,render) {
  const page=$(`op-${kind}-page`);
  page.className="op-pager";
  page.innerHTML=`<small role="status" id="op-${kind}-count"></small>
    <nav id="op-${kind}-paging" class="infra-tools" aria-label="${noun} pages" hidden>
    <button type="button" class="g" data-step="-1" id="op-${kind}-prev">Previous</button>
    <button type="button" class="g" data-step="1" id="op-${kind}-next">Next</button></nav>`;
  page.onclick=e=>{
    const button=e.target.closest("button[data-step]");
    if (!button || button.disabled) return;
    OPS[kind+"Page"]+=Number(button.dataset.step);
    render();
    if (button.disabled) $(`op-${kind}-${button.dataset.step==="1"?"prev":"next"}`).focus({preventScroll:true});
  };
}

$("op-nav").insertAdjacentHTML("beforeend",`<select id="op-group" aria-label="Task group"></select>
  <select id="op-availability" aria-label="Task availability"><option value="">Any availability</option>
  <option value="available">Available</option><option value="unavailable">Unavailable</option></select>`);
$("op-history-controls").innerHTML=`<input type="search" id="op-history-search" aria-label="Search action history" placeholder="Search history" autocomplete="off">
  <select id="op-history-state" aria-label="Action status">
  ${irOptions([["","All statuses"],["Active","Active"],["Failed","Failed"],["Accepted","Accepted"],["Completed","Completed"]])}</select>`;
for (const id of ["op-search","op-group","op-availability"]) {
  $(id).oninput=()=>{
    OPS.taskPage=0;
    renderOperationTasks();
  };
}
for (const id of ["op-history-search","op-history-state"]) {
  $(id).oninput=()=>{
    OPS.historyPage=0;
    renderOperationHistory();
  };
}
opInitPager("task","Task",renderOperationTasks);
opInitPager("history","Action history",renderOperationHistory);
$("op-refresh").onclick=load;
$("op-history-jump").onclick=()=>{
  const heading=$("op-history-title");
  heading.focus({preventScroll:true});
  heading.scrollIntoView({block:"start"});
};
$("op-tools").onclick=e=>{
  const button=e.target.closest("button[data-operation]");
  if (button && !button.disabled) OPS.items.find(item=>item.key===button.dataset.operation)?.run();
};
document.addEventListener("click",e=>{
  const b=e.target.closest("button[data-media]");
  if(b && !b.disabled && D) mediaDialog(b.dataset.media,b.dataset.snapshot);
});
