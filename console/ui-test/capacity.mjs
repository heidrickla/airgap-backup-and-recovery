export async function testCapacity({evaluate,check,expect,s,sleep,posted,pageErrors}, serve) {
  const revision = "1".repeat(64), changedRevision = "2".repeat(64);
  const active = "a".repeat(64), paused = "b".repeat(64), candidate = "c".repeat(64), small = "d".repeat(64);
  const label = "Available archive-grade volume", gib = 2 ** 30;
  const volume = (id,label,role,free,reserve=15*gib) => ({
    id,label,role,available:true,free_bytes:free,total_bytes:200*gib,reserve_bytes:reserve,
    usable_bytes:Math.max(0,free-reserve),reason:null
  });
  const baseline = {
    revision,pack_bytes:gib/4,usable_bytes:60*gib,error:null,volumes:[
      volume("local","Local backup disk","primary",55*gib),
      volume(active,"Busy pool volume","active",35*gib),
      volume(paused,"Paused pool volume","paused",20*gib),
      volume(candidate,label,"candidate",50*gib),
      volume(small,"Nearly full candidate","candidate",15*gib)
    ]
  };
  const navigate = () => evaluate('load().then(()=>$("nav-storage").click())');
  const exactBody = (target,op,reserve=0) => ({
    kind:"destination",task:{op:"capacity",capacity_revision:revision,revision:"destination-revision-1",
      id:target,confirm:target,operation:op,reserve_gib:reserve}
  });
  const query = (op,id) => `[data-st-op="capacity-${op}"][data-st-id="${id}"]`;
  const click = (op,id) => evaluate(`document.querySelector(${JSON.stringify(query(op,id))}).click()`);
  const type = value => evaluate(`(()=>{
    $("dlg-in").value=${JSON.stringify(value)};
    $("dlg-in").dispatchEvent(new Event("input"));
    return !$("dlg-ok").disabled;
  })()`);
  const request = async (index,expected) => {
    const until = Date.now()+3500;
    while (!posted[index] && Date.now()<until) await sleep(25);
    const actual = posted[index];
    expect(actual?.kind === expected.kind && Object.keys(actual.task).length === Object.keys(expected.task).length &&
      Object.entries(expected.task).every(([key,value]) => actual.task[key] === value),JSON.stringify(actual));
  };
  let reset=()=>{};
  const change = async ({capacity=baseline,history=true,cloud=false,filesystems}={}) => {
    reset();
    reset=serve(d=>{
      d.destinations.network.capacity=capacity;
      if (filesystems) d.inventory.disk.filesystems=filesystems;
      if (cloud) d.destinations.primary="b2-archive";
      const run=(name,age,ok,bytes) => ({
        run:name,started:d.now-age*86400,seconds:60,ok,stored_bytes:bytes,vms:[],deleted:[],gc:""
      });
      d.engine.runs=history ? [
        ...[1,2,3].map(i=>run(`run-${i}`,i,true,10*gib)),
        run("failed",3,false,1000*gib),
        run("today",0,true,1000*gib)
      ] : [run("one-day",1,true,10*gib)];
    });
    await navigate();
  };
  const errors=pageErrors().length;
  try {
    await navigate();
    await check("Storage accepts older destination payloads and reveals measured pool capacity by keyboard",async()=>{
      expect(await evaluate('!$("st-capacity")'),"an older Storage report shows unsupported controls");
      await change();
      const view=await evaluate(`(()=>{
        const panel=$("st-capacity"), disclosure=$("st-capacity-volumes");
        disclosure.querySelector("summary").focus();
        return {closed:!disclosure.open,text:panel.innerText};
      })()`);
      expect(view.closed && view.text.includes("64.4 GB") && view.text.includes("About 6 backup days") &&
        !view.text.includes("Busy pool volume"),JSON.stringify(view));
      for (const type of ["keyDown","keyUp"]) {
        await s("Input.dispatchKeyEvent",{type,key:"Enter",code:"Enter",windowsVirtualKeyCode:13,text:type==="keyDown"?"\r":""});
      }
      const disclosure=await evaluate(`(()=>{
        const summary=$("st-capacity-volumes").querySelector("summary");
        return {open:summary.parentElement.open,focus:document.activeElement===summary,text:summary.parentElement.innerText};
      })()`);
      expect(disclosure.open && disclosure.focus && disclosure.text.includes("3 days in the past 14 complete UTC days") &&
        disclosure.text.includes("Writes paused") && disclosure.text.includes("Reserve"),JSON.stringify(disclosure));
      await evaluate('load()');
      expect(await evaluate('$("st-capacity-volumes").open && document.activeElement.dataset.stFocus==="capacity-volumes"'),
        "refresh changed disclosure or keyboard focus");
    });

    await check("adding a volume validates its reserve and uses typed repository approval",async()=>{
      const index=posted.length;
      const disabled=await evaluate(`document.querySelector(${JSON.stringify(query("add",small))}).disabled`);
      expect(disabled,"a candidate without a pack of free space after reserve can be added");
      await click("add",candidate);
      const limits=await evaluate(`(()=>{
        const input=$("st-capacity-reserve");
        const voice=document.activeElement===input && input.labels.length===1 && input.valueAsNumber===15;
        input.value=14;
        const tooSmall=!input.checkValidity();
        input.value=50;
        $("ir-ok").click();
        const bad=$("ir-error").textContent;
        input.value=20;
        input.dispatchEvent(new Event("input"));
        const projection=$("st-capacity-projection").textContent;
        $("ir-ok").click();
        return {voice,tooSmall,bad,projection,review:$("dlg-b").textContent};
      })()`);
      expect(limits.voice && limits.tooSmall && limits.bad.includes("one configured pack") &&
        limits.projection.includes("32.2 GB") && limits.review.includes("reserve 20 GiB"),JSON.stringify(limits));
      expect(!await type("wrong volume") && posted.length===index,"typed confirmation accepted another target");
      expect(await type(label),"the exact volume label did not enable confirmation");
      await evaluate('$("dlg-ok").click()');
      await request(index,exactBody(candidate,"add",20));
      const until = Date.now()+2500;
      const announced = () => evaluate('$("toast").textContent.includes("Sent for second approval")');
      while (!await announced() && Date.now()<until) await sleep(25);
      expect(await announced(),"the approval response was not announced");
    });

    await check("pausing, resuming, and consolidation pin their volume even with a cloud primary",async()=>{
      await change({cloud:true});
      for (const [op,id,name,detail] of [
        ["pause",active,"Busy pool volume","Keep it mounted"],
        ["resume",paused,"Paused pool volume","Its reserve still applies"],
        ["consolidate","local","Local backup disk","fresh generation"]
      ]) {
        const index=posted.length;
        await click(op,id);
        expect(await evaluate(`$("dlg-b").textContent.includes(${JSON.stringify(detail)})`),"missing consequence in review");
        expect(await type(name),"confirmation did not match intended volume");
        await evaluate('$("dlg-ok").click()');
        await request(index,exactBody(id,op));
      }
    });

    await check("changing the mounted working primary reviews verified consolidation",async()=>{
      await change();
      const index=posted.length;
      await evaluate('document.querySelector(\'[data-st-op="primary"][data-st-id="nas"]\').click()');
      expect(await evaluate('$("dlg-b").textContent.includes("consolidates the pool into a fresh repository on Backup NAS")'),
        "moving the working primary did not explain consolidation");
      expect(await type("Backup NAS"),"the mounted target label did not enable confirmation");
      await evaluate('$("dlg-ok").click()');
      const until=Date.now()+3500;
      while (!posted[index] && Date.now()<until) await sleep(25);
      expect(posted[index]?.task?.op==="primary" && posted[index]?.task?.id==="nas",JSON.stringify(posted[index]));
    });

    await check("a refreshed capacity revision rejects an open typed review",async()=>{
      await change();
      const index=posted.length;
      await click("pause",active);
      await change({capacity:{...baseline,revision:changedRevision}});
      expect(await evaluate('$("dlg").open'),"refresh closed an active review");
      expect(await type("Busy pool volume"),"typed field did not accept the original label");
      await evaluate('$("dlg-ok").click()');
      await sleep(120);
      expect(posted.length===index &&
        await evaluate('$("toast").textContent.includes("Repository capacity changed")'),"stale topology reached the request API");
    });

    await check("instant VM recovery space is visible on phones without offering it for backups",async()=>{
      await s("Emulation.setDeviceMetricsOverride",{width:390,height:844,deviceScaleFactor:1,mobile:true});
      try {
        const capacity={...baseline,volumes:[baseline.volumes[0]],usable_bytes:40*gib};
        const mount="/srv/airgap-scratch";
        await change({capacity,filesystems:[{mount,mounted:true,avail:248302714880,total:269427478528}]});
        const result=await evaluate(`(()=>{
          $("st-capacity-volumes").open=true;
          const panel=$("st-capacity"), recovery=$("st-recovery-space");
          return {text:recovery?.innerText,fit:document.documentElement.scrollWidth<=innerWidth,
            usable:panel.querySelector("dd").textContent,buttons:panel.querySelectorAll("[data-st-op]").length,
            candidates:!!panel.querySelector(".st-capacity-candidates")};
        })()`);
        expect(result.text?.includes("248.3 GB") && result.text.includes("269.4 GB") && result.text.includes(mount)
          && result.fit && result.usable==="42.9 GB" && !result.buttons && !result.candidates,JSON.stringify(result));
        await change({capacity,filesystems:[{mount,mounted:false,avail:0,total:0}]});
        expect(await evaluate('$("st-recovery-space").textContent.includes("Not mounted") && !$("st-recovery-space").querySelector("dd")'),
          "missing recovery mount showed a capacity measurement");
        await change({capacity,filesystems:[]});
        expect(await evaluate('!$("st-recovery-space")'),"unconfigured recovery space appeared");
      } finally {
        await s("Emulation.clearDeviceMetricsOverride");
      }
    });

    await check("missing pooled volumes and short history stay explicit on phones",async()=>{
      await s("Emulation.setDeviceMetricsOverride",{width:390,height:844,deviceScaleFactor:1,mobile:true});
      try {
        await change({history:false});
        expect(await evaluate('[...$("st-capacity").querySelectorAll("dt")].find(dt=>dt.textContent==="Capacity forecast").nextElementSibling.textContent==="Unknown"'),"short history produced a forecast");
        const missing={...baseline,volumes:baseline.volumes.map(v=>v.role==="paused"?
          {...v,available:false,free_bytes:null,total_bytes:null,reason:"Mount is offline"}:v)};
        await change({capacity:missing});
        const result=await evaluate(`(()=>{
          const panel=$("st-capacity"), disclosure=$("st-capacity-volumes");
          disclosure.open=true;
          return {
            fit:document.documentElement.scrollWidth<=innerWidth,
            summary:[...panel.querySelectorAll("dt")].find(dt=>dt.textContent==="Usable now").nextElementSibling.textContent==="Unknown",
            disabled:[...panel.querySelectorAll("[data-st-op]")].every(b=>b.disabled) &&
              document.querySelector('[data-st-op="primary"][data-st-id="nas"]').disabled,
            reason:panel.innerText.includes("Mount is offline")
          };
        })()`);
        expect(result.fit && result.summary && result.disabled && result.reason,JSON.stringify(result));
        await change({capacity:null});
        const unavailable=await evaluate('$("st-capacity").innerText.includes("Capacity information is unavailable")');
        expect(unavailable && pageErrors().length===errors,JSON.stringify({unavailable,errors:pageErrors().slice(errors)}));
      } finally {
        await s("Emulation.clearDeviceMetricsOverride");
      }
    });
  } finally {
    reset();
    await evaluate('for (const d of document.querySelectorAll("dialog[open]")) d.close(); load()');
  }
}
