// A small, mixed inventory models the two B2 listing formats. No remote reads
// are needed for the archive view or the exported worksheet.
export function withArchive(overview) {
  const d=JSON.parse(overview), now=d.now, day=86400;
  const image=d.inventory.b2, local=d.inventory.engine, meta=d.b2meta;
  const store=meta.buckets[1], label="Airgap store";
  const engine=d.engine.points.find(p=>p.in_store && p.vm==="CertManager");
  Object.assign(d.engine.offsite_production,{bucket:store.name,repository:label});
  Object.assign(local,{listed:true,snapshots:[engine.snapshot]});
  Object.assign(image,{listed:true,bucket:meta.buckets[0].name,
    folders:[{name:"Device settings",files:7,bytes:14500,newest:now-day}]});
  image.vms.push({name:"Lab gateway",points:[
    {stamp:"20260908-060000",time:now-69*day,bytes:9050000000,complete:true,files:2},
    {stamp:"20261009-060000",time:now-38*day,bytes:7300000000,complete:false,files:1}
  ]});
  const point=(id,time,attrs={})=>({id,time,bytes:1250,legal_hold:null,retain_until:null,...attrs});
  const group=(kind,name,points,prefix=label)=>({kind,name,prefix,files:points.length,bytes:1250*points.length,points});
  const archive=store.usage.value.archive;
  archive.groups=[
    group("engine","CertManager",[
      point("20260830-010000",now-78*day,{legal_hold:true}),point(engine.run,engine.time,{retain_until:now+14*day,retention_mode:"compliance",legal_hold:false})
    ]),
    group("engine","Netbox",[point("20261107-110000",now-9*day)]),
    group("engine","Old research",[point("20261108-013008",now-8*day)],"Repository 5b392e8b0ce89a23"),
    group("workstation","Design workstation",[point("20261115-013008-6000e755",now-day)],"Workstation"),
    group("media","rbd-data",[point("20261103-180000",now-13*day)]),
    group("archive","Archive sets",[point("Weekly",now-3*day)],"Repository 72ec4651fec7cc32"),
    {...group("packs","Shared packs",[]),files:2012,bytes:187060000000}
  ];
  Object.assign(store.usage.value,{files:2019,versions:2021,current_bytes:187060008750,bytes:187060018750});
  Object.assign(meta.buckets[0].usage.value,{files:12,versions:16,current_bytes:26500000000,bytes:29000000000});
  return JSON.stringify(d);
}

export async function testArchive({check,evaluate,expect,posted,s,sleep}, serve) {
  const js=fn=>evaluate("(" + fn + ")()");
  const before=posted.length;
  await evaluate('go("backblaze"); load()');
  await check("B2 groups by identity and repository and distinguishes a name miss from a duplicate",async()=>{
    const r=await js(()=>{
      const m=ArchiveView.data;
      return {matches:m.rows.filter(r=>r.match).map(r=>[r.name,r.match]).sort(),
        remote:m.counts.remote,other:m.rows.filter(r=>r.kind!=="VM").every(r=>!r.match && r.remote===0),
        first:ArchiveView.rows[0].name,counts:m.counts,missing:m.messages};
    });
    expect(JSON.stringify(r.matches)===JSON.stringify([["CertManager","Name matches"],["Lab gateway","Missing from inventory"],
      ["Netbox","Check identity"],["zabbix","Name matches"]]) && r.remote===2 && r.other && r.first==="Lab gateway",JSON.stringify(r));
  });
  await check("An inaccessible inventory entry with a VMX path does not turn into an apparent deletion",async()=>{
    const flags=await js(()=>{
      const d=structuredClone(D);
      const primary=d.infrastructure.sources.find(src=>src.primary && src.platform==="vcenter");
      const name=encodeURIComponent("/vmfs/volumes/lab/Lab gateway/Lab gateway.vmx");
      primary.objects.push({kind:"vm",state:"inaccessible",name});
      const model=archiveModel(d,d.now);
      const row=model.rows.find(r=>r.name==="Lab gateway");
      return [model.comparable,row.match,row.unmatched,model.counts.unmatched];
    });
    expect(JSON.stringify(flags)===JSON.stringify([true,"Check identity",false,0]),JSON.stringify(flags));
  });
  await check("stale, failed, absent and partial sources never justify a missing-VM claim",async()=>{
    const bad=await js(()=>{
      const cases=[
        d=>d.infrastructure.sources[0].scanned=d.now-3601,
        d=>d.infrastructure.sources[1].available=false,
        d=>d.infrastructure.sources[0].objects=[],
        d=>d.infrastructure.sources[0].primary=false,
        d=>d.inventory.b2.listed=false,
        d=>d.inventory.b2.bucket="prior-bucket",
        d=>delete d.inventory.b2.bucket,
        d=>d.inventory.b2.listed_at=d.now-2500,
        d=>d.b2meta.keys=[],
        d=>d.b2meta.buckets.pop(),
        d=>d.b2meta.keys[0].discovery="Partial",
        d=>d.b2meta.buckets[0].usage.value.archive.truncated=true,
        d=>delete d.b2meta.buckets[1].usage.value.archive,
        d=>d.b2meta.buckets[0].usage.at-=3600,
        d=>d.b2meta.buckets[1].usage.why="Timed out",
        d=>d.valid_until=d.now-1
      ];
      return cases.map((change,i)=>{
        const d=structuredClone(D);
        change(d);
        const m=archiveModel(d,d.now);
        return m.counts.unmatched || m.comparable || !m.messages.length ? i : null;
      }).filter(n=>n!==null);
    });
    expect(!bad.length,"unsafe matches for cases "+bad);
  });
  await check("current store comparisons require a complete local listing and the right production mirror",async()=>{
    const bad=await js(()=>{
      const cases=[
        d=>d.inventory.engine.listed=false,
        d=>d.inventory.errors.push("engine repository refresh: failed"),
        d=>d.engine.offsite_production.scope="test",
        d=>d.engine.offsite_production.bucket="different",
        d=>d.engine.offsite_production.repository="Another repository",
        d=>d.b2meta.buckets[1].usage.value.archive.truncated=true
      ];
      return cases.map((change,i)=>{
        const d=structuredClone(D);
        change(d);
        const m=archiveModel(d,d.now);
        return m.counts.remote || m.rows.some(r=>r.points.some(p=>p.where)) ? i : null;
      }).filter(n=>n!==null);
    });
    expect(!bad.length,"unreliable local evidence for cases "+bad);
  });
  await check("archive details keep exact restore links, object evidence, expansion and focus across refresh",async()=>{
    const r=await js(async()=>{
      const find=()=>[...$("ar-groups").children].find(e=>e.querySelector("strong")?.textContent==="CertManager");
      find().querySelector("summary").click();
      await new Promise(ok=>setTimeout(ok,30));
      const btn=find().querySelector("[data-pt]");
      const link=JSON.parse(btn.dataset.pt);
      btn.focus();
      await load();
      const flags={open:find().open,same:document.activeElement.dataset.pt===JSON.stringify(link),
        text:find().innerText,buttons:find().querySelectorAll("[data-pt]").length};
      find().querySelector("[data-pt]").click();
      const result={...flags,exact:W.view==="restore" && W.kind==="engine" && W.sel.engine===link.snapshot && W.vm==="CertManager"};
      go("backblaze");
      find().open=false;
      return result;
    });
    expect(r.open && r.same && r.buttons===1 && r.exact && ["Absent from current store","Legal hold","Compliance until","Retention unknown","Also in current store","Hold off"].every(x=>r.text.includes(x)),JSON.stringify(r));
  });
  await check("elapsed time withdraws old comparisons even without a successful refresh",async()=>{
    const r=await js(()=>{
      const sent=D.sent;
      try {
        D.sent-=4000*1000;
        staleCheck();
        return [ArchiveView.data.counts.unmatched,ArchiveView.data.counts.remote,$("ar-groups").querySelectorAll("[data-pt]").length,$("ar-count").textContent];
      } finally { D.sent=sent;renderArchive(D); }
    });
    expect(!r[0] && !r[1] && !r[2] && r[3].includes("incomplete"),JSON.stringify(r));
  });
  await check("B2 review filters and exports matching groups without asking the server to change anything",async()=>{
    const r=await js(async()=>{
      const select=v=>{ $("ar-filter").value=v; $("ar-filter").dispatchEvent(new Event("change")); return ArchiveView.rows.map(row=>row.name); };
      const remote=select("remote"),old=select("old"),incomplete=select("incomplete"),missing=select("unmatched");
      const search=q=>{ $("ar-search").value=q; $("ar-search").dispatchEvent(new Event("input")); };
      search("missing-text");
      const none=$("ar-export").disabled;
      search("20260908");
      const save=URL.createObjectURL, click=HTMLAnchorElement.prototype.click;
      let file, filename;
      try {
        URL.createObjectURL=b=>{ file=b; return save.call(URL,b); };
        HTMLAnchorElement.prototype.click=function(){filename=this.download;};
        $("ar-export").click();
      } finally { URL.createObjectURL=save;HTMLAnchorElement.prototype.click=click;search("");select("all"); }
      const data=JSON.parse(await file.text());
      const system=data.systems[0];
      return {old,missing,remote,incomplete,none,filename,scope:data.scope,systems:data.systems.length,name:system.name,
        newest:system.points[0].id,stamp:data.vmware_at,issues:data.issues,older:data.buckets[1].older};
    });
    expect(r.old.join()==="Lab gateway" && r.missing.join()===r.old.join() && r.incomplete.includes("Lab gateway") &&
      r.remote.sort().join()==="CertManager,Netbox" && r.none && r.filename.endsWith(".json") &&
      r.scope.filter==="unmatched" && r.systems===1 && r.name==="Lab gateway" && r.newest==="20261009-060000" &&
      r.stamp && r.older===10000 && before===posted.length,JSON.stringify(r));
  });
  await check("B2 profiles open their own cached sets in Storage without issuing a refresh",async()=>{
    const r=await js(()=>{
      const panel=$("ar-profiles");
      panel.open=true;
      const detail=panel.innerText;
      const rows=ArchiveView.data.rows.length;
      panel.querySelector("[data-ar-profile='b2-archive']").click();
      const focus=document.activeElement.dataset.stSelect;
      const page=W.view;
      go("backblaze");
      panel.open=false;
      return {page,focus,detail,rows};
    });
    expect(r.page==="storage" && r.focus==="b2-archive" && r.detail.includes("Partial list") &&
      !r.detail.includes("Quarterly Azure") && r.rows===9 && posted.length===before,JSON.stringify(r));
  });
  await check("archive handles long names and pagination across refresh at desktop and phone widths",async()=>{
    // Keep the mock endpoint and the UI on the same fixture during automatic polling.
    const restore=serve(d=>{
      for (let i=0;i<18;i++) d.inventory.b2.vms.push({...d.inventory.b2.vms[0],name:"<b>test</b>"+"very-long-".repeat(12)+i});
    });
    try {
      await evaluate("load()");
      for (const w of [1280,768,375,320]) {
        await s("Emulation.setDeviceMetricsOverride",{width:w,height:850,deviceScaleFactor:1,mobile:w<600});
        const r=await js(async()=>{
          const groups=$("ar-groups");
          groups.firstElementChild.open=true;
          $("ar-capacity").open=true;
          await load();
          const result={bad:!!groups.querySelector("b"),expanded:!!groups.firstElementChild.querySelector("li"),count:groups.childElementCount,
            overflow:document.documentElement.scrollWidth-document.documentElement.clientWidth,
            clipped:$("archive").scrollWidth-$("archive").clientWidth,info:$("ar-buckets").innerText};
          $("ar-next").click();
          result.next=ArchiveView.page===1 && $("ar-next").disabled && groups.childElementCount>0;
          $("ar-prev").click();
          $("ar-capacity").open=false;
          groups.firstElementChild.open=false;
          return result;
        });
        expect(!r.bad && r.expanded && r.count===16 && r.overflow<=0 && r.clipped<=1 && r.next &&
          r.info.includes("previous versions") && r.info.includes("Shared packs") && r.info.includes("Device settings"),w+" px "+JSON.stringify(r));
        await sleep(20);
      }
    } finally {
      restore();
      await s("Emulation.clearDeviceMetricsOverride");
      await evaluate('go("home"); load()');
    }
    expect(posted.length===before,"archive review made a write");
  });
}
