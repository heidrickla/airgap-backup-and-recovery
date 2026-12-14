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
  let current=plan;
  let restore=serve(d=>{
    d.infrastructure.replication={sites,plans:[current]};
    d.infrastructure.native_points=[{snapshot,time:point.time,bytes:point.bytes,name:"Ledger",source:origin,
      source_label:"East site",object:"qemu:110",identity:uid,instance:"fixture-east",platform:"proxmox"}];
  });
  const replace=async p=>{
    restore();
    current=p;
    restore=serve(d=>{d.infrastructure.replication={sites,plans:[current]};});
    await evaluate('load().then(()=>go("inventory"))');
  };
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
      const open=op=>evaluate(`(()=>{
        $("iv-replication").click();
        document.querySelector('[data-rp-action="${op}"]').click();
      })()`);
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
      expect(pageErrors().length===errors,JSON.stringify(pageErrors().slice(errors)));
    });
  } finally {
    restore();
    await evaluate('for (const d of document.querySelectorAll("dialog[open]")) d.close(); load()');
  }
}
