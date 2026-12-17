// Recovery examples for the guide. Only the gallery server supplies these receipts.
import { checkedDryRun } from "./cleanroom.mjs";

export function recoveryExamples(now) {
  const plan="20261117T013000-000017",revision="20261117T014000-000018";
  return {
    cleanroom:{id:plan,revision,label:"Finance recovery drill",phase:"dry-run",
      dry_run:checkedDryRun(now),
      rows:[
        {state:"waiting",step:{id:"ledger",kind:"recover",after:[],selection:{destination:"410"}}},
        {state:"waiting",step:{id:"directory",kind:"directory",after:[],directory:{domain:"corp.example.test"}}},
        {state:"waiting",step:{id:"billing",kind:"recover",after:["ledger","directory"],selection:{destination:"411"}}}
      ]},
    directory:{
      preview:{plan:{forest:{dns_name:"corp.example.test"},targets:[
        {computer_name:"DC01",domain:"corp.example.test",hardware:"virtual",method:{kind:"seed"}},
        {computer_name:"DC03",domain:"corp.example.test",hardware:"virtual",method:{kind:"replica",source:"dc01.corp.example.test"}}
      ]}},
      review:{verified_domains:["corp.example.test"]}
    }
  };
}

// The controls read the same saved plan, location and point fields as a normal replica.
function preparedReplica() {
  const origin="20261116T210000-000011",recovery="20261116T210000-000012";
  const uid="a".repeat(20),operation="20261117T010000-000015";
  const sites=[
    {id:origin,label:"Main site",vms:[{id:"qemu:110",name:"Ledger"}]},
    {id:recovery,label:"Recovery site",vms:[]}
  ];
  const point={snapshot:"20261117-003000_native-"+"e".repeat(40),time:"2026-11-17T00:30:00Z",
    workload:{lineage:{source:origin,instance:"proxmox-main",object:"qemu:110",identity:uid}}};
  const plan={
    id:"20261116T224000-000014",revision:operation,label:"Ledger recovery",
    origin:{source:origin,instance:"proxmox-main",label:sites[0].label},
    recovery:{source:recovery,instance:"proxmox-recovery",label:sites[1].label},
    active:{side:"origin",guest:{vmid:"110",uid}},
    copies:[{operation,point,location:{side:"recovery",guest:{vmid:"210",uid:"b".repeat(20),owner:operation}}}],
    drills:[],fenced:[],pending:null
  };
  return {sites,plans:[plan]};
}

// Executed by Chromium. Provide local read responses for the record browser only.
// Nothing opens a real file, initiates an export, or calls a worker.
async function recordsExample(close = false) {
  const snapshot="20261117-010000_ledger",stage="20261117T015600-000019";
  const rows=[
    ["4126","Project materials","320.00","Approved"],
    ["4127","Site equipment","119.50","Pending review"],
    ["4128","Delivery","42.00","Approved"],
    ["4129","Parts","185.30","Pending review"]
  ].map((row,i)=>({key:String(i+1),cells:row.map((sample,k)=>({sample,storage:["integer","text","real","text"][k]}))}));
  const data=D, wait=runAndWait;
  try {
    D={...D,engine:{...D.engine,points:[{vm:"Ledger",run:"20261117-010000",time:D.now-3600,
      in_store:true,disks:["disk0"],snapshot}]}};
    runAndWait=async (action,options)=>{
      if (action.kind!=="application-recovery") throw new Error("Unexpected gallery action");
      if (action.task.op==="close" && action.task.stage===stage) return {state:"ok"};
      if (action.task.op==="stage") {
        options.onStart(stage);
        return {state:"ok",id:stage,recovery_point:{kind:"engine",key:snapshot},
          application:{stage,tables:["expenses","vendors"],has_wal:true,wal_commits:3}};
      }
      if (action.task.op!=="page") throw new Error("Only record previews are available");
      return {state:"ok",application:{stage,table:"expenses",page:{offset:0,more:false,columns:["id","description","amount","status"],rows}}};
    };
    if (close) return await closeApplicationRecovery();
    openGuestFiles(snapshot);
    await openApplicationRecovery("/data/ledger.sqlite");
    const choices=$("application-rows").querySelectorAll("input");
    choices[1].click();
    choices[3].click();
  } finally {
    runAndWait=wait;
    D=data;
  }
}

export async function recoveryViews({evaluate,sleep,paint,save,size}) {
  async function waitFor(ready) {
    for(let i=0;i<80;i++) {
      if(await evaluate(ready)) return;
      await sleep(40);
    }
    throw new Error("Recovery example did not load: "+ready);
  }
  async function panel(name,selector,ready) {
    await waitFor(ready);
    await evaluate("document.activeElement.blur()");
    await paint();
    const clip=await evaluate(`(() => {
      const node=document.querySelector(${JSON.stringify(selector)}), r=node.getBoundingClientRect();
      if(!r.width || !r.height || node.scrollWidth>node.clientWidth+1 ||
         node.scrollHeight>node.clientHeight+1) return null;
      const margin=["iv-forests","application-recovery"].includes(node.id) ? 12 : 0;
      return {x:Math.floor(r.left+scrollX)-margin,y:Math.floor(r.top+scrollY),
        width:Math.ceil(r.width)+2*margin,height:Math.ceil(r.height)};
    })()`);
    if (!clip) throw new Error("Clipped recovery guide: "+name);
    await save(name,clip);
  }

  await size(1280,1100);
  await evaluate(`go("inventory");$("iv-coverage").open=true;
    document.querySelector(".iv-forest").open=true`);
  await panel("forest-coverage","#iv-forests",
    '$("iv-forests").innerText.includes("History below objective") && $("iv-forests").innerText.includes("Unmapped")');
  await evaluate(`$("iv-coverage").open=false;
    D.infrastructure.replication=${JSON.stringify(preparedReplica())};$("iv-replication").click();`);
  await panel("replication","#ir-dialog",
    '$("ir-dialog").open && $("rp-details").innerText.includes("Start isolated drill")');
  await evaluate(`$("ir-dialog").close();go("restore");cleanroom.open("20261117T013000-000017","20261117T014000-000018")`);
  await panel("cleanroom","#cleanroom",
    '$("cleanroom-record").innerText.includes("Dry run verified") && $("cleanroom-record").innerText.includes("Request execution")');
  await size(1560,1100);
  await evaluate('$("cleanroom").open=false;go("home","engine");$("directory-plan").value="corp-recovery";$("directory-recovery-form").requestSubmit()');
  await panel("directory-review",'[data-card="options"] .ro:has(#directory-recovery-form)', '$("directory-recovery-status").innerText.includes("Replication verified")');
  await size(1280,1100);
  await evaluate("("+recordsExample.toString()+")()");
  await panel("sqlite-selection","#application-recovery",
    '$("application-selection").innerText==="2 selected" && !$("application-export").disabled');
  await evaluate("("+recordsExample.toString()+")(true)");
  await evaluate('go("inventory");scrollTo(0,0)');
  await evaluate(`ivNativeRecovery([{key:"table",platform:"cloud",name:"orders",source_label:"AWS · Retail",
    instance:"aws:111122223333:us-east-1",object:"cloud:01db247cd6f5836082bb3b810751846d",time:D.now-7200,bytes:1812,
    consistency:"provider-snapshot",origin:{format:"Provider snapshot receipt"},
    restore:{label:"AWS account 111122223333, us-east-1, DynamoDB tables under ddb-recovery-"},provider_check:{at:D.now-60,passed:true}}]);
    $("iv-native-restore").click();$("iv-native-destination").value="ddb-recovery-orders";`);
  await panel("dynamodb","#ir-dialog",
    '$("ir-dialog").open && $("iv-native-destination").checkValidity() && $("ir-dialog").innerText.includes("DynamoDB")');
  await evaluate('$("ir-dialog").close()');
}
