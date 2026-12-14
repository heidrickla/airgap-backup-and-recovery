export async function testReplication({evaluate,check,expect,s,sleep,posted,pageErrors}, serve) {
  const origin="20261214T030000-000001", recovery="20261214T030000-000002";
  const id="20261214T030000-000003", prepared="20261214T030000-000004";
  const changed="20261214T030000-000005";
  const uid="a".repeat(20), replicaUid="b".repeat(20), snapshot="20261214-030001_native-"+"d".repeat(40);
  const sites=[
    {id:origin,label:"East site",selection:"a".repeat(64),vms:[{id:"qemu:110",name:"Ledger",selection:"c".repeat(64)}]},
    {id:recovery,label:"West site",selection:"b".repeat(64),vms:[]}
  ];
  const point={snapshot,time:"2026-12-14T03:00:01Z",bytes:120_000_000,
    workload:{lineage:{source:origin,instance:"fixture-east",object:"qemu:110",identity:uid}}};
  const original={side:"origin",guest:{vmid:"110",uid,owner:null}};
  const replica={side:"recovery",guest:{vmid:"210",uid:replicaUid,owner:prepared}};
  const copy={operation:prepared,point,location:replica,created:1765681300};
  const plan={id,revision:prepared,label:"Ledger recovery",origin:{source:origin,instance:"fixture-east",label:"East site"},
    recovery:{source:recovery,instance:"fixture-west",label:"West site"},active:original,
    copies:[copy],drills:[],fenced:[],pending:null};
  const nativePoint={snapshot,time:point.time,bytes:point.bytes,name:"Ledger",source_label:"East site",
    platform:"proxmox",...point.workload.lineage};
  let current=plan;
  const fixture=(enrolled, points)=>serve(d=>{
    d.infrastructure.replication={sites:enrolled,plans:[current]};
    d.infrastructure.native_points=points;
  });
  let restore=fixture(sites,[nativePoint]);
  const replace=async (p,enrolled=sites,points=[nativePoint])=>{
    restore();
    current=p;
    restore=fixture(enrolled,points);
    await evaluate('load().then(()=>go("inventory"))');
  };
  const open=op=>evaluate(`(()=>{
    $("iv-replication").click();
    document.querySelector('[data-rp-action="${op}"]').click();
  })()`);
  const typed=async value=>evaluate(`(()=>{
    $("dlg-in").value=${JSON.stringify(value)};
    $("dlg-in").dispatchEvent(new Event("input"));
    return !$("dlg-ok").disabled;
  })()`);
  const press=async()=>{await evaluate('$("dlg-ok").click()');await sleep(180);};
  const errors=pageErrors().length;
  try {
    await check("replica plan creation pins a VM and two named Proxmox sites",async()=>{
      await evaluate('load().then(()=>go("inventory"))');
      const start=posted.length;
      await evaluate(`(()=>{
        $("iv-replication").click();
        $("rp-add").click();
        $("rp-name").value="Ledger recovery";
        $("ir-ok").click();
      })()`);
      await press();
      const action=posted.at(-1);
      expect(posted.length===start+1 && action.kind==="replica" && action.task.op==="create" &&
        action.task.origin===origin && action.task.object==="qemu:110" && action.task.recovery===recovery &&
        action.task.origin_selection==="c".repeat(64) && action.task.recovery_selection==="b".repeat(64),JSON.stringify(action));
    });
    await check("a replica and its separate drill use exact prepared points and independent VMIDs",async()=>{
      await open("replicate");
      const visible=await evaluate(`(()=>{
        const point=$("rp-snapshot");
        if (!point) return false;
        point.value=${JSON.stringify(snapshot)};
        $("rp-vmid").value="212";
        $("ir-ok").click();
        return $("dlg").open;
      })()`);
      expect(visible,"exact backup point was not selectable");
      await press();
      let action=posted.at(-1);
      expect(action.task.step.op==="replicate" && action.task.step.snapshot===snapshot && action.task.step.vmid==="212",
        JSON.stringify(action));
      await open("drill");
      await evaluate(`(()=>{
        $("rp-vmid").value="211";
        $("ir-ok").click();
      })()`);
      await press();
      action=posted.at(-1);
      expect(action.task.step.op==="drill" && action.task.step.replica===prepared && action.task.step.vmid==="211",
        JSON.stringify(action));
    });
    await check("cutover warns about point age and requires exact confirmation on a phone",async()=>{
      await s("Emulation.setDeviceMetricsOverride",{width:390,height:844,deviceScaleFactor:1,mobile:true});
      try {
        const start=posted.length;
        const visible=await evaluate(`(()=>{
          $("iv-replication").click();
          document.querySelector('[data-rp-action="cutover"]').click();
          return {text:$("dlg").innerText,width:$("dlg").getBoundingClientRect().width,viewport:innerWidth};
        })()`);
        expect(visible.width<=visible.viewport && visible.text.includes("Shut down") && visible.text.includes("West site"),JSON.stringify(visible));
        expect(!(await typed("CUTOVER wrong")) && posted.length===start,"wrong confirmation enabled cutover");
        expect(await typed("CUTOVER "+id),"correct confirmation did not enable cutover");
        await press();
        const action=posted.at(-1);
        expect(posted.length===start+1 && action.confirm==="CUTOVER "+id && action.task.revision===prepared &&
          action.task.step.replica===prepared,JSON.stringify(action));
      } finally {
        await s("Emulation.clearDeviceMetricsOverride");
      }
    });
    await check("return uses a fresh origin VMID and interrupted return exposes an exact resume",async()=>{
      await replace({...plan,revision:changed,active:replica,fenced:[original]});
      const start=posted.length;
      await evaluate(`(()=>{
        $("iv-replication").click();
        document.querySelector('[data-rp-action="return"]').click();
        $("rp-vmid").value="310";
        $("ir-ok").click();
      })()`);
      expect(await typed("RETURN "+id),"typed return was refused");
      await press();
      const returned=posted.at(-1);
      expect(posted.length===start+1 && returned.confirm==="RETURN "+id &&
        returned.task.step.op==="return" && returned.task.step.vmid==="310",JSON.stringify(returned));
      await replace({...current,pending:{step:{op:"return",vmid:"310"},point,materialized:null,
        error:"VMID contains an unconfirmed copy",activation_authorized:false}});
      const state=await evaluate(`(()=>{
        $("iv-replication").click();
        return $("rp-details").innerText;
      })()`);
      expect(state.includes("unconfirmed copy") && state.includes(snapshot),"saved pending state not presented");
      await evaluate(`(()=>{
        document.querySelector('[data-rp-action="resume"]').click();
        $("rp-vmid").value="311";
        $("ir-ok").click();
      })()`);
      expect(await typed("RESUME "+id),"typed resume was refused");
      await press();
      const resumed=posted.at(-1);
      expect(resumed.confirm==="RESUME "+id && resumed.task.revision===changed && resumed.task.vmid==="311",JSON.stringify(resumed));
    });

    const vc="20261214T031000-000001", esxi="20261214T031000-000002";
    const vmwareUid="a0000000-0000-0000-0000-000000000001";
    const vmwareSites=[
      {...sites[0],id:vc,platform:"vcenter",vms:[{...sites[0].vms[0],id:"vm-123"}]},
      {...sites[1],id:esxi,platform:"esxi",vms:[{id:"42",name:"Reports",selection:"e".repeat(64)}]},
      ...sites
    ];
    const lineage={...point.workload.lineage,platform:"vcenter",source:vc,object:"vm-123",identity:vmwareUid};
    const vmwarePoint={...point,workload:{lineage}};
    const points=[
      {...nativePoint,...lineage},
      {...nativePoint,...lineage,object:"vm-456",snapshot:"wrong-ref"},
      {...nativePoint,...lineage,identity:"replaced",snapshot:"wrong-identity"},
      {...nativePoint,...lineage,instance:"other-vcenter",snapshot:"wrong-instance"},
      {...nativePoint,...lineage,platform:"esxi",snapshot:"wrong-platform"},
      nativePoint
    ];
    const vmwareOriginal={side:"origin",guest:{vmid:"Ledger",uid:vmwareUid,owner:null,vmware:{object:"vm-123"}}};
    const vmwareReplica={...replica,guest:{...replica.guest,vmid:"Ledger-west",vmware:{object:"38"}}};
    const vmwareCopy={...copy,point:vmwarePoint,location:vmwareReplica};
    const drillId="20261214T031000-000003";
    const vmwareDrill={running:true,copy:{...vmwareCopy,operation:drillId,location:{
      side:"recovery",guest:{...vmwareReplica.guest,vmid:"Ledger-drill",vmware:{object:"39"}}}}};
    const vmwarePlan={...plan,origin:{...plan.origin,source:vc,platform:"vcenter"},
      recovery:{...plan.recovery,source:esxi,platform:"esxi"},active:vmwareOriginal,copies:[vmwareCopy],drills:[vmwareDrill]};
    const showVmware=p=>replace(p,vmwareSites,points);

    await check("VMware pairs vCenter with standalone ESXi and submits raw VM references",async()=>{
      await showVmware(vmwarePlan);
      const start=posted.length;
      const pairs=await evaluate(`(()=>{
        $("iv-replication").click();
        $("rp-add").click();
        const origin=$("rp-origin"), recovery=$("rp-recovery"), vm=$("rp-object");
        const targets=()=>[...recovery.options].map(o=>[o.value,o.text]);
        const vcenter=targets();
        const hostHint=$("rp-site-help").textContent;
        const vmwareHelp=recovery.getAttribute("aria-describedby");
        origin.value=${JSON.stringify(esxi)};
        origin.dispatchEvent(new Event("change"));
        const standalone=targets();
        const original=vm.value;
        origin.value=${JSON.stringify(origin)};
        origin.dispatchEvent(new Event("change"));
        const proxmox=targets();
        const legacyHelp=recovery.getAttribute("aria-describedby");
        origin.value=${JSON.stringify(esxi)};
        origin.dispatchEvent(new Event("change"));
        $("rp-name").value="Reports recovery";
        $("ir-ok").click();
        return {vcenter,standalone,proxmox,original,hostHint,vmwareHelp,legacyHelp};
      })()`);
      expect(JSON.stringify(pairs.vcenter)===JSON.stringify([[esxi,"West site · Standalone ESXi"]]) &&
        JSON.stringify(pairs.standalone)===JSON.stringify([[vc,"East site · VMware vCenter"]]) &&
        JSON.stringify(pairs.proxmox)===JSON.stringify([[recovery,"West site · Proxmox VE"]]) &&
        pairs.original==="42" && pairs.hostHint.includes("physical hosts") &&
        pairs.vmwareHelp==="rp-site-help" && pairs.legacyHelp===null,JSON.stringify(pairs));
      await press();
      const action=posted.at(-1);
      expect(posted.length===start+1 && action.kind==="replica" && action.task.op==="create" &&
        action.task.origin===esxi && action.task.recovery===vc && action.task.object==="42" &&
        action.task.origin_selection==="e".repeat(64) && action.task.recovery_selection==="a".repeat(64),JSON.stringify(action));
    });

    await check("VMware preparation and drills use VM names and exact point lineage",async()=>{
      const start=posted.length;
      await open("replicate");
      const state=await evaluate(`(()=>{
        const field=$("rp-vmid"), picker=$("rp-snapshot");
        field.value="bad name";
        $("ir-ok").click();
        return {label:field.labels[0].textContent.trim(),hint:field.getAttribute("aria-describedby"),
          options:[...picker.options].map(o=>o.value),message:$("ir-error").textContent,open:$("ir-dialog").open};
      })()`);
      expect(state.label==="Unused VMware VM name" && state.hint==="rp-destination-hint ir-error" &&
        JSON.stringify(state.options)===JSON.stringify(["fresh",snapshot]) && state.message.includes("80 letters") &&
        state.open && posted.length===start,JSON.stringify(state));
      await evaluate(`$("rp-snapshot").value=${JSON.stringify(snapshot)}; $("rp-vmid").value="Ledger-replica.2"; $("ir-ok").click()`);
      expect((await evaluate('$("dlg-b").textContent')).includes("point captured"),"confirmation omitted exact point");
      await press();
      const preparedAction=posted.at(-1);
      expect(preparedAction.task.step.op==="replicate" && preparedAction.task.step.snapshot===snapshot &&
        preparedAction.task.step.vmid==="Ledger-replica.2",JSON.stringify(preparedAction));
      await open("replicate");
      await evaluate('$("rp-vmid").value="Ledger-replica.3"; $("ir-ok").click()');
      expect((await evaluate('$("dlg-b").textContent')).includes("Capture a fresh point"),"fresh point was not selectable");
      await press();
      const fresh=posted.at(-1);
      expect(fresh.task.step.op==="replicate" && fresh.task.step.snapshot===null &&
        fresh.task.step.vmid==="Ledger-replica.3",JSON.stringify(fresh));
      await open("drill");
      await evaluate('$("rp-vmid").value="Ledger_drill-2"; $("ir-ok").click()');
      await press();
      const drilled=posted.at(-1);
      expect(posted.length===start+3 && drilled.task.step.op==="drill" &&
        drilled.task.step.replica===prepared && drilled.task.step.vmid==="Ledger_drill-2",JSON.stringify(drilled));
    });

    await check("VMware cutover and drill stop name the guest that the operator must shut down",async()=>{
      await s("Emulation.setDeviceMetricsOverride",{width:390,height:844,deviceScaleFactor:1,mobile:true});
      await s("Emulation.setTouchEmulationEnabled",{enabled:true});
      try {
        const start=posted.length;
        const mobile=await evaluate(`(()=>{
          $("iv-replication").click();
          const stop=document.querySelector("[data-rp-drill]");
          const dialog=$("ir-dialog");
          const size=stop.getBoundingClientRect().height;
          const fits=dialog.scrollWidth<=dialog.clientWidth;
          const label=stop.getAttribute("aria-label");
          stop.click();
          return {size,fits,label,body:$("dlg-b").textContent};
        })()`);
        expect(mobile.size>=44 && mobile.fits && mobile.label.includes("Ledger-drill") &&
          mobile.body.includes("Shut down Ledger-drill") && mobile.body.includes("powered off and isolated"),JSON.stringify(mobile));
        await press();
        const stopped=posted.at(-1);
        expect(stopped.task.step.op==="stop-drill" && stopped.task.step.drill===drillId,JSON.stringify(stopped));
        await open("cutover");
        const instructions=await evaluate('$("dlg-b").textContent');
        expect(instructions.includes("Shut down Ledger") && instructions.includes("East site") &&
          instructions.includes("Ledger-west at West site") && instructions.includes("point captured"),instructions);
        expect(!(await typed("CUTOVER wrong")) && posted.length===start+1,"wrong VMware cutover confirmation enabled submission");
        expect(await typed("CUTOVER "+id),"correct VMware cutover confirmation was refused");
        await press();
        const switched=posted.at(-1);
        expect(posted.length===start+2 && switched.confirm==="CUTOVER "+id &&
          switched.task.revision===prepared && switched.task.step.replica===prepared,JSON.stringify(switched));
      await showVmware({...vmwarePlan,pending:{
        step:{op:"stop-drill",drill:drillId},materialized:null,error:"Shut down the drill guest",activation_authorized:false
      }});
      await open("resume");
      expect((await evaluate('$("dlg-b").textContent')).includes("Shut down Ledger-drill"),"resume omitted the drill shutdown");
      expect(await typed("RESUME "+id),"correct VMware drill resume confirmation was refused");
      await press();
      const resumed=posted.at(-1);
      expect(posted.length===start+3 && resumed.confirm==="RESUME "+id && resumed.task.vmid===null,JSON.stringify(resumed));
      } finally {
        await s("Emulation.setTouchEmulationEnabled",{enabled:false});
        await s("Emulation.clearDeviceMetricsOverride");
      }
    });

    await check("VMware return and resume preserve the pending operation and require exact confirmation",async()=>{
      const serving={...vmwarePlan,revision:changed,active:vmwareReplica,fenced:[vmwareOriginal]};
      await showVmware(serving);
      const start=posted.length;
      await open("return");
      await evaluate('$("rp-vmid").value="Ledger-east-return"; $("ir-ok").click()');
      const instructions=await evaluate('$("dlg-b").textContent');
      expect(instructions.includes("Shut down Ledger-west") && instructions.includes("powered off and isolated") &&
        instructions.includes("Ledger-east-return"),instructions);
      expect(!(await typed("RETURN wrong")) && posted.length===start,"wrong VMware return confirmation enabled submission");
      expect(await typed("RETURN "+id),"correct VMware return confirmation was refused");
      await press();
      const returned=posted.at(-1);
      expect(returned.confirm==="RETURN "+id && returned.task.step.vmid==="Ledger-east-return" &&
        returned.task.revision===changed,JSON.stringify(returned));
      const pending={step:{op:"return",vmid:"Ledger-east-return"},point:vmwarePoint,materialized:null,
        error:"The import name is already in use",activation_authorized:false};
      await showVmware({...serving,pending});
      await open("resume");
      const resume=await evaluate(`(()=>{
        const field=$("rp-vmid");
        const defaultName=field.value;
        field.value="Ledger-east-return.2";
        $("ir-ok").click();
        return {defaultName,body:$("dlg-b").textContent};
      })()`);
      expect(resume.defaultName==="Ledger-east-return" && resume.body.includes("Shut down Ledger-west"),JSON.stringify(resume));
      expect(await typed("RESUME "+id),"correct VMware resume confirmation was refused");
      await press();
      const resumed=posted.at(-1);
      expect(posted.length===start+2 && resumed.confirm==="RESUME "+id && resumed.task.revision===changed &&
        resumed.task.vmid==="Ledger-east-return.2",JSON.stringify(resumed));
      const returnedGuest={side:"origin",guest:{
        vmid:"Ledger-east-return.2",uid:"a0000000-0000-0000-0000-000000000002",owner:changed,vmware:{object:"vm-840"}
      }};
      await showVmware({...serving,active:returnedGuest});
      const after=await evaluate(`(()=>{
        $("iv-replication").click();
        const summary=$("rp-details").innerText;
        const actions=[...$("rp-details").querySelectorAll("[data-rp-action]")].map(button=>button.dataset.rpAction);
        document.querySelector('[data-rp-action="replicate"]').click();
        return {summary,actions,hasStalePoints:!!$("rp-snapshot")};
      })()`);
      expect(after.summary.includes("Ledger-east-return.2") && JSON.stringify(after.actions)===JSON.stringify(["replicate"]) &&
        !after.hasStalePoints,JSON.stringify(after));
      expect(pageErrors().length===errors,JSON.stringify(pageErrors().slice(errors)));
    });
  } finally {
    restore();
    await evaluate('for (const d of document.querySelectorAll("dialog[open]")) d.close(); load()');
  }
}
