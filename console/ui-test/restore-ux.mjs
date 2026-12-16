// Verify the point the operator actually chose with fixture-only requests.
export async function testRestoreUx({evaluate,check,expect,s,sleep,posted}) {
  const before=posted.length;
  const js=fn=>evaluate("("+fn.toString()+")()");
  await check("Directory plan review is readable and reachable from Overview on a narrow phone",async()=>{
    await s("Emulation.setDeviceMetricsOverride",{width:360,height:800,deviceScaleFactor:1,mobile:true});
    try {
      const layout=await js(()=>{
        go("home","engine");
        const form=$("directory-recovery-form");
        const field=$("directory-plan").getBoundingClientRect();
        const button=form.querySelector("button").getBoundingClientRect();
        return {width:field.width,gap:button.top-field.bottom,right:Math.max(field.right,button.right),
          height:button.height,visible:form.getClientRects().length};
      });
      expect(layout.visible && layout.width>=200 && layout.gap>=6 && layout.height>=38 && layout.right<=360,JSON.stringify(layout));
    } finally {
      await s("Emulation.clearDeviceMetricsOverride");
      await evaluate('go("home","summary")');
    }
  });
  for (const width of [390,1100,1101,1400]) {
    await check(`Restore preserves the chosen VM point, focus and exact log after a refresh at ${width}px`,async()=>{
      await s("Emulation.setDeviceMetricsOverride",{width,height:844,deviceScaleFactor:1,mobile:width===390});
      try {
        const state=await selectionAfterRefresh();
        const target=width<=1100 ? "rs-how" : state.expected;
        expect(state.width===width && state.focus===target && state.kept && state.focused &&
          state.entered && state.exact && state.gone && state.filter && state.ambiguous,JSON.stringify(state));
      } finally {
        await s("Emulation.clearDeviceMetricsOverride");
      }
    });
  }

  function selectionAfterRefresh() {
    return js(()=>{
      const original=D, saved={...W,sel:{...W.sel}};
      const entry=(stamp,time)=>({stamp,time,bytes:12000,complete:true});
      try {
        D=structuredClone(D);
        go("home","summary");
        const host="all", older="20261203-030000", newer="20261204-030000";
        const points=[entry(older,D.now-86400),entry(newer,D.now)];
        D.inventory.b2.vms=[{name:host,points},{name:"other",points:[entry(older,D.now)]}];
        D.assets=[{name:host,kind:"VM image",points:2,last_good:D.now,objective_s:86400,state:"ok",target:"Remote",compression:"3:1"}];
        const request=(summary,key)=>({summary,state:"ok",requested_at:D.now,recovery_point:key?{kind:"vm",key}:null});
        D.actions=[request("legacy all "+older),request("wrong run","all|"+newer),request("other VM","other|"+older),request("exact match","all|"+older)];
        renderAssets(D);
        const button=$("assets").querySelector(".asset-link");
        button.focus();
        renderAssets(D);
        const focused=document.activeElement.matches(".asset-link");
        document.activeElement.click();
        const vms=$("rs-machine");
        const rows=()=>[...$("rs-points").querySelectorAll("[data-rp]")];
        const entered=W.view==="restore" && vms.value===host && vms.options[0].value==="" &&
          rows().length===2 && rows()[0].dataset.rp==="all|"+newer;
        rows()[1].focus();
        rows()[1].click();
        points.unshift(entry("20261205-030000",D.now+1));
        renderRestore(D);
        const expected=host+"|"+older, kept=W.sel.vm===expected;
        const focus=document.activeElement.dataset.rp || document.activeElement.id;
        const log=$("rs-act").textContent;
        const exact=log.includes("exact match") && !/legacy all|wrong run|other VM/.test(log);
        points.splice(points.findIndex(p=>p.stamp===older),1);
        renderRestore(D);
        const gone=!$("rs-act").querySelector("button") && $("rs-act").textContent.includes("no longer available");
        vms.value="";
        vms.dispatchEvent(new Event("change"));
        $("rs-search").value="other";
        $("rs-search").dispatchEvent(new Event("input"));
        const filter=rows().length===1 && W.sel.vm==="other|"+older;
        D.inventory.b2.vms[1].points.push(entry(older,D.now));
        renderRestore(D);
        const ambiguous=!$("rs-act").querySelector("button") && $("rs-act").textContent.includes("Multiple records");
        return {width:innerWidth,expected,focus,focused,entered,kept,exact,gone,filter,ambiguous};
      } finally {
        D=original;
        Object.assign(W,saved);
        $("rs-search").value="";
        renderAssets(D);
        go("home","summary");
      }
    });
  }

  await check("The historical boot dialog names the selected snapshot, while kept and active recoveries stay distinct",async()=>{
    const state=await js(()=>{
      const original=D, saved={...W,sel:{...W.sel}};
      try {
        D=structuredClone(D);
        const vm="lab", run="20261210-010000", snapshot=run+"_"+vm;
        const point={vm,run,snapshot,time:D.now-3600,disks:["disk0"],in_store:true};
        D.engine.points=[{...point,time:D.now,run:"20261210-020000",snapshot:"20261210-020000_lab"},point];
        const active={vm,run,status:"starting",name:"lab-test",host:"test"};
        D.engine.instant=[active,{...active,status:"kept",name:"recovered-lab",since:D.now}];
        D.actions=[];
        pick("engine",snapshot,vm);
        go("restore");
        const act=$("rs-act"), has=op=>!!act.querySelector('[data-inst="'+op+'"]');
        const starting=has("stop") && !has("keep") && !has("start");
        active.status="keeping";
        renderRestore(D);
        const keeping=!has("stop") && has("keep") && !has("start");
        active.status="running";
        renderRestore(D);
        const running=has("stop") && has("keep");
        renderInstantRecovery(D);
        const kept=$("eng-restore").querySelector("details");
        kept.open=true;
        renderInstantRecovery(D);
        const historic=$("eng-restore").querySelector("details[open]");
        const history=historic?.textContent.includes("recovered-lab") && !historic.querySelector("button");
        act.querySelector('[data-ra="boot"]').click();
        const text=$("dlg-b").textContent;
        const boot=$("dlg").open && text.includes(snapshot) && !text.includes("newest") && !text.includes("020000");
        return {starting,keeping,running,history,boot};
      } finally {
        if ($("dlg").open) $("dlg-no").click();
        Object.assign(W,saved);
        D=original;
        renderInstantRecovery(D);
        go("home","summary");
      }
    });
    expect(Object.values(state).every(Boolean) && posted.length===before,JSON.stringify(state));
  });

  await check("On phones the compact Restore selector opens the chosen type and discards stale file lists",async()=>{
    try {
      await s("Emulation.setDeviceMetricsOverride",{width:375,height:780,deviceScaleFactor:1,mobile:true});
      const state=await js(()=>{
        const original=D, saved={...W,sel:{...W.sel}}, browser={...GB};
        try {
          D=structuredClone(D);
          const point={vm:"demo",run:"20261210-010000",snapshot:"20261210-010000_demo",time:D.now,disks:["disk0","disk1"],in_store:true};
          D.engine.points=[point];
          pick("vm",null);
          go("restore");
          const input=$("rs-compact");
          input.value="files";
          input.dispatchEvent(new Event("change"));
          const selected=input.getClientRects().length>0 && W.kind==="files" && $("gb-snap").value===point.snapshot;
          Object.assign(GB,{snapshot:point.snapshot,disk:"disk0",listing:{snapshot:point.snapshot,disk:"disk0"}});
          $("gb-list").textContent="old directory";
          $("gb-disk").value="disk1";
          $("gb-disk").dispatchEvent(new Event("change"));
          const cleared=!GB.listing && !$("gb-list").textContent;
          const fits=document.documentElement.scrollWidth<=375;
          D.engine.points=[];
          renderBrowser(D);
          renderRestore(D);
          return {selected,cleared,fits,removed:$("rs-files").hidden && !$("rs-act").querySelector("button")};
        } finally {
          D=original;
          Object.assign(W,saved);
          Object.assign(GB,browser);
          renderBrowser(D);
          go("home","summary");
        }
      });
      expect(Object.values(state).every(Boolean) && posted.length===before,JSON.stringify(state));
    } finally { await s("Emulation.clearDeviceMetricsOverride"); }
  });

  const old="20261001-013500_Netbox";
  const recent="20261116-010000_Netbox";
  const legacy="20261114-010000_Netbox";
  const unknown="20261115-010000_Netbox";
  const fixture=()=>evaluate(`(()=>{
    const vm="Netbox";
    const source=D.infrastructure.sources.find(source=>source.primary);
    const object=source.objects.find(object=>object.engine_vm===vm);
    const identity={instance:source.instance,object:object.id,identity:object.identity};
    const pt=(snapshot,time,rollup,extra={})=>({
      vm,run:snapshot.split("_")[0],snapshot,time,in_store:true,disks:["disk0"],rollup,vmware_identity:identity,...extra
    });
    const utc=iso=>Date.parse(iso)/1000;
    D=structuredClone(D);
    D.engine.points=[
      pt(${JSON.stringify(recent)},D.now-100,{status:"eligible",original_cbt_reused_bytes:8_000_000}),
      pt(${JSON.stringify(old)},D.now-200,{
        status:"active",days:90,until:utc("2026-12-30T01:35:00Z"),offsite_until:utc("2026-12-01T01:30:00Z"),
        verified_at:D.now-300,verification_scope:"manifest and pack indexes",
        original_cbt_reused_bytes:2_000_000, logical_bytes_shared_with_older_vm_points:3_000_000
      },{transport:"vadp: cbt + snapshot + nbdssl"}),
      pt(${JSON.stringify(unknown)},D.now-300,{status:"unknown"}),
      pt(${JSON.stringify(legacy)},D.now-400,undefined),
      pt("20261001-013500_volume",D.now-500,{status:"eligible"},{vm:"volume",media:true})
    ];
    D.actions=[];
  })()`);

  await check("Engine history offers roll-up for the exact stored VMware point and status for unknown holds",async()=>{
    const start=posted.length;
    try {
      await fixture();
      const first=await evaluate(`(()=>{
        go("home","engine");
        renderEnginePoints(D);
        const table=$("eng-points");
        const toggle=table.querySelector('[data-point-system="vm:Netbox"]');
        if (toggle.getAttribute("aria-expanded")==="false") toggle.click();
        const row=snapshot=>table.querySelector('[data-snap="'+snapshot+'"]');
        const item=r=>r.querySelector("template[data-row-menu-items]").content.querySelector('[data-eng="rollup"]');
        const old=row(${JSON.stringify(old)});
        const unknown=row(${JSON.stringify(unknown)});
        const noLegacy=!item(row(${JSON.stringify(legacy)}));
        const noMedia=!item(row("20261001-013500_volume"));
        const oldAction=item(old).textContent;
        const statusAction=item(unknown).textContent;
        old.querySelector("[data-menu-trigger]").click();
        old.querySelector('[data-row-menu] [data-eng="rollup"]').click();
        const form=$("ir-dialog").innerText;
        const options=[...$("vm-rollup-days").options].map(o=>o.value);
        $("ir-cancel").click();
        unknown.querySelector("[data-menu-trigger]").click();
        unknown.querySelector('[data-row-menu] [data-eng="rollup"]').click();
        const status=$("ir-dialog").innerText;
        const readOnly=$("ir-ok").hidden && !$("vm-rollup-days");
        return {noLegacy,noMedia,oldAction,statusAction,form,options,status,readOnly};
      })()`);
      expect(first.noLegacy && first.noMedia && first.oldAction==="Roll up" && first.statusAction==="Roll-up status" &&
        first.form.includes(old) && !first.form.includes(recent) && first.form.includes("Dec 30, 2026") &&
        first.form.includes("Dec 1, 2026") && first.form.includes("Recheck after the next production mirror") &&
        first.form.includes("Original capture") && first.form.includes("Oct 1, 2026") &&
        first.form.includes("2.0 MB") && first.form.includes("3.0 MB") && first.form.includes("manifest and pack indexes") &&
        JSON.stringify(first.options)===JSON.stringify(["90","365"]) && first.status.includes("Unknown") &&
        first.readOnly && posted.length===start,JSON.stringify(first));
    } finally {
      await evaluate('if ($("ir-dialog").open) $("ir-dialog").close(); load().then(()=>go("home","summary"))');
    }
  });

  for (const [surface,width] of [["Restore",1400],["Inventory",390]]) {
    await check(`${surface} rolls up only the selected VMware point at ${width}px`,async()=>{
      const start=posted.length;
      await s("Emulation.setDeviceMetricsOverride",{width,height:844,deviceScaleFactor:1,mobile:width===390});
      await s("Emulation.setTouchEmulationEnabled",{enabled:width===390});
      try {
        await fixture();
        const pickPoint=async()=>evaluate(`(()=>{
          const surface=${JSON.stringify(surface)};
          const selected=${JSON.stringify(old)};
          const inventory=surface==="Inventory";
          if (inventory) {
            go("inventory");
            const source=D.infrastructure.sources.find(s=>s.primary);
            ivNavigate(source.id);
            const vm=IV.rows.find(row=>row.src.id===source.id && row.obj.engine_vm==="Netbox");
            $("iv-list").querySelector('[data-row="'+CSS.escape(vm.key)+'"]').click();
            const picker=$("iv-point");
            picker.value=selected;
            picker.dispatchEvent(new Event("change",{bubbles:true}));
          } else {
            pick("engine",selected,"Netbox");
            go("restore");
          }
          const root=$(inventory?"iv-detail":"rs-act");
          const button=root.querySelector(inventory?'[data-iv="engine-rollup"]':'[data-ra="rollup"]');
          const state={height:button.getBoundingClientRect().height,proof:root.querySelector(".rollup-facts").textContent};
          button.click();
          const modal=$("ir-dialog");
          const fits=modal.scrollWidth<=modal.clientWidth && modal.getBoundingClientRect().width<=innerWidth;
          const options=[...$("vm-rollup-days").options].map(o=>o.textContent);
          const focus=document.activeElement.id;
          $("vm-rollup-days").value="365";
          $("ir-ok").click();
          return {...state,fits,options,focus,token:$("dlg-w").textContent,body:$("dlg-b").textContent};
        })()`);
        const details=await pickPoint();
        expect(details.proof.includes("Local roll-up") && details.proof.includes("Offsite Object Lock") && details.fits &&
          (width!==390 || details.height>=44) && details.focus==="vm-rollup-days" && details.token===old &&
          details.body.includes("365 days from capture") && details.body.includes("packs, config, and manifest") &&
          details.body.includes("storage costs") && details.body.includes("Longer existing locks") &&
          details.body.includes("irreversible"),JSON.stringify(details));
        const type=token=>evaluate(`(()=>{
          $("dlg-in").value=${JSON.stringify(token)};
          $("dlg-in").dispatchEvent(new Event("input"));
          return !$("dlg-ok").disabled;
        })()`);
        expect(!(await type(recent)) && await type(old),"only the exact selected snapshot should enable confirmation");
        await evaluate(`D.engine.points.find(p=>p.snapshot===${JSON.stringify(old)}).rollup=null; $("dlg-ok").click()`);
        await sleep(120);
        expect(posted.length===start && await evaluate('$("toast").textContent.includes("changed")'),"a vanished roll-up authorization was sent");
        await fixture();
        await pickPoint();
        expect(await type(old),"review refused the exact point");
        await evaluate('$("dlg-ok").click()');
        await sleep(180);
        const action=posted[start];
        expect(posted.length===start+1 && JSON.stringify(action)===JSON.stringify({
          kind:"engine-rollup",snapshot:old,days:365,confirm:old
        }) && await evaluate('$("toast").textContent.includes("queued")'),JSON.stringify(action));
      } finally {
        await evaluate('document.querySelectorAll("dialog[open]").forEach(d=>d.close())');
        await s("Emulation.setTouchEmulationEnabled",{enabled:false});
        await s("Emulation.clearDeviceMetricsOverride");
        await evaluate('load().then(()=>go("home","summary"))');
      }
    });
  }
}
