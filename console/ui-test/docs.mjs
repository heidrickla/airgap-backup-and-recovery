// Render documentation from the generated UI fixture against the console's normal routes.
import assert from "node:assert/strict";
import { mkdir, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { withArchive } from "./archive.mjs";
import { withDestinations } from "./destinations.mjs";
import { withInfrastructure } from "./infrastructure.mjs";
import { withJobs } from "./jobs.mjs";

const DAY=86400;
const GB=1000**3;
const VM="CertManager";

function docsOverview(fixture) {
  const d=JSON.parse(withArchive(withDestinations(withJobs(withInfrastructure(fixture)))));
  const now=d.now;
  d.user="Demo operator";
  d.alerts=[];
  d.actions=[];
  d.archive_actions=[];
  d.inventory.disk.stages=[];
  Object.assign(d.inventory.mirrors,{raw_bytes:2.4*GB,pack_bytes:1.6*GB,ratio:1.5});
  d.inventory.disk.filesystems=[{mount:"/srv/airgap-store",total:2000*GB,avail:1280*GB,mounted:true}];
  d.backup_progress.jobs=d.backup_progress.jobs.filter(j=>j.name==="Project files");
  assert.equal(d.backup_progress.jobs.length,1,"The synthetic Project files progress fixture is missing");
  const [active]=d.backup_progress.jobs;
  active.host="File server";
  active.work.entries=null;
  active.work.completion_eta_seconds=null;
  d.backup_progress.unavailable=[];

  const daily=[60,82,71,93,55,38,46,80,91,69,85,60,42,76];
  d.engine.activity=daily.map((size,i)=>({
    started:now-(daily.length-1-i)*DAY-3600,runs:i%3+3,failed:0,unknown:0,stored_bytes:size*GB
  }));
  const enginePoint=d.engine.points.find(p=>p.vm===VM && p.in_store);
  const monitoring={...enginePoint,vm:"zabbix",snapshot:enginePoint.run+"_zabbix",time:now-3300};
  d.engine.points.push(monitoring);
  for (const p of d.engine.points.filter(p=>!p.media)) {
    const size=p.vm===VM?6.7*GB:8.4*GB;
    Object.assign(p,{stored_bytes:size,read_bytes:2*size,compression_ratio:2,dedup_ratio:p.logical_bytes/size});
  }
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
  const source=d.infrastructure.sources.find(s=>s.primary);
  for (const object of source.objects.filter(o=>o.access)) {
    Object.assign(object.access,{status:"ready",message:"Backup access verified.",
      checks:[{name:"Read disk",ok:true,message:"The service can read the disk."}]});
  }
  const {jobs}=d.protection;
  const nightly=jobs.find(j=>j.id==="nightly");
  Object.assign(nightly.timer,{next:now+23*3600,last:now-3600,
    schedule:{days:[1,2,3,4,5,6,7],time:"01:00",zone:"UTC",every_hours:0}});
  const completed=nightly.members.map(member=>[member,d.engine.points.find(p=>p.vm===member.name)]);
  nightly.last.time=Math.max(...completed.map(([,point])=>point.time));
  nightly.last.results=completed.map(([member,point])=>({member,state:"done",point:{kind:"engine",id:point.snapshot}}));
  for (const job of jobs.filter(j=>j.id!==nightly.id && j.timer.enabled)) {
    const imageJob=job.id==="image";
    Object.assign(job.timer,{next:now+DAY+(imageJob?30:120)*60,last:now-6*DAY+(imageJob?30:120)*60,
      schedule:{days:[3],time:imageJob?"02:30":"04:00",zone:"UTC",every_hours:0}});
  }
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

export async function captureDocs({evaluate,s,posted},{fixture,serve,output}) {
  const docs=docsOverview(fixture);
  const restoreOverview=serve(JSON.stringify(docs));
  const before=posted.length;
  const size=(width,height,mobile=false)=>s("Emulation.setDeviceMetricsOverride",{width,height,deviceScaleFactor:1,mobile});
  async function save(name,clip) {
    const shot=await s("Page.captureScreenshot",{format:"png",captureBeyondViewport:true,clip:{...clip,scale:1}});
    const file=join(output,name+".png");
    await writeFile(file,Buffer.from(shot.data,"base64"));
    console.log("screenshot "+file);
  }
  const full=(name,height)=>save(name,{x:0,y:0,width:1536,height});
  async function progress(name) {
    const clip=await evaluate(`(() => {
      const r=document.querySelector('[data-card="backup-progress"]').getBoundingClientRect();
      return {x:Math.floor(r.left+scrollX),y:Math.floor(r.top+scrollY),width:Math.ceil(r.width),height:Math.ceil(r.height)};
    })()`);
    await save(name,clip);
  }
  const paint=()=>evaluate("new Promise(resolve=>requestAnimationFrame(()=>requestAnimationFrame(()=>resolve(true))))");
  async function view(name,expression,ready,lastElement) {
    await evaluate(expression);
    await paint();
    assert.ok(await evaluate(ready),`The ${name} screenshot did not reach its expected console view`);
    const height=await evaluate(`Math.ceil((${lastElement || '$("foot")'}).getBoundingClientRect().bottom+scrollY+8)`);
    await full(name,height);
  }
  try {
    await mkdir(output,{recursive:true});
    await size(1536,1120);
    await s("Emulation.setEmulatedMedia",{features:[{name:"prefers-reduced-motion",value:"reduce"}]});
    await s("Input.dispatchMouseEvent",{type:"mouseMoved",x:0,y:0});
    await evaluate(`(() => {
      document.querySelectorAll("dialog[open]").forEach(d=>d.close());
      const nativeDate=Date, at=${docs.now*1000};
      window.restoreDocsClock=()=>{window.Date=nativeDate;delete window.restoreDocsClock;tick();};
      window.Date=class extends nativeDate {
        constructor(...args) { super(...(args.length?args:[at])); }
        static now() { return at; }
      };
      tick();
      $("toast").style.display="none";
    })()`);
    await evaluate("load()");
    await view("console-overview",'go("home","summary");document.activeElement.blur()',
      '$("backup-progress-data").textContent.includes("Project files") && $("activity-days").children.length===14 && $("k-next-l").textContent.includes("Nightly workloads")');
    await progress("backup-progress");
    await size(390,844,true);
    await paint();
    await progress("backup-progress-mobile");
    await size(1536,1120);
    const primary=docs.infrastructure.sources.find(s=>s.primary);
    await view("inventory",`go("inventory");ivNavigate("");ivNotice("");
      [...$("iv-list").querySelectorAll("[data-row]")].find(button=>button.dataset.row===${JSON.stringify(primary.id+"|vm-1")}).click();`,
      '$("iv-detail").querySelector("h2")?.textContent==="CertManager" && $("iv-point").options.length>0');
    await view("jobs",'JOBS_UI.selected="nightly";go("jobs")',
      '$("jb-detail").textContent.includes("Nightly workloads") && $("jb-detail").textContent.includes("Backed up")');
    await view("storage",'STORAGE_UI.selected.clear();go("storage")',
      '$("storage-root").textContent.includes("Backup NAS") && $("storage-root").textContent.includes("Azure Archive")');
    await view("b2-archive",`go("backblaze");$("ar-search").value="";$("ar-filter").value="unmatched";$("ar-sort").value="review";ArchiveView.page=0;arList();
      const summary=$("ar-groups").querySelector("summary");if(summary && !summary.parentElement.open) summary.click();`,
      '$("ar-groups").innerText.includes("Lab gateway") && $("ar-count").textContent.includes("1 missing from inventory")',
      '$("archive")');
    const point=docs.engine.points.find(p=>p.vm===VM && p.in_store);
    await view("restore",`pick("engine",${JSON.stringify(point.snapshot)});go("restore")`,
      '$("rs-act").textContent.includes("Export to KVM") && $("rs-points").querySelector("button.on")!=null',
      '[...$("rs-act").querySelectorAll(".actx")].find(card=>card.firstElementChild.textContent==="Export to KVM")');
    assert.equal(posted.length,before,"Documentation screenshots submitted an action");
  } finally {
    restoreOverview();
    await evaluate("window.restoreDocsClock?.()");
    await s("Emulation.setEmulatedMedia",{features:[]});
    await s("Emulation.clearDeviceMetricsOverride");
  }
}
