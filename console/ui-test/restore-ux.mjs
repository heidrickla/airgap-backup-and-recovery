// Verify the point the operator actually chose. No restore or boot request leaves the browser.
export async function testRestoreUx({evaluate,check,expect,s,posted}) {
  const before=posted.length;
  const js=fn=>evaluate("("+fn.toString()+")()");
  await check("Overview opens points for exactly one VM. A refresh cannot retarget a selection or its log",async()=>{
    const state=await js(()=>{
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
        const kept=W.sel.vm==="all|"+older && document.activeElement.dataset.rp===W.sel.vm;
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
        return {focused,entered,kept,exact,gone,filter,ambiguous};
      } finally {
        D=original;
        Object.assign(W,saved);
        $("rs-search").value="";
        renderAssets(D);
        go("home","summary");
      }
    });
    expect(Object.values(state).every(Boolean),JSON.stringify(state));
  });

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
}
