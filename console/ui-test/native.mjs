export async function testNative({evaluate,check,expect,s,sleep,posted,pageErrors}, serve) {
  const snapshot="20261212-013500_native-"+"a".repeat(40);
  const vmSnapshot="20261212-014500_native-"+"c".repeat(40);
  const instance="fixture-daemon";
  const object="a".repeat(64);
  const restore=serve(d=>{
    const source=d.infrastructure.sources.find(s=>s.platform==="docker");
    source.instance=instance;
    const target=source.objects[0];
    const vmware=d.infrastructure.sources.find(s=>s.platform==="esxi");
    const vm=vmware.objects.find(o=>o.kind==="vm");
    vmware.instance="fixture-vmware-host";
    Object.assign(target,{id:object,state:"exited",selection:"native-selection",
      job_type:"native",job_available:true,backup_type:"native",backup_token:"native-backup-token",
      access:{assigned:"native",status:"ready",choices:[{id:"native",label:"Docker native backup"}]}});
    d.infrastructure.native_points=[
      {snapshot,time:"2026-12-12T01:35:00Z",bytes:8_000_000,name:target.name,source:source.id,source_label:source.label,
        object,identity:object,instance,platform:"docker",restore:{label:source.label,revision:"destination-settings"}},
      {snapshot:"20261210-013500_native-"+"b".repeat(40),time:"2026-12-10T01:35:00Z",bytes:16_000_000,
        name:target.name,source:"retired-source",source_label:"Retired site",object,identity:object,instance,platform:"docker"},
      {snapshot:vmSnapshot,time:"2026-12-12T01:45:00Z",bytes:160_000_000,name:vm.name,source:vmware.id,source_label:vmware.label,
        object:vm.id,identity:vm.identity,instance:vmware.instance,platform:"esxi",consistency:"quiesced",
        restore:{label:"Recovery folder · Isolated recovery",revision:"vmware-restore-placement"}}
    ];
    const member={source:source.id,object,name:target.name,selection:target.selection};
    const template=d.protection.jobs.find(j=>j.kind==="managed");
    d.protection.jobs.push({...template,id:"native-fixture",name:"Native container",
      members:[member],last:{ok:true,time:d.now-100,message:"Verified",results:[
        {member,point:{kind:"native",id:snapshot},state:"done",message:"Verified protected bundle"}
      ]}});
  });
  const errors=pageErrors().length;
  try {
    await check("native workload recovery opens the exact verified point from Inventory and the job receipt",async()=>{
      await evaluate('load().then(()=>go("inventory"))');
      const inventory=await evaluate(`(()=>{
        const object=IV.rows.find(r=>r.src.platform==="docker");
        document.querySelector('[data-scope="' + object.src.id + '"]').click();
        document.querySelector('#iv-detail [data-iv="native-recover"]').click();
        return {points:object.history.map(p=>p.key),verify:!$("iv-native-verify").hidden,restore:!$("iv-native-restore").hidden,
          dialog:$("ir-dialog").open,body:$("iv-native-details").innerText};
      })()`);
      expect(inventory.dialog && inventory.points.length===1 && inventory.points[0]===snapshot &&
        inventory.verify && inventory.restore && inventory.body.includes("Docker"),JSON.stringify(inventory));
      await evaluate(`(()=>{
        $("ir-dialog").close();
        go("jobs");
        document.querySelector('[data-jb-job="native-fixture"]').click();
        document.querySelector('#jb-detail [data-jb-point]').click();
      })()`);
      const receipt=await evaluate('[$("ir-dialog").open,$("iv-native-details").innerText]');
      expect(receipt[0] && receipt[1].includes("Applications"),JSON.stringify(receipt));
    });
    await check("native recovery requires a typed copy name and confirms its destination",async()=>{
      await s("Emulation.setDeviceMetricsOverride",{width:390,height:844,deviceScaleFactor:1,mobile:true});
      try {
        const start=posted.length;
        const compact=await evaluate(`(()=>{
          $("iv-native-restore").click();
          const input=$("iv-native-destination");
          const dialog=$("ir-dialog").getBoundingClientRect();
          input.value="new/web";
          $("ir-ok").click();
          const invalid=$("ir-error").textContent;
          input.value="web-recovered";
          $("ir-ok").click();
          const prompted=$("dlg").open && $("dlg-ok").disabled;
          $("dlg-in").value="web";
          $("dlg-in").dispatchEvent(new Event("input"));
          const refused=$("dlg-ok").disabled;
          $("dlg-in").value="web-recovered";
          $("dlg-in").dispatchEvent(new Event("input"));
          $("dlg-ok").click();
          return {invalid,prompted,refused,fit:dialog.width<=innerWidth};
        })()`);
        const end=Date.now()+2200;
        while (!posted[start] && Date.now()<end) await sleep(25);
        const action=posted[start];
        expect(compact.prompted && compact.refused && compact.fit && compact.invalid.includes("new container name"),
          JSON.stringify(compact));
        expect(action?.kind==="native-recovery" && action.confirm==="web-recovered" &&
          action.task.op==="restore" && action.task.snapshot===snapshot && action.task.revision==="destination-settings",
          JSON.stringify(action));
      } finally {
        await s("Emulation.clearDeviceMetricsOverride");
      }
    });
    await check("a retired native point remains available for verification from Inventory",async()=>{
      await evaluate('load().then(()=>go("inventory"))');
      const start=posted.length;
      const state=await evaluate(`(()=>{
        $("iv-native").click();
        $("iv-native-point").selectedIndex=1;
        $("iv-native-point").dispatchEvent(new Event("change"));
        const hidden=$("iv-native-restore").hidden;
        $("iv-native-verify").click();
        $("dlg-ok").click();
        return hidden;
      })()`);
      const end=Date.now()+2200;
      while (!posted[start] && Date.now()<end) await sleep(25);
      expect(state && posted[start]?.task?.op==="verify" && posted[start].task.snapshot.includes("20261210") &&
        pageErrors().length===errors,JSON.stringify({state,action:posted[start],errors:pageErrors().slice(errors)}));
    });
    await check("VMware recovery displays provider consistency and pins the isolated copy placement",async()=>{
      await evaluate('load().then(()=>go("inventory"))');
      const start=posted.length;
      const view=await evaluate(`(()=>{
        const row=IV.rows.find(r=>r.src.platform==="esxi" && r.workload);
        const primary=IV.rows.find(r=>r.src.primary && r.name===row.name);
        ivNavigate(row.src.id);
        document.querySelector('#iv-detail [data-iv="native-recover"]').click();
        const detail=$("iv-native-details").innerText;
        $("iv-native-restore").click();
        $("iv-native-destination").value="recovery-vm";
        $("ir-ok").click();
        const confirm=$("dlg-b").innerText;
        $("dlg-in").value="recovery-vm";
        $("dlg-in").dispatchEvent(new Event("input"));
        $("dlg-ok").click();
        return {detail,confirm,separate:!primary.history.some(p=>p.kind==="native")};
      })()`);
      const end=Date.now()+2200;
      while (!posted[start] && Date.now()<end) await sleep(25);
      const action=posted[start];
      expect(view.detail.includes("Guest-quiesced") && view.confirm.includes("Isolated recovery") && view.separate,
        JSON.stringify(view));
      expect(action?.kind==="native-recovery" && action.confirm==="recovery-vm" &&
        action.task.snapshot===vmSnapshot && action.task.revision==="vmware-restore-placement",JSON.stringify(action));
    });
  } finally {
    restore();
    await evaluate('for (const d of document.querySelectorAll("dialog[open]")) d.close(); load()');
  }
}
