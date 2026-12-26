// Synthetic sites only. The fixture includes overlapping object names, a
// collecting host with no jobs, an unprotected VM, and a workstation report.
export function withInfrastructure(overview) {
  const d=JSON.parse(overview);
  const server=(n,platform,label,objects,extra={})=>({
    id:"20261117T011000-00000"+n,connection:platform+"-sample",platform,address:platform+".example.test",label,objects,
    current:true,available:true,error:null,attempted:d.now-60,scanned:d.now-60,...extra
  });
  const host=(id,name,parent=null,kind="host")=>({id,parent,kind,name,state:"connected"});
  const vm=(n,name,parent,extra={})=>({id:"vm-"+n,kind:"vm",name,parent,state:"poweredOn",cpu:n%2?4:2,
    memory_bytes:(n%2?16:8)*1024**3,disk_bytes:n*24*1e9,address:"192.0.2."+(n+40),os:"Ubuntu Linux (64-bit)",identity:"sample-"+n,...extra});
  const primary=(n,name,parent)=>vm(n,name,parent,{engine_vm:name,backup_type:"engine",backup_token:"fixture-"+n});
  const points=[{run:"20261117-013008-6000e755",time:d.now-1900}];
  const sources=[
    server(1,"vcenter","Main site",[
      host("dc","Datacenter",null,"datacenter"),host("cluster","Compute","dc","cluster"),
      host("host-10","192.0.2.11","cluster"),host("host-20","192.0.2.12","cluster"),
      primary(1,"CertManager","host-10"),primary(2,"Netbox","host-10"),primary(3,"zabbix","host-20"),
      primary(4,"Studio","host-20"),{...primary(5,"Runner","host-20"),state:"poweredOff"}
    ],{primary:true,connection:"primary",instance:"01234567-89ab-cdef-8123-0123456789ab"}),
    server(2,"esxi","Edge server",[host("host-1","192.0.2.21"),vm(1,"Netbox","host-1")]),
    server(3,"server","Design workstation",[{id:"server",name:"Design workstation",kind:"server",address:"design.example.test"}],
      {report:"Design workstation",control:true,status:{fresh:true,busy:false,observed_at:d.now-30,points}}),
    server(4,"docker","Applications",[{id:"c1",name:"web",kind:"container",state:"running",backup_type:"job",backup_token:"fixture-container"}]),
    server(5,"proxmox","Compute lab",[host("lab1","pve-01",null,"node"),vm(8,"Build agent","lab1",{state:"running"})]),
    server(6,"hyperv","Windows lab",[vm(9,"Windows lab",null,{os:"Windows Server",state:"Running"})]),
  ];
  const choices=sources.map((s,n)=>({id:"extra"+n,label:"Extra "+s.label,address:"extra"+n+".example.test",platform:s.platform}));
  for (const point of d.engine.points) {
    const object = sources[0].objects.find(o => o.engine_vm === point.vm);
    if (object && point.in_store) {
      point.vmware_identity = {instance:sources[0].instance,object:object.id,identity:object.identity};
    }
  }
  choices[0].protection_hint = "Supported virtual machines can use the primary vCenter backup engine.";
  d.infrastructure={sources,choices};
  const raw="20261117-013008_rbd-data";
  d.engine.points.push({vm:"rbd-data",snapshot:raw,run:"20261117-013008",time:d.now-4900,in_store:true,media:true});
  const snapshots=d.engine.points.filter(p=>p.in_store).map(p=>p.snapshot);
  d.media={sources:[{id:"logs",label:"Archive",kind:"cephfs",ops:["cephfs-backup"],previous:[]},
    {id:"data",label:"Shared data",kind:"rbd",ops:["image-backup"],previous:[raw]},
    {id:"online",label:"Thin volume",kind:"lvm-online",ops:["image-online"],previous:[]},
    {id:"offline",label:"Staged disk",kind:"offline-image",ops:["ls-image","cp-image"],previous:[]}],
    restore:snapshots,restore_kvm:snapshots.filter(s=>s!==raw),error:null,
    openstack:[
      {id:"rhoso",label:"RHOSO volume",provider:"Red Hat OpenStack",managed:false,
        points:["20261117-013008_openstack-0123456789abcdef0123456789abcdef01234567"]},
      {id:"vhi",label:"Virtuozzo volume",provider:"Virtuozzo Infrastructure",managed:true,points:[]},
      {id:"vhi-native",label:"Virtuozzo CBT volume",provider:"Virtuozzo Infrastructure CBT",managed:false,
        points:["20261117-013008_openstack-fedcba9876543210fedcba9876543210fedcba98"]}
    ]};
  d.maintenance=[
    {task:{op:"run-job",job:"airgap-engine-backup"},group:"Jobs",label:"Back up configured VMs",detail:"Start the backup service. Follow completion in its job history."},
    {task:{op:"run-job",job:"airgap-engine-offsite"},group:"Jobs",label:"Copy the VM store offsite",detail:"Start the offsite service. Follow completion in its job history."},
    {task:{op:"run-job",job:"airgap-engine-bootcheck"},group:"Jobs",label:"Boot-check configured VMs",detail:"Start the isolated recovery check for the configured machines."},
    {task:{op:"store-verify"},group:"Store",label:"Verify whole store",detail:"Re-read every stored chunk."},
    {task:{op:"store-gc"},group:"Store",label:"Apply retention and collect garbage",confirm:"COLLECT GARBAGE",detail:"Expire snapshots under the retention policy."},
    {task:{op:"proxy-ensure",host:"192.0.2.11"},group:"Proxies",label:"Update proxy",detail:"Check one proxy."},
    {task:{op:"restore-guard-check",vm:"Netbox"},group:"Diagnostics",label:"Check restore write guard",detail:"Check the write guard."},
    {task:{op:"gpu-adapters"},group:"Diagnostics",label:"List GPU adapters",detail:"List adapters.",disabled:"No GPU present."}
  ];
  return JSON.stringify(d);
}

export async function testInfrastructure({evaluate,check,expect,s,sleep,posted,pageErrors}) {
  const errors=pageErrors().length;
  const js=(fn)=>evaluate("("+fn.toString()+")()");
  await evaluate('load().then(()=>go("inventory"))');
  await check("six separate inventory types include unprotected objects and scope overlapping VM names",async()=>{
    const result=await js(()=>{
      const all=IV.rows.filter(r=>r.workload);
      const overlap=all.filter(r=>r.name==="Netbox");
      const main=all.find(r=>r.name==="Studio");
      const pickHost=document.querySelector('[data-scope$="|host-10"]');
      pickHost.click();
      const count=document.querySelectorAll("#iv-list button[data-row]").length;
      const active=IV.scope;
      $("iv-search").value="cert";
      $("iv-search").dispatchEvent(new Event("input"));
      const filtered=ivSearchRows().length;
      $("iv-point").value="20261116-005413_CertManager";
      $("iv-point").dispatchEvent(new Event("change",{bubbles:true}));
      renderInventory(D);
      const retained=$("iv-point").value;
      document.querySelector('[data-iv="recover"]').click();
      return {groups:new Set(all.map(r=>r.src.platform)).size,count,active,filtered,
        duplicate:overlap.map(r=>[r.history.length,!!r.obj.backup_token]).sort(),
        unprotected:main.history.length===0 && !!main.obj.backup_token,retained,selected:W.sel.engine,
        correct:W.view==="restore" && $("rs-act").textContent.includes("Export to KVM")};
    });
    expect(result.groups===6 && result.count===2 && result.filtered===1 && result.duplicate[0][0]===0 &&
      !result.duplicate[0][1] && result.duplicate[1][0]===1 && result.unprotected &&
      result.correct && result.retained==="20261116-005413_CertManager" && result.selected===result.retained,JSON.stringify(result));
  });

  await check("keyboard selection of an older snapshot survives a fresh overview",async()=>{
    await js(()=>{go("inventory");ivNavigate(D.infrastructure.sources[0].id);$("iv-point").focus();});
    for(const type of ["keyDown","keyUp"]) await s("Input.dispatchKeyEvent",{type,key:"ArrowDown",code:"ArrowDown",windowsVirtualKeyCode:40,nativeVirtualKeyCode:40});
    await sleep(75);
    const selected=await js(async()=>{
      const before=$("iv-point").value;
      await load();
      document.querySelector('[data-iv="recover"]').click();
      return [before,W.sel.engine];
    });
    expect(selected.every(v=>v==="20261116-005413_CertManager"),JSON.stringify(selected));
  });

  await check("inventory backup retains the source, object, selection and manual transport",async()=>{
    const n=posted.length;
    await js(()=>{
      go("inventory"); ivNavigate(D.infrastructure.sources[0].id);
      document.querySelector('[data-row$="|vm-4"]').click();
      document.querySelector('[data-iv="backup"]').click();
      $("ir-transport").value="vadp"; $("ir-via").value="nbdssl"; $("ir-full").checked=true;
      renderInventory(D);
      $("ir-ok").click(); $("dlg-ok").click();
    });
    await sleep(150);
    const a=posted[n];
    expect(a?.kind==="inventory-backup" && a.object==="vm-4" && a.source.endsWith("000001") && a.selection==="fixture-4" &&
      a.options.read==="nbdssl" && a.options.verify_full && a.options.transport==="vadp",JSON.stringify(a));
  });

  await check("Add server selects all platforms and separates registration from discovery",async()=>{
    const n=posted.length;
    const ready=await js(()=>{
      $("iv-add").click();
      const platforms=[...$("iv-platform").options].map(o=>o.value);
      $("iv-platform").value="proxmox";
      $("iv-platform").dispatchEvent(new Event("change"));
      const choice=$("iv-connection").value;
      $("iv-connection").value="@new";
      $("iv-connection").dispatchEvent(new Event("change"));
      $("iv-address").value="labs.example";
      $("iv-id").value="labs";
      $("iv-label").value="Lab server";
      $("ir-ok").click();
      return {platforms,choice};
    });
    await sleep(1050);
    const expected=["vcenter","esxi","server","docker","proxmox","hyperv","cloud","tenant","export"];
    expect(ready.platforms.length===expected.length && expected.every(v=>ready.platforms.includes(v)) && ready.choice==="extra4" && posted[n]?.kind==="inventory-register" && posted[n].address==="labs.example" &&
      posted[n].platform==="proxmox",JSON.stringify([ready,posted[n]]));
    await js(()=>{
      $("iv-add").click();
      $("ir-ok").click();
    });
    await sleep(1050);
    expect(posted[n+1]?.kind==="inventory-add" && posted[n+1]?.connection==="extra0",JSON.stringify(posted[n+1]));
  });

  await check("removing an entry requires its exact label and cancelling never submits",async()=>{
    const n=posted.length;
    const ok=await js(()=>{
      ivNavigate(D.infrastructure.sources[0].id);
      document.querySelector('[data-iv="remove"]').click();
      const locked=$("dlg-ok").disabled;
      $("dlg-in").value="Main site";$("dlg-in").dispatchEvent(new Event("input"));
      const enabled=!$("dlg-ok").disabled;
      $("dlg-no").click();
      return locked && enabled;
    });
    expect(ok && posted.length===n,"confirmation guard");
  });

  await check("stale imports and reporting-only workstations cannot dispatch jobs",async()=>{
    const r=await js(()=>{
      const d=structuredClone(D);
      const src=d.infrastructure.sources[0]; src.current=false; src.error="example failure";
      for(const obj of src.objects) delete obj.backup_token;
      IV.scope=src.id;
      renderInventory(d);
      const stale=$("iv-source").textContent.includes("example failure") && !document.querySelector('[data-iv="backup"]');
      const report=d.infrastructure.sources[2]; report.control=false; IV.scope=report.id;
      renderInventory(d);
      const reportOnly=document.querySelector('[data-iv="tree-restore"]').disabled && document.querySelector('[data-iv="tree-backup"]').disabled;
      ivNavigate("");return {stale,reportOnly};
    });
    expect(r.stale && r.reportOnly,JSON.stringify(r));
  });

  await check("a source shows what has to be done before a day, as text",async()=>{
    const r=await js(()=>{
      const d=structuredClone(D);
      const src=d.infrastructure.sources[0]; IV.scope=src.id;
      renderInventory(d);
      const quiet=!$("iv-source").textContent.includes("2027-03-25");
      src.warning={date:"2027-03-25",text:"The password ends on 2027-03-25 <b>soon</b>."};
      renderInventory(d);
      const line=[...$("iv-source").querySelectorAll(".ir-warn")].some(e=>e.textContent===src.warning.text);
      ivNavigate("");return {quiet,line};
    });
    expect(r.quiet && r.line,JSON.stringify(r));
  });

  await check("independent backup confirms the exact idle workstation and latest committed point",async()=>{
    const before=posted.length;
    const open=await js(()=>{
      const source=D.infrastructure.sources[2];
      const prior=source.status.points[0].run;
      ivNavigate(source.id);
      const full=()=>document.querySelector('[data-iv="tree-full"]');
      const disabled=full().disabled && !document.querySelector('[data-iv="tree-backup"]').disabled;
      source.status.full_requests=true;
      source.status.full_after=prior;
      renderInventory(D);
      full().click();
      const review=$("dlg").open && $("dlg-t").textContent.includes(source.label) && $("dlg-w").textContent===prior &&
        $("dlg-b").textContent.includes("fresh set of packs") && $("dlg-ok").disabled && document.activeElement===$("dlg-in");
      $("dlg-in").value="wrong point";$("dlg-in").dispatchEvent(new Event("input"));
      const wrong=$("dlg-ok").disabled;
      $("dlg-in").value=prior;$("dlg-in").dispatchEvent(new Event("input"));
      source.status.full_after="20261117-023000-6000e756";
      $("dlg-ok").click();
      return {disabled,review,wrong,id:source.id,after:source.status.full_after};
    });
    await sleep(80);
    expect(open.disabled && open.review && open.wrong && posted.length===before,JSON.stringify(open));
    const pending=await js(()=>{
      const source=D.infrastructure.sources[2];
      source.status.busy=true;renderInventory(D);
      const disabled=document.querySelector('[data-iv="tree-full"]').disabled;
      source.status.busy=false;renderInventory(D);
      document.querySelector('[data-iv="tree-full"]').click();
      $("dlg-in").value=source.status.full_after;$("dlg-in").dispatchEvent(new Event("input"));
      $("dlg-ok").click();
      return disabled;
    });
    await sleep(140);
    const action=posted[before];
    expect(pending && posted.length===before+1 && action?.kind==="workstation" && action.source===open.id &&
      action.task.op==="full" && action.task.after===open.after && action.task.confirmation===open.after,
      JSON.stringify([pending,action]));
  });

  await check("workstation restore keeps its reported run and separate paths",async()=>{
    const n=posted.length;
    await js(()=>{
      ivNavigate(D.infrastructure.sources[2].id);
      document.querySelector('[data-iv="tree-restore"]').click();
      $("ir-paths").value="home/owner/One file\nprojects/second";
      $("ir-ok").click();$("dlg-ok").click();
    });
    await sleep(180);
    const a=posted[n];
    expect(a?.kind==="workstation" && a.source.endsWith("000003") && a.task.run==="20261117-013008-6000e755" &&
      a.task.paths.length===2 && a.task.paths[0]==="home/owner/One file",JSON.stringify(a));
  });

  await check("workstation views agree on capture across midnight and the Central daylight change",async()=>{
    try {
      // The browser clock, capture time and publication time must remain distinct.
      await s("Emulation.setTimezoneOverride",{timezoneId:"Asia/Tokyo"});
      const result=await js(()=>{
        const source=D.infrastructure.sources[2];
        const committed=Date.parse("2026-11-17T07:15:00Z")/1000;
        source.status.points=[
          {run:"20260308-075900-6000e756",time:committed+60},
          {run:"20261117-013008-6000e755",time:committed},
          {run:"20260230-013000-6000e757",time:committed-60},
          {run:"20260308-080100-6000e758",time:committed-120}
        ];
        go("inventory");
        ivNavigate(source.id);
        const row=IV.rows.find(r=>r.src===source && r.workload);
        const picker=$("iv-point");
        const recovery=workstationRecoveryPoints(D).filter(p=>p.host===source.report);
        const restore=pointsOf(D,"tree").filter(p=>p.raw.source===source).sort(newestPointFirst);
        const times=points=>points.map(p=>p.time);
        return {label:document.querySelector('#iv-list button[data-row]').textContent,
          views:[times(row.history),times(recovery),times(restore)],
          options:[...picker.options].map(o=>o.textContent),restore:restore[0].sub,
          selected:picker.value,original:source.status.points[1].time};
      });
      const times=["2026-11-17T01:30:08Z","2026-03-08T08:01:00Z","2026-03-08T07:59:00Z"].map(t=>Date.parse(t)/1000);
      expect(result.views.every(view=>view.length===4 && view[3]===null && times.every((t,i)=>view[i]===t)) &&
        result.label.includes("16 Nov, 19:30") && result.selected==="20261117-013008-6000e755" &&
        result.original===Date.parse("2026-11-17T07:15:00Z")/1000 && result.restore.includes("Nov 17, 2026, 01:30 UTC") &&
        result.options.join("/")==="16 Nov, 19:30 · Workstation/08 Mar, 03:01 · Workstation/08 Mar, 01:59 · Workstation/Capture time unknown · Workstation",
        JSON.stringify(result));
    } finally {
      await s("Emulation.setTimezoneOverride",{timezoneId:""});
      await evaluate('load().then(()=>go("inventory"))');
    }
  });

  await check("Inventory exports the latest workstation capture and keeps an unknown capture null",async()=>{
    try {
      const result=await js(async()=>{
        const source=D.infrastructure.sources[2];
        const publish=Date.parse("2026-11-17T07:15:00Z")/1000;
        const invalid={run:"20260230-013000-6000e757",time:publish+60};
        const download=async points=>{
          source.status.points=points;
          ivNavigate(source.id);
          const create=URL.createObjectURL,click=HTMLAnchorElement.prototype.click;
          let file,filename;
          try {
            URL.createObjectURL=blob=>{ file=blob; return create.call(URL,blob); };
            HTMLAnchorElement.prototype.click=function(){filename=this.download;};
            $("iv-export").click();
          } finally {
            URL.createObjectURL=create;
            HTMLAnchorElement.prototype.click=click;
          }
          const {objects}=JSON.parse(await file.text());
          const [row]=objects;
          return {filename,rows:objects.length,source:row.source,count:row.recovery_points,capture:row.latest_point};
        };
        const mixed=await download([invalid,{run:"20261116-220000-6000e756",time:publish+120},
          {run:"20261117-013008-6000e755",time:publish}]);
        return [mixed,await download([invalid])];
      });
      const [mixed,unknown]=result;
      expect(result.every(r=>r.filename==="airgap-inventory.json" && r.rows===1 && r.source==="Design workstation") &&
        mixed.count===3 && mixed.capture===Date.parse("2026-11-17T01:30:08Z")/1000 &&
        unknown.count===1 && unknown.capture===null,JSON.stringify(result));
    } finally {
      await evaluate('load().then(()=>go("inventory"))');
    }
  });

  const rollupPoint="20261001-013500-6000e756";
  const openRollupFixture=()=>evaluate(`(()=>{
    const source=D.infrastructure.sources[2];
    const seconds=iso=>Date.parse(iso)/1000;
    const [latest]=source.status.points;
    source.status.points=[
      latest,
      {run:${JSON.stringify(rollupPoint)},time:D.now-5000,rollup:{
        packs:12,bytes:3_500_000,inherited:4,inherited_bytes:1_000_000,
        until:seconds("2026-12-30T01:35:00Z"),pack_until:seconds("2027-01-29T01:35:00Z")
      }},
      {run:"20260927-034551-6000e757",time:D.now-6000,rollup:{
        packs:9,bytes:2_500_000,until:seconds("2026-12-26T03:45:51Z"),pack_until:seconds("2026-12-26T03:45:51Z")
      }},
      {run:"20241117-000000-6000e758",time:D.now-6900}
    ];
    source.status.rollup_requests=true;
    go("inventory");
    ivNavigate(source.id);
    if ($("iv-open-detail").getClientRects().length) $("iv-open-detail").click();
    return source.id;
  })()`);
  const selectPoint=run=>evaluate(`(()=>{
    const picker=$("iv-point");
    picker.value=${JSON.stringify(run)};
    picker.dispatchEvent(new Event("change",{bubbles:true}));
  })()`);

  await check("workstation roll-up evidence belongs to the selected point and labels older reports",async()=>{
    try {
      await openRollupFixture();
      const unknown=await evaluate('$("iv-point-info").innerText');
      expect(unknown.includes("No verified roll-up reported"),unknown);
      await selectPoint(rollupPoint);
      const verified=await evaluate('$("iv-point-info").innerText');
      expect(verified.includes(rollupPoint) && verified.includes("Verified") && verified.includes("4 packs") &&
        verified.includes("1.0 MB") && verified.includes("90 days from capture") &&
        verified.includes("Jan 29, 2027") && verified.includes("UTC"),verified);
      await selectPoint("20260927-034551-6000e757");
      const legacy=await evaluate('$("iv-point-info").innerText');
      expect(legacy.includes("Verified") && legacy.includes("Unreported") &&
        !legacy.includes("4 packs"),legacy);
      await selectPoint("20241117-000000-6000e758");
      const elapsed=await js(()=>({
        disabled:document.querySelector('[data-iv="tree-rollup"]').disabled,
        reason:$("iv-rollup-unavailable").textContent
      }));
      expect(elapsed.disabled && elapsed.reason.includes("elapsed"),JSON.stringify(elapsed));
      await selectPoint(rollupPoint);
      const states=await js(()=>{
        const source=D.infrastructure.sources[2];
        const unavailable=()=>document.querySelector('[data-iv="tree-rollup"]').disabled;
        source.status.rollup_requests=false;
        renderInventory(D);
        const legacy=unavailable() && $("iv-rollup-unavailable").textContent.includes("Upgrade");
        source.status.rollup_requests=true;
        source.status.busy=true;
        renderInventory(D);
        const busy=unavailable() && $("iv-rollup-unavailable").textContent.includes("idle");
        source.status.busy=false;
        source.status.fresh=false;
        renderInventory(D);
        const stale=unavailable();
        source.status.fresh=true;
        source.control=false;
        renderInventory(D);
        const passive=unavailable() && $("iv-rollup-unavailable").textContent.includes("Enroll");
        return {legacy,busy,stale,passive};
      });
      expect(Object.values(states).every(Boolean),JSON.stringify(states));
    } finally {
      await evaluate('load().then(()=>go("inventory"))');
    }
  });

  for (const width of [1400,390]) {
    await check(`workstation roll-up sends an exact, unexpired retention request at ${width}px`,async()=>{
      const before=posted.length;
      await s("Emulation.setDeviceMetricsOverride",{width,height:844,deviceScaleFactor:1,mobile:width===390});
      await s("Emulation.setTouchEmulationEnabled",{enabled:width===390});
      try {
        const source=await openRollupFixture();
        await selectPoint(rollupPoint);
        const review=async()=>js(()=>{
          const button=document.querySelector('[data-iv="tree-rollup"]');
          button.focus();
          const height=button.getBoundingClientRect().height;
          button.click();
          const days=$("iv-rollup-days");
          const dialog=$("ir-dialog");
          const result={days:[...days.options].map(o=>o.value),label:days.labels[0].textContent.trim(),
            retention:days.options[0].textContent,focus:document.activeElement.id,touch:height,fit:dialog.scrollWidth<=dialog.clientWidth};
          $("ir-ok").click();
          return {...result,typed:$("dlg-w").textContent,body:$("dlg-b").textContent,
            title:$("dlg-t").textContent,confirmFocus:document.activeElement.id,locked:$("dlg-ok").disabled};
        });
        const first=await review();
        expect(first.fit && (width!==390 || first.touch>=44) && first.focus==="iv-rollup-days" &&
          first.confirmFocus==="dlg-in" && first.label.startsWith("Retention from original capture") &&
          JSON.stringify(first.days)===JSON.stringify(["90","365"]) && first.retention.includes("Dec 30, 2026") &&
          first.typed===rollupPoint && first.title.includes("Design workstation") && first.locked &&
          first.body.includes("storage costs") && first.body.includes("cannot be undone") &&
          first.body.includes("Longer existing locks are kept"),JSON.stringify(first));
        const typed=run=>evaluate(`(()=>{
          $("dlg-in").value=${JSON.stringify(run)};
          $("dlg-in").dispatchEvent(new Event("input"));
          return !$("dlg-ok").disabled;
        })()`);
        expect(!(await typed("20261117-013008-6000e755")),"another reported point enabled confirmation");
        expect(await typed(rollupPoint),"the exact run did not enable confirmation");
        await js(()=>{
          D.infrastructure.sources[2].status.busy=true;
          $("dlg-ok").click();
        });
        await sleep(100);
        expect(posted.length===before && await evaluate('$("toast").textContent.includes("report changed")'),
          "a workstation that became busy before confirmation received a request");
        await js(()=>{D.infrastructure.sources[2].status.busy=false;});
        await review();
        expect(await typed(rollupPoint),"retry did not accept the exact run");
        await evaluate('$("dlg-ok").click()');
        await sleep(180);
        const action=posted[before];
        expect(posted.length===before+1 && action?.kind==="workstation" && action.source===source &&
          JSON.stringify(action.task)===JSON.stringify({op:"rollup",run:rollupPoint,days:90,confirmation:rollupPoint}) &&
          !("confirm" in action) && await evaluate('$("toast").textContent.includes("Verification is pending")'),
          JSON.stringify(action));
      } finally {
        await evaluate('document.querySelectorAll("dialog[open]").forEach(dialog=>dialog.close())');
        await s("Emulation.setTouchEmulationEnabled",{enabled:false});
        await s("Emulation.clearDeviceMetricsOverride");
        await evaluate('load().then(()=>go("inventory"))');
      }
    });
  }

  await check("media and VMware recovery stay distinct and pick the requested destination host",async()=>{
    const n=posted.length;
    const r=await js(()=>{
      const media=pointsOf(D,"media")[0];
      const separate=!pointsOf(D,"engine").some(p=>p.key===media.key) && !pointsOf(D,"files").some(p=>p.key===media.key);
      pick("media",media.key);go("restore");
      const controls=$("rs-act").textContent.includes("Stage stored file") && !$("rs-act").textContent.includes("KVM");
      const vm=pointsOf(D,"engine").find(p=>p.vm==="Netbox");
      pick("engine",vm.key,vm.vm);go("restore");
      $("rs-act").querySelector('[data-inst="start"]').click();
      $("ir-host").value="192.0.2.11";$("ir-ok").click();$("dlg-ok").click();
      return separate && controls;
    });
    await sleep(150);
    expect(r && posted[n]?.host==="192.0.2.11" && posted[n].snapshot==="20261117-010000_Netbox",JSON.stringify([r,posted[n]]));
  });

  await check("Operations exposes the registered media, confirmation, unavailable reason and action log",async()=>{
    const n=posted.length;
    const r=await js(async()=>{
      go("operations");
      const select=(q)=>{ $("op-search").value=q; $("op-search").dispatchEvent(new Event("input")); $("op-tools").querySelector("button").click(); };
      select("Apply retention");
      const guarded=$("dlg-ok").disabled && $("dlg-w").textContent==="COLLECT GARBAGE";$("dlg-no").click();
      select("GPU adapters");
      const reason=$("op-tools").textContent.includes("No GPU present") && $("op-tools").querySelector("button").disabled;
      $("op-history").querySelector("summary").click();
      await new Promise(r=>setTimeout(r,220));
      const log=$("op-history").querySelector("pre").textContent.includes("line two");
      select("frozen disk");$("op-base").selectedIndex=1;$("ir-ok").click();$("dlg-ok").click();
      return {guarded,reason,log};
    });
    await sleep(150);
    const a=posted[n];
    expect(r.guarded && r.reason && r.log && a?.kind==="media" && a.task.source==="data" && a.task.previous.endsWith("_rbd-data"),JSON.stringify([r,a]));
  });

  await check("responsive inventory, operations and source forms fit at desktop and phone widths",async()=>{
    await evaluate('ivNavigate("");$("op-search").value="";');
    for(const w of [1440,1280,1024,900,650,390,375,320]) {
      await s("Emulation.setDeviceMetricsOverride",{width:w,height:900,deviceScaleFactor:1,mobile:w<600});
      for(const view of ["inventory","operations"]) {
        await evaluate("go("+JSON.stringify(view)+")");await sleep(80);
        const sizes=await js(()=>{
          const overflow=[...document.querySelectorAll(".infra button,.iv-detail dd,#iv-source,.iv-table button>span")].filter(b=>b.offsetWidth>0 && b.scrollWidth>b.clientWidth+1).map(b=>b.textContent.slice(0,32));
          const page=document.documentElement.scrollWidth-innerWidth;
          const dialog=W.view==="inventory";
          if(dialog) $("iv-add").click();
          const modal=dialog?$("ir-dialog").scrollWidth-$("ir-dialog").clientWidth:0;
          if(dialog) $("ir-cancel").click();
          return {overflow,page,modal};
        });
        expect(sizes.overflow.length===0 && sizes.page<=0 && sizes.modal<=1,view+" "+w+" "+JSON.stringify(sizes));
      }
    }
    await s("Emulation.clearDeviceMetricsOverride");
    expect(pageErrors().length===errors,JSON.stringify(pageErrors().slice(errors)));
  });

  const press = async key => {
    const code = {Enter:13,Tab:9,Escape:27}[key];
    await s("Input.dispatchKeyEvent",{type:"keyDown",key,code:key,windowsVirtualKeyCode:code,text:key==="Enter"?"\r":""});
    await s("Input.dispatchKeyEvent",{type:"keyUp",key,code:key,windowsVirtualKeyCode:code});
  };
  const settle = async predicate => {
    for (let i=0; i<70; i++) {
      if (await predicate()) return true;
      await sleep(30);
    }
    return false;
  };
  const focus = id => evaluate(`$(${JSON.stringify(id)}).focus()`);
  const active = () => evaluate("document.activeElement.id");
  for (const width of [1400,390]) {
    await check(`Enrollment probes a provisioned connection by keyboard at ${width}px`,async()=>{
      const n = posted.length;
      await s("Emulation.setDeviceMetricsOverride",{width,height:844,deviceScaleFactor:1,mobile:width===390});
      try {
        await evaluate('go("inventory")');
        await focus("iv-add");
        await press("Enter");
        const fields = await js(() => ({
          focus:document.activeElement.id,hint:$("iv-help").textContent,
          label:$("iv-connection").selectedOptions[0].textContent
        }));
        expect(fields.focus==="iv-platform" && fields.hint.includes("primary vCenter backup engine"),JSON.stringify(fields));
        await focus("iv-label");
        await press("Tab");
        expect(await active()==="iv-probe","Check connection is missing from the Tab order");
        await press("Enter");
        expect(await active()==="dlg-no" &&
          await evaluate(`$("dlg-b").textContent.includes(${JSON.stringify(fields.label)})`),"Review did not identify the connection");
        await press("Escape");
        expect(await settle(async()=>await active()==="iv-probe" &&
          await evaluate('$("ir-dialog").open && !$("dlg").open && !$("iv-probe").hasAttribute("aria-disabled")')),
          "Cancel did not return to Check connection");
        expect(posted.length===n,"Cancel submitted a request");
        await press("Enter");
        expect(await settle(async()=>await active()==="dlg-no" && await evaluate('$("dlg").open')),"Review failed to reopen");
        await press("Tab");
        expect(await active()==="dlg-ok","Approval is missing from the Tab order");
        await press("Enter");
        expect(await settle(()=>evaluate('$("iv-probe-status").textContent.includes("1 of 2 systems")')),"Probe result was missing");
        const form = await js(()=>({
          connection:$("iv-connection").value,open:$("ir-dialog").open,
          status:$("iv-probe-status").getAttribute("role"),
          overflow:$("ir-dialog").scrollWidth-$("ir-dialog").clientWidth
        }));
        expect(form.open && form.status==="status" && form.overflow<=1 && posted.length===n+1 &&
          posted[n]?.kind==="inventory-probe" && posted[n].connection===form.connection && Object.keys(posted[n]).length===2,
          JSON.stringify([form,posted[n]]));
        await evaluate('$("iv-connection").value="@new"; $("iv-connection").dispatchEvent(new Event("change"))');
        expect(await evaluate('$("iv-probe").hidden && $("iv-probe-status").hidden && !$("iv-probe-status").textContent'),
          "A new connection exposed a probe or the previous result");
        await press("Escape");
        expect(await settle(async()=>await active()==="iv-add"),"The enrollment dialog lost its focus return");
      } finally {
        await evaluate('document.querySelectorAll("dialog[open]").forEach(dialog=>dialog.close())');
        await s("Emulation.clearDeviceMetricsOverride");
      }
    });
  }
  await check("Inventory distinguishes routed, available, and unbound workloads",async()=>{
    const result = await js(()=>{
      D = structuredClone(D);
      const source = D.infrastructure.sources[0];
      source.coverage = {workloads:5,bound:2,available:1};
      const object = source.objects.find(row=>row.id==="vm-2");
      delete object.backup_token;
      object.access = {status:"blocked",message:"Register a matching service for this workload."};
      go("inventory");
      ivNavigate(source.id);
      document.querySelector('[data-row$="|vm-2"]').click();
      return {coverage:$("iv-source").innerText,details:$("iv-detail").innerText,
        backup:!!document.querySelector('#iv-detail [data-iv="backup"]')};
    });
    expect(result.coverage.includes("2 of 5 systems have a backup route") && result.coverage.includes("1 currently available") &&
      result.details.includes("Register a matching service") && !result.backup,JSON.stringify(result));
    expect(pageErrors().length===errors,JSON.stringify(pageErrors().slice(errors)));
  });
  await evaluate("load()");
  await evaluate('go("home"); $("iv-notice").hidden=true;OPS.open.clear();');
}
