// Render documentation from the generated UI fixture against the console's normal routes.
import assert from "node:assert/strict";
import { mkdir, readdir, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { withArchive } from "./archive.mjs";
import { withDestinations } from "./destinations.mjs";
import { withInfrastructure } from "./infrastructure.mjs";
import { withJobs } from "./jobs.mjs";
import { withBackupList } from "./inventory-backups.mjs";
import { recoveryViews } from "./docs-recovery.mjs";

const DAY=86400;
const GB=1000**3;
const VM="CertManager";

// Exercise the checked-in preview directly from disk, independent of the fixture server.
export async function testPreview({check, s, sleep, evaluate}) {
  await check("the offline preview opens each guide screenshot exactly once", async () => {
    const url = new URL("../../dashboard/mockup.html", import.meta.url).href;
    const opened = await s("Page.navigate", {url});
    assert.ok(!opened.errorText, opened.errorText);
    const ready = `location.href === ${JSON.stringify(url)} && document.readyState === "complete"`;
    for (let i = 0; i < 100 && !await evaluate(ready).catch(() => false); i++) await sleep(50);
    assert.ok(await evaluate(ready), "The offline preview did not open");
    const images = await readdir(new URL("../../docs/images/", import.meta.url), {recursive:true});
    const expected = images.filter(name => /\.png$/i.test(name)).map(name => new URL("../docs/images/" + name, url).href).sort();
    for (const width of [1280, 390]) {
      await s("Emulation.setDeviceMetricsOverride", {width, height:850, deviceScaleFactor:1, mobile:width < 600});
      const actual = await evaluate(`(async () => {
        const views = [];
        for (const link of document.querySelectorAll("nav a")) {
          link.click();
          const shown = [...document.querySelectorAll("section")].filter(el => el.offsetWidth);
          if (shown.length !== 1 || "#" + shown[0].id !== link.hash) throw Error("Wrong view for " + link.hash);
          const img = shown[0].querySelector("img");
          const source = new URL("../docs/images/" + shown[0].id + ".png", location.href).href;
          if (img.src !== source || img.closest("a").href !== source || shown[0].querySelector(".full").href !== source)
            throw Error("Wrong screenshot for " + link.hash);
          // A newly visible lazy image can have no selected source until the next layout.
          if (!img.complete) await new Promise((resolve, reject) => {
            const timer = setTimeout(() => reject(Error("Preview did not load " + img.src)), 3000);
            img.onload = img.onerror = () => { clearTimeout(timer); resolve(); };
          });
          await img.decode();
          if (!img.alt.trim() || document.documentElement.scrollWidth > innerWidth)
            throw Error("Check preview for " + link.hash);
          views.push(img.src);
        }
        return views.sort();
      })()`);
      assert.deepEqual(actual, expected, "Match the preview to docs/images at " + width + " px");
    }
  });
}

function docsOverview(fixture) {
  const d=JSON.parse(withArchive(withDestinations(withJobs(withInfrastructure(fixture)))));
  const now=d.now;
  d.user="Demo operator";
  d.alerts=[];
  d.actions=[
    ["engine-bootcheck","Boot check CertManager"],
    ["engine-verify","Verify snapshot Netbox"],
    ["engine-backup","Back up CertManager"],
    ["verify-mirror","Verify mirror repo-a"]
  ].map(([kind,summary],i)=>({
    kind,summary,id:"20261117T01"+(50-i*10)+"00-00000"+i,
    requested_at:now-(10+i*10)*60,requested_by:d.user,state:"ok"
  }));
  d.archive_actions=[];
  d.inventory.disk.stages=[];
  Object.assign(d.inventory.mirrors,{raw_bytes:2.4*GB,pack_bytes:1.6*GB,ratio:1.5});
  d.inventory.disk.filesystems=[{mount:"/srv/airgap-store",total:2000*GB,avail:1280*GB,mounted:true}];
  d.backup_progress.jobs=d.backup_progress.jobs.filter(j=>j.name==="Project files");
  assert.equal(d.backup_progress.jobs.length,1,"The synthetic Project files progress fixture is missing");
  const [active]=d.backup_progress.jobs;
  Object.assign(active,{host:"File server",read_bytes:156*GB,written_bytes:64*GB});
  Object.assign(active.work,{
    bytes:{done:156*GB,total:200*GB},entries:{done:380140,total:460000},
    eta_seconds:180,completion_eta_seconds:420
  });
  d.backup_progress.unavailable=[];

  const daily=[18,40,31,38,22,12,15,27,43,26,37,23,12,24];
  d.engine.activity=daily.map((size,i)=>({
    started:now-(daily.length-1-i)*DAY-3600,runs:i%3+3,failed:0,unknown:0,stored_bytes:size*GB
  }));
  const enginePoint=d.engine.points.find(p=>p.vm===VM && p.in_store);
  const network=d.engine.points.find(p=>p.vm==="Netbox");
  Object.assign(network,{consistency:"powered-off",hash_backend:"cpu"});
  const [vm]=d.engine.vcenter.vms;
  d.engine.vcenter.vms=d.engine.vms.map(name=>({
    ...vm,vm:name,cbt:name!=="zabbix",host:name==="zabbix"?"/DC1/host/Compute/192.0.2.12":vm.host,
    power:name===network.vm?"poweredOff":"poweredOn",
    tools:name===network.vm?"guestToolsNotRunning":"guestToolsRunning"
  }));
  const source=d.infrastructure.sources.find(s=>s.primary);
  const guest=source.objects.find(o=>o.engine_vm==="zabbix");
  const monitoring={...enginePoint,vm:guest.name,snapshot:enginePoint.run+"_"+guest.name,time:now-3300,
    vmware_identity:{instance:source.instance,object:guest.id,identity:guest.identity}};
  d.engine.points.push(monitoring);
  for (const p of d.engine.points.filter(p=>!p.media)) {
    const size=p.vm===VM?6.7*GB:8.4*GB;
    if (p.in_store) p.rollup={status:"eligible",offsite_until:now+14*DAY};
    Object.assign(p,{stored_bytes:size,new_bytes:2*size,read_bytes:2*size,compression_ratio:2,
      ingest_mb_per_s:Math.round(2*size/p.seconds/1e6),dedup_ratio:p.logical_bytes/size});
  }
  Object.assign(d.engine.store,{bytes:158*GB,packs:1720,chunks:324000});
  Object.assign(d.engine.points.find(p=>p.media),{transport:"Ceph RBD",stored_bytes:900_000_000});
  d.engine.timers=d.engine.timers.filter(t=>t.unit.endsWith(".timer"));
  Object.assign(d.engine.timers[0],{next:now+23*3600,last:now-3600,calendar:["*-*-* 01:00:00 UTC"]});
  d.engine.offsite="offsite: 158 GB in B2 under airgap-store/, 0 pending; Object Lock enabled";
  d.inventory.engine.snapshots=d.engine.points.filter(p=>p.in_store).map(p=>p.snapshot);

  const image=d.inventory.b2;
  const lab=image.vms.find(vm=>vm.name==="Lab gateway");
  for (const point of lab.points) point.time+=12*3600;
  image.vms=["CertManager","Netbox","zabbix"].map((name,i)=>({
    name,points:[{
      time:now-(19-i)*3600,bytes:(i+4)*GB,complete:true,files:2
    }]
  })).concat(lab);
  const images=image.vms.flatMap(vm=>vm.points);
  for (const point of images) {
    const [date,time]=new Date(point.time*1000).toISOString().split("T");
    point.stamp=date.replaceAll("-","")+"-"+time.slice(0,8).replaceAll(":","");
  }
  image.points=images.length;
  image.total_bytes=images.reduce((total,p)=>total+p.bytes,0);
  image.ratio=1.7;
  image.ratio_stored_bytes=images.filter(p=>p.complete).reduce((total,p)=>total+p.bytes,0);
  image.ratio_raw_bytes=Math.round(image.ratio_stored_bytes*image.ratio);

  const repos=d.inventory.mirrors.groups.flatMap(g=>g.repos);
  repos[1].stored_bytes=d.inventory.mirrors.pack_bytes-repos[0].stored_bytes;
  Object.assign(d.inventory.ca[0],{file:"demo-ca-20261116.tar",bytes:4_000_000});
  for (const [id,points,bytes] of [
    ["vm",images.filter(p=>p.complete),image.total_bytes],
    ["engine",d.engine.points,d.engine.store.bytes],
    ["ca",d.inventory.ca,d.inventory.ca[0].bytes],
    ["repo",repos.map(r=>({time:r.fetched})),d.inventory.mirrors.pack_bytes]
  ]) {
    const type=d.recovery.types.find(t=>t.id===id);
    const times=points.map(p=>p.time);
    Object.assign(type.count,{value:points.length,at:now,every:3600,why:""});
    Object.assign(type.bytes,{value:bytes,at:now,why:""});
    type.stale=[];
    if (id!=="repo") type.state="ok";
    type.growth_bytes_30d=null;
    Object.assign(type,{oldest:Math.min(...times),newest:Math.max(...times),added_points_30d:points.filter(p=>p.time>=now-30*DAY).length});
  }
  const {recovery}=d;
  recovery.left_out=[];
  recovery.total_bytes=recovery.types.reduce((n,t)=>n+t.bytes.value,0);
  recovery.arcs=recovery.types.map(t=>({id:t.id,frac:t.bytes.value/recovery.total_bytes}));
  const imageBucket="demo-vm-images", storeBucket="demo-engine-store";
  image.bucket=imageBucket;
  const [imagesBucket,engineBucket]=d.b2meta.buckets;
  imagesBucket.name=imageBucket;
  engineBucket.name=storeBucket;
  for (const key of d.b2meta.keys) key.bucket=key.label==="B2_VMIMAGES"?imageBucket:storeBucket;
  Object.assign(d.engine.offsite_production,{
    bucket:storeBucket,started:now-2*3600,uploaded:12,uploaded_bytes:2.4*GB
  });
  d.engine.offsite_runs=[d.engine.offsite_production];
  const imageUsage=imagesBucket.usage.value;
  imageUsage.current_bytes=image.total_bytes+image.vcenter.reduce((total,p)=>total+p.bytes,0);
  imageUsage.bytes=imageUsage.current_bytes+5*GB;
  const buckets=d.b2meta.buckets;
  d.b2meta.history=buckets.flatMap((bucket,i)=>daily.map((size,j)=>({
    bucket:bucket.name,bucket_id:bucket.id,time:now-(daily.length-1-j)*DAY,
    bytes:bucket.usage.value.bytes-(daily.length-1-j)*(i+1)*800_000_000
  })));
  d.engine.store_sizes=daily.map((_,i)=>[now-(daily.length-1-i)*DAY-3480,(132+2*i)*GB]);
  const bytes=buckets.reduce((total,b)=>total+b.usage.value.bytes,0);
  Object.assign(d.backblaze,{
    bytes,inputs_at:now,price_read:"2026-11-16",left_out:[],
    usd_per_month:Math.max(0,bytes-d.backblaze.free_bytes)/1000**4*d.backblaze.price_usd_per_tb_month
  });

  d.assets=d.assets.filter(a=>["CertManager","Netbox","Home Assistant config"].includes(a.name)
    || (a.name==="zabbix" && a.kind==="VM image"));
  for (const asset of d.assets) {
    if (asset.kind==="engine snapshot") asset.compression="2.0:1";
    if (asset.kind!=="VM image") continue;
    const [point]=image.vms.find(vm=>vm.name===asset.name).points;
    Object.assign(asset,{state:"ok",last_good:point.time,points:1,note:""});
  }
  d.updates={
    installed:true,enrolled:true,revision:"demo",
    timer:{installed:true,enabled:true,active:true,next:now+2*3600,
      schedule:{days:[1,2,3,4,5,6,7],time:"04:00",zone:"UTC",every_hours:0}},
    status:{state:"updated",updated_at:now-22*3600,os_applied:true,release_sequence:12,
      message:"Maintenance completed",reboot_required:false}
  };
  d.infrastructure.sources.find(s=>s.platform==="server").status.updates={state:"updated",updated_at:now-21*3600};
  for (const o of source.objects.filter(o=>o.kind==="vm")) {
    const point=d.engine.points.find(p=>p.vm===o.name);
    if (point) o.disk_bytes=point.logical_bytes;
    if (o.name===network.vm) o.state="poweredOff";
  }
  const edge=d.infrastructure.sources.find(s=>s.platform==="esxi");
  Object.assign(edge.objects.find(o=>o.kind==="vm"),{name:"Edge DNS",address:"192.0.2.51"});
  for (const object of source.objects.filter(o=>o.access)) {
    Object.assign(object.access,{status:"ready",message:"Backup access verified.",
      checks:[{name:"Read disk",ok:true,message:"The service can read the disk."}]});
  }
  const {jobs}=d.protection;
  const nightly=jobs.find(j=>j.id==="nightly");
  Object.assign(nightly.timer,{next:now+23*3600,last:now-3600,
    schedule:{days:[1,2,3,4,5,6,7],time:"01:00",zone:"UTC",every_hours:0}});
  const completed=nightly.members.map(member=>[member,d.engine.points.filter(p=>p.vm===member.name && p.in_store)
    .toSorted((a,b)=>b.time-a.time)[0]]);
  // Use the same successful nightly points in Inventory and Jobs.
  const coverage=d.workload_protection;
  coverage.rows=completed.map(([member,point])=>({
    name:member.name,source:member.source,source_label:source.label,platform:source.platform,
    status:"current",reason:"A committed point meets the recovery age objective.",
    latest:{id:point.snapshot,kind:"engine",time:point.time},policy:nightly.coverage,
    jobs:[{id:nightly.id,name:nightly.name}]
  }));
  withBackupList(d);
  nightly.last.time=Math.max(...completed.map(([,point])=>point.time));
  nightly.last.results=completed.map(([member,point])=>({member,state:"done",point:{kind:"engine",id:point.snapshot}}));
  for (const job of jobs.filter(j=>j.id!==nightly.id && j.timer.enabled)) {
    const imageJob=job.id==="image";
    Object.assign(job.timer,{next:now+DAY+(imageJob?30:120)*60,last:now-6*DAY+(imageJob?30:120)*60,
      schedule:{days:[3],time:imageJob?"02:30":"04:00",zone:"UTC",every_hours:0}});
  }
  Object.assign(jobs.find(job=>job.id==="local"),{name:"Offsite repository copy",running:true});
  d.protection.jobs=jobs.filter(j=>j.id!=="stale");
  d.destinations.network.targets=d.destinations.network.targets.filter(t=>t.available);
  d.destinations.profiles=d.destinations.profiles.filter(p=>p.timer.enabled);
  for (const profile of d.destinations.profiles) {
    profile.truncated=false;
    if (profile.provider==="azure") {
      profile.name="Azure Archive";
      profile.account="demoarchiveaccount";
      profile.prefix="archives/compliance/";
      profile.timer.next=now+185*60;
      profile.timer.last=profile.timer.next-7*DAY;
      profile.sets=profile.sets.filter(p=>p.status==="offline");
    } else {
      Object.assign(profile.timer,{next:now+22*3600,last:now-2*3600,
        schedule:{days:[1,2,3,4,5,6,7],time:"00:00",zone:"UTC",every_hours:0}});
    }
    profile.last={time:profile.timer.last+300,ok:true,message:"Archive set verified."};
    profile.sets.forEach((set,i)=>{set.created=profile.last.time-i*DAY;});
  }
  return d;
}

export async function captureDocs({evaluate,s,sleep,posted},{fixture,serve,output,reports,start,cleanups,origin}) {
  const docs=docsOverview(fixture);
  const restoreOverview=serve(JSON.stringify(docs));
  const before=posted.length;
  const capturedFiles=[];
  const size=(width,height,mobile=false)=>s("Emulation.setDeviceMetricsOverride",{width,height,deviceScaleFactor:1,mobile});
  async function save(name,clip) {
    assert.equal(await evaluate('$("toast").getClientRects().length'),0,`Unexpected notification on ${name}`);
    // Let Chrome keep the actual viewport for popovers, which close on resize.
    const outside=clip.y+clip.height>await evaluate("innerHeight");
    const shot=await s("Page.captureScreenshot",{format:"png",captureBeyondViewport:outside,clip:{...clip,scale:1}});
    const filename=name+".png";
    const file=join(output,filename);
    await writeFile(file,Buffer.from(shot.data,"base64"));
    capturedFiles.push(filename);
    console.log("screenshot "+file);
  }
  const desktop=1280;
  async function progress(name) {
    assert.ok(await evaluate('$("active-backups").scrollHeight <= $("active-backups").clientHeight'),`Clipped backup status on ${name}`);
    const clip=await evaluate(`(() => {
      const r=document.querySelector('[data-card="backup-progress"]').getBoundingClientRect();
      return {x:Math.floor(r.left+scrollX),y:Math.floor(r.top+scrollY),width:Math.ceil(r.width),height:Math.ceil(r.height)};
    })()`);
    await save(name,clip);
  }
  const paint=()=>evaluate("new Promise(resolve=>requestAnimationFrame(()=>requestAnimationFrame(()=>resolve(true))))");
  async function reach(ready,what) {
    for (let i=0;i<100 && !await evaluate(`!!(${ready})`);i++) await sleep(50);
    assert.ok(await evaluate(`!!(${ready})`),"The page did not show "+what);
  }
  async function view(name,expression,ready,lastElement,fixedHeight) {
    if (expression) await evaluate(expression);
    await paint();
    assert.ok(await evaluate(ready),`The ${name} screenshot did not reach its expected console view`);
    const height=fixedHeight ?? await evaluate(`Math.ceil((${lastElement || '$("foot")'}).getBoundingClientRect().bottom+scrollY+8)`);
    await save(name,{x:0,y:0,width:await evaluate("innerWidth"),height});
  }
  try {
    await mkdir(output,{recursive:true});
    // Start with new client state. Previous tests have open confirmations,
    // sample file selections, filters and results that do not belong in a guide.
    const open=await s("Page.navigate",{url:origin+"/?gallery"});
    assert.ok(!open.errorText,open.errorText);
    const ready='location.search==="?gallery" && document.readyState==="complete" && typeof D!=="undefined" && D?.user==="Demo operator"';
    for (let i=0;i<150 && !await evaluate(ready).catch(()=>false);i++) await sleep(100);
    assert.ok(await evaluate(ready),"The documentation overview did not load");
    await s("Emulation.setScrollbarsHidden",{hidden:true});
    await size(desktop,1120);
    await s("Emulation.setEmulatedMedia",{features:[{name:"prefers-reduced-motion",value:"reduce"}]});
    await s("Input.dispatchMouseEvent",{type:"mouseMoved",x:0,y:0});
    await evaluate(`(() => {
      const nativeDate=Date, at=${docs.now*1000};
      window.restoreDocsClock=()=>{window.Date=nativeDate;delete window.restoreDocsClock;tick();};
      window.Date=class extends nativeDate {
        constructor(...args) { super(...(args.length?args:[at])); }
        static now() { return at; }
      };
      tick();
    })()`);
    await evaluate("load()");
    await view("console-overview",'go("home","summary");document.activeElement.blur()',
      '$("backup-progress-data").textContent.includes("Project files") && $("activity-days").children.length===14 && $("k-next-l").textContent.includes("Nightly workloads")',
      'document.querySelector(\'[data-card="alerts"]\')');
    await progress("backup-progress");
    await size(412,915,true);
    await paint();
    await progress("backup-progress-mobile");
    await size(desktop,1120);
    start.guide();
    await evaluate('go("start")');
    await reach('document.querySelector("#bu-systems input") && document.querySelector("#bu-places input")',"systems and places");
    await evaluate(`(() => {
      const pick=(id,name)=>[...$(id).querySelectorAll("label")].find(l=>l.querySelector("b").textContent===name).querySelector("input").click();
      pick("bu-systems","web01");pick("bu-places","Backup disk");
    })()`);
    await reach('$("bu-go") && !$("bu-go").disabled',"the plan");
    await view("start",'document.activeElement.blur();scrollTo(0,0)',
      '$("bu-plan").innerText.includes("Files, read over the server\'s login") && $("bu-plan").innerText.includes("Backup disk")','$("bu-now")');
    cleanups.guide(docs.user);
    await evaluate('Cleanup.open.clear();Cleanup.chosen.clear();go("cleanup")');
    await reach('document.querySelector("[data-cl-row]")',"the old backups");
    // The bar with the choice stays at the bottom of the window, so the window shows the whole list.
    await size(desktop,1500);
    await view("clean-up",`document.querySelector("[data-cl-all]").click();document.activeElement.blur();scrollTo(0,0)`,
      '$("cl-root").innerText.includes("Old research") && $("cl-picked").textContent==="4 backups of 1 system chosen" && $("cl-root").getBoundingClientRect().bottom<=$("cl-bar").getBoundingClientRect().top',
      null,1500);
    await evaluate("Cleanup.chosen.clear();clMarks()");
    await size(desktop,1120);
    await view("recovery-points",`go("points");$("rp-clear").click();
      $("rp-capacity").open=false;
      $("rp-chips").querySelector('[data-rpt="engine"]').click();`,
      '$("rp-table").innerText.includes("CertManager") && $("rp-table").innerText.includes("Netbox") && $("rp-sub").textContent.includes($("k-points").textContent+" recovery points")',
      '$("rp-browser")');
    await size(1920,1170);
    await evaluate(`(() => {
      go("home","engine");
      document.querySelector(".engine-history").open=false;
      const button=$("eng-points").querySelector('[data-point-system="vm:CertManager"]');
      if (button.getAttribute("aria-expanded")==="false") button.click();
    })()`);
    await paint();
    const pointInRow=await evaluate(`(() => {
      const row=$("eng-points").querySelector('[data-point-system="vm:CertManager"]').closest("tr");
      const box=row.cells[0].getBoundingClientRect();
      return {x:box.left+50,y:box.bottom-2};
    })()`);
    for (const type of ["mousePressed","mouseReleased"]) {
      await s("Input.dispatchMouseEvent",{type,button:"right",buttons:type==="mousePressed"?2:0,clickCount:1,...pointInRow});
    }
    await view("snapshot-history",null,
      `$("eng-points").innerText.includes("Powered off") && $("eng-points").innerText.includes("Quiesced")
        && $("eng-points").clientWidth <= $("eng-points").parentElement.clientWidth
        && $("eng-points").querySelector("[data-row-menu]:not([hidden])")?.textContent.includes("Roll up")
        && $("eng-points").querySelector("[data-row-menu]:not([hidden])")?.textContent.includes("Restore")`,
      'document.querySelector(\'[data-card="timeline"]\')');
    await evaluate("closeRowMenu()");
    await s("Input.dispatchMouseEvent",{type:"mouseMoved",x:0,y:0});
    await size(1600,1460);
    const primary=docs.infrastructure.sources.find(s=>s.primary);
    await view("inventory",`go("inventory");ivNavigate("");ivNotice("");
      [...$("iv-list").querySelectorAll("[data-row]")].find(button=>button.dataset.row===${JSON.stringify(primary.id+"|vm-1")}).click();`,
      '$("iv-detail").querySelector("h2")?.textContent==="CertManager" && $("iv-point").options[0].text.startsWith(when(IV.rows.find(r=>r.key===IV.selected).backup.latest)) && $("iv-coverage-count").textContent.includes("2 within objective") && $("iv-list").innerText.includes("Configuration only") && $("iv-list").innerText.includes("Workstation backup")');
    await size(desktop,1120);
    await view("jobs",'JOBS_UI.selected="nightly";go("jobs")',
      '$("jb-detail").textContent.includes("Nightly workloads") && $("jb-detail").textContent.includes("Backed up") && $("jb-list").querySelector(\'[data-jb-job="local"] .jb-badges\').innerText==="Running"');
    await view("storage",'STORAGE_UI.selected.clear();go("storage")',
      '$("storage-root").textContent.includes("Backup NAS") && $("storage-root").textContent.includes("Azure Archive")');
    await view("b2-archive",`go("backblaze");$("ar-search").value="";$("ar-filter").value="unmatched";$("ar-sort").value="review";ArchiveView.page=0;arList();
      const summary=$("ar-groups").querySelector("summary");if(summary && !summary.parentElement.open) summary.click();`,
      '$("ar-groups").innerText.includes("Lab gateway") && $("ar-count").textContent.includes("1 missing from inventory")',
      '$("archive")');
    await view("operations",`go("operations");
      for (const id of ["op-search","op-group","op-availability","op-history-search","op-history-state"]) {
        $(id).value="";
        $(id).dispatchEvent(new Event("input",{bubbles:true}));
      }`,
      '$("op-tools").innerText.includes("Copy the VM store offsite") && $("op-history").innerText.includes("CertManager")');
    await view("backup",'go("protect")',
      '$("pane-protect").innerText.includes("Powered off") && $("pane-protect").innerText.includes("Read only changes") && !$("pane-protect").innerText.includes("ago ago")',
      '$("pane-protect").querySelector(".card")');
    const point=docs.engine.points.find(p=>p.vm===VM && p.in_store);
    await view("restore",`pick("engine",${JSON.stringify(point.snapshot)});go("restore")`,
      '$("rs-act").textContent.includes("Export to KVM") && $("rs-points").querySelector("button.on")!=null',
      '[...$("rs-act").querySelectorAll(".actx")].find(card=>card.firstElementChild.textContent==="Export to KVM")');
    await size(1560,1780);
    await view("configuration",'go("configuration");document.activeElement.blur();scrollTo(0,0)',
      '!$("patch-schedule").hidden && $("patch-details").textContent.includes("Design workstation") && $("patch-details").textContent.includes("CT") && !$("portable-recovery-status").textContent.trim() && !$("portable-export-status").textContent.trim()',
      'document.querySelector("#v-configuration .repo-setup-layout")');
    reports.useGallery();
    await size(1560,1480);
    await evaluate(`go("reports");$("reports-explore").click();$("report-filter").reset();
      $("report-kind").value="coverage";$("report-kind").dispatchEvent(new Event("change"));
      $("report-filter").requestSubmit();`);
    const coverageReady=`$("report-result-title")?.textContent==="Workload protection" &&
      $("report-document").querySelectorAll(".report-chart i").length===14 &&
      $("report-document").querySelector('[data-report-section="workloads"]')?.innerText.includes("Retail site") &&
      $("report-document").querySelector('[data-report-section="workloads"]')?.innerText.includes("Overdue")`;
    for (let i=0;i<100 && !await evaluate(coverageReady);i++) await sleep(50);
    await view("reports",'document.activeElement.blur();scrollTo(0,0)',coverageReady,
      '$("report-document").querySelector(\'[data-report-section="workloads"]\')');
    await size(1280,1050);
    await evaluate('go("inventory");scrollTo(0,0)');
    const captured=new Date((docs.now-7200)*1000).toISOString();
    for (const [name,source,workload,instance,recovery,expected] of [
      ["cloud-sql","Google Cloud · Shop","orders-db","gcp:example-shop:123456789012",
        {kind:"cloud-sql",backup_id:String(Date.parse(captured)),description:"airgap-2509f671a94c4f83a77e010851395d50"},"Cloud SQL backup ID"],
      ["azure-files","Azure · Operations","department-files","azure:00000000-0000-0000-0000-000000000013:00000000-0000-0000-0000-000000000012:eastus",
        {kind:"azure-files",account:"examplefiles",snapshot:captured.replace(".000Z",".1234567Z")},"Share snapshot (UTC)"],
      ["aws-files","AWS · Finance","fs-0ca1f1089abc23456","aws:111122223333:us-east-1",
        {kind:"aws-backup",account:"111122223333",region:"us-east-1",vault:"finance-daily",
          recovery_point_arn:"arn:aws:backup:us-east-1:111122223333:recovery-point:43a11f23-0000-4000-8000-000000000003"},"Recovery point ARN"],
      ["redshift","AWS · Analytics","sales-west","aws:111122223333:us-east-1",
        {kind:"redshift",serverless:false,snapshot:"airgap-2209f671a94c4f83a77e010851395d50",region:"us-east-1"},"Cluster snapshot"],
      ["redshift-serverless","AWS · Analytics","sales-daily","aws:111122223333:us-east-1",
        {kind:"redshift",serverless:true,snapshot:"airgap-2309f671a94c4f83a77e010851395d50",region:"us-east-1"},"Restoring overwrites"],
      ["azure-sql","Azure · Operations","prod-sql/orders","azure:00000000-0000-0000-0000-000000000013:00000000-0000-0000-0000-000000000012:eastus",
        {kind:"azure-sql",server:"prod-sql",region:"eastus",database:"orders",
          backup_name:"55555555-6666-7777-8888-999999999999;"+((BigInt(Date.parse(captured))+11644473600000n)*10000n)+";Hot"},"Long-term backup"],
      ["cosmos","Azure · Operations","orders-docs/Inventory/Orders","azure:00000000-0000-0000-0000-000000000013:00000000-0000-0000-0000-000000000012:eastus",
        {kind:"cosmos",region:"eastus",instance_id:"00000000-0000-4000-8000-000000000004",restore_time:captured},"Restore time (UTC)"],
      ["spanner","Google Cloud · Shop","ledger-prod/payments","gcp:example-shop:123456789012",
        {kind:"spanner",project:"example-shop",instance:"ledger-prod",backup:"airgap-2409f671a94c4f83a77e010851395d50"},"Spanner instance"]
    ]) {
      const example={key:name,platform:"cloud",name:workload,source_label:source,instance,
        object:"cloud:01db247cd6f5836082bb3b810751846d",time:docs.now-7200,bytes:1452,
        consistency:"provider-snapshot",origin:{format:"Provider snapshot receipt"},
        provider_check:{at:docs.now-60,passed:true,recovery}};
      await evaluate(`ivNativeRecovery([${JSON.stringify(example)}]);document.activeElement.blur()`);
      await paint();
      const rect=await evaluate(`(() => {
        const dialog=$("ir-dialog"),r=dialog.getBoundingClientRect();
        return {visible:dialog.open && $("iv-native-details").innerText.includes(${JSON.stringify(expected)}) &&
          $("iv-native-restore").hidden && dialog.scrollHeight<=dialog.clientHeight+1 && r.bottom<=innerHeight,
          x:Math.floor(r.left+scrollX),y:Math.floor(r.top+scrollY),
          width:Math.ceil(r.width),height:Math.ceil(r.height)};
      })()`);
      const {visible,...clip}=rect;
      assert.ok(visible,"Missing or clipped recovery instructions on "+name);
      await save(name,clip);
      await evaluate('$("ir-dialog").close()');
    }
    await recoveryViews({evaluate,sleep,paint,save,size});
    assert.equal(posted.length,before,"Documentation screenshots submitted an action");
    // Compare this run with the repository, even when output already contains older files.
    const gallery=await readdir(new URL("../../docs/images/",import.meta.url),{recursive:true});
    assert.deepEqual(capturedFiles.sort(),gallery.filter(file=>/\.png$/i.test(file)).sort(),
      "Capture each gallery PNG exactly once. Refresh docs/images and remove retired examples.");
  } finally {
    restoreOverview();
    await evaluate("window.restoreDocsClock?.()");
    await s("Emulation.setEmulatedMedia",{features:[]});
    await s("Emulation.setScrollbarsHidden",{hidden:false});
    await s("Emulation.clearDeviceMetricsOverride");
  }
}
