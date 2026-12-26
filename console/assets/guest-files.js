// One read-only file browser for local engine snapshots and completed VM exports.
// A staged receipt stays addressable even after the original rotates out of B2.
const GB={busy:false,source:null,listing:null,sequence:0};

function stagedImages(d) {
  return (d.inventory.disk.stages || []).flatMap(s=>{
    if (!s.vm_image?.disks?.length) return [];
    const {vm,point,disks}=s.vm_image;
    return [{vm,point,disks,stage:s.id,time:s.time,bytes:s.bytes,key:"stage:"+s.id}];
  });
}

function stageButton(s) {
  return `<button type="button" class="g" data-files-stage="${esc(s.stage)}" data-files-vm="${esc(s.vm)}" data-files-point="${esc(s.point)}">Browse files</button>`;
}

function fileSources(d) {
  const live=enginePoints(d).filter(p=>!p.media).map(p=>({
    key:p.snapshot, vm:p.vm, snapshot:p.snapshot, disks:p.disks?.length?p.disks:["disk0"],
    label:p.vm+" · "+p.run+(p.mounted?" · Mounted":"")
  }));
  // A server's backup has one set of folders where a virtual machine has disks.
  const servers=ivNativePoints(d).filter(p=>p.server).map(p=>({
    key:p.key, vm:p.name, snapshot:p.key, disks:["files"], server:true, label:p.name+" · "+ivPointTime(p)
  }));
  return live.concat(servers,stagedImages(d).map(p=>({...p,label:p.vm+" · "+p.point+" · Staged "+p.stage})));
}

function currentSource(d,key) {
  const matches=fileSources(d).filter(p=>p.key===key);
  return matches.length===1 ? matches[0] : null;
}

function clearGuestFiles() {
  closeApplicationRecovery();
  GB.listing=null;
  GB.sequence++;
  for (const id of ["gb-crumb","gb-list","gb-status"]) $(id).replaceChildren();
  $("gb-search").value="";
  $("gb-filter").hidden=true;
}

// Equality includes the disk, the original VM and the point as well as the
// receipt. Delayed results cannot repaint the browser of a different disk.
function guestIdentity(p,disk) {
  return p && JSON.stringify([p.key,p.vm,p.point,disk]);
}

function renderBrowser(d,requested) {
  const options=fileSources(d);
  const source=$("gb-snap"), part=$("gb-disk");
  const key=requested ?? (source.options.length ? source.value : options[0]?.key);
  const p=currentSource(d,key);
  const disk=p?.key===GB.key ? part.value : p?.disks[0];
  keepSelect("gb-snap",(p?"":option("","Choose a recovery point"))+options.map(x=>option(x.key,x.label)).join(""));
  source.value=p?.key || "";
  const valid=p && disk && p.disks.filter(x=>x===disk).length===1;
  keepSelect("gb-disk",(valid?"":option("","Choose a disk"))+(p?.disks||[]).map(x=>option(x,p.server?"All files":x)).join(""));
  part.value=valid?disk:"";
  part.disabled=!p;
  const next=guestIdentity(p,part.value);
  if (GB.source!==next) clearGuestFiles();
  GB.source=next;
  GB.key=p?.key;
  $("gb-open").disabled=!valid || GB.busy;
  $("gb-open").textContent=!p ? "Browse" : p.stage ? "Browse staged disk" : p.server ? "Browse files" : "Mount and browse";
  $("gb-note").textContent=!p ? "Choose a recovery point" : p.stage ? "Staged VM image · Opens read-only for each request" : p.server ? "Backup of a Linux server · Read-only" : "Read-only snapshot · Unmount when finished";
  const M=p?.stage ? [] : d.engine?.mounts || [];
  $("gb-mounts").innerHTML = M.length
    ? M.map((m) => `<div class="notice" style="display:flex;gap:10px;align-items:center"><span style="flex:1">${esc(m.snapshot)} mounted at ${esc(m.path)}${m.guest.length ? "; guest file system open: " + esc(m.guest.join(", ")) : ""}. A mounted snapshot holds off garbage collection; unmount when done.</span><button class="g" data-eng="unmount" data-snap="${esc(m.snapshot)}">Unmount</button></div>`).join("")
    : "";
}

function joinPath(dir, name) {
  return (dir === "/" ? "" : dir) + "/" + name;
}

function linkTarget(dir, target) {
  const parts = (target.startsWith("/") ? [] : dir.split("/").filter(Boolean));
  for (const c of target.split("/")) {
    if (!c || c === ".") continue;
    if (c === "..") parts.pop();
    else parts.push(c);
  }
  return "/" + parts.join("/");
}

function renderListing() {
  const L=GB.listing;
  if (!L) return;
  const segs=L.path.split("/").filter(Boolean);
  let acc="";
  const goLink=(path,label)=>`<button type="button" data-gb="${esc(path)}">${esc(label)}</button>`;
  $("gb-crumb").innerHTML=goLink("/","Root")+segs.map(name=>{
    acc+="/"+name;
    return " / "+goLink(acc,name);
  }).join("");
  $("gb-filter").hidden=false;
  const term=$("gb-search").value.toLowerCase().trim();
  const entries=L.entries.filter(e=>e.name.toLowerCase().includes(term));
  $("gb-count").textContent=(term ? n0(entries.length)+" of " : "")+n0(L.entries.length)+" listed"+(L.truncated?" · First 5,000 only":"");
  const up=L.path==="/"?"":'<tr><td colspan="4">'+goLink("/"+segs.slice(0,-1).join("/"),"Parent directory")+"</td></tr>";
  $("gb-list").innerHTML='<thead><tr><th>Name</th><th>Size</th><th>Modified</th><th>Action</th></tr></thead><tbody>'+up+
    (entries.map(e=>{
      const path=joinPath(L.path,e.name);
      const name=e.lossy ? '<span class="calm" title="This name cannot be represented exactly">'+esc(e.name)+'</span>'
        : e.kind==="d" ? goLink(path,e.name+"/")
        : e.kind==="l" ? esc(e.name)+" · "+(e.target ? goLink(linkTarget(L.path,e.target),"Open target "+e.target) : "Link target unavailable")
        : esc(e.name);
      const download=e.kind==="f" && !e.lossy
        ? `<button type="button" class="g" data-gbget="${esc(path)}" aria-label="Download ${esc(e.name)}">Download</button>` : "";
      const records=download && L.disk!=="files" && /\.(?:db|sqlite|sqlite3)$/i.test(e.name)
        ? ` <button type="button" class="g" data-gb-records="${esc(path)}" aria-label="Recover records from ${esc(e.name)}">Recover records</button>` : "";
      return `<tr><td>${name}</td><td class="m">${e.kind==="f"?esc(sz(e.size)):""}</td><td class="m">${e.mtime?esc(when(e.mtime)):""}</td><td>${download}${records}</td></tr>`;
    }).join("") || '<tr><td colspan="4" class="calm">'+(term?"No matching names.":"This directory is empty.")+'</td></tr>')+"</tbody>";
}

function guestAction(p,disk,path,operation) {
  if (p.server) return {kind:"native-recovery",task:{op:operation,snapshot:p.snapshot,path}};
  return p.stage ? {kind:"staged-vm-"+operation,stage:p.stage,vm:p.vm,point:p.point,disk,path} :
    {kind:"engine-"+operation,snapshot:p.snapshot,disk,path};
}

async function readGuest(path,operation="browse") {
  if (GB.busy) return;
  const p=currentSource(D,$("gb-snap").value), disk=$("gb-disk").value;
  if (!p || !disk || !p.disks.includes(disk) || guestIdentity(p,disk)!==GB.source)
    return toast("The selection changed. Choose the disk again.",true);
  const fetch=operation==="fetch", status=$("gb-status"), sequence=GB.sequence;
  const selection=()=>GB.sequence===sequence && GB.source===guestIdentity(currentSource(D,p.key),disk) && GB.source===guestIdentity(p,disk);
  GB.busy=true;
  $("gb-open").disabled=true;
  status.textContent=(fetch?"Preparing download for ":"Opening ")+disk+" · "+path+"…";
  try {
    const action=guestAction(p,disk,path,operation);
    let request;
    const res=await runAndWait(action,{location:"Operations",onStart:id=>{request=id;}});
    const point=p.stage ? ["vm",p.vm+"|"+p.point] : [p.server ? "native" : "engine",p.snapshot];
    if (!request || res.id!==request || res.kind!==action.kind) throw new Error("The response did not match this request. See Operations.");
    if (res.state!=="ok") throw new Error(res.message || "Guest files are unavailable.");
    if (res.recovery_point?.kind!==point[0] || res.recovery_point.key!==point[1]) throw new Error("The recovery point changed. Refresh and try again.");
    if (!selection()) {
      if (fetch) toast("Selection changed. The requested file is available in Operations.");
      return;
    }
    if (fetch) {
      if (res.download!==request+".file") throw new Error("No matching download was returned. See Operations.");
      const link="/api/download/"+encodeURIComponent(res.id);
      status.innerHTML=esc(res.message)+' <a class="dl" href="'+link+'">Download '+esc(res.download_name || "file")+'</a>';
      location.href=link;
      return;
    }
    const list=res.listing;
    if (!list || list.snapshot!==(p.stage || p.snapshot) || list.disk!==disk || list.path!==path || !Array.isArray(list.entries))
      throw new Error("The returned directory does not match the selected disk and path. Refresh and try again.");
    GB.listing=list;
    status.textContent=res.message;
    $("gb-search").value="";
    const moving=$("gb-list").contains(document.activeElement) || $("gb-crumb").contains(document.activeElement);
    renderListing();
    if (moving) $("gb-search").focus({preventScroll:true});
  } catch(e) {
    if (selection()) status.textContent=e.message;
    else toast(e.message,true);
  } finally {
    GB.busy=false;
    renderBrowser(D);
    load();
  }
}

function openGuestFiles(key) {
  const p=currentSource(D,key);
  if (!p) return toast("The selected recovery point is unavailable.",true);
  pick("files",p.key,p.vm);
  go("restore");
  showBrowser(p);
}

// A virtual machine still needs its disk chosen. A server has one set of folders, so they open.
async function showBrowser(p) {
  $("gb-disk").focus({preventScroll:true});
  gbCard.scrollIntoView({block:"center"});
  if (!p?.server || GB.listing) return;
  await readGuest("/");
  // Whoever went on to something else meanwhile stays there.
  if (GB.listing && document.activeElement===$("gb-disk")) $("gb-search").focus({preventScroll:true});
}

document.addEventListener("click",event=>{
  const button=event.target.closest("[data-files-stage]");
  if (!button || !D) return;
  const a=button.dataset;
  const stage=stagedImages(D).find(x=>x.stage===a.filesStage && x.vm===a.filesVm && x.point===a.filesPoint);
  if (!stage) return toast("That staged copy is no longer available.",true);
  openGuestFiles(stage.key);
});

document.addEventListener("click",ev=>{
  const a=ev.target.closest("[data-gb],[data-gbget],[data-gb-records]");
  if (!a || !GB.listing) return;
  ev.preventDefault();
  if (a.dataset.gbRecords) openApplicationRecovery(a.dataset.gbRecords);
  else if (a.dataset.gbget) readGuest(a.dataset.gbget,"fetch");
  else readGuest(a.dataset.gb);
});
$("gb-search").oninput=renderListing;
$("gb-snap").onchange=()=>{
  if (W.view==="restore" && W.kind==="files") {
    const p=currentSource(D,$("gb-snap").value);
    if (p) { pick("files",p.key,p.vm); renderRestore(D); }
  }
  renderBrowser(D);
};
$("gb-disk").onchange=()=>renderBrowser(D);
$("gb-open").onclick=()=>readGuest("/");
