// A single movable grid keeps its saved order across every dashboard section.
const BOARD = new Map([
  ["summary",["kpi-points","kpi-vm","kpi-offsite","kpi-next","backup-progress","activity-chart","posture","alerts","assets","targets"]],
  ["engine",["engine-points","timeline","boot-checks","proxmox","guest-files","options"]],
  ["activity",["backup-progress","schedule","run-history","action-log"]],
  ["infra",["hash-backends","transports","proxies","vcenter"]],
  ["all",null],
]);
let lastPanel="summary";
const mobileNav=matchMedia("(max-width: 68rem)");

function closeNavigation() {
  if ($("main-nav").matches(":popover-open")) $("main-nav").hidePopover();
}
function sizeNavigation() {
  closeNavigation();
  if (mobileNav.matches) $("main-nav").setAttribute("popover","auto");
  else $("main-nav").removeAttribute("popover");
}
mobileNav.addEventListener("change",sizeNavigation);
sizeNavigation();
$("main-nav").addEventListener("toggle",ev=>{
  const open=ev.newState==="open";
  $("open-nav").setAttribute("aria-expanded",String(open));
  if (open) $("main-nav").querySelector('[aria-current="page"]')?.focus();
});
const boardLinks=[...$("board-bar").querySelectorAll("[data-panel]")];
for (const link of boardLinks) $("panel-picker").add(new Option(link.textContent,link.dataset.panel));
$("panel-picker").addEventListener("change",ev=>go("home",ev.target.value));

function showBoard(panel) {
  const visible=BOARD.get(panel);
  lastPanel=panel;
  $("dashboard").dataset.panel=panel;
  $("panel-picker").value=panel;
  for (const link of boardLinks) {
    if (link.dataset.panel===panel) link.setAttribute("aria-current","page");
    else link.removeAttribute("aria-current");
  }
  for (const el of $("dashboard").querySelectorAll(":scope > [data-card]")) {
    el.hidden=!!visible && !visible.includes(el.dataset.card);
  }
  if (D && !$("ha-file").closest("[data-card]").hidden) requestHaFiles();
}
$("status").addEventListener("click",()=>{
  go("home","summary");
  $("alerts-title").focus({preventScroll:true});
  $("alerts-title").scrollIntoView({block:"center"});
});

// systemd writes a timer's times in the server's own zone, as `Sat 2026-12-26 02:00:00 CST`.
const wallTime=new Intl.DateTimeFormat("sv-SE",{timeZone:TZ,dateStyle:"short",timeStyle:"medium"});
const wallZone=new Intl.DateTimeFormat("en-US",{timeZone:TZ,timeZoneName:"short"});
function timerSeconds(value) {
  if (Number.isFinite(value)) return value;
  const stamp=typeof value==="string" && value.match(/^(?:[A-Za-z]{3} )?(\d{4}-\d\d-\d\d) (\d\d:\d\d:\d\d) ([A-Z]{2,5}|[+-]\d{2,4})$/);
  if (!stamp) return null;
  const [,day,clock,zone]=stamp, read=text=>Date.parse(text.replace(" ","T")+"Z")/1000, asUtc=read(day+" "+clock);
  if (zone==="UTC" || !Number.isFinite(asUtc)) return Number.isFinite(asUtc) ? asUtc : null;
  // The offset a day before and a day after differ around a clock change, when an hour can come twice.
  const times=[-DAY,DAY].map(d=>asUtc-(read(wallTime.format((asUtc+d)*1000))-asUtc-d)).filter(t=>read(wallTime.format(t*1000))===asUtc);
  return times.find(t=>wallZone.formatToParts(t*1000).some(p=>p.type==="timeZoneName" && p.value===zone)) ?? times[0] ?? null;
}

function renderFirstBackup(d) {
  const panel=$("first-backup");
  panel.hidden=!(W.view==="home" && lastPanel==="summary" && d.inventory.monitored && !recoveryPointCounts(d).total);
  if (panel.hidden) return;
  const waiting=d.protection?.jobs?.find(j=>j.members?.length);
  $("first-text").textContent=waiting ? `“${waiting.name}” is set up but has not made a backup yet. Run it now, then try getting a file back.` :
    "Choose a system and where its backups go. Airgap works out the rest.";
}

function renderKpis(d) {
  const {inventory:inv,now}=d;
  const {engine,workstations,systems:connected,vms:machines,computers,complete,mirrors,versions,other,total}=recoveryPointCounts(d);
  $("k-points").textContent=n0(total);
  $("k-points-l").textContent=n0(machines)+" VM · "+n0(computers)+" computer · "+n0(other)+" other";
  $("k-points").parentElement.title=[complete+" complete VM images",engine+" engine snapshots",workstations+" workstation points",...(connected?[connected+" backups of servers and other systems"]:[]),
    inv.b2.vcenter.length+" vCenter archives",mirrors+" repository mirrors",versions+" HA config versions",inv.ca.length+" CA backups"].join(" · ");

  const vms=inv.b2.vms;
  const newest=vms.flatMap(v=>v.points).filter(p=>p.complete).sort((a,b)=>b.time-a.time)[0];
  const freshVms=vms.filter(v=>v.points.some(p=>p.complete && now-p.time<=8*DAY)).length;
  const [n,u]=newest ? ago(newest.time,now) : ["—",""];
  $("k-vm").innerHTML=esc(n)+"<small>"+esc(u)+"</small>";
  $("k-vm-l").textContent=inv.monitored?.exports===false ? "No exports configured" : !inv.b2.listed ? "Last known · listing unavailable" :
    vms.length ? freshVms+" of "+vms.length+" exported in 8 days" : "No VM exports listed";
  $("k-vm-bar").style.width=(vms.length ? 100*freshVms/vms.length : 0)+"%";

  // Bucket measurements include previous versions. Do not substitute the plaintext image total.
  const buckets=d.b2meta?.buckets||[], known=buckets.filter(b=>b.usage?.value?.bytes!=null);
  const bytes=known.reduce((sum,b)=>sum+b.usage.value.bytes,0);
  const current=known.length===buckets.length && known.every(b=>!b.error && !b.usage.why && fresh(b.usage,now));
  const [size,unit]=known.length?arSize(bytes).split(" "):["—",""];
  $("k-b2").innerHTML=esc(size)+"<small>"+esc(unit)+"</small>";
  $("k-b2-l").textContent=known.length ? known.length+" of "+buckets.length+" buckets · "+(current?"All versions":"Partial or stale") :
    !buckets.length && inv.monitored?.exports===false ? "No buckets configured" : "Awaiting bucket listing";

  // Sites without VM exports or cloud storage can use the same space to
  // track their own sources and backup capacity. Keep saved card positions.
  const vm=$("k-vm").parentElement, offsite=$("k-b2").parentElement;
  const systems=inv.monitored?.exports===false && !vms.length;
  vm.querySelector("h2").textContent=systems?"Inventory sources":"Latest VM image";
  vm.dataset.goto=systems?"inventory":"protect";
  vm.title=systems?"Review inventory sources":"Review current protection";
  if (systems) {
    const sources=d.infrastructure?.sources || [];
    $("k-vm").textContent=d.infrastructure?.error?"—":n0(sources.length);
    $("k-vm-l").textContent=d.infrastructure?.error?"Inventory unavailable":
      sources.length?"Review systems and access":"Add a system to get started";
  }
  const primary=systems && !buckets.length;
  offsite.querySelector("h2").textContent=primary?"Backup space":"B2 storage";
  offsite.dataset.goto=primary?"storage":"backblaze";
  offsite.title=primary?"Review backup storage":"Review archived backups and storage";
  if (primary) {
    const capacity=d.destinations?.network?.capacity;
    const usable=capacity?.pack_bytes && !capacity.error && Number.isFinite(capacity.usable_bytes);
    $("k-b2").textContent=usable?arSize(capacity.usable_bytes):"—";
    $("k-b2-l").textContent=usable?"Free for backups"+buKept(capacity):
      inv.monitored.store?"Check storage":"Choose a backup location";
  }

  const next=(d.protection?.jobs||[]).filter(j=>j.timer?.enabled && j.timer.active!==false)
    .map(j=>({name:j.name,next:timerSeconds(j.timer.next)})).filter(j=>j.next>now).sort((a,b)=>a.next-b.next)[0];
  $("k-next").innerHTML=next ? esc(fmtHM.format(new Date(next.next*1000)))+"<small>"+zoneAt(next.next)+"</small>" : "—";
  $("k-next-l").textContent=next ? fmtDay.format(new Date(next.next*1000))+" · "+next.name : "No upcoming job reported";
}

function renderPosture(d) {
  const count=state=>d.assets.filter(a=>a.state===state).length;
  const good=count("ok"), warn=count("warn"), off=count("off"), total=d.assets.length-off;
  const pending=count("pending"), bad=total-good-warn-pending;
  let offset=0;
  const segment=(n,color)=>{
    if (!total || !n) return "";
    const width=n*100/total;
    const svg='<circle cx="75" cy="75" r="62" pathLength="100" stroke="var(--'+color+')" stroke-dasharray="'+width+' 100" stroke-dashoffset="'+(-offset)+'" transform="rotate(-90 75 75)"/>';
    offset+=width;
    return svg;
  };
  $("ring").innerHTML='<g stroke-width="10" fill="none"><circle cx="75" cy="75" r="62" stroke="var(--line)"/>'+
    segment(good,"teal")+segment(pending,"blue")+segment(warn,"amber")+segment(bad,"red")+"</g>";
  $("ring-n").textContent=total?good+"/"+total:"—";
  $("legend").innerHTML=[["ok","On target",good],...(pending?[["pending","Pending",pending]]:[]),["warn","Warning",warn],["bad","Overdue",bad],["off","Excluded",off]]
    .map(([state,label,n])=>'<div><span class="dot d-'+state+'"></span>'+label+'<strong>'+n0(n)+'</strong></div>').join("");
  const extra=d.assets.filter(a=>a.state!=="ok");
  $("rpo-detail").hidden=!extra.length;
  $("rpo-label").textContent="Review "+extra.length+(extra.length===1?" asset":" assets");
  $("rpo-list").innerHTML=extra.map(a=>"<p><strong>"+esc(a.name)+"</strong> · "+esc(a.kind)+"<br>"+
    esc(a.state==="pending" ? a.note || "Pending" : a.state==="off" ? a.note || "Excluded" : "Last good "+when(a.last_good))+"</p>").join("");
}

// Bucket runs by site calendar date, even on the 23- and 25-hour days at a DST change.
const dayKey=new Intl.DateTimeFormat("sv-SE",{timeZone:TZ,year:"numeric",month:"2-digit",day:"2-digit"});
const shortDay=new Intl.DateTimeFormat("en-GB",{timeZone:"UTC",day:"numeric",month:"short"});
let selectedDay=null;
function renderActivityChart(d) {
  const end=Date.parse(dayKey.format(new Date(d.now*1000))+"T00:00:00Z");
  const days=Array.from({length:14},(_,i)=>{
    const date=new Date(end-(13-i)*DAY*1000);
    return {id:date.toISOString().slice(0,10),label:shortDay.format(date),n:0,bad:0,unknown:0,bytes:0,systems:0,held:0};
  });
  const activity=d.engine?.activity??d.engine?.runs??[];
  for (const run of activity) {
    if (!run.started || run.started>d.now) continue;
    const key=dayKey.format(new Date(run.started*1000)), day=days.find(x=>x.id===key);
    if (!day) continue;
    day.n+=run.runs??1;
    day.bad+=run.failed??Number(run.ok===false);
    day.unknown+=run.unknown??Number(run.stored_bytes==null);
    day.bytes+=run.stored_bytes??0;
    day.systems+=run.systems??0;
    day.held+=run.system_bytes??0;
  }
  const total=days.reduce((n,x)=>n+x.bytes,0), reported=days.reduce((n,x)=>n+x.n,0);
  const peak=Math.max(1,...days.map(x=>x.bytes));
  const summary=reported ? (days.some(x=>x.unknown) ? "Reported size" : "Stored")+" across "+n0(reported)+(reported===1?" run":" runs") : "No runs reported";
  $("day-summary").innerHTML="<strong>"+esc(reported && days.some(x=>x.n>x.unknown) ? arSize(total) : "—")+"</strong> "+summary;
  // A backup of a connected system does not say what it added, so its runs are the figure.
  const systems=days.some(x=>x.systems);
  $("activity-name").textContent=systems ? "Backups" : "VM backups";
  if (systems && days.every(x=>x.n===x.unknown)) $("day-summary").innerHTML="<strong>"+n0(reported)+"</strong> "+(reported===1?"backup":"backups")+" in 14 days";
  const chart=$("activity-days"),focus=chart.contains(document.activeElement)?document.activeElement.dataset.day:null;
  // The size of a connected system's backup is what it holds, not what it added to the store.
  const sizes=x=>[x.unknown===x.n ? "" : arSize(x.bytes)+(x.unknown>x.systems?" reported":" stored"),x.held ? arSize(x.held)+" backed up" : ""].filter(Boolean).join(" · ");
  const text=x=>x.label+" · "+(x.n ? (sizes(x) || "Size unavailable")+
    " · "+x.n+(x.n===1?" run":" runs")+(x.bad?" · "+x.bad+" failed":"") : "No run reported");
  const current=days.find(x=>x.id===selectedDay) || days.at(-1);
  const select=x=>{
    selectedDay=x.id;
    for (const b of chart.children) {
      const active=b.dataset.day===x.id;
      b.tabIndex=active ? 0 : -1;
      b.setAttribute("aria-pressed",String(active));
    }
    $("day-detail").textContent=text(x);
  };
  chart.replaceChildren(...days.map(x=>{
    const b=document.createElement("button");
    b.type="button"; b.dataset.day=x.id;
    b.setAttribute("aria-label",text(x));
    b.title=text(x);
    b.className=x.bad?"is-failed":!x.n?"empty":"";
    b.innerHTML='<span><i style="height:'+Math.max(100*x.bytes/peak,x.systems?25:0)+'%"></i></span><small>'+x.label+"</small>";
    b.onclick=()=>select(x);
    b.onfocus=()=>select(x);
    b.onkeydown=e=>{
      const i=days.indexOf(x);
      const target={ArrowLeft:i-1,ArrowRight:i+1,Home:0,End:days.length-1};
      if (chart.children[7].offsetTop!==chart.children[0].offsetTop) {
        target.ArrowUp=i-7;
        target.ArrowDown=i+7;
      }
      if (!Object.hasOwn(target,e.key)) return;
      e.preventDefault();
      chart.children[target[e.key]]?.focus();
    };
    return b;
  }));
  select(current);
  if (focus) [...chart.children].find(b=>b.dataset.day===focus)?.focus({preventScroll:true});
}
