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
  const totals=(files=0,bytes=0,evidence={})=>({files,bytes,active_retention:0,unknown_retention:0,
    legal_holds:0,unknown_holds:0,latest_retain_until:null,...evidence});
  const packs=totals(3,44000,{active_retention:1,unknown_retention:2,legal_holds:1,unknown_holds:1,latest_retain_until:now+6*day,
    unlocks:{first:now+day,last:now+6*day,bytes:35000,days:{[now+day+1]:20000,[now+6*day+1]:15000}}});
  const metadata=totals(3,1480,{unknown_retention:2,unknown_holds:1});
  const run={id:"20261115-013008-6000e755",time:now-day,objects:totals(2,1280,{unknown_retention:2,unknown_holds:1}),
    start:true,manifest:false,commit:true};
  archive.scratch={at:now,repositories_seen:2,contents:{packs,metadata:totals(4,1540,{unknown_retention:3,unknown_holds:2})},repositories:[
    {kind:"benchmark",name:"Repository f2dfe2a003ace591",contents:{packs,metadata},
      descriptor:{time:now-day,bytes:200,retention_mode:"none",retain_until:null,legal_hold:false},
      first:now-day,latest:now,runs_seen:1,runs:[run]},
    {kind:"lock-test",name:"Repository 364cee2bd7ae972a",contents:{packs:totals(),metadata:totals(1,60,{unknown_retention:1,unknown_holds:1})},
      descriptor:null,first:now-day,latest:now-day,runs_seen:0,runs:[]}
  ]};
  Object.assign(store.usage.value,{files:2026,versions:2028,current_bytes:187060054290,bytes:187060064290});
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
  await check("B2 scratch disclosures stay outside system and recovery views, with keyboard and mobile access",async()=>{
    const enter=async()=>{
      for (const type of ["keyDown","keyUp"]) {
        await s("Input.dispatchKeyEvent",{type,key:"Enter",code:"Enter",windowsVirtualKeyCode:13,text:type==="keyDown"?"\r":""});
      }
    };
    try {
      await js(()=>$("ar-scratch-title").focus());
      await enter();
      await sleep(40);
      await js(()=>$("ar-scratch-repositories").querySelector("summary").focus());
      await enter();
      await sleep(40);
      await s("Emulation.setDeviceMetricsOverride",{width:320,height:850,deviceScaleFactor:1,mobile:true});
      const r=await js(async()=>{
        const panel=$("ar-scratch"), row=panel.querySelector(".ar-scratch-repository");
        await load();
        const model=ArchiveView.data;
        const flags={open:panel.open && row.open,focused:document.activeElement===row.querySelector("summary"),
          text:panel.innerText,writeControls:panel.querySelectorAll("button,a,[data-pt]").length,
          runList:!!panel.querySelector("ul.ar-scratch-runs[role=list]"),
          overflow:document.documentElement.scrollWidth-document.documentElement.clientWidth,
          mixed:model.rows.some(r=>r.name?.includes("f2dfe2a003ace591")) ||
            model.storage.some(b=>b.shared.some(g=>g.name?.includes("f2dfe2a003ace591")))};
        const archive=D.b2meta.buckets[1].usage.value.archive;
        const scratch=archive.scratch;
        try {
          delete archive.scratch;
          renderArchive(D);
          const search=$("ar-search"), target=search.getBoundingClientRect();
          flags.recoveredFocus=panel.hidden && document.activeElement===search &&
            target.top>=0 && target.bottom<=window.innerHeight;
        } finally {
          archive.scratch=scratch;
          renderArchive(D);
        }
        return flags;
      });
      expect(r.open && r.focused && r.runList && r.recoveredFocus && r.overflow<=0 && !r.mixed && r.writeControls===0 &&
        ["2 repositories","3 packs","Benchmark trial","Lock test","repository.json","35 kB unlocks between 17 Nov 2026 and 22 Nov 2026 (20 kB by 17 Nov 2026, 15 kB by 22 Nov 2026)",
          "B2 gave no lock date for 2","1 on legal hold","legal hold not readable for 1","Partial run metadata","repository-wide","Reclaimable"].every(x=>r.text.includes(x)),
        JSON.stringify(r));
    } finally {
      await s("Emulation.clearDeviceMetricsOverride");
      await js(()=>{$("ar-scratch").open=false;});
    }
  });
  await check("Older cache keeps its system rows and recent but failed listings keep stale scratch evidence",async()=>{
    const r=await js(()=>{
      const old=structuredClone(D), failed=structuredClone(D);
      delete old.b2meta.buckets[1].usage.value.archive.scratch;
      failed.b2meta.buckets[1].usage.why="Timed out";
      const legacy=archiveModel(old,old.now), stale=archiveModel(failed,failed.now);
      return {legacy:legacy.scratch.length===0 && legacy.scratchPending.length===1 &&
          legacy.messages.some(x=>x.includes("predate")) &&
          legacy.rows.length===ArchiveView.data.rows.length &&
          legacy.rows.some(r=>r.points.some(p=>p.where==="Also in current store" || p.restore)),
        stale:stale.scratch.length===1 && !stale.scratch[0].current &&
          stale.scratch[0].at===failed.now && stale.scratch[0].repositories_seen===2};
    });
    expect(r.legacy && r.stale,JSON.stringify(r));
  });
  await check("A VM with missing files or one removed from the list does not turn into an apparent deletion",async()=>{
    const flags=await js(()=>[
      vc=>vc.objects.push({kind:"vm",state:"inaccessible",name:"%2fvmfs%2fvolumes%2flab%2f1",display_name:"Lab gateway"}),
      vc=>vc.removed=[{id:"vm-9",kind:"vm",name:"Lab gateway",original:"Lab gateway",at:1}]
    ].map(change=>{
      const d=structuredClone(D);
      change(d.infrastructure.sources.find(src=>src.primary && src.platform==="vcenter"));
      const model=archiveModel(d,d.now);
      const row=model.rows.find(r=>r.name==="Lab gateway");
      return [model.comparable,row.match,row.unmatched,model.counts.unmatched];
    }));
    const kept=[true,"Check identity",false,0];
    expect(JSON.stringify(flags)===JSON.stringify([kept,kept]),JSON.stringify(flags));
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
  await check("The date cutoff uses Central midnight and skips points with an unknown date",async()=>{
    const r=await js(()=>{
      const row={name:"Midnight",points:[
        {id:"before",time:Date.parse("2026-11-01T04:59:59Z")/1000},
        {id:"at",time:Date.parse("2026-11-01T05:00:00Z")/1000},
        {id:"unknown",time:null}
      ]};
      const scope={...arScope(),before:"2026-11-01"};
      return arRows({rows:[row]},scope)[0].points.map(p=>p.id);
    });
    expect(r.join()==="before",JSON.stringify(r));
  });
  await check("Pending images cannot be mistaken for incomplete or usable backups",async()=>{
    const r=await js(()=>{
      const d=structuredClone(D);
      const name="Lab gateway", stamp="20261116-034300";
      const vm=d.inventory.b2.vms.find(v=>v.name===name);
      const prior=vm.points.find(p=>p.complete);
      const pending={stamp,time:d.now-60,bytes:72500,files:1,complete:false,export_status:"uploading"};
      const link=jobOutcome({member:{name},state:"done",point:{kind:"vm",id:prior.stamp}});
      const absent=jobOutcome({member:{name},state:"done",point:{kind:"vm",id:"other"}});
      const partial=jobOutcome({member:{name},state:"done",point:{kind:"vm",id:vm.points.find(p=>!p.complete).stamp}});
      const failed=jobOutcome({member:{name},state:"failed",point:{kind:"vm",id:prior.stamp}});
      const selected=document.createElement("div");
      selected.innerHTML=link;
      const marker=JSON.parse(selected.querySelector("[data-jb-point]").dataset.jbPoint);
      vm.points.push(pending);
      const model=archiveModel(d,d.now);
      const points=evidence=>arRows(model,{...arScope(),query:name,point_evidence:evidence}).flatMap(row=>row.points);
      const image=points("pending")[0];
      const chosen=pointsOf(d,"vm").find(p=>p.key===name+"|"+stamp);
      const progress=actionsFor(d,"vm",chosen);
      const summary=model.rows.find(row=>row.name===name);
      const row=arDetail(summary,image);
      pending.export_status="awaiting_listing";
      const refresh=pointsOf(d,"vm").find(p=>p.key===name+"|"+stamp);
      const waiting=actionsFor(d,"vm",refresh);
      const older=points("incomplete");
      const asset={name,kind:"VM image",state:"pending",note:"Image export in progress"};
      try {
        renderKpis(D);
        const base=$("k-points").textContent;
        renderKpis(d);
        const same=base===$("k-points").textContent;
        renderPosture({assets:[asset,{name:"A",state:"ok"}]});
        const dot=$("legend").querySelector(".d-pending");
        const ring=$("ring-n").textContent;
        return {same,ring,mark:!!dot && dot.parentElement.textContent.includes("Pending") &&
          $("rpo-list").textContent.includes(asset.note) && $("legend").querySelector(".d-bad").parentElement.querySelector("strong").textContent==="0",
          exact:marker[0]==="vm" && marker[1]===name+"|"+prior.stamp && !(absent+partial+failed).includes("data-jb-point"),
          visible:image.id===stamp && arEvidence(image).includes("Export in progress") && !row.includes("Open in Restore"),
          older:older.length===1 && older[0].id!==stamp && summary.incomplete===1 && summary.pending===1,
          safe:progress.includes("Export in progress") && waiting.includes("Awaiting inventory") &&
               !progress.includes("data-ra") && !waiting.includes("data-ra")};
      } finally {renderPosture(D);renderKpis(D);}
    });
    expect(r.exact && r.same && r.visible && r.older && r.safe && r.mark && r.ring==="1/2",JSON.stringify(r));
  });
  await check("Point evidence filters require a current listing and keep unknown retention visible",async()=>{
    const r=await js(()=>{
      const d=structuredClone(D), fresh=archiveModel(d,d.now);
      const points=(model,point_evidence)=>arRows(model,{...arScope(),point_evidence}).flatMap(row=>row.points);
      const held=points(fresh,"protected");
      const unknown=points(fresh,"unknown");
      d.inventory.b2.listed=false;
      d.b2meta.buckets[1].usage.value.archive.truncated=true;
      const partial=archiveModel(d,d.now);
      const expired=archiveModel(D,D.now+15*DAY);
      return {protected:held.length,hold:held.some(p=>p.legal_hold===true),
        retention:held.some(p=>p.retention_mode==="compliance"),
        unknowns:unknown.every(p=>p.kind!=="VM image" && p.kind!=="vCenter archive"),
        unknownHeld:unknown.some(p=>p.legal_hold===true && p.retain_until==null),
        staleUnknown:points(partial,"unknown").some(p=>!p.current && arEvidence(p).startsWith("Last known")),
        staleClaim:["protected","remote","incomplete"].some(e=>points(partial,e).length || points(expired,e).length)};
    });
    expect(r.protected===2 && r.hold && r.retention && r.unknowns && r.unknownHeld && r.staleUnknown && !r.staleClaim,JSON.stringify(r));
  });
  await check("B2 review exports exactly the matching points with full system context and clears its filters",async()=>{
    const r=await js(async()=>{
      const set=(id,value,event="change")=>{ $(id).value=value; $(id).dispatchEvent(new Event(event)); };
      const names=()=>ArchiveView.rows.map(row=>row.name);
      const points=()=>ArchiveView.rows.flatMap(row=>row.points.map(p=>p.id));
      const panel=$("ar-point-filters").parentElement;
      const collapsed=!panel.open && $("ar-clear").hidden;
      $("ar-point-filters").click();
      set("ar-evidence","remote");
      const remote=names(), remotePoints=points();
      set("ar-evidence","all");
      set("ar-filter","old");
      const old=names();
      set("ar-filter","unmatched");
      const missing=names();
      set("ar-search","missing-text","input");
      const none=!$("ar-export").disabled && ArchiveView.rows.length===0;
      set("ar-search","20260908","input");
      const runSearch=points();
      set("ar-search","Lab gateway","input");
      const lab=ArchiveView.rows[0];
      const before=ArchiveView.day.format(new Date((lab.newest+DAY)*1000));
      const find=()=>$("ar-groups").firstElementChild;
      find().open=true;
      set("ar-before",before,"input");
      set("ar-evidence","incomplete");
      const details=find().querySelector("ol").innerText;
      const summary=find().querySelector("summary").innerText;
      const preview=points();
      const save=URL.createObjectURL, click=HTMLAnchorElement.prototype.click;
      let file, filename;
      try {
        URL.createObjectURL=b=>{ file=b; return save.call(URL,b); };
        HTMLAnchorElement.prototype.click=function(){filename=this.download;};
        $("ar-export").click();
      } finally {
        URL.createObjectURL=save;
        HTMLAnchorElement.prototype.click=click;
        $("ar-clear").click();
        panel.open=false;
      }
      const data=JSON.parse(await file.text());
      const system=data.systems[0];
      const reset=$("ar-clear").hidden && !$("ar-before").value && !$("ar-search").value &&
        $("ar-filter").value==="all" && $("ar-evidence").value==="all" && document.activeElement===$("ar-search");
      const opened=[...$("ar-groups").children].find(row=>row.dataset.system===lab.key);
      const open=opened.open && opened.querySelectorAll("li").length===lab.points.length;
      opened.open=false;
      return {collapsed,reset,open,old,missing,remote,remotePoints,runSearch,none,filename,scope:data.scope,before,details,summary,preview,
        systems:data.systems.length,name:system.name,pointCount:system.point_count,ids:system.points.map(p=>p.id),
        scratch:data.scratch_listing, pending:data.scratch_breakdown_pending, stamp:data.vmware_at,older:data.buckets[1].older,shared:data.buckets.flatMap(b=>b.shared).filter(g=>g.name==="Shared packs").length};
    });
    expect(r.collapsed && r.reset && r.open && r.old.join()==="Lab gateway" && r.missing.join()===r.old.join() &&
      r.runSearch.join()==="20260908-060000" && r.remote.sort().join()==="CertManager,Netbox" &&
      r.remotePoints.sort().join()==="20260830-010000,20261107-110000" && r.none && r.filename.endsWith(".json") &&
      r.scope.filter==="unmatched" && r.scope.before===r.before && r.scope.time_zone==="America/Chicago" &&
      r.scope.point_evidence==="incomplete" && r.systems===1 && r.name==="Lab gateway" && r.pointCount===2 &&
      r.ids.join()===r.preview.join() && r.ids.join()==="20261009-060000" && r.summary.includes("1 of 2 points") &&
      r.details.includes("20261009-060000") && !r.details.includes("20260908-060000") &&
      r.scratch.length===1 && r.scratch[0].repositories_seen===2 && !r.pending.length &&
      r.scratch[0].repositories.every(repo=>!repo.name.includes("/")) && r.stamp && r.older===10000 && r.shared===1 && before===posted.length,JSON.stringify(r));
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
      const points=Array.from({length:24},(_,i)=>({stamp:"run-"+i,time:d.now-86400*(i+1),bytes:1024,complete:true,files:2}));
      for (let i=0;i<18;i++) d.inventory.b2.vms.push({name:"<b>test</b>"+"very-long-".repeat(12)+i,points});
    });
    try {
      await evaluate("load()");
      for (const w of [1280,768,375,320]) {
        await s("Emulation.setDeviceMetricsOverride",{width:w,height:850,deviceScaleFactor:1,mobile:w<600});
        const r=await js(async()=>{
          const groups=$("ar-groups");
          $("ar-sort").dispatchEvent(new Event("change"));
          const long=()=>[...groups.children].find(e=>e.querySelector("strong").textContent.startsWith("<b>test</b>"));
          const list=()=>long().querySelector("ol");
          long().open=true;
          $("ar-capacity").open=true;
          $("ar-point-filters").parentElement.open=true;
          await load();
          list().focus({preventScroll:true});
          list().scrollTop=520;
          const top=list().scrollTop;
          await load();
          const result={bad:!!groups.querySelector("b"),expanded:!!list().querySelector("li"),count:groups.childElementCount,
            overflow:document.documentElement.scrollWidth-document.documentElement.clientWidth,
            clipped:$("archive").scrollWidth-$("archive").clientWidth,info:$("ar-buckets").innerText,
            scroll:top>0 && Math.abs(list().scrollTop-top)<=1 && document.activeElement===list()};
          $("ar-next").click();
          await load();
          result.next=ArchiveView.page===1 && $("ar-next").disabled && groups.childElementCount>0;
          $("ar-prev").click();
          result.returned=long().open && Math.abs(list().scrollTop-top)<=1;
          $("ar-capacity").open=false;
          $("ar-point-filters").parentElement.open=false;
          long().open=false;
          return result;
        });
        expect(!r.bad && r.expanded && r.count===16 && r.overflow<=0 && r.clipped<=1 && r.scroll && r.next && r.returned &&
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
