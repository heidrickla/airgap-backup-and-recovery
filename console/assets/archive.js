// The B2 inventory already comes with the authenticated overview. No calls to
// storage here. A listing establishes object presence, never restore validity.
const ArchiveView = {
  data: null, scratchSignature: null, page: 0, limit: 16, rows: [], expires: null, anchor: null, expanded: new Map(),
  clock: new Intl.DateTimeFormat("en-GB", {timeZone:TZ, hour:"2-digit", minute:"2-digit", second:"2-digit"}),
  date: new Intl.DateTimeFormat("en-GB", {timeZone:TZ, day:"2-digit", month:"short", year:"numeric"}),
  day: new Intl.DateTimeFormat("en-CA", {timeZone:TZ, year:"numeric", month:"2-digit", day:"2-digit"}),
};
const arDate = t => Number.isFinite(t) ? ArchiveView.date.format(new Date(t * 1000)) : "Unknown";
const arSize = bytes => bytes == null ? "Unknown" : bytes < 1000 ? bytes + " B" : tb(bytes);
const arFresh = (time, now, age) => Number.isFinite(time) && time > 0 && time <= now && now-time <= age;

function archiveModel(d, now) {
  const inv = d.inventory || {}, image = inv.b2 || {}, meta = d.b2meta || {};
  const messages = new Set(), systems = new Map(), names = new Map(), deadlines = [];
  const buckets = meta.buckets || [];
  const sources = (d.infrastructure?.sources || []).filter(s => s.platform==="vcenter" || s.platform==="esxi");
  const primary = sources.filter(s => s.primary);
  const current = d.valid_until==null || d.valid_until>=now;
  if (d.valid_until!=null && current) deadlines.push(d.valid_until);
  let comparable = current && !d.infrastructure?.error && primary.length === 1 && primary[0].platform === "vcenter";
  const uncertain = name => {
    const key=name.toLowerCase();
    if (!names.has(key)) names.set(key,[]);
    names.get(key).push({unavailable:true});
  };
  for (const s of sources) {
    const vms = (s.objects || []).filter(o => o.kind==="vm" || o.kind==="template");
    if (!s.current || !s.available || s.error || !arFresh(s.scanned, now, 3600) || !vms.length) comparable=false;
    else deadlines.push(s.scanned+3600);
    for (const vm of vms) {
      const key = vm.name.toLowerCase();
      if (!names.has(key)) names.set(key, []);
      names.get(key).push({name:vm.name,kind:vm.kind,primary:s.primary,unavailable:vm.state==="inaccessible"});
      if (vm.display_name) uncertain(vm.display_name);
    }
    // Taking a system off the list says nothing about whether it still exists.
    for (const vm of s.removed || []) uncertain(vm.name);
  }
  if (!comparable) messages.add("VM matching paused. Refresh the primary vCenter and any other VMware sources in Inventory.");
  const sourceTime = comparable ? Math.min(...sources.map(s=>s.scanned)) : null;
  const groups = (kind, name) => {
    const key = JSON.stringify([kind,name]);
    if (!systems.has(key)) systems.set(key, {key,kind,name,points:[], complete:true});
    return systems.get(key);
  };
  const imageKey=meta.keys?.find(k=>k.label==="B2_VMIMAGES");
  const imageBucket = image.bucket || "VM image storage";
  const sameBucket=image.bucket && image.bucket===imageKey?.bucket && buckets.some(b=>b.name===image.bucket);
  const imagesFresh = current && sameBucket && image.listed===true && arFresh(image.listed_at,now,2400);
  if (!imagesFresh) messages.add("VM images could not be matched to a current bucket listing. Cached images are for reference only.");
  else deadlines.push(image.listed_at+2400);
  for (const vm of image.vms || []) {
    const row=groups("VM",vm.name);
    row.complete &&= imagesFresh;
    for (const p of vm.points) row.points.push({kind:"VM image",id:p.stamp,time:p.time,bytes:p.bytes,
      bucket:imageBucket,files:p.files,complete:p.complete,export_status:imagesFresh?p.export_status:undefined,listed:image.listed_at,current:imagesFresh});
  }
  for (const p of image.vcenter || []) {
    const row=groups("Appliance","vCenter");
    row.complete &&= imagesFresh;
    row.points.push({kind:"vCenter archive",id:p.name,time:p.time,bytes:p.bytes,bucket:imageBucket,listed:image.listed_at,current:imagesFresh});
  }
  const localOK=current && inv.engine?.listed && arFresh(inv.generated,now,2400) &&
    !(inv.errors || []).some(msg => /^engine repository/i.test(msg));
  const local = new Set(inv.engine?.snapshots || []);
  if (localOK) deadlines.push(inv.generated+2400);
  const off = d.engine?.offsite_production;
  const storage = [], scratch = [], scratchPending = [];
  const bucketNames=new Set(buckets.map(b=>b.name));
  let coverage = current && !!buckets.length && !!meta.keys?.length && !meta.why &&
    arFresh(meta.at,now,meta.every) && meta.keys.every(k=>k.ok && !k.discovery && (!k.bucket || bucketNames.has(k.bucket)));
  if (coverage) deadlines.push(meta.at+meta.every);
  for (const b of buckets) {
    const usage=b.usage, u=usage?.value, archive=u?.archive;
    const listingCurrent=current && !!archive && !usage.why && !b.error &&
      usage.at===meta.at && arFresh(usage.at,now,usage.every);
    const ok=listingCurrent && !archive.truncated;
    coverage &&= ok;
    if (ok) deadlines.push(usage.at+usage.every);
    else if (archive?.truncated) messages.add(b.name+" reached its display limit. Some groups or points are omitted. The byte totals include them.");
    else messages.add(b.name+" has no current complete object index. The hourly B2 listing updates this view.");
    if (archive?.scratch?.repositories_seen) {
      scratch.push({bucket:b.name,current:listingCurrent,...archive.scratch});
      if (listingCurrent && !ok) deadlines.push(usage.at+usage.every);
    } else if (archive && !archive.scratch && archive.groups.some(g=>g.prefix.startsWith("Repository "))) {
      scratchPending.push(b.name);
    }
    const capacity={name:b.name,listed:usage?.at,current:ok,bytes:u?.current_bytes,files:u?.files,
      older:u ? u.bytes-u.current_bytes : null, versions:u ? u.versions-u.files : null,
      hidden:u?.hidden,unfinished:u?.unfinished,shared:[]};
    storage.push(capacity);
    for (const g of archive?.groups || []) {
      if (g.kind==="packs" || g.kind==="other" || !g.points.length) {
        const caption=b.name===imageBucket && g.name==="Other objects" ? "Includes encrypted exports" : g.name;
        capacity.shared.push({name:caption,prefix:g.prefix,files:g.files,bytes:g.bytes,oldest:g.oldest,newest:g.newest,unlocks:g.unlocks});
        continue;
      }
      const production=["engine","media","system"].includes(g.kind) && off?.scope==="production" && b.name===off.bucket &&
        !!off.repository && g.prefix===off.repository;
      const kind=g.kind==="workstation" ? "Workstation" : g.kind==="archive" ? "Archive set" :
        g.kind==="media" ? "Media or VM" : g.kind==="system" && production ? "Server or other system" : production ? "VM" : "Other repository";
      const name=g.kind==="archive" || g.name==="Workstation backup" ? g.prefix :
        kind==="Other repository" ? g.name+" ("+g.prefix+")" :
        g.kind==="system" ? d.engine?.systems?.find(p=>p.slot===g.name)?.name || g.name : g.name;
      const row=groups(kind,name);
      row.complete &&= ok;
      for (const p of g.points) {
        const where=production && g.kind==="engine" && ok && localOK ?
          (local.has(p.id+"_"+g.name) ? "Also in current store" : "Absent from current store") : null;
        const type=g.kind==="workstation" ? "Workstation commit" : g.kind==="archive" ? "Archive commit" :
          g.kind!=="engine" || !production ? "Engine manifest" : "VM manifest";
        row.points.push({...p,kind:type,bucket:b.name,repository:g.prefix,listed:usage?.at,current:ok,where});
        if (ok && p.retain_until>now) deadlines.push(p.retain_until);
      }
    }
  }
  if (scratchPending.length) messages.add("Some cached repositories predate the benchmark breakdown. The next complete hourly listing will identify benchmark and lock-test data.");
  if (!coverage) messages.add("The bucket index is incomplete. Inventory and local store comparisons are paused.");
  if (!localOK) messages.add("Local engine listing unavailable. Local copies cannot be compared.");
  const canLocate=!!(coverage && localOK && off?.scope==="production" && off.repository && bucketNames.has(off.bucket));
  if (coverage && localOK && !canLocate) messages.add("No production mirror identified. Local copies cannot be compared.");
  const rows=[...systems.values()];
  const counts={unmatched:0,unknown:0,remote:0,images:0,manifests:0,points:0};
  for (const row of rows) {
    row.points.sort((a,b)=>(b.time||0)-(a.time||0) || a.id.localeCompare(b.id));
    row.newest=row.points[0]?.time;
    row.oldest=row.points.at(-1)?.time;
    row.imageBytes=null;
    row.remote=0;
    row.incomplete=0;
    row.pending=0;
    row.complete &&= coverage;
    for (const p of row.points) {
      if (!row.complete) p.where=null;
      if (p.where==="Absent from current store") row.remote++;
      if (p.kind==="VM image") {
        row.imageBytes=(row.imageBytes || 0)+p.bytes;
        if (vmTransferLabel(p)) row.pending++;
        else if (p.complete===false) row.incomplete++;
        counts.images++;
      }
      if (p.kind==="VM manifest") counts.manifests++;
    }
    counts.remote+=row.remote;
    counts.points+=row.points.length;
    if (row.kind==="VM") {
      const candidates=names.get(row.name.toLowerCase()) || [], found=candidates[0];
      if (!comparable || !row.complete || !imagesFresh || !row.points.length) row.match="Unknown";
      else if (!found) row.match="Missing from inventory";
      else if (candidates.length!==1 || found.unavailable || found.name!==row.name || !found.primary || found.kind!=="vm") row.match="Check identity";
      else row.match="Name matches";
      row.unmatched=row.match==="Missing from inventory";
      row.unknown=row.match==="Unknown" || row.match==="Check identity";
      counts.unmatched+=Number(row.unmatched);
      counts.unknown+=Number(row.unknown);
    }
    row.old=row.complete && row.newest>0 && now-row.newest>=30*DAY;
    if (row.complete && row.newest>0 && !row.old) deadlines.push(row.newest+30*DAY);
  }
  // Profile credentials may be prefix-scoped or refer to another account.
  // Never add profile counts to the bucket index or infer a VM from a set ID.
  const profiles=(d.destinations?.profiles||[]).filter(p=>p.provider==="b2").map(p=>({
    id:p.id,name:p.name,partial:!!p.truncated,failed:p.last?.ok===false,
    sets:(p.sets||[]).map(s=>({id:s.id,created:s.created,status:s.status})).sort((a,b)=>b.created-a.created)
  }));
  const folders=[...(image.folders||[])];
  for (const name of image.other || []) if (!folders.some(f=>f.name===name)) folders.push({name});
  return {now,sourceTime,canLocate,localTime:localOK ? inv.generated : null, imageTime:image.listed_at,
    imageBucket,folders,storage,profiles,scratch,scratchPending,rows,counts,messages:[...messages],
    comparable:comparable && coverage && imagesFresh,
    expires:deadlines.length ? Math.min(...deadlines) : null};
}

// Use the same rows for the on-screen list and the JSON review. No storage operations
// are attached to these controls. Open in Restore only navigates to an existing point.
function arEvidence(p) {
  const evidence=p.current ? [] : ["Last known"];
  if (p.kind==="VM image") evidence.push(vmTransferLabel(p) || (p.complete===true ? "Complete" : p.complete===false ? "Incomplete" : "Completeness unknown"));
  else if (p.kind==="vCenter archive") evidence.push("Appliance export");
  else {
    if (p.where) evidence.push(p.where);
    else if (p.kind==="VM manifest") evidence.push("Current store comparison unavailable");
    if (p.retain_until) {
      const mode=p.retention_mode==="compliance" ? "Compliance" : p.retention_mode==="governance" ? "Governance" : "Retention";
      evidence.push(mode+" until "+arDate(p.retain_until)+" "+ArchiveView.clock.format(new Date(p.retain_until*1000))+" "+zoneAt(p.retain_until));
    } else evidence.push(p.retention_mode==="none" ? "No retention set" : "Retention unknown");
    evidence.push(p.legal_hold===true ? "Legal hold" : p.legal_hold===false ? "Hold off" : "Hold unknown");
  }
  return evidence.join(" · ");
}

const arPointKey = p => JSON.stringify([p.kind,p.bucket,p.repository,p.id]);

function arDetail(row,p) {
  let target=null;
  if (row.complete) {
    if (p.kind==="VM image" && p.complete===true) target={vm:row.name,point:p.id};
    if (p.kind==="vCenter archive") target={archive:p.id};
    if (p.where==="Also in current store" && D && enginePoints(D).some(e=>e.snapshot===p.id+"_"+row.name))
      target={snapshot:p.id+"_"+row.name};
  }
  const size=p.kind==="VM image" || p.kind==="vCenter archive" ? arSize(p.bytes) : arSize(p.bytes)+" metadata";
  const locate=target ? '<button type="button" class="g" data-pt="'+esc(JSON.stringify(target))+'">Open in Restore</button>' : "";
  return `<li data-ar-point="${esc(arPointKey(p))}"><div><strong>${esc(arDate(p.time))}</strong> · ${esc(p.kind)}
    <small>${esc(p.id)}</small></div><div>${esc(p.bucket)}<small>${esc(p.repository||"Encrypted export")} · ${esc(size)}</small></div>
    <div class="ar-evidence">${esc(arEvidence(p))}</div>${locate}</li>`;
}

function arRow(row, open) {
  const parts=[row.kind];
  const count=n0(row.points.length)+(row.points.length===row.point_count ? "" : " of "+n0(row.point_count));
  if (row.imageBytes!=null) parts.push(arSize(row.imageBytes)+" in images");
  if (row.remote) parts.push(n0(row.remote)+" outside current store");
  if (row.pending) parts.push(n0(row.pending)+" pending");
  if (row.incomplete) parts.push(n0(row.incomplete)+" incomplete");
  const status=row.match || (row.complete ? "Listed" : "Last known");
  const state=row.unmatched || row.unknown || !row.complete || row.incomplete ? "warn" : "";
  return `<details class="ar-system" data-system="${esc(row.key)}"${open?" open":""}>
    <summary><span><strong>${esc(row.name)}</strong><small>${esc(parts.join(" · "))}</small></span>
      <span class="ar-status ${state}">${esc(status)}</span><span>${count} ${row.point_count===1?"point":"points"}</span>
      <span>Latest ${esc(arDate(row.newest))}<small>First ${esc(arDate(row.oldest))}</small></span>
    </summary><ol tabindex="0" aria-label="${esc(row.name)} backups">${open?row.points.map(p=>arDetail(row,p)).join(""):""}</ol></details>`;
}

// Only a key without readFileLegalHolds leaves a hold unknown.
const arHoldsUnread = meta => (meta?.buckets||[]).some(b=>{
  const a=b.usage?.value?.archive, c=a?.scratch?.contents;
  return c?.packs.unknown_holds || c?.metadata.unknown_holds || a?.groups.some(g=>g.points.some(p=>p.legal_hold==null));
});

function arCapacity(m) {
  const lines=m.storage.map(b=>{
    const old=b.older==null ? "Listing unavailable" :
      arSize(b.older)+" in "+n0(b.versions)+" previous versions · "+n0(b.hidden)+" hidden names · "+n0(b.unfinished)+" unfinished uploads";
    return `<div><strong>${esc(b.name)}</strong><p>${esc(arSize(b.bytes))} current in bucket · ${esc(n0(b.files))} objects · ${esc(old)}</p>
      <p>${b.current?"Listed":"Last reading"} ${esc(at(b.listed))}</p>
      ${b.shared.map(g=>`<p>${esc([g.prefix,g.name].filter(Boolean).join(" / "))} · ${esc(arSize(g.bytes))} · ${n0(g.files)} objects${g.unlocks?.bytes ? " · "+esc(arUnlocks(g.unlocks)) : ""}</p>`).join("")}</div>`;
  });
  if (m.folders.length) lines.push(`<div><strong>Other encrypted folders</strong><p>${esc(m.imageBucket)} · sizes before encryption</p>
    ${m.folders.map(f=>`<p>${esc(f.name)} · ${esc(arSize(f.bytes))}${f.files!=null?" · "+n0(f.files)+" files":""}${f.newest?" · Last modified "+arDate(f.newest):""}</p>`).join("")}</div>`);
  return lines.join("") || "<p>Waiting for the first bucket listing.</p>";
}

// "35 GB unlocks between 4 Jan 2027 and 9 Jan 2027": never the earliest date alone.
function arUnlocks(u) {
  if (!u?.bytes) return "";
  const first=arDate(u.first), last=arDate(u.last), days=Object.entries(u.days||{});
  const each=days.length>1 && days.length<=6 ? " ("+days.map(([end,bytes])=>
    arSize(bytes)+" by "+arDate(Number(end)-1)).join(", ")+")" : "";
  return arSize(u.bytes)+" unlocks "+(first===last ? "on "+first : "between "+first+" and "+last)+each;
}

function arScratchLocks(totals) {
  const lines=[arUnlocks(totals.unlocks) || (totals.active_retention ? n0(totals.active_retention)+" locked" : "")];
  if (totals.unknown_retention) lines.push("B2 gave no lock date for "+n0(totals.unknown_retention));
  if (totals.legal_holds) lines.push(n0(totals.legal_holds)+" on legal hold");
  if (totals.unknown_holds) lines.push("legal hold not readable for "+n0(totals.unknown_holds));
  return lines.filter(Boolean).join(" · ") || "Nothing locked";
}

function arScratchTotals(totals) {
  return esc(n0(totals.files)+" objects · "+arSize(totals.bytes))+
    `<small>${esc(arScratchLocks(totals))}</small>`;
}

const arScratchKey = (bucket, repo) => JSON.stringify([bucket.bucket,repo.name]);

function arScratchDetails(bucket, repo) {
  const descriptor=repo.descriptor;
  const runs=repo.runs.map(run=>{
    const listed=[run.start && "Start",run.manifest && "Manifest",run.commit && "Commit marker"].filter(Boolean);
    return `<li><div><strong>${esc(arDate(run.time))}</strong><small>${esc(run.id)}</small></div>
      <div>${esc(listed.join(" · "))}<small>${esc(run.start && run.manifest && run.commit ?
        "Expected run metadata listed" : "Partial run metadata")}</small></div>
      <div>${arScratchTotals(run.objects)}</div></li>`;
  }).join("");
  return `<dl class="ar-scratch-totals">
    <dt>Packs</dt><dd>${arScratchTotals(repo.contents.packs)}</dd>
    <dt>Metadata and other objects</dt><dd>${arScratchTotals(repo.contents.metadata)}</dd>
    <dt>Repository descriptor</dt><dd>${descriptor ?
      `repository.json · ${esc(arSize(descriptor.bytes))}<small>${esc(arEvidence({...descriptor,current:bucket.current}))}</small>` :
      "Descriptor absent from this listing"}</dd>
    <dt>Upload dates</dt><dd>${repo.first!=null && repo.latest!=null ?
      esc(arDate(repo.first)+" through "+arDate(repo.latest)+" "+zoneAt(repo.latest)) : "Upload dates unavailable"}</dd>
    </dl>${runs?`<p>${repo.runs_seen>repo.runs.length ?
      "Showing "+n0(repo.runs.length)+" of "+n0(repo.runs_seen)+" listed backup runs" :
      n0(repo.runs.length)+" listed backup "+(repo.runs.length===1?"run":"runs")}</p>
      <ul class="ar-scratch-runs" role="list">${runs}</ul>`:"<p>No backup run metadata in this listing.</p>"}`;
}

function arScratch(m) {
  const panel=$("ar-scratch"), list=$("ar-scratch-repositories"), summary=$("ar-scratch-title");
  if (!m.scratch.length) {
    const focused=panel.contains(document.activeElement);
    panel.hidden=true;
    if (focused) $("ar-search").focus();
    return;
  }
  panel.hidden=false;
  const counts=m.scratch.reduce((a,b)=>{
    a.repos+=b.repositories_seen;
    a.objects+=b.contents.packs.files+b.contents.metadata.files;
    a.bytes+=b.contents.packs.bytes+b.contents.metadata.bytes;
    return a;
  },{repos:0,objects:0,bytes:0});
  const heading="Benchmark and lock-test data · "+n0(counts.repos)+" "+
    (counts.repos===1?"repository":"repositories")+" · "+n0(counts.objects)+" "+
    (counts.objects===1?"object":"objects")+" · "+arSize(counts.bytes);
  if (summary.textContent!==heading) summary.textContent=heading;
  if (!panel.open) return;
  const signature=JSON.stringify(m.scratch);
  if (ArchiveView.scratchSignature===signature) return;
  const previous=[...list.querySelectorAll("details[data-ar-scratch-repo]")];
  const focused=document.activeElement.closest("summary")?.parentElement.dataset.arScratchRepo;
  const open=new Set(previous.filter(e=>e.open).map(e=>e.dataset.arScratchRepo));
  list.innerHTML=m.scratch.map(bucket=>`<div class="ar-scratch-bucket">
    <h3>${esc(bucket.bucket)}</h3><p>${bucket.current?"Listed":"Last completed listing"} ${esc(at(bucket.at))}</p>
    <p>Packs · ${arScratchTotals(bucket.contents.packs)}</p><p>Metadata and other objects · ${arScratchTotals(bucket.contents.metadata)}</p>
    ${bucket.repositories_seen>bucket.repositories.length?
      `<p>Showing ${n0(bucket.repositories.length)} of ${n0(bucket.repositories_seen)} scratch repositories. Totals include all listed objects.</p>`:""}
    ${bucket.repositories.map(repo=>{
      const key=arScratchKey(bucket,repo), expanded=open.has(key);
      return `<details class="ar-scratch-repository" data-ar-scratch-repo="${esc(key)}"${expanded?" open":""}>
        <summary><strong>${esc(repo.name)}</strong>
          <small>${repo.kind==="lock-test"?"Lock test":"Benchmark trial"} · ${esc(arSize(repo.contents.packs.bytes+repo.contents.metadata.bytes))} · ${n0(repo.contents.packs.files)} packs</small>
        </summary><div class="ar-scratch-detail">${expanded?arScratchDetails(bucket,repo):""}</div></details>`;
    }).join("")}</div>`).join("");
  ArchiveView.scratchSignature=signature;
  if (focused) {
    const row=[...list.querySelectorAll("details")].find(e=>e.dataset.arScratchRepo===focused);
    if (row) row.querySelector("summary").focus({preventScroll:true});
    else summary.focus();
  }
}

$("ar-scratch").addEventListener("toggle",e=>{
  const detail=e.target;
  if (!detail.open || !ArchiveView.data) return;
  if (detail===$("ar-scratch")) {
    arScratch(ArchiveView.data);
    return;
  }
  const key=detail.dataset.arScratchRepo;
  const body=detail.querySelector(".ar-scratch-detail");
  if (!key || body?.firstChild) return;
  for (const bucket of ArchiveView.data.scratch) {
    const repo=bucket.repositories.find(r=>arScratchKey(bucket,r)===key);
    if (repo) {
      body.innerHTML=arScratchDetails(bucket,repo);
      break;
    }
  }
},true);

function arProfiles({profiles}) {
  const panel=$("ar-profiles"), list=$("ar-profile-list");
  const focus=list.contains(document.activeElement) ? document.activeElement.dataset.arProfile : null;
  panel.hidden=!profiles.length;
  $("ar-profile-count").textContent="Independent B2 profiles ("+n0(profiles.length)+")";
  list.innerHTML=profiles.map(p=>`<div><strong>${esc(p.name)}</strong>
    <p>${p.sets.length ? n0(p.sets.length)+" cached sets · Latest "+arDate(p.sets[0].created) : "No sets in cache"}${p.partial?" · Partial list":""}${p.failed?" · Last operation failed":""}</p>
    <button type="button" class="g" data-ar-profile="${esc(p.id)}">View in Storage</button></div>`).join("");
  if (focus) ([...list.querySelectorAll("button")].find(b=>b.dataset.arProfile===focus) || $("ar-profile-count")).focus({preventScroll:true});
}
$("ar-profile-list").addEventListener("click",ev=>{
  const id=ev.target.closest("[data-ar-profile]")?.dataset.arProfile;
  if (!id) return;
  go("storage");
  const root=$("storage-root");
  const field=[...root.querySelectorAll("[data-st-select]")].find(x=>x.dataset.stSelect===id)
    || [...root.querySelectorAll("[data-st-op=list]")].find(x=>x.dataset.stId===id);
  if (field) {
    field.focus({preventScroll:true});
    field.scrollIntoView({block:"center"});
  }
});

function arScope() {
  return {query:$("ar-search").value,filter:$("ar-filter").value,sort:$("ar-sort").value,
    before:$("ar-before").value || null,time_zone:TZ,point_evidence:$("ar-evidence").value};
}

function arMatchesEvidence(p, evidence, now) {
  if (evidence==="all") return true;
  if (evidence==="remote") return p.where==="Absent from current store";
  if (evidence==="pending") return p.current && p.kind==="VM image" && !!vmTransferLabel(p);
  if (evidence==="incomplete") return p.current && p.kind==="VM image" && p.complete===false && !vmTransferLabel(p);
  if (p.kind==="VM image" || p.kind==="vCenter archive") return false;
  if (evidence==="protected") return p.current && (p.legal_hold===true || p.retain_until>now);
  return !p.current || (p.retention_mode!=="none" && p.retain_until==null) || p.legal_hold==null;
}

function arRows(m, {query, filter, sort, before, point_evidence}) {
  const term=query.trim().toLowerCase();
  const rows=[];
  for (const row of m.rows) {
    if (filter!=="all" && !row[filter]) continue;
    const systemMatches=!term || row.name.toLowerCase().includes(term);
    const points=row.points.filter(p=>
      (!before || (p.time>0 && ArchiveView.day.format(new Date(p.time*1000))<before)) &&
      arMatchesEvidence(p,point_evidence,m.now) &&
      (systemMatches || [p.id,p.bucket,p.repository,p.kind].some(v=>v?.toLowerCase().includes(term))));
    if (points.length) rows.push({...row,point_count:row.points.length,points});
  }
  const rank=r=>r.unmatched ? 0 : r.incomplete ? 1 : r.unknown ? 2 : r.old ? 3 : 4;
  return rows.sort((a,b)=>{
    let cmp=0;
    if (sort==="review") cmp=rank(a)-rank(b);
    if (sort==="old") cmp=(a.oldest??Infinity)-(b.oldest??Infinity);
    if (sort==="new") cmp=(b.newest??0)-(a.newest??0);
    if (sort==="count") cmp=b.point_count-a.point_count;
    if (sort==="size") cmp=(b.imageBytes??-1)-(a.imageBytes??-1);
    return cmp || a.name.localeCompare(b.name,undefined,{numeric:true});
  });
}

function arList(keepPage=true) {
  const a=ArchiveView, m=a.data;
  if (!m) return;
  const el=$("ar-groups"), active=document.activeElement;
  const key=active?.closest("[data-system]")?.dataset.system;
  const point=active?.dataset.pt;
  const visible=[...el.querySelectorAll("details")];
  for (const detail of visible) {
    const id=detail.dataset.system;
    if (!detail.open) {
      a.expanded.delete(id);
      continue;
    }
    const list=detail.querySelector("ol"), top=list.scrollTop;
    const first=top>0 ? [...list.children].find(p=>p.offsetTop+p.offsetHeight>top) : null;
    a.expanded.set(id,{top,key:first?.dataset.arPoint,offset:first ? top-first.offsetTop : 0});
  }
  const scope=a.scope=arScope(), rows=a.rows=arRows(m,scope);
  const pages=Math.max(1,Math.ceil(rows.length/a.limit));
  if (keepPage) {
    for (const id of [key,...visible.map(e=>e.dataset.system),a.anchor]) {
      const index=rows.findIndex(row=>row.key===id);
      if (index>=0) {
        a.page=Math.floor(index/a.limit);
        break;
      }
    }
  }
  a.page=Math.min(a.page,pages-1);
  $("ar-prev").disabled=a.page===0;
  $("ar-next").disabled=a.page===pages-1;
  $("ar-pages").hidden=pages===1;
  $("ar-page").textContent=(a.page+1)+" of "+pages;
  const pointFilters=Number(!!scope.before)+Number(scope.point_evidence!=="all");
  const filtered=pointFilters || scope.query.trim() || scope.filter!=="all";
  $("ar-clear").hidden=!filtered;
  $("ar-point-filters").textContent=pointFilters ? "Point filters ("+pointFilters+")" : "Point filters";
  const count=rows.reduce((sum,row)=>sum+row.points.length,0);
  const points=n0(count)+(count===m.counts.points ? "" : " of "+n0(m.counts.points));
  $("ar-count").textContent=n0(rows.length)+" of "+n0(m.rows.length)+" groups · "+points+" points · "+
    (m.comparable ? n0(m.counts.unmatched)+" missing from inventory" : "Matching incomplete");
  $("ar-export").disabled=!rows.length && !m.scratch.length;
  const slice=rows.slice(a.page*a.limit,(a.page+1)*a.limit);
  if (slice.length) a.anchor=slice[0].key;
  el.innerHTML=slice.map(r=>arRow(r,a.expanded.has(r.key))).join("") ||
    '<p class="ar-empty">'+(!m.rows.length?"No systems are listed yet. Check storage coverage below.":"No matching backup points. Clear a filter to see more.")+'</p>';
  for (const [i,row] of slice.entries()) {
    const detail=el.children[i], list=detail.querySelector("ol"), state=a.expanded.get(row.key);
    if (state) {
      const first=state.key && [...list.children].find(p=>p.dataset.arPoint===state.key);
      list.scrollTop=first ? first.offsetTop+state.offset : state.top;
    }
    detail.ontoggle=()=>{
      if (detail.open && !list.childElementCount) list.innerHTML=row.points.map(p=>arDetail(row,p)).join("");
    };
  }
  if (key) {
    const matching=[...el.children].find(e=>e.dataset.system===key);
    const replacement=active.matches("ol") ? matching?.querySelector("ol") :
      point && matching && [...matching.querySelectorAll("[data-pt]")].find(e=>e.dataset.pt===point);
    (replacement || matching?.querySelector("summary") || $("ar-search")).focus({preventScroll:true});
  } else if ((active===$("ar-clear") && !filtered) || (active===$("ar-export") && $("ar-export").disabled)) {
    $("ar-search").focus({preventScroll:true});
  }
}

function renderArchive(d) {
  const now=d.now+(Number.isFinite(d.sent)?Math.max(0,(performance.now()-d.sent)/1000):0);
  const m=ArchiveView.data=archiveModel(d,now);
  ArchiveView.expires=m.expires;
  const c=m.counts;
  $("ar-total").textContent=n0(c.images)+" VM images · "+n0(c.manifests)+" VM manifests · "+
    (m.canLocate ? n0(c.remote)+" VM manifests absent from current store" : "Store comparison unavailable");
  $("ar-checked").textContent=(m.sourceTime ? "VMware "+at(m.sourceTime)+" · " : "")+
    (m.imageTime ? "Images "+at(m.imageTime) : "Awaiting image listing");
  const notes=[...m.messages];
  if(c.unmatched) notes.unshift(n0(c.unmatched)+" VM "+(c.unmatched===1?"name is":"names are")+" missing from inventory. Check for moves or renames before retiring a backup.");
  if (arHoldsUnread(d.b2meta)) notes.push("B2 does not tell this server which files are on legal hold, because its key may not read that. Airgap treats those files as held and does not delete them. To fix this, give the server a B2 key that also has readFileLegalHolds and readFileRetentions.");
  $("ar-notices").innerHTML=notes.map(msg=>"<p>"+esc(msg)+"</p>").join("");
  $("ar-buckets").innerHTML=arCapacity(m);
  arProfiles(m);
  arScratch(m);
  arList();
}

for (const id of ["ar-search","ar-filter","ar-before","ar-evidence"]) {
  $(id).addEventListener(id==="ar-search" || id==="ar-before" ? "input" : "change",()=>arList());
}
$("ar-sort").addEventListener("change",()=>{
  ArchiveView.page=0;
  arList(false);
});
$("ar-clear").addEventListener("click",()=>{
  $("ar-search").value=$("ar-before").value="";
  $("ar-filter").value=$("ar-evidence").value="all";
  $("ar-search").focus({preventScroll:true});
  arList();
});
for (const [id,step] of [["ar-prev",-1],["ar-next",1]]) {
  $(id).addEventListener("click",()=>{
    ArchiveView.page+=step;
    arList(false);
    const row=$("ar-groups").querySelector("summary");
    row?.focus({preventScroll:true});
    row?.scrollIntoView({block:"nearest"});
  });
}
$("ar-export").addEventListener("click",()=>{
  if (!ArchiveView.data) return;
  if (D) renderArchive(D);
  const m=ArchiveView.data;
  if (!ArchiveView.rows.length && !m.scratch.length) return;
  const report={generated:new Date().toISOString(), vmware_at:m.sourceTime, local_at:m.localTime,
    images_at:m.imageTime, issues:m.messages, systems:ArchiveView.rows, buckets:m.storage, folders:m.folders,
    independent_profiles:m.profiles, scratch_listing:m.scratch, scratch_breakdown_pending:m.scratchPending,
    scope:ArchiveView.scope,
    comparison:"Only the indexed buckets are compared with the current engine store and VMware inventory by name. Independent profiles may overlap. Check for moves, renames, reused names, retention and shared data before cleanup.",
    sizes:"Image bytes are before encryption. Manifests and commit markers exclude shared packs. No sizes estimate reclaimable space."};
  const link=document.createElement("a");
  link.href=URL.createObjectURL(new Blob([JSON.stringify(report,null,2)],{type:"application/json"}));
  link.download="airgap-b2-review-"+new Date().toISOString().slice(0,10)+".json";
  link.click();
  setTimeout(()=>URL.revokeObjectURL(link.href),1000);
});
