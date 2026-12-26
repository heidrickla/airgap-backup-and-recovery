export async function testNative({evaluate,check,expect,s,sleep,posted,pageErrors}, serve) {
  const snapshot="20261212-013500_native-"+"a".repeat(40);
  const vmSnapshot="20261212-014500_native-"+"c".repeat(40);
  const storagePoint="20261212-015500_native-"+"d".repeat(40);
  const serverPoint="20261212-020500_native-"+"e".repeat(40);
  let sourceVmid, sourceId, sourceObject;
  const instance="fixture-daemon";
  const object="a".repeat(64);
  const restore=serve(d=>{
    const source=d.infrastructure.sources.find(s=>s.platform==="docker");
    source.instance=instance;
    const target=source.objects[0];
    const vmware=d.infrastructure.sources.find(s=>s.platform==="esxi");
    const vm=vmware.objects.find(o=>o.kind==="vm");
    vmware.instance="fixture-vmware-host";
    const proxmox=d.infrastructure.sources.find(s=>s.platform==="proxmox");
    const stored=proxmox.objects.find(o=>o.kind==="vm");
    sourceId=proxmox.id;
    sourceObject=stored.id;
    sourceVmid=stored.id.split(":")[1];
    Object.assign(stored,{identity:"u".repeat(20),state:"running",selection:"coordinated-selection",
      job_type:"native",job_available:true,backup_type:"native",backup_token:"coordinated-backup",
      access:{assigned:"native",status:"ready",choices:[{id:"native",label:"Proxmox VE coordinated storage backup"}]}});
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
        restore:{label:"Recovery folder · Isolated recovery",revision:"vmware-restore-placement"}},
      {snapshot:storagePoint,time:"2026-12-12T01:55:00Z",bytes:33_500_000,name:stored.name,source:proxmox.id,source_label:proxmox.label,
        object:stored.id,identity:stored.identity,instance:proxmox.instance,platform:"proxmox",consistency:"quiesced",
        coordinated_storage:{disks:3,drivers:["ceph-rbd","lvm-thin","zfs"]},
        restore:{label:"Recovery pool on pve-lab",revision:"coordinated-destination"}},
      {snapshot:serverPoint,time:"2026-12-12T02:05:00Z",bytes:9e9,name:"web<1>",source:"web",source_label:"Web server",
        object:"server",identity:"f".repeat(64),instance:"f".repeat(64),platform:"server",consistency:"read-while-running",
        restore:{label:"A folder on this backup server",revision:"local"},
        server:{filesystems:[{mount:"/",kind:"ext4",read:"live",why:"unsupported",changed:2,vanished:1},{mount:"/srv",kind:"btrfs",read:"btrfs",changed:0,vanished:0}],
          changed:2,vanished:1,named:["/var/log/a.log"],left_out:[{mount:"/mnt/nas",why:"network"}],databases:["MySQL"]}}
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
    await check("manual cloud recovery shows only the checked point and suppresses stale details after failure",async()=>{
      await evaluate('load().then(()=>go("inventory"))');
      const results=await evaluate(`(()=>{
        const p={...ivNativePoints(D)[0],platform:"cloud",restore:null};
        const rows=[
          {kind:"cloud-sql",backup_id:"1700000000123",description:"airgap-ff"},
          {kind:"azure-files",snapshot:"2026-01-01T02:03:04.007Z",account:"testfiles"}
        ];
        ivNativeRecovery([rows[0],rows[1],rows[0]].map((recovery,i)=>({...p,key:String(i),provider_check:{at:D.now,passed:i<2,recovery}})));
        const result=[];
        for (const id of ["0","1","2"]) {
          $("iv-native-point").value=id;
          $("iv-native-point").onchange();
          result.push({text:$("iv-native-details").innerText,hidden:$("iv-native-restore").hidden});
        }
        $("ir-dialog").close();
        return result;
      })()`);
      const [sql,files,failed]=results.map(r=>r.text);
      expect(results.every(r=>r.hidden) && sql.includes("1700000000123") && sql.includes("airgap-ff") &&
        sql.includes("new private instance") && !sql.includes("recovery share") &&
        files.includes("02:03:04.007Z") && files.includes("testfiles") && files.includes("recovery share") && !files.includes("1700000000123") &&
        failed.includes("Check the provider snapshot") && !failed.includes("airgap-ff"),JSON.stringify(results));
    });
    await check("cloud recovery instructions stay bound to the verified point on a phone",async()=>{
      await s("Emulation.setDeviceMetricsOverride",{width:360,height:740,deviceScaleFactor:1,mobile:true});
      try {
        const results=await evaluate(`(()=>{
          const base={...ivNativePoints(D)[0],platform:"cloud",restore:null};
          const aws="aws:111122223333:us-east-1",azure="azure:"+"a".repeat(36)+":"+"b".repeat(36)+":eastus";
          const cases=[
            [aws,{kind:"aws-backup",vault:"lab-vault",recovery_point_arn:"arn:aws:backup:us-east-1:111122223333:recovery-point:"+"d".repeat(36)},"lab-vault"],
            [aws,{kind:"redshift",snapshot:"airgap-"+"a".repeat(32),serverless:true},"overwrites"],
            [aws,{kind:"redshift",snapshot:"airgap-"+"b".repeat(32),serverless:false},"new private cluster"],
            [azure,{kind:"azure-sql",server:"test-sql",database:"orders",backup_name:"a".repeat(36)+";123456789123456789;Hot"},";Hot"],
            [azure,{kind:"cosmos",instance_id:"c".repeat(36),restore_time:"2026-12-15T01:02:03.456Z"},"01:02:03.456Z"],
            ["gcp:example-shop:123456789012",{kind:"spanner",instance:"ledger-prod",backup:"airgap-"+"c".repeat(32)},"ledger-prod"]
          ];
          return cases.map(([instance,recovery,expected])=>{
            const p={...base,instance,time:Date.parse("2026-12-15T01:02:03.456Z")/1000,
              provider_check:{at:D.now,passed:true,recovery}};
            ivNativeRecovery([p]);
            const d=$("iv-native-details"),dialog=$("ir-dialog");
            const fits=dialog.scrollWidth<=dialog.clientWidth && d.scrollWidth<=d.clientWidth &&
              [...d.querySelectorAll("dd")].every(dd=>dd.scrollWidth<=dd.clientWidth);
            const shows=d.innerText.includes(expected) && d.innerText.includes("2026-12-15 01:02:03 UTC") &&
              $("iv-native-restore").hidden;
            dialog.close();
            const failed=ivManualRecovery({...p,provider_check:{...p.provider_check,passed:false}});
            return [recovery.kind,fits,shows,!JSON.stringify(failed).includes(expected),ivManualRecovery({...p,restore:{label:"auto"}}).length===0];
          });
        })()`);
        expect(results.every(([, ...checks])=>checks.every(Boolean)),JSON.stringify(results));
      } finally {
        await evaluate('if ($("ir-dialog").open) $("ir-dialog").close()');
        await s("Emulation.clearDeviceMetricsOverride");
      }
    });
    await check("a verified Azure Files account and UTC timestamp fit a phone without horizontal scrolling",async()=>{
      await s("Emulation.setDeviceMetricsOverride",{width:360,height:740,deviceScaleFactor:1,mobile:true});
      try {
        const ok=await evaluate(`(()=>{
          const p={...ivNativePoints(D)[0],platform:"cloud",instance:"azure:"+"a".repeat(36)+":"+"b".repeat(36)+":eastus",
            restore:null,provider_check:{at:D.now,passed:true,recovery:{kind:"azure-files",account:"testfiles",snapshot:"2026-11-17T00:00:00.1234567Z"}}};
          ivNativeRecovery([p]);
          const dialog=$("ir-dialog"), details=$("iv-native-details");
          return dialog.scrollWidth<=dialog.clientWidth && details.scrollWidth<=details.clientWidth &&
            ["Microsoft Azure","Subscription","Tenant","eastus","1234567Z"].every(label=>details.innerText.includes(label)) &&
            [...details.querySelectorAll("dd")].every(dd=>dd.scrollWidth<=dd.clientWidth);
        })()`);
        expect(ok,"Manual recovery details overflow a phone or omit the provider");
      } finally {
        await evaluate('$("ir-dialog").close()');
        await s("Emulation.clearDeviceMetricsOverride");
      }
    });
    await check("cloud and export recovery identify the account, billing and where data lives",async()=>{
      await evaluate('load().then(()=>go("inventory"))');
      const results=await evaluate(`(()=>{
        const result=[];
        for(const [platform,format] of [["cloud","application archive"],["export","mssql-bak"],["export","PostgreSQL custom archive"],["export","Kubernetes configuration and CSI snapshot references"]]){
          const p={...ivNativePoints(D)[0],platform,instance:"org/site/department",origin:{format}};
          ivNativeRecovery([p]);
          const facts=$("iv-native-details").innerText;
          const button=$("iv-native-restore").textContent;
          const verification=$("iv-native-verify").textContent;
          $("iv-native-restore").click();
          const instructions=$("ir-fields").innerText;
          let error="";
          if(platform==="cloud"){
            $("iv-native-destination").value="invalid.name";
            $("ir-ok").click();
            error=$("ir-error").textContent;
          }
          $("ir-dialog").close();
          result.push({facts,button,instructions,error,verification});
        }
        const stale={...ivNativePoints(D)[0],platform:"export",origin:{format:"legacy-export"},restore:null,
          restore_error:"The recovery point kind or format does not match its enrolled export. Check the original enrollment."};
        ivNativeRecovery([stale]);
        result.push({facts:$("iv-native-details").innerText,verify:!$("iv-native-verify").hidden,
          restore:!$("iv-native-restore").hidden});
        $("ir-dialog").close();
        return result;
      })()`);
      const [cloud,file,postgres,kubernetes,stale]=results;
      expect(cloud.facts.includes("org/site/department") && cloud.facts.includes("Encrypted receipt only") &&
        cloud.button==="Restore in cloud" && cloud.instructions.includes("incur charges") &&
        cloud.error.includes("lowercase"),JSON.stringify(cloud));
      expect(file.facts.includes("Encrypted data") && file.facts.includes("mssql-bak") &&
        file.instructions.includes("private staging") && !file.instructions.includes(".bundle") &&
        file.button==="Recover file",JSON.stringify(file));
      expect(postgres.facts.includes("Encrypted PostgreSQL schema and data") &&
        postgres.button==="Recover PostgreSQL archive" && postgres.verification==="Verify PostgreSQL archive" &&
        postgres.instructions.includes(".dump") && postgres.instructions.includes("isolated PostgreSQL"),
        JSON.stringify(postgres));
      expect(kubernetes.facts.includes("Volume recovery depends on the original provider snapshots") &&
        kubernetes.button==="Stage recovery files" && kubernetes.verification==="Verify stored configuration" &&
        kubernetes.instructions.includes(".json") && kubernetes.instructions.includes("original cluster, namespace and snapshots"),
        JSON.stringify(kubernetes));
      expect(stale.verify && !stale.restore && stale.facts.includes("Restore unavailable") &&
        stale.facts.includes("Check the original enrollment."),JSON.stringify(stale));
    });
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
          const fieldFits=input.offsetHeight>=38 && input.offsetWidth>=input.parentElement.clientWidth-1 &&
            input.getBoundingClientRect().right<=dialog.right;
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
          return {invalid,prompted,refused,fit:dialog.width<=innerWidth && fieldFits};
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
    await check("a server's backup opens its folders, downloads a file and restores to a folder",async()=>{
      const point=serverPoint;
      await evaluate('load()');
      await evaluate(`(()=>{
        window.serverSaved={run:runAndWait,view:{...W,sel:{...W.sel}}};
        window.serverAsked=[];
        window.serverAnswer=(action,id)=>({id,kind:action.kind,state:"ok",message:"Done",recovery_point:{kind:"native",key:"${point}"},
          ...(action.task.op==="fetch" ? {download:"other.file"} : {listing:{snapshot:"${point}",disk:"files",path:action.task.path,truncated:false,
            entries:[{name:"etc",kind:"d",size:0,mtime:1,target:null,lossy:false},{name:"app.db",kind:"f",size:12,mtime:1,target:null,lossy:false}]}})});
        runAndWait=async(action,options)=>{serverAsked.push(action);options.onStart("r1");return serverAnswer(action,"r1");};
      })()`);
      try {
        const facts=await evaluate(`(()=>{
          ivNativeRecovery(ivNativePoints(D).filter(p=>p.server));
          const result={text:$("iv-native-details").innerText,browse:!$("iv-native-files").hidden,restore:$("iv-native-restore").textContent};
          $("iv-native-files").click();
          return {...result,open:$("gb-open").textContent,disk:$("gb-disk").selectedOptions[0].textContent,view:W.view};
        })()`);
        for (const part of ["Read while running","/srv (Btrfs snapshot)","/mnt/nas (on the network","3 files, such as /var/log/a.log","MySQL"])
          expect(facts.text.includes(part),part+" in "+facts.text);
        expect(facts.browse && facts.restore==="Restore all files" && facts.open==="Browse files" && facts.disk==="All files" && facts.view==="restore",JSON.stringify(facts));
        const list=await evaluate(`(async()=>{
          const text=$("gb-list").innerText;
          await readGuest("/app.db","fetch");
          return {text,records:!!document.querySelector("[data-gb-records]"),status:$("gb-status").textContent,asked:serverAsked};
        })()`);
        expect(list.text.includes("app.db") && !list.records && list.status.includes("No matching download") &&
          JSON.stringify(list.asked)===JSON.stringify([
            {kind:"native-recovery",task:{op:"browse",snapshot:point,path:"/"}},
            {kind:"native-recovery",task:{op:"fetch",snapshot:point,path:"/app.db"}}]),JSON.stringify(list));
        const wrong=await evaluate(`(async()=>{
          const good=serverAnswer;
          serverAnswer=(...a)=>({...good(...a),recovery_point:{kind:"native",key:"another"}});
          await readGuest("/etc");
          return $("gb-status").textContent;
        })()`);
        expect(wrong.includes("recovery point changed"),wrong);
        const start=posted.length;
        const errors=await evaluate(`(()=>{
          ivNativeRecovery(ivNativePoints(D).filter(p=>p.server));
          $("iv-native-restore").click();
          const seen=[];
          for (const bad of ["restore","/","/a/../b","/a/"]) {
            $("iv-native-destination").value=bad;
            $("ir-ok").click();
            seen.push($("ir-error").textContent);
          }
          $("iv-native-destination").value="/srv/restore";
          $("ir-ok").click();
          $("dlg-in").value="/srv/restore";
          $("dlg-in").dispatchEvent(new Event("input"));
          $("dlg-ok").click();
          return seen;
        })()`);
        const end=Date.now()+2200;
        while (!posted[start] && Date.now()<end) await sleep(25);
        expect(errors.every(e=>e.includes("full path")) && posted[start]?.confirm==="/srv/restore" &&
          posted[start].task.destination==="/srv/restore" && posted[start].task.revision==="local",JSON.stringify([errors,posted[start]]));
      } finally {
        await evaluate('runAndWait=serverSaved.run;clearGuestFiles();Object.assign(W,serverSaved.view);go("home","summary")');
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
    await check("coordinated backup dispatches the exact Proxmox VM from Inventory",async()=>{
      await evaluate('load().then(()=>go("inventory"))');
      const start=posted.length;
      await evaluate(`(()=>{
        ivNavigate(${JSON.stringify(sourceId)});
        document.querySelector('#iv-detail [data-iv="backup"]').click();
        $("dlg-ok").click();
      })()`);
      const end=Date.now()+2200;
      while (!posted[start] && Date.now()<end) await sleep(25);
      const action=posted[start];
      expect(action?.kind==="inventory-backup" && action.source===sourceId &&
        action.object===sourceObject && action.selection==="coordinated-backup",JSON.stringify(action));
    });
    await check("coordinated VM recovery shows every disk and restores only to a different VMID",async()=>{
      await evaluate('load().then(()=>go("inventory"))');
      const start=posted.length;
      await s("Emulation.setDeviceMetricsOverride",{width:390,height:844,deviceScaleFactor:1,mobile:true});
      try {
        const view=await evaluate(`(()=>{
          $("iv-native").focus();
          $("iv-native").click();
          const selector=$("iv-native-point");
          const keyboard=document.activeElement===selector && selector.labels.length>0;
          selector.value="${storagePoint}";
          selector.dispatchEvent(new Event("change"));
          const facts=$("iv-native-details").innerText;
          const fit=$("ir-dialog").getBoundingClientRect().width<=innerWidth;
          $("iv-native-restore").click();
          $("iv-native-destination").value=${JSON.stringify(sourceVmid)};
          $("ir-ok").click();
          const refused=Boolean($("ir-error").textContent);
          $("iv-native-destination").value="190321";
          $("ir-ok").click();
          const isolated=$("dlg-b").innerText.includes("Recovery pool on pve-lab");
          $("dlg-in").value="190321";
          $("dlg-in").dispatchEvent(new Event("input"));
          $("dlg-ok").click();
          return {keyboard,fit,facts,refused,isolated};
        })()`);
        const end=Date.now()+2200;
        while (!posted[start] && Date.now()<end) await sleep(25);
        const action=posted[start];
        expect(view.keyboard && view.fit && view.refused && view.isolated &&
          view.facts.includes("Coordinated storage snapshots") && view.facts.includes("Guest filesystems quiesced") &&
          view.facts.includes("Captured disks\n3") && view.facts.includes("Ceph RBD, LVM-thin, ZFS"),JSON.stringify(view));
        expect(action?.task?.op==="restore" && action.confirm==="190321" &&
          action.task.snapshot===storagePoint && action.task.revision==="coordinated-destination",JSON.stringify(action));
      } finally {
        await s("Emulation.clearDeviceMetricsOverride");
      }
    });
  } finally {
    restore();
    await evaluate('for (const d of document.querySelectorAll("dialog[open]")) d.close(); load()');
  }
}
