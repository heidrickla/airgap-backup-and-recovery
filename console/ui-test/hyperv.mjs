export async function testHyperv({evaluate,check,expect,s,sleep,posted},serve) {
  const instance = "44f10000-e74b-4c68-95c8-8bc223a123c9";
  const object = "4dd40000-5b70-4cb4-affe-03e4a9bda3ce";
  const snapshot = "20261212-013500_native-" + "a".repeat(40);
  const restoreFixture = serve(d=>{
    const source = d.infrastructure.sources.find(s=>s.platform === "hyperv");
    source.instance = instance;
    const vm = source.objects[0];
    Object.assign(vm,{id:object,identity:object,name:"Today",state:"Running",selection:"hyperv-vm",job_type:"native",
      job_available:true,backup_type:"native",backup_token:"host-and-guest-bound",
      access:{assigned:"native",status:"ready",choices:[{id:"native",label:"Hyper-V native backup"}]}});
    d.infrastructure.native_points = [{snapshot,time:"2026-12-12T01:35:00Z",bytes:8_000_000,name:vm.name,
      source:source.id,source_label:source.label,object,identity:object,instance,platform:"hyperv",
      restore:{label:source.label,revision:"hyperv-destination"}}];
  });
  const click = selector => evaluate(`document.querySelector(${JSON.stringify(selector)}).click()`);
  const waitFor = async index => {
    const deadline = Date.now()+2200;
    while (!posted[index] && Date.now()<deadline) await sleep(25);
    return posted[index];
  };
  const selectVm = () => evaluate(`(()=>{
    const vm=IV.rows.find(row=>row.src.platform==="hyperv");
    document.querySelector('[data-scope="'+vm.src.id+'"]').click();
    return vm.src.id;
  })()`);
  try {
    await check("Hyper-V Inventory submits the exact VM for native capture and verifies its point",async()=>{
      await evaluate('load().then(()=>go("inventory"))');
      const source = await selectVm();
      const index = posted.length;
      await click('#iv-detail [data-iv="backup"]');
      expect(await evaluate('$("dlg").open && $("dlg-b").innerText.includes("configuration and data")'),"Native capture review did not open");
      await click("#dlg-ok");
      const action = await waitFor(index);
      expect(action?.kind === "inventory-backup" && action.source === source && action.object === object &&
        action.selection === "host-and-guest-bound", JSON.stringify(action) ?? "No Hyper-V capture request was submitted");
      await click('#iv-detail [data-iv="native-recover"]');
      expect(await evaluate('$("iv-native-details").innerText.includes("Microsoft Hyper-V")'),"Wrong recovery platform");
      await click("#iv-native-verify");
      await click("#dlg-ok");
      const verify = await waitFor(index+1);
      expect(verify?.kind === "native-recovery" && verify.task.op === "verify" && verify.task.snapshot === snapshot, JSON.stringify(verify) ?? "No Hyper-V verification request was submitted");
    });
    await check("Hyper-V restore confirms a distinct copy name on a narrow viewport",async()=>{
      await s("Emulation.setDeviceMetricsOverride",{width:375,height:820,deviceScaleFactor:1,mobile:true});
      try {
        const index = posted.length;
        await click('#iv-detail [data-iv="native-recover"]');
        await click("#iv-native-restore");
        const editor = await evaluate(`(()=>{
          const input=$("iv-native-destination");
          const focus=document.activeElement===input;
          const fits=$("ir-dialog").getBoundingClientRect().width<=innerWidth;
          input.value="TODAY";
          $("ir-ok").click();
          const refused=$("ir-dialog").open && !$("dlg").open && $("ir-error").innerText.includes("differs from the original");
          input.value="Today-Recovery";
          $("ir-ok").click();
          const confirm=$("dlg").open && $("dlg-ok").disabled && $("dlg-t").textContent==="Restore stopped copy";
          $("dlg-in").value="Today-Recovery";
          $("dlg-in").dispatchEvent(new Event("input"));
          $("dlg-ok").click();
          return {focus,fits,refused,confirm};
        })()`);
        expect(Object.values(editor).every(Boolean),JSON.stringify(editor));
        const action = await waitFor(index);
        expect(action?.kind === "native-recovery" && action.confirm === "Today-Recovery" && action.task.op === "restore" &&
          action.task.destination === "Today-Recovery" && action.task.revision === "hyperv-destination" && action.task.snapshot === snapshot,
          JSON.stringify(action));
      } finally { await s("Emulation.clearDeviceMetricsOverride"); }
    });
  } finally {
    restoreFixture();
    await evaluate('for (const dialog of document.querySelectorAll("dialog[open]")) dialog.close(); load()');
  }
}
