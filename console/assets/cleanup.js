// "Clean up old backups". The server decides what may go and why something stays; this page
// only shows that, collects a choice and sends back the digest of what was reviewed.
const Cleanup = {data:null, error:null, chosen:new Set(), open:new Set(), review:null, action:null, asked:0, focus:null,
  day:new Intl.DateTimeFormat("en-GB",{timeZone:TZ,day:"numeric",month:"short"}),
  dayYear:new Intl.DateTimeFormat("en-GB",{timeZone:TZ,day:"numeric",month:"short",year:"numeric"}),
  year:new Intl.DateTimeFormat("en-GB",{timeZone:TZ,year:"numeric"})};
const CL_LIMIT = 2000;
const clHere = "This server";

function clDay(t) {
  const now=Cleanup.data?.now ?? Date.now()/1000, date=new Date(t*1000);
  const same=Cleanup.year.format(date)===Cleanup.year.format(new Date(now*1000));
  return (same ? Cleanup.day : Cleanup.dayYear).format(date);
}
const clCount = (n,one,many) => n0(n)+" "+(n===1 ? one : many);
const clBackups = n => clCount(n,"backup","backups");

// "on 4 Jan" or "between 4 Jan and 9 Jan": mixed locks are never told by the earliest alone.
function clSpan(later) {
  const first=clDay(later[0].at), last=clDay(later.at(-1).at);
  return first===last ? "on "+first : "between "+first+" and "+last;
}
const clLaterBytes = s => s.later.reduce((sum,l)=>sum+l.bytes,0);

function clFrees(s) {
  const soon=s.local+s.now, later=clLaterBytes(s), parts=[];
  if (soon) parts.push("Frees "+tb(soon)+" now");
  if (later) parts.push(tb(later)+(soon ? " more " : " can go ")+clSpan(s.later));
  return parts.join(", ") || "Frees nothing by itself";
}

function clCover(s) {
  const c=s.cover;
  if (c.again) return "This is an earlier entry of "+c.again.name+", which "+c.again.job+" backs up.";
  if (c.now_called) return "This system is now called "+c.now_called+". It may only have been renamed.";
  if (c.state==="retired") return c.exists ? "Still on your servers, but no job backs it up." : "No job backs it up, and it is not on your servers.";
  if (c.state==="covered") return "Backed up by "+c.jobs.join(", ")+".";
  if (c.state==="unsure" && c.jobs.length) return "Airgap cannot tell whether "+c.jobs.join(", ")+" still backs this up, so its newest backup stays. Open that job and check its systems.";
  if (c.state==="unsure") return "Airgap cannot tell whether this is still in use, so its newest backup always stays.";
  return "Not a backup of any system.";
}

const clFreePoints = s => s.points.filter(p=>!p.blocked);
// "on this server and in B2 bucket a", or "in B2 (a, b)" for several buckets.
function clWhere(places) {
  const b2=places.filter(p=>p!==clHere), out=[];
  if (b2.length<places.length) out.push("on this server");
  if (b2.length===1) out.push("in "+b2[0]);
  if (b2.length>1) out.push("in B2 ("+b2.map(p=>p.replace("B2 bucket ","")).join(", ")+")");
  return out.join(" and ");
}
const clKind = {engine:"Backup",image:"Full copy",workstation:"Workstation backup",test:"Test data",loose:"Unused data"};

function clPoint(p, name) {
  const facts=[clKind[p.kind]+" "+clWhere(p.places)];
  if (name!==p.label && !name.startsWith(p.label+" (")) facts.push("made as "+p.label);
  if (!p.blocked) {
    facts.push(p.alone ? "Alone it frees "+tb(p.alone) : "Alone it frees nothing: others share its data");
    if (p.until) facts.push("Locked until "+clDay(p.until));
  }
  const id="cl-p-"+p.id, body=`<strong>${esc(when(p.time))}</strong><small>${esc(facts.join(" · "))}</small>
    ${p.note ? `<small>${esc(p.note)}</small>` : ""}`;
  return p.blocked ?
    `<li class="cl-stays"><span aria-hidden="true"></span><div>${body}<small class="cl-why">Stays. ${esc(p.blocked)}</small></div></li>` :
    `<li><input type="checkbox" id="${esc(id)}" data-cl-point="${esc(p.id)}"><label for="${esc(id)}">${body}</label></li>`;
}

function clRule(scope, name) {
  const rule=Cleanup.data.rules.find(r=>r.scope===scope);
  if (rule) return `<p class="cl-rule">${esc(clRuleSays(rule))} You can turn this off under Automatic rules.</p>`;
  return `<details class="cl-more"><summary>Do this automatically from now on</summary>
    <form class="cl-rule" data-cl-rule="${esc(scope)}" data-cl-name="${esc(name)}"><label>Remove copies in B2 older than
      <input type="number" min="7" max="3650" step="1" value="90" required> days once their lock ends</label>
      <button type="submit" class="g">Turn on</button></form>
    <p>This also deletes copies made later, without showing you a list first. The newest good backup always stays. Copies on this server follow the backup schedule instead.</p></details>`;
}
const clRuleSays = rule => "Copies in B2 older than "+n0(rule.days)+" days are removed once their lock ends, also those made later.";

// Every rule, so one whose system is back in a job or gone from the list can still be turned off.
function clRules(d) {
  return d.rules.map(r=>{
    const system=d.survey?.systems.find(s=>s.id===r.scope), paused=system && system.cover.state!=="retired";
    return `<li><div><strong>${esc(r.name)}</strong><small>${esc(clRuleSays(r)+" Turned on by "+r.by+" on "+clDay(r.at)+".")}</small>
      ${paused ? `<small class="cl-why">It does nothing now, because Airgap no longer sees this system as retired.</small>` : ""}</div>
      <button type="button" class="g" data-cl-unrule="${esc(r.scope)}" aria-label="${esc("Turn off the rule for "+r.name)}">Turn off</button></li>`;
  }).join("");
}

// `whole` is false for a system that may still be backed up: only single backups of it can go.
function clRow({id,name,lines,points,body,label,whole=true}) {
  const free=points.length>0, box="cl-s-"+id;
  return `<div class="cl-row" data-cl-row="${esc(id)}">
    ${whole ? `<input type="checkbox" id="${esc(box)}" data-cl-all="${esc(id)}" aria-label="${esc(label || "Choose all backups of "+name)}"${free ? "" : " disabled"}>` : "<span></span>"}
    <details data-cl-open="${esc(id)}"><summary><strong>${esc(name)}</strong>
      ${lines.map(l=>`<small>${esc(l)}</small>`).join("")}</summary><div class="cl-body">${Cleanup.open.has(id) ? body() : ""}</div></details></div>`;
}

function clSystem(s) {
  const free=clFreePoints(s), whole=s.cover.state==="retired";
  return clRow({id:s.id,name:s.name,points:free,whole,
    lines:[clCover(s),
      "Last backup "+clDay(s.last)+" · "+clBackups(s.points.length)+" · "+clWhere(s.places),
      !free.length ? "Nothing here can be deleted now. Open this to see why." :
        whole ? clFrees(s.sums) : clCount(free.length,"older backup","older backups")+" can go. Open this to choose."],
    body:()=>clSystemBody(s)});
}
const clSystemBody = s => `<ul>${s.points.map(p=>clPoint(p,s.name)).join("")}</ul>${clStays(s.sums.stays)}
  ${s.places.some(p=>p!==clHere) && s.cover.state==="retired" ? clRule(s.id,s.name) : ""}`;

function clStays(stays) {
  return stays.length ? `<p class="cl-shared">Some data stays: ${stays.map(x=>esc(x.why+" ("+tb(x.bytes)+")")).join(" ")}</p>` : "";
}

function clGroupBody(g) {
  const by=new Map(), all=new Map(Cleanup.data.survey.systems.flatMap(s=>s.points.map(p=>[p.id,[s,p]])));
  for (const id of g.points) {
    const [s,p]=all.get(id) || [];
    if (!s) continue;
    if (!by.has(s.id)) by.set(s.id,{name:s.name,points:[]});
    by.get(s.id).points.push(p);
  }
  return `<ul>${[...by.values()].map(({name,points})=>{
    const days=points.map(p=>p.time), first=clDay(Math.min(...days)), last=clDay(Math.max(...days));
    return `<li class="cl-part"><strong>${esc(name)}</strong><small>${esc(clBackups(points.length)+" · "+(first===last ? first : first+" to "+last))}</small></li>`;
  }).join("")}</ul>${clStays(g.sums.stays)}${g.id==="old-points" || g.id==="replaced-runs" ? clRule(g.id,g.title) : ""}`;
}

function clGroup(g) {
  return clRow({id:g.id,name:g.title,points:g.points,label:"Choose "+g.title.toLowerCase(),
    lines:[g.why,(g.id==="loose-data" ? "" : (g.id==="finished-tests" ? clCount(g.points.length,"test","tests") : clBackups(g.points.length))+" · ")+clFrees(g.sums)],body:()=>clGroupBody(g)});
}

const clPointsOf = id => {
  const s=Cleanup.data.survey;
  const system=s.systems.find(x=>x.id===id);
  return system ? clFreePoints(system).map(p=>p.id) : s.groups.find(g=>g.id===id)?.points || [];
};

function clQueue(d) {
  return d.queue.map(q=>{
    const due=q.next!=null && q.next<=d.now, need=q.buckets.filter(b=>!d.kept_keys.includes(b));
    const left=q.later.reduce((sum,l)=>sum+l.bytes,0);
    const later=q.later.filter(l=>l.at>d.now);
    const line=due ? (need.length ? "The locks have ended. "+tb(left)+" is ready to go and waits for your Backblaze key." : tb(left)+" is ready and goes with the next hourly check.") :
      later.length ? tb(left)+" will be removed "+clSpan(later)+"." : "Waiting for the next check.";
    return `<li><div><strong>${esc(q.systems.join(", "))}</strong><small>${esc(line)}</small>
      ${!due && need.length ? "<small>Airgap reminds you on that day, because it keeps no key that can delete.</small>" : ""}
      ${q.later.length>1 ? `<details class="cl-more"><summary>Every date</summary><ul class="cl-dates">${q.later.map(l=>`<li>${esc(l.at<=d.now ? "Now" : clDay(l.at))}: ${esc(tb(l.bytes))}</li>`).join("")}</ul></details>` : ""}
      ${q.note ? `<small class="cl-why">${esc(q.note)}</small>` : ""}
      <small>${esc((q.rule ? "By the rule for "+q.rule : "Approved by "+q.by)+" on "+clDay(q.at)+(q.freed ? ". Freed so far: "+tb(q.freed) : ""))}</small></div>
      <div class="cl-buttons">${due && need.length ? `<button type="button" data-cl-due>Finish now</button>` : ""}
      <button type="button" class="g" data-cl-cancel="${esc(q.id)}" aria-label="${esc("Keep the waiting backups of "+q.systems.join(", "))}">Keep them after all</button></div></li>`;
  }).join("");
}

function clReceipts(d) {
  return d.receipts.map(r=>{
    const what=[r.local && clCount(r.local,"backup","backups")+" on this server",r.files && clCount(r.files,"file","files")+" in B2"].filter(Boolean);
    const head=r.cancelled ? "Cancelled. What was still waiting stays." : what.length ? "Removed "+what.join(" and ")+", "+tb(r.freed)+" freed." : "Nothing was removed.";
    return `<li><strong>${esc(r.systems.join(", "))}</strong><small>${esc(clDay(r.at)+" · "+(r.rule ? "Rule for "+r.rule : r.by))}</small>
      <small>${esc(head)}</small>
      ${r.backups.length ? `<details class="cl-more"><summary>Which backups are gone (${n0(r.backups.length)})</summary><ul class="cl-dates">${r.backups.map(b=>`<li>${esc(b.system+", "+when(b.time))}</li>`).join("")}</ul></details>` : ""}
      ${r.proven ? "<small>Checked again afterwards: they are gone.</small>" : r.cancelled ? "" : '<small class="cl-why">The check afterwards did not confirm this. Choose Check again.</small>'}
      ${r.kept.map(k=>`<small class="cl-why">Stayed: ${esc(k.why)}</small>`).join("")}
      ${r.note ? `<small class="cl-why">${esc(r.note)}</small>` : ""}</li>`;
  }).join("");
}

function clSection(title, help, html, id) {
  return html ? `<section class="ir-panel cl-panel" aria-labelledby="${id}"><h2 id="${id}">${esc(title)}</h2>${help ? `<p>${esc(help)}</p>` : ""}${html}</section>` : "";
}

function renderCleanup() {
  const d=Cleanup.data, root=$("cl-root"), s=d?.survey;
  $("cl-checked").textContent=s ? "Last checked "+at(s.at) : "";
  if (!d) {
    root.innerHTML=Cleanup.error ? `<p class="ir-warn" role="alert">${esc(Cleanup.error)}</p>` : "<p>Loading…</p>";
    return clBar();
  }
  const active=document.activeElement, focus=root.contains(active) ? clFocusKey(active) : null;
  const known=new Set(s?.systems.flatMap(x=>clFreePoints(x).map(p=>p.id)) || []);
  for (const id of Cleanup.chosen) if (!known.has(id)) Cleanup.chosen.delete(id);
  const step=Cleanup.action;
  const busy=!step ? "" : step.key ? `<div class="cl-note" role="status"><p>Waiting for your Backblaze key. Nothing is deleted without it, and this step ends by itself after three minutes.</p><button type="button" data-cl-key>Paste the key</button></div>` :
    `<p class="cl-note" role="status">${esc(step.text)}</p>`;
  const error=Cleanup.error ? `<p class="ir-warn" role="alert">${esc(Cleanup.error)}</p>` : "";
  const queue=clSection("Waiting to be removed","B2 keeps these locked until the dates below. Nobody can delete them earlier, not even you.",d.queue.length ? `<ul class="cl-list">${clQueue(d)}</ul>` : "","cl-h-queue");
  const receipts=d.receipts.length ? `<details class="ir-panel cl-panel" data-cl-open="receipts"${Cleanup.open.has("receipts") ? " open" : ""}><summary>Earlier clean-ups</summary><ul class="cl-list">${clReceipts(d)}</ul></details>` : "";
  const standing=clSection("Automatic rules","These run every day without asking. Every backup they remove is listed under Earlier clean-ups.",
    d.rules.length ? `<ul class="cl-list">${clRules(d)}</ul>` : "","cl-h-rules");
  const keys=d.kept_keys.length ? clSection("Delete keys kept on this server","While a key is kept here, someone who takes over this server could also delete unlocked backups in that bucket.",
    `<ul class="cl-list">${d.kept_keys.map(b=>`<li><strong>${esc(b)}</strong>${d.made_keys?.[b] ? `<small>Airgap made this key. It goes when nothing waits for it, and Backblaze ends it on ${esc(clDay(d.made_keys[b]))} at the latest.</small>` : ""}<button type="button" class="g" data-cl-forget="${esc(b)}" aria-label="${esc("Forget the delete key for "+b)}">Forget this key</button></li>`).join("")}</ul>`,"cl-h-keys") : "";
  let main;
  if (!s) {
    main=`<section class="ir-panel cl-panel"><h2>Find old backups</h2><p>Airgap first looks through this server and B2 for backups of systems you no longer back up. Looking changes nothing.</p>
      <button type="button" class="ir-primary" data-cl-scan>Look for old backups</button></section>`;
  } else {
    const gone=s.systems.filter(x=>x.cover.state==="retired"), rest=s.systems.filter(x=>x.cover.state!=="retired" && x.cover.state!=="spare");
    const stale=s.stale ? `<p class="cl-note ir-amber">${esc(s.stale)}</p>` : "";
    main=stale+
      clSection("Systems you no longer back up","Tick a system to delete all its old backups, or open it to choose single ones.",
        gone.length ? gone.map(clSystem).join("") : "<p>None. Every system with backups is still in a backup job.</p>","cl-h-gone")+
      clSection("Other things you can remove","",s.groups.map(clGroup).join(""),"cl-h-groups")+
      (rest.length ? `<details class="ir-panel cl-panel" data-cl-open="rest"${Cleanup.open.has("rest") ? " open" : ""}><summary>Systems you still back up or may still use (${n0(rest.length)})</summary>
        <p>These cannot be chosen as a whole. The newest backup of each always stays, and you can remove older ones one by one.</p>${rest.map(clSystem).join("")}</details>` : "")+
      (s.managed.length ? `<details class="ir-panel cl-panel" data-cl-open="managed"${Cleanup.open.has("managed") ? " open" : ""}><summary>Managed elsewhere (${n0(s.managed.length)})</summary>
        <p>Something other than Airgap's backup jobs puts these in B2 and looks after them. This page never deletes them.</p>
        <ul class="cl-list">${s.managed.map(m=>`<li><strong>${esc(m.label)}</strong><small>${esc(m.bucket+" · "+clCount(m.files,"file","files")+" · "+tb(m.bytes))}</small></li>`).join("")}</ul></details>` : "");
  }
  const rules=d.rules_note ? `<div class="cl-note ir-amber"><p>${esc(d.rules_note)}</p><button type="button" data-cl-due>Finish now</button></div>` : "";
  root.innerHTML=error+busy+queue+rules+main+standing+keys+receipts;
  for (const row of root.querySelectorAll("details[data-cl-open]")) if (Cleanup.open.has(row.dataset.clOpen)) row.open=true;
  clMarks();
  if (focus) root.querySelector(focus)?.focus({preventScroll:true});
}

function clFocusKey(el) {
  if (el.id) return "#"+CSS.escape(el.id);
  if (el.matches("summary")) {
    const id=el.parentElement.dataset.clOpen;
    return id ? `[data-cl-open="${CSS.escape(id)}"]>summary` : null;
  }
  for (const [key,value] of Object.entries(el.dataset)) if (key.startsWith("cl"))
    return `[data-${key.replace(/[A-Z]/g,c=>"-"+c.toLowerCase())}="${CSS.escape(value)}"]`;
  return null;
}

// Ticks follow the chosen points, so a system half chosen inside a group shows as half.
function clMarks() {
  for (const box of $("cl-root").querySelectorAll("[data-cl-point]")) box.checked=Cleanup.chosen.has(box.dataset.clPoint);
  for (const box of $("cl-root").querySelectorAll("[data-cl-all]")) {
    const ids=clPointsOf(box.dataset.clAll), n=ids.filter(id=>Cleanup.chosen.has(id)).length;
    box.checked=n>0 && n===ids.length;
    box.indeterminate=n>0 && n<ids.length;
  }
  clBar();
}

function clBar() {
  const n=Cleanup.chosen.size, bar=$("cl-bar");
  bar.hidden=!n;
  if (!n) return;
  const systems=Cleanup.data.survey.systems.filter(s=>s.points.some(p=>Cleanup.chosen.has(p.id))).length;
  $("cl-picked").textContent=n>CL_LIMIT ? "Choose at most "+n0(CL_LIMIT)+" backups at a time." :
    clBackups(n)+" of "+clCount(systems,"system","systems")+" chosen";
  $("cl-review").disabled=n>CL_LIMIT || !!Cleanup.action;
}

async function loadCleanup() {
  const asked=++Cleanup.asked;
  try {
    const data=await api("/api/cleanup");
    if (asked!==Cleanup.asked) return;
    Cleanup.data=data;
    Cleanup.error=null;
  } catch (e) {
    if (asked!==Cleanup.asked) return;
    Cleanup.error=e.message;
  }
  renderCleanup();
}

const clSend = (path,body) => api(path,{method:"POST",headers:{"content-type":"application/json","x-airgap-request":"1"},body:JSON.stringify(body)});

// Follows one action to its end. `secret` is called once for each key the root action waits for:
// after a key for one bucket it asks for the next. The action goes on being followed, since it stops by itself when no key comes.
async function clFollow(task, text, secret) {
  if (Cleanup.action) throw new Error("Another step is still running. Wait until it is done.");
  Cleanup.action={text};
  renderCleanup();
  try {
    const r=await clSend("/api/actions",{action:{kind:"cleanup",task}});
    if (r.approval_required) return {state:"approval",message:"Sent for a second approval. Another administrator confirms it under Configuration."};
    for (let asked=null;;) {
      const a=await api("/api/actions/"+encodeURIComponent(r.id));
      if (a.state!=="running" && a.state!=="queued" && a.state!=="starting") return a;
      if (a.awaiting_secret && a.awaiting_secret.id!==asked && secret) {
        asked=a.awaiting_secret.id;
        Cleanup.action.key=()=>secret(r.id,a.awaiting_secret);
        renderCleanup();
        Cleanup.action.key();
      }
      await new Promise(done=>setTimeout(done,1000));
    }
  } finally {
    Cleanup.action=null;
    if (Cleanup.alone) $("cl-dialog").close();
    Cleanup.alone=false;
    loadCleanup();
  }
}

async function clSimple(task, text, secret) {
  try {
    const r=await clFollow(task,text,secret);
    toast(r.message || "Done",r.state==="failed");
  } catch (e) {
    toast(e.message,true);
  }
}

// ---------- review ----------

const clTitles = {"cl-r-review":"Delete these backups?","cl-r-key":"Paste your Backblaze key","cl-r-done":"Clean up"};
const clStage = name => {
  $("cl-r-title").textContent=clTitles[name];
  for (const part of ["cl-r-review","cl-r-key","cl-r-done"]) $(part).hidden=part!==name;
};

// `now` and `b2` say when: an approval comes first, and a key may only come after it.
function clReviewText(r, now, b2) {
  const s=r.sums, by=new Map();
  for (const p of r.points) {
    const row=by.get(p.system) || {n:0,here:0,cover:p.cover};
    row.n++; row.here+=Number(p.here);
    by.set(p.system,row);
  }
  const rows=[...by].sort((a,b)=>a[0].localeCompare(b[0])).map(([name,x])=>`<li><strong>${esc(name)}</strong> · ${esc(clBackups(x.n)+(x.here ? ", "+(x.here===x.n ? "" : n0(x.here)+" of them ")+"also on this server" : ""))}
    ${x.cover.now_called ? `<small class="cl-why">Now called ${esc(x.cover.now_called)}. Make sure it was not just renamed.</small>` : ""}</li>`).join("");
  const figures=[];
  if (s.local) figures.push(["Freed on this server "+now,tb(s.local)]);
  if (s.now) figures.push(["Freed in B2 "+b2,tb(s.now)]);
  for (const l of s.later.slice(0,6)) figures.push(["Removed from B2 on "+clDay(l.at),tb(l.bytes)]);
  if (s.later.length>6) figures.push(["Removed later, until "+clDay(s.later.at(-1).at),tb(s.later.slice(6).reduce((n,l)=>n+l.bytes,0))]);
  if (!figures.length) figures.push(["Freed","Nothing. Other backups use all of this data."]);
  return `<ul class="cl-goes">${rows}</ul><dl>${figures.map(([a,b])=>`<dt>${esc(a)}</dt><dd>${esc(b)}</dd>`).join("")}</dl>
    ${s.later.length ? "<p>B2 locks backups for a while so nobody can delete them early. Locked ones go after their lock ends. You can still cancel until then.</p>" : ""}
    ${s.stays.length ? `<h3>What stays</h3><ul>${s.stays.map(x=>`<li>${esc(x.why)} · ${esc(tb(x.bytes))}</li>`).join("")}</ul>` : ""}
    ${s.hold_unknown ? `<p class="ir-amber">B2 does not tell Airgap's own key whether ${esc(tb(s.hold_unknown))} of this is on legal hold. The key Airgap makes for deleting can read that. If you use your own limited key, it needs readFileLegalHolds, or these files stay.</p>` : ""}`;
}

async function clReview() {
  const button=$("cl-review");
  button.disabled=true;
  try {
    const points=[...Cleanup.chosen].sort();
    const r=await clSend("/api/cleanup/review",{points});
    Cleanup.review={...r,ids:points};
    const kept=Cleanup.data.kept_keys, need=r.key_now.filter(b=>!kept.includes(b)), later=r.key_later.filter(b=>!kept.includes(b) || r.key_short.includes(b));
    const approval=Cleanup.data.approval, now=approval ? "after approval" : "now";
    $("cl-r-text").innerHTML=clReviewText(r,now,approval && need.length ? "when you finish" : now);
    $("cl-delete").textContent=approval ? "Ask for approval" : "Delete backups";
    $("cl-r-need").textContent=!need.length ? "" : approval ?
      "Another administrator approves this first. The copies on this server go then. Afterwards come back here and choose Finish now to remove the ones in B2. That step asks for your Backblaze key and makes one with it that can delete in "+need.join(" and ")+"." :
      "Airgap's own B2 key cannot delete, on purpose. The next step asks for your Backblaze key once, makes one with it that can delete only in "+need.join(" and ")+", and forgets yours.";
    $("cl-r-make").hidden=approval || !(need.length || later.length);
    $("cl-keep-row").hidden=approval || !(r.sums.later.length && later.length);
    $("cl-keep").checked=false;
    $("cl-word").textContent=r.confirm;
    $("cl-typed").value="";
    $("cl-delete").disabled=true;
    $("cl-r-error").textContent="";
    clStage("cl-r-review");
    $("cl-dialog").showModal();
    $("cl-r-title").focus();
  } catch (e) {
    toast(e.message,true);
    loadCleanup();
  } finally {
    clBar();
  }
}

const clKeyFocus = () => $("cl-key-fields").querySelector("input")?.focus();
// Shows what the waiting action asks for. `alone` is a key without the review around it.
function clAskKey(id, ask, alone) {
  Cleanup.alone=alone;
  Object.assign($("cl-key-form").dataset,{action:id,question:ask.id});
  $("cl-key-help").textContent=ask.prompt;
  $("cl-key-fields").innerHTML=ask.fields.map((f,i)=>`<label for="cl-key-${i}">${esc(f.label)}</label>
    <input type="${f.name.startsWith("key_id") ? "text" : "password"}" id="cl-key-${i}" name="${esc(f.name)}" autocomplete="off" autocapitalize="off" spellcheck="false" required>`).join("");
  $("cl-key-error").textContent="";
  clStage("cl-r-key");
  if (!$("cl-dialog").open) $("cl-dialog").showModal();
  clKeyFocus();
}
const clAskKeyAlone = (id,ask) => clAskKey(id,ask,true);

function clDone(r) {
  const waits=r.state==="approval", good=r.state==="ok" || waits;
  $("cl-r-outcome").textContent=waits ? "Waiting for approval" : good ? "Done" : "This did not finish";
  $("cl-r-message").textContent=r.message || r.error || "Open the action history in Operations to see what happened.";
  clStage("cl-r-done");
  $("cl-close").focus();
}

$("cl-r-form").addEventListener("submit",async event=>{
  event.preventDefault();
  const r=Cleanup.review, typed=$("cl-typed").value;
  if (typed!==r.confirm) return;
  const task={do:"remove",points:r.ids,digest:r.digest,confirm:typed,keep_key:$("cl-keep").checked && !$("cl-keep-row").hidden};
  $("cl-delete").disabled=true;
  $("cl-r-error").textContent="Working. This can take a few minutes. You may close this window; it goes on by itself.";
  try {
    const end=await clFollow(task,"Removing the backups you chose…",(id,ask)=>clAskKey(id,ask,false));
    if (end.state==="ok" || end.state==="approval") Cleanup.chosen.clear();
    if ($("cl-dialog").open) clDone(end); else toast(end.message || "Done",end.state==="failed");
  } catch (e) {
    clStage("cl-r-review");
    $("cl-r-error").textContent=e.message;
    if (!$("cl-dialog").open) toast(e.message,true);
  }
});
$("cl-typed").addEventListener("input",()=>{$("cl-delete").disabled=!Cleanup.review || $("cl-typed").value!==Cleanup.review.confirm;});

$("cl-key-form").addEventListener("submit",async event=>{
  event.preventDefault();
  const {action:id,question}=event.target.dataset, inputs=[...$("cl-key-fields").querySelectorAll("input")];
  const fields=Object.fromEntries(inputs.map(x=>[x.name,x.value.trim()]));
  // The key leaves the page once and is not kept in it.
  for (const x of inputs) x.value="";
  try {
    await clSend("/api/actions/"+encodeURIComponent(id)+"/secret",{question,fields});
    if (Cleanup.action) Cleanup.action.key=null;
    renderCleanup();
    if (Cleanup.alone) return $("cl-dialog").close();
    $("cl-r-error").textContent="Working. This can take a few minutes. You may close this window; it goes on by itself.";
    clStage("cl-r-review");
    $("cl-r-title").focus();
  } catch (e) {
    $("cl-key-error").textContent=e.message;
    clKeyFocus();
  }
});
// Without the key the step has nothing to do, so it ends now and not when its time runs out.
$("cl-key-no").addEventListener("click",async()=>{
  const {action:id,question}=$("cl-key-form").dataset;
  $("cl-key-no").disabled=true;
  try {
    await clSend("/api/actions/"+encodeURIComponent(id)+"/secret",{question,cancel:true});
    if (Cleanup.action) Object.assign(Cleanup.action,{key:null,text:"Stopping. Nothing is deleted."});
    renderCleanup();
    $("cl-dialog").close();
  } catch (e) {
    $("cl-key-error").textContent=e.message;
  } finally {
    $("cl-key-no").disabled=false;
  }
});
for (const id of ["cl-no","cl-close"]) $(id).addEventListener("click",()=>$("cl-dialog").close());
// The event comes late: a dialog that was opened again meanwhile keeps its new fields.
$("cl-dialog").addEventListener("close",ev=>{ if (!ev.target.open) $("cl-key-fields").replaceChildren(); });

// ---------- events ----------

$("cl-root").addEventListener("change",event=>{
  const {clPoint:point,clAll:all}=event.target.dataset;
  if (point==null && all==null) return;
  for (const id of all!=null ? clPointsOf(all) : [point]) {
    if (event.target.checked) Cleanup.chosen.add(id); else Cleanup.chosen.delete(id);
  }
  clMarks();
});
$("cl-root").addEventListener("toggle",event=>{
  const id=event.target.dataset?.clOpen;
  if (!id) return;
  if (!event.target.open) {
    Cleanup.open.delete(id);
    return;
  }
  Cleanup.open.add(id);
  const body=event.target.querySelector(":scope>.cl-body");
  if (!body || body.firstChild) return;
  const s=Cleanup.data.survey, system=s.systems.find(x=>x.id===id), group=s.groups.find(g=>g.id===id);
  body.innerHTML=system ? clSystemBody(system) : group ? clGroupBody(group) : "";
  clMarks();
},true);
$("cl-root").addEventListener("click",async event=>{
  const b=event.target.closest("button");
  if (!b) return;
  const {clScan:scan,clCancel:cancel,clDue:due,clUnrule:unrule,clForget:forget}=b.dataset;
  if (scan!=null) return clScan();
  if (b.dataset.clKey!=null) return Cleanup.action?.key?.();
  if (due!=null) return clSimple({do:"due"},"Removing what is ready…",clAskKeyAlone);
  if (cancel!=null && await ask("Keep these backups","They stay where they are and are not removed. You can choose them again later.",null,{ok:"Keep them",no:"Back"}))
    return clSimple({do:"cancel",id:cancel},"Cancelling…");
  if (unrule!=null) return clSimple({do:"unrule",scope:unrule},"Turning the rule off…");
  if (forget!=null) return clSimple({do:"forget-key",bucket:forget},"Forgetting the key…");
});
$("cl-root").addEventListener("submit",async event=>{
  const form=event.target.closest("[data-cl-rule]");
  if (!form) return;
  event.preventDefault();
  const days=Number(form.querySelector("input").value), name=form.dataset.clName;
  const key=Cleanup.data.approval ? " Another administrator approves this first. After that, choose Finish now and paste your Backblaze key whenever Airgap says that the rule needs one." :
    " This needs a key on this server that can delete in that bucket. If there is none, the next step asks for your Backblaze key once and makes it. Someone who takes over this server could then also delete unlocked backups in that bucket.";
  if (await ask("Remove old copies automatically",name+": from now on Airgap deletes copies in B2 older than "+n0(days)+" days once their lock ends. That includes backups made after today. It does not show you a list or ask you first. The newest good backup always stays. Every backup it removes is listed under Earlier clean-ups. Turning it off also keeps what it still has waiting."+key,null,{ok:"Turn on"}))
    clSimple({do:"rule",scope:form.dataset.clRule,days},"Turning the rule on…",clAskKeyAlone);
});
const clScan = () => clSimple({do:"scan"},"Looking through this server and B2. This can take a few minutes…");
$("cl-scan").addEventListener("click",clScan);
$("cl-review").addEventListener("click",clReview);
$("cl-clear").addEventListener("click",()=>{Cleanup.chosen.clear();clMarks();$("cl-heading").focus();});
