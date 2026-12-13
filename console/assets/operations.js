// The operator menu is derived from validated engine tasks. The server
// reconstructs capabilities from the site, installed services and store.
const OPS = {group:"Jobs", open:new Set(), items:[]};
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
      entries.push({...item,run:()=>runMaintenance(item),search:task.job||""});
    }
  }
  for(const [op,items] of targets) {
    const {group,detail}=items[0],label=op==="restore-guard-check"?"Check restore guard":"Manage a host proxy";
    const choices=items.map((i,n)=>[n,i.task.vm || i.task.host]);
    entries.push({group,label,detail,search:choices.map(c=>c[1]).join(" "),disabled:items.every(i=>i.disabled)?items[0].disabled:null,
      run:()=>irDialog(label,irField("op-binding",op==="restore-guard-check"?"Virtual machine":"Host",choices),"Review",()=>{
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
    entries.push({group:recovery?"Recovery":"Images and files",label,detail,disabled,run:()=>mediaDialog(op),
      search:op+" "+choices.map(c=>c.label||c).join(" ")});
  }
  for(const s of d.infrastructure?.sources || []) {
    if(!s.report) continue;
    entries.push({group:"Jobs",label:s.label,detail:"Open backup, scrub and recovery options for this workstation.",
      run:()=>{go("inventory");ivNavigate(s.id);}});
  }
  return entries;
}

function renderOperationCards() {
  const q=$("op-search").value.trim().toLowerCase();
  const groups=[...new Set(OPS.items.map(i=>i.group))].sort((a,b)=>a.localeCompare(b));
  if(!groups.includes(OPS.group)) OPS.group=groups[0];
  $("op-nav").innerHTML=groups.map(g=>`<button class="g" aria-pressed="${!q && OPS.group===g}" data-group="${esc(g)}">${esc(g)}</button>`).join("");
  $("op-tools").innerHTML=OPS.items.map(({group,label,detail,disabled,confirm,search},i)=>{
    if(q?![label,detail,group,search].some(v=>v?.toLowerCase().includes(q)):group!==OPS.group) return "";
    return `<article class="ir-panel op-card"><div class="ir-cap">${esc(group)}</div><h3>${esc(label)}</h3>
      <p>${esc(detail)}</p>${disabled?`<small class="ir-amber">${esc(disabled)}</small>`:""}
      <button class="${confirm?"d":""}" data-operation="${i}" aria-label="${esc(label)}"${disabled?" disabled":""}>${disabled?"Unavailable":confirm?"Review":"Open"}</button></article>`;
  }).join("") || '<p class="ir-note">No matching operation.</p>';
}

async function operationLog(details) {
  const id=details.dataset.log;
  const box=details.querySelector("pre");
  if(!details.open) { OPS.open.delete(id);return; }
  OPS.open.add(id);
  try {
    const data=await api("/api/actions/"+encodeURIComponent(id)+"/log");
    box.textContent=data || "Waiting for output.";
  } catch(e) { box.textContent=e.message; }
}

function opFocusKey(control) {
  if (control.id) return control.id;
  const {group,operation}=control.dataset;
  if (group != null) return JSON.stringify(["group",group]);
  if (operation != null) {
    const item=OPS.items[Number(operation)];
    if (item) return JSON.stringify(["operation",item.group,item.label,item.search]);
  }
  const id=control.closest("[data-log]")?.dataset.log;
  return id ? JSON.stringify(["log",id,control.tagName,control.getAttribute("href")]) : null;
}

function renderOperations(d) {
  irRefreshView($("v-operations"),opFocusKey,$("op-search"),()=>paintOperations(d));
}

function paintOperations(d) {
  OPS.items=operationEntries(d);
  renderOperationCards();
  const history=$("op-history");
  history.innerHTML=d.actions.map(a=>{
    const state=a.state==="ok" && /queued|requested|submitted/i.test(a.message)?"Accepted":a.state;
    return `<details class="op-history-entry" data-log="${esc(a.id)}"${OPS.open.has(a.id)?" open":""}>
      <summary><span>${esc(when(a.requested_at))}</span><b>${esc(a.summary)}</b><span class="${a.state==="ok"?"ir-good":a.state==="failed"?"ir-alert":"ir-amber"}">${esc(state)}</span></summary>
      <p>${esc(a.requested_by)} · ${esc(a.id)}</p><p>${esc(a.message)}${a.download?` <a href="/api/download/${encodeURIComponent(a.id)}">Download file</a>`:""}</p><pre>Loading output…</pre></details>`;
  }).join("") || '<p class="ir-empty">No actions yet.</p>';
  for(const el of history.querySelectorAll("details")) el.ontoggle=()=>operationLog(el);
}

$("op-search").oninput=renderOperationCards;
$("op-refresh").onclick=load;
$("op-nav").onclick=e=>{
  const b=e.target.closest("button[data-group]");
  if(!b)return;
  OPS.group=b.dataset.group;
  $("op-search").value="";
  renderOperationCards();
};
$("op-tools").onclick=e=>{
  const b=e.target.closest("button[data-operation]");
  if(b && !b.disabled) OPS.items[Number(b.dataset.operation)].run();
};
document.addEventListener("click",e=>{
  const b=e.target.closest("button[data-media]");
  if(b && !b.disabled && D) mediaDialog(b.dataset.media,b.dataset.snapshot);
});
