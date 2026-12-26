// "Back up a system": the page against answers the console itself composed (console/src/jobs/
// protect/tests.rs), with a small stand-in for the requests that connect systems and places.
import fs from "node:fs";

const PRINT = "SHA256:"+"k".repeat(43);
const NEW_SYSTEM = {source:"20261225T100000-abcdef",object:"server",name:"nas-lab",kind:"Server",from:"nas-lab",address:"nas-lab.example.test",
  running:true,bytes:null,note:null,connections:["sys-0a1b2c3d"],ready:true,missing:null,job:null,in_jobs:[]};
const NEW_PLACE = {id:"dst-0a1b2c3d",name:"Backup disk",kind:"disk",role:"working",free_bytes:931e9};
const SPARE = {id:"dst-0000000b",name:"Office NAS",kind:"share",instead_of:"NAS",uncopied:2,open:"Restored files are not encrypted there."};
const DISKS = [
  {identity:"wwn-1",device:"/dev/sdb",model:"Samsung SSD 870",size:1e12,state:"empty",reason:"Nothing was found on it.",filesystem:null,label:null,mounted_at:null,free:null,can_format:true,can_use:false},
  {identity:"wwn-2",device:"/dev/sda",model:"Boot disk",size:25e10,state:"in-use",reason:"This server runs from it.",filesystem:null,label:null,mounted_at:null,free:null,can_format:false,can_use:false},
];

export function startFixture(file) {
  if (!file) return null;
  const text = fs.readFileSync(file,"utf8");
  let docs = JSON.parse(text);
  const f = {docs, connects:[], logins:[], answers:[], protects:[], plans:[], actions:new Map(), wrongPassword:false};
  let n = 0;
  f.reset = (empty=false)=>{
    f.empty = empty; f.systems = []; f.places = []; f.run = null; f.job = null; f.wrongPassword = false; f.revision = "r1"; f.many = false; f.gone = []; f.away = {}; f.left = ""; f.none = false; f.identity = null; f.uses = {}; f.open = []; f.runs = {}; f.lost = false; f.unlisted = false;
    for (const list of [f.connects,f.logins,f.answers,f.protects,f.plans]) list.length = 0;
    f.actions.clear();
  };
  f.reset();
  f.start = ()=>({...docs.start, revision:f.revision,
    connected:f.connected(), open:f.open,
    systems:[...(f.empty ? [] : docs.start.systems.map(s=>({...s,...f.runs[s.name]}))),...f.systems], destinations:[...(f.empty ? [] : docs.start.destinations),...f.places,...(f.lost ? [{...SPARE,role:"other",beside:"NAS",issue:null,free_bytes:null}] : [])]});
  // What the guide shows: the console's own answers for a server that keeps its backups on a disk,
  // with one Linux server that is read over its login.
  f.guide = ()=>{
    f.reset();
    docs = JSON.parse(text.replace(/\bNAS\b/g,"Backup disk"));
    docs.start.destinations[0].kind = "disk";
    docs.start.systems = docs.start.systems.filter(x=>["web01","mail01","Office PC"].includes(x.name));
    const server = docs.start.systems.find(x=>x.name==="web01");
    Object.assign(server,{kind:"Server",from:"web01",address:"web01.example.test"});
    const [name,plan] = Object.entries(docs.plans).find(([k,p])=>p.system.name==="web01" && k.includes("|nas|") && k.endsWith("|native"));
    docs.plans[name.split("|").slice(0,3).join("|")+"|"] = {...plan,alternatives:[],system:{...plan.system,kind:"Server"}};
  };
  f.connected = ()=>{
    const {systems,places} = docs.start.connected, left = c=>!f.gone.includes(c.id);
    return f.empty ? {systems:f.systems.length ? [{id:"sys-0a1b2c3d",name:"nas-lab",kind:"linux",address:"nas-lab.example.test",often_off:false,program:false}] : [],places:[]} :
      {systems:systems.filter(left).map(c=>({...c,...f.away[c.id],jobs:f.uses[c.id] || []})),places:[...places,...(f.lost ? [SPARE] : [])].filter(left)};
  };
  f.plan = q=>{
    const key = [q.get("source"),q.get("object"),q.get("destination"),q.get("method")].join("|");
    const known = docs.plans[key];
    const base = known || docs.plans[Object.keys(docs.plans).find(k=>k.endsWith("|nas|") && docs.plans[k].method.method==="engine")];
    const plan = structuredClone(base);
    if (!known) {
      const place = f.places.find(p=>p.id===q.get("destination"));
      plan.system = {...plan.system,source:q.get("source"),object:q.get("object"),name:NEW_SYSTEM.name};
      plan.copies = place ? [place.name] : [];
      plan.ready = !!place;
    }
    if (f.job) plan.job = {...f.job,run:f.run};
    if (f.lost) plan.steps.push({state:"note",text:"If NAS is gone for good, Airgap can go on with the copy on Office NAS.",run:"use-copy"});
    return plan;
  };
  const asks = {"add-system":["password"],"list-shares":["password"],"use-share":["password"],"add-b2":["key_id","application_key"],
    "remove-system":["username","password"],"remove-program":["username","password"],"update-program":["username","password"],"install-program":["username","password","key_id","application_key"]};
  const label = {username:"User name",password:"Password",private_key:"Private key",key_id:"Key ID",application_key:"Application key"};
  f.route = (req,res,url,send)=>{
    const json = (body,code=200)=>send(code,"application/json",JSON.stringify(body));
    if (url.pathname==="/api/start") return json(f.start()), true;
    if (url.pathname==="/api/plan") { f.plans.push(url.search); return json(f.plan(url.searchParams)), true; }
    const [, , , id, part] = url.pathname.split("/");
    const action = url.pathname.startsWith("/api/actions/") && f.actions.get(id);
    if (!action) return false;
    if (part==="log") return send(200,"text/plain",f.installing ? "Checking the address.\nInstalling what this server needs for it: cifs-utils, smbclient.\n" : "Checking the address.\n"), true;
    if (part==="secret") {
      let body = "";
      req.on("data",c=>{body+=c;});
      // The rules of console/src/connect/secret.rs: a refusal leaves the question open.
      req.on("end",()=>{
        const sent = JSON.parse(body), {question} = action;
        f.answers.push(sent);
        if (!question) return json({accepted:false,error:"This step is no longer waiting for a login. Start it again."},409);
        const names = Object.keys(sent.fields || {}).join();
        if (sent.question!==question.id || (!sent.cancel && (names!==question.fields.map(x=>x.name).join() || sent.accept!==question.identity?.fingerprint || f.refuse))) {
          const error = f.refuse || "That does not answer this question.";
          f.refuse = "";
          return json({accepted:false,error},400);
        }
        if (sent.cancel) action.stopped = true; else { f.logins.push(sent); action.done = [...(action.done || []),question.id]; }
        action.question = null;
        json({accepted:true});
      });
      return true;
    }
    if (action.kind==="protect") return json({id,state:"ok",message:"Started"}), true;
    const {task} = action, byKey = task.address?.startsWith("keys");
    const needs = task.protocol==="nfs" ? null : byKey && task.op==="add-system" ? ["private_key","password"] : asks[task.op];
    if (task.revision && task.revision!==f.revision) return json({id,state:"failed",message:"The systems or destinations changed meanwhile. Refresh the page and try again."}), true;
    if (action.stopped) return json({id,state:"failed",message:"You stopped this. Start it again when you are ready."}), true;
    // A step asks for a login, and then for the identity the test set, each with an id of its own.
    const questions = [...(needs ? [{prompt:byKey ? "This server lets people in only with a key." : "Login",
      fields:needs.map(name=>({name,label:label[name],...(name==="private_key" && {lines:true})}))}] : []),
      ...(needs && f.identity ? [f.identity] : [])].map((q,i)=>({...q,id:`${id}-q${i}`,until:0}));
    const next = questions.find(q=>!action.done?.includes(q.id));
    if (next && !action.late) { action.question = next; return json({id,state:"running",awaiting_secret:next}), true; }
    if (needs && f.installing) return json({id,state:"running"}), true;
    if (f.unlisted && task.op==="list-shares") return json({id,state:"failed",message:`${task.address} does not list its NFS folders.`}), true;
    if (needs && f.wrongPassword) return json({id,state:"failed",message:"nas-lab.example.test did not accept that password. Type it again."}), true;
    const connect = {
      look:()=>({address:task.address,found:task.address.startsWith("nothing") ? [] : [{kind:task.address.startsWith("vc") ? "vcenter" : "linux",fingerprint:PRINT}]}),
      "list-disks":()=>({disks:DISKS}),
      "list-shares":()=>({shares:["backups","media"].map((name,i)=>({name:(task.protocol==="nfs" ? "/export/" : "")+name,comment:i ? "" : "Backup space"})),warnings:[]}),
      "add-system":()=>{ f.systems = f.none ? [] : f.many ? ["a","b","c"].map(n=>({...NEW_SYSTEM,object:n,name:"vm-"+n})) : [NEW_SYSTEM]; 
        return {id:"sys-0a1b2c3d",notes:f.many ? ["The password of its account expires after 90 days."] : []}; },
    }[task.op];
    if (connect) return json({id,state:"ok",message:"Connected.",connect:connect()}), true;
    const change = {
      "mark-system":()=>{ f.away[task.id] = {often_off:task.often_off}; return "Saved."; },
      "install-program":()=>{ f.away[task.id] = {program:true}; return "The program is installed and has reported."; },
      "update-program":()=>"The program is up to date.",
      "remove-program":()=>{ f.away[task.id] = {program:false}; return "The program is removed."; },
      "remove-system":()=>{ f.gone.push(task.id); return "It is removed. Its backups are kept."+f.left; },
      "use-copy":()=>{ f.lost = false; return "Airgap now works from Office NAS. 3 backups there can be restored, and new backups go there."; },
      "remove-destination":()=>{ f.gone.push(task.id); return "Offsite is removed. The copies in it stay there."; },
    }[task.op];
    if (change) return json({id,state:"ok",message:change(),connect:{id:task.id}}), true;
    f.places = [{...NEW_PLACE,name:task.name}];
    return json({id,state:"ok",message:"It is ready for backups.",connect:{id:NEW_PLACE.id}}), true;
  };
  f.action = action=>{
    if (action.kind!=="connect" && action.kind!=="protect") return null;
    const id = `20261225T1000${String(n++%60).padStart(2,"0")}-${"abcdef"}`;
    f.actions.set(id,{...action});
    f.last = id;
    if (action.kind==="connect") f.connects.push(action.task);
    else {
      f.protects.push(action);
      f.job = {id:"airgap-job@0123456789abcdef",name:"Backup of web01",schedule:action.schedule,enabled:!!action.schedule,next:action.schedule?"Sat 2026-12-26 08:00:00 UTC":null};
      f.run = {state:"running",started:Math.floor(Date.now()/1000)-60,batch:1,finished:null,message:null,stored_bytes:12e8};
    }
    return id;
  };
  f.finish = (state="done",message="Saved and checked.")=>{
    f.run = {...f.run,state,finished:Math.floor(Date.now()/1000),message,stored_bytes:null};
  };
  return f;
}

export async function testStart({check,expect,evaluate,s,sleep,centre,click}, fixture) {
  if (!fixture) return;
  const until = async (condition,what=condition)=>{
    for (let i=0;i<200;i++) {
      if (await evaluate(`!!(${condition})`)) return;
      await sleep(50);
    }
    throw new Error("The page did not get there: "+what+" / "+await evaluate('$("v-start").innerText.slice(0,900)'));
  };
  const open = async empty=>{
    fixture.reset(empty);
    await evaluate(`(()=>{ clearTimeout(BU.timer); Object.assign(BU,{data:null,error:"",system:"",place:"",method:"",schedule:undefined,plan:null,planError:"",run:null,how:false,starting:false,loaded:-Infinity,adding:{system:false,place:false}});
      for (const part of ["manage-system","manage-place","setup"]) buClear($("bu-"+part)); BU.installing=false; document.querySelectorAll(".bu-own").forEach(d=>{d.open=false;});
      buOpenSystem(); buOpenPlace(); $("bu-said-system").replaceChildren(); $("bu-said-place").replaceChildren(); $("bu-search").value=""; go("home","summary"); go("start"); })()`);
    await until("BU.data");
  };
  const press = async selector=>{ const p = await centre(selector); expect(p,"missing "+selector); await click(p.x,p.y); };
  const fill = (id,value)=>evaluate(`(()=>{const e=$(${JSON.stringify(id)});e.value=${JSON.stringify(value)};e.dispatchEvent(new Event("input",{bubbles:true}));})()`);
  const key = async (code,windowsVirtualKeyCode,text)=>{
    for (const type of ["keyDown","keyUp"]) await s("Input.dispatchKeyEvent",{type,key:code,code,windowsVirtualKeyCode,text:type==="keyDown"?text:undefined});
    await sleep(60);
  };
  const choose = name=>evaluate(`[...document.querySelectorAll("#bu-systems label")].find(l=>l.querySelector("b").textContent===${JSON.stringify(name)}).querySelector("input").click()`);

  // The page asks about a running step every second or so. Here its clock runs five times as fast.
  await evaluate("window.realTimeout=setTimeout, window.setTimeout=(run,ms,...rest)=>realTimeout(run,ms/5,...rest), 0");

  await check("The page fills itself the first time it is opened, however young the tab is",async()=>{
    await evaluate(`go("start")`);
    await until("BU.data && document.querySelector('#bu-systems input')");
  });

  await check("Back up opens one page with what, where and one button, and the VMware options stay reachable",async()=>{
    await open();
    const seen = await evaluate(`({nav:$("nav-start").textContent.trim(),current:$("nav-start").getAttribute("aria-current"),title:$("bu-title").textContent,
      off:$("bu-plan").querySelector(".bu-go").disabled,links:$("bu-vmware").hash,shown:!$("bu-vmware").hidden})`);
    expect(seen.nav==="Back up" && seen.current==="page" && seen.title==="Back up a system" && seen.off && seen.shown && seen.links==="#/protect",JSON.stringify(seen));
    await press("#bu-vmware");
    const old = await evaluate(`({view:W.view,shown:!$("pane-protect").hidden,nav:$("nav-start").getAttribute("aria-current")})`);
    expect(old.view==="protect" && old.shown && old.nav==="page",JSON.stringify(old));
  });

  await check("A keyboard chooses a system and a place, and the plan explains itself in plain words",async()=>{
    await open();
    await evaluate(`document.querySelector("#bu-systems input").focus()`);
    await key(" ",32," ");
    await until("BU.plan || BU.system");
    await choose("web01");
    await evaluate(`document.querySelector("#bu-places input").focus()`);
    await key(" ",32," ");
    await until(`BU.plan?.destination && $("bu-go")`);
    const seen = await evaluate(`({text:$("bu-plan").innerText,visible:$("v-start").innerText,ready:!$("bu-go").disabled,how:$("bu-how").open,focus:document.activeElement.name})`);
    expect(seen.ready && !seen.how && seen.focus==="bu-place",JSON.stringify(seen));
    for (const part of ["Copy of the whole VM","Nothing is installed on this server","NAS","every night at","One copy for each of the last 7 days","network drives"])
      expect(seen.text.includes(part),part+" is missing from "+seen.text);
    for (const word of ["CBT","RPO","prefix","connection ID","primary","profile","forced command","engine"])
      expect(!new RegExp("\\b"+word+"\\b","i").test(seen.visible),word+" is on the page");
  });

  await check("A Backblaze B2 place shows both copies, and says when the second one is not there yet",async()=>{
    await evaluate(`BU.place="dst-0000000c",buPlan()`);
    await until(`BU.plan?.destination?.id==="dst-0000000c" && $("bu-go")`);
    const plan = await evaluate(`({text:$("bu-plan").innerText,ready:!$("bu-go").disabled})`);
    expect(plan.ready && plan.text.includes("First NAS, then a copy in Offsite.") && plan.text.includes("Each backup is copied to Offsite when it finishes."),JSON.stringify(plan));
    await press("#bu-go");
    await until(`BU.run?.state==="running" && BU.run.seen`);
    expect(fixture.protects.at(-1).destination==="dst-0000000c",JSON.stringify(fixture.protects));
    const copy = async (state,message="",locked_until=null)=>{
      fixture.finish(); fixture.run.copies = [{destination:"dst-0000000c",name:"Offsite",state,message,locked_until}];
      await evaluate("buPlan()");
    };
    await copy("copying");
    await until(`$("bu-plan").innerText.includes("NAS. The copy to Offsite is being made.")`);
    await copy("failed","The key does not work.");
    await until(`$("bu-plan").innerText.includes("The copy to Offsite failed. The key does not work.")`);
    await copy("copied");
    await until(`$("bu-plan").innerText.includes("NAS and Offsite.")`);
    await copy("absent","This backup was not sent there.");
    await until(`$("bu-plan").innerText.includes("NAS. Offsite does not have it. This backup was not sent there.")`);
    await copy("copied","",1800000000);
    await until(`$("bu-plan").innerText.includes("NAS and Offsite. Nobody can delete the copy in Offsite before 15 Jan 2027.")`);
    await open(); await choose("web01"); await evaluate(`BU.place="nas",buPlan()`);
    await until(`BU.plan?.destination?.id==="nas" && $("bu-go")`);
  });

  await check("Another way to back up is offered under Change how, with its technical name",async()=>{
    await press("#bu-how summary");
    const ways = await evaluate(`[...document.querySelectorAll("[name=bu-method]")].map(i=>[i.checked,i.closest("label").innerText])`);
    expect(ways.length===2 && ways[0][0] && ways[0][1].includes("(CBT)") && ways[1][1].includes("Files"),JSON.stringify(ways));
    await evaluate(`document.querySelectorAll("[name=bu-method]")[1].click()`);
    await until(`BU.plan.method.method==="native" && $("bu-how").open`);
    expect((await evaluate(`$("bu-plan").innerText`)).includes("limited login of its own"),"the login it adds is not named");
  });

  await check("A program on the server is something Airgap installs, never the person",async()=>{
    await open();
    await choose("edge01");
    await evaluate(`BU.place="nas",buPlan()`);
    await until(`BU.plan && $("bu-plan").innerText.includes("straight to Backblaze B2")`);
    expect(await evaluate(`!$("bu-install") && !$("bu-go")`),"a place the program cannot use was accepted");
    await evaluate(`BU.place="dst-0000000c",buPlan()`);
    await until(`$("bu-install")`);
    const text = await evaluate(`$("bu-plan").innerText`);
    expect(text.includes("Airgap installs its backup program on edge01, because this computer is often off") && !/every night/.test(text),text);
    await press("#bu-install");
    await until(`document.querySelectorAll("#bu-setup .bu-ask input").length===4`);
    expect(await evaluate(`$("bu-install").disabled && document.activeElement===$("bu-ask-0")`),"Install can be pressed twice");
    for (let i=0;i<4;i++) await fill("bu-ask-"+i,"typed-"+i);
    await press("#bu-setup .bu-ask [type=submit]");
    await until(`$("bu-setup").innerText.includes("has reported")`);
    const task = fixture.connects.at(-1);
    expect(task.op==="install-program" && task.id==="sys-0000000e" && task.destination==="dst-0000000c" && task.revision==="r1" && !JSON.stringify(task).includes("typed-"),JSON.stringify(task));
    expect(Object.keys(fixture.logins.at(-1).fields).join()==="username,password,key_id,application_key","a field of the question was lost");
  });

  await check("A computer that backs itself up says so and has nothing to press",async()=>{
    await open();
    expect((await evaluate(`$("bu-systems").innerText`)).includes("Backs itself up"),"the list does not say it");
    await choose("laptop");
    await until(`BU.plan?.method?.by_itself`);
    const text = await evaluate(`$("bu-plan").innerText`);
    expect(text.includes("sends its backups to Offsite every day") && await evaluate(`!$("bu-go") && !$("bu-often")`),text);
  });

  await check("A connected server is marked as often off, and removed after its name was typed and with a login",async()=>{
    await open();
    await press("#bu-own-system summary");
    await press('[data-bu-own="sys-1a2b3c4d"]');
    await until(`document.activeElement.id==="bu-away"`);
    await press("#bu-away");
    await until(`$("bu-manage-system").innerText==="Saved."`);
    expect(fixture.connects.at(-1).op==="mark-system" && fixture.connects.at(-1).often_off===true,JSON.stringify(fixture.connects));
    // While the program is on it, the mark cannot be taken away.
    await press('[data-bu-own="sys-0000000f"]');
    expect(await evaluate(`$("bu-away").disabled && !!document.querySelector("[value=remove-program]")`),"the program is not named");
    await press('[data-bu-own="sys-1a2b3c4d"]');
    const n = fixture.connects.length;
    await fill("bu-remove-system","web0");
    await press('#bu-manage-system [value="remove-system"]');
    expect(fixture.connects.length===n && (await evaluate(`$("bu-manage-system").innerText`)).includes("Type web01 to confirm."),"a wrong name was accepted");
    fixture.left = " Its user may still be there.";
    await fill("bu-remove-system","web01");
    await press('#bu-manage-system [value="remove-system"]');
    await until(`document.querySelectorAll("#bu-manage-system .bu-ask input").length===2`);
    await fill("bu-ask-0","root"); await fill("bu-ask-1","typed-away");
    await press("#bu-manage-system .bu-ask [type=submit]");
    await until(`$("bu-manage-system").innerText.includes("may still be there")`);
    const task = fixture.connects.at(-1);
    expect(task.op==="remove-system" && task.confirm==="web01" && !JSON.stringify(task).includes("typed-") && fixture.logins.at(-1).fields.username==="root",JSON.stringify(task));
    await until(`!document.querySelector('[data-bu-own="sys-1a2b3c4d"]')`);
    expect(await evaluate(`document.activeElement===document.querySelector("#bu-manage-system .bu-line")`),"the focus was lost");
  });

  await check("A question the server closed goes away, and the page shows what was done without an answer",async()=>{
    await open();
    const n = fixture.logins.length;
    await press("#bu-own-system summary");
    await press('[data-bu-own="sys-0000000e"]');
    await until(`!!$("bu-remove-system")`);
    await fill("bu-remove-system","edge01");
    await press('#bu-manage-system [value="remove-system"]');
    await until(`document.querySelector("#bu-manage-system .bu-ask")`);
    await fill("bu-ask-1","typed-late");
    fixture.actions.get(fixture.last).late = true;
    await until(`$("bu-manage-system").innerText.includes("Its backups are kept.")`);
    expect(fixture.answers.length===n && fixture.logins.length===n && await evaluate(`!document.querySelector(".bu-ask")`),"an empty answer was sent, or the question stayed");
  });

  await check("A destination is removed without a login, and the answer stays when the list is empty",async()=>{
    await press("#bu-own-place summary");
    await press('[data-bu-own="dst-0000000c"]');
    await until(`document.activeElement.id==="bu-remove-place"`);
    expect((await evaluate(`$("bu-manage-place").innerText`)).includes("still bills them"),"what stays is not said");
    await fill("bu-remove-place","Offsite");
    await press('#bu-manage-place [value="remove-destination"]');
    await until(`$("bu-manage-place").innerText.includes("stay there") && !document.querySelector("#bu-own-place li")`);
    expect(await evaluate(`!$("bu-own-place").hidden`),"the answer vanished");
  });

  await check("A copy on a second place replaces a lost first one, after its name is typed",async()=>{
    await open();
    fixture.lost = true;
    await evaluate("buLoad()");
    await until(`document.querySelector('[data-bu-own="dst-0000000b"]')`);
    await press("#bu-own-place summary");
    await until(`$("bu-own-place-list").innerText.includes("Use its copy or remove")`);
    await press('[data-bu-own="dst-0000000b"]');
    await until(`document.activeElement.id==="bu-use-copy-name"`);
    const said = await evaluate(`$("bu-manage-place").innerText`);
    for (const part of ["NAS cannot be used right now","2 backups were not copied yet","Nothing on NAS is changed","Restored files are not encrypted there."]) expect(said.includes(part),part+" is missing from "+said);
    expect(await evaluate(`!$("bu-remove-place").checkVisibility()`),"removing it is asked beside using its copy");
    const n = fixture.connects.length;
    await fill("bu-use-copy-name","NAS");
    await press('#bu-manage-place [value="use-copy"]');
    await until(`$("bu-manage-place").innerText.includes("Type Office NAS to confirm.")`);
    expect(fixture.connects.length===n,"it started without the right name");
    // The plan's own button leads to the same question.
    await choose("web01");
    await evaluate(`$("bu-own-place").open=false, BU.place="dst-0000000b", buPlan()`);
    await press("#bu-use-copy");
    await until(`$("bu-own-place").open && document.activeElement.id==="bu-use-copy-name"`);
    await fill("bu-use-copy-name","Office NAS");
    await press('#bu-manage-place [value="use-copy"]');
    await until(`$("bu-manage-place").innerText.includes("Airgap now works from Office NAS.")`);
    const task = fixture.connects.at(-1);
    expect(task.op==="use-copy" && task.id==="dst-0000000b" && task.confirm==="Office NAS" && task.revision==="r1",JSON.stringify(task));
  });

  await check("What is needed first is said with what to do, and the button waits",async()=>{
    await open();
    await choose("files01");
    await evaluate(`BU.place="nas",buPlan()`);
    await until(`BU.plan && $("bu-go")`);
    const seen = await evaluate(`({off:$("bu-go").disabled,step:document.querySelector(".bu-steps li").innerText})`);
    expect(seen.off && seen.step.includes("Needed first") && seen.step.includes("Choose Add a system"),JSON.stringify(seen));
  });

  await check("The schedule can be changed on the page and travels with the request",async()=>{
    await open();
    await choose("web01");
    await evaluate(`BU.place="nas",buPlan()`);
    await until(`BU.plan?.ready && $("bu-often")`);
    await evaluate(`(()=>{ $("bu-often").value="weekly"; $("bu-often").dispatchEvent(new Event("change",{bubbles:true})); $("bu-day").value="3"; $("bu-day").dispatchEvent(new Event("change",{bubbles:true}));
      $("bu-time").value="21:30"; $("bu-time").dispatchEvent(new Event("change",{bubbles:true})); })()`);
    expect((await evaluate(`$("bu-plan").innerText`)).includes("every Wednesday at 21:30"),"the plan does not say the new time");
    await press("#bu-go");
    await until(`BU.run?.state==="running" && BU.run.started`);
    const [sent] = fixture.protects;
    expect(fixture.protects.length===1 && sent.schedule.days.join()==="3" && sent.schedule.time==="21:30" && sent.method.endsWith("|engine") && sent.revision,JSON.stringify(sent));
  });

  await check("The first backup shows a rough time left and ends with what is protected and a file to try",async()=>{
    const running = await evaluate(`({text:$("bu-plan").innerText,form:$("bu-form").hidden,bar:document.querySelector("#bu-plan progress").value,live:$("bu-live").textContent})`);
    expect(running.form && running.text.includes("Backing up web01") && /At most about \d+ minutes left/.test(running.text) && running.text.includes("1.2 GB written") && running.bar>0 && running.live==="The backup is running.",JSON.stringify(running));
    fixture.finish();
    await evaluate("buPlan()");
    await until(`BU.run?.state==="done"`);
    const done = await evaluate(`({text:$("bu-plan").innerText,live:$("bu-live").textContent})`);
    for (const part of ["web01 is backed up","The whole machine.","Next backup","every Wednesday","Try getting a file back"])
      expect(done.text.toLowerCase().includes(part.toLowerCase()),part+" is missing from "+done.text);
    expect(done.live==="The backup is done.",done.live);
    // The overview does not have the new backup yet. Another system's files must not open instead.
    await press('[data-bu="restore"]');
    await sleep(200);
    expect(await evaluate(`W.view==="start" && $("toast").textContent.includes("not in the list yet")`),"it opened another system's backup");
    const restore = await evaluate(`(async()=>{
      const real=load, sel={...W.sel}, point={vm:"web01",run:"20261225-100000",snapshot:"20261225-100000_web01",time:D.now,disks:["disk0"],in_store:true};
      load=async()=>{ D={...D,engine:{...D.engine,points:[point,...D.engine.points]}}; };
      try {
        await buRestore();
        return {view:W.view,kind:W.kind,vm:W.vm,point:$("gb-snap").value};
      } finally { load=real; pick("vm",null); W.sel=sel; await load(); }
    })()`);
    expect(restore.view==="restore" && restore.kind==="files" && restore.vm==="web01" && restore.point==="20261225-100000_web01",JSON.stringify(restore));
  });

  await check("A failed backup says why and keeps the way back to the plan",async()=>{
    await open();
    await choose("web01");
    await evaluate(`BU.place="nas",buPlan()`);
    await until(`BU.plan?.ready && $("bu-go")`);
    await press("#bu-go");
    await until(`BU.run?.state==="running" && BU.run.started`);
    fixture.finish("failed","NAS stopped answering. Check that it is on.");
    await evaluate("buPlan()");
    await until(`BU.run?.state==="failed"`);
    expect((await evaluate(`$("bu-plan").innerText`)).includes("NAS stopped answering"),"no reason");
    await press('[data-bu="again"]');
    await until(`!$("bu-form").hidden && $("bu-go")`);
  });

  await check("A refresh leaves the focus and the typed text of an open panel alone",async()=>{
    await open();
    await press("#bu-add-system");
    await until(`document.activeElement.id==="bu-address"`);
    await fill("bu-address","nas-l");
    await evaluate("BU.loaded=-Infinity,load()");
    await sleep(300);
    const seen = await evaluate(`({id:document.activeElement.id,value:$("bu-address").value})`);
    expect(seen.id==="bu-address" && seen.value==="nas-l",JSON.stringify(seen));
  });

  await check("An empty server asks for both on the page itself, without a dialog",async()=>{
    await open(true);
    await until(`!$("bu-new-system").hidden && !$("bu-new-place").hidden`);
    await fill("bu-address","nothing.example.test");
    await press("#bu-look button");
    await until(`document.querySelector("#bu-new-system .bu-line").textContent.includes("Check the address")`);
    await fill("bu-address","vc.example.test");
    await press("#bu-look button");
    await until(`document.querySelector(".bu-login")`);
    // What the login is used for is said before it is typed.
    const said = await evaluate(`(()=>{const f=document.querySelector(".bu-login"),note=[...f.querySelectorAll("p")].find(p=>p.textContent.includes("Airgap asks before it keeps it, and it never keeps an administrator's"));
      return !!note && !!(note.compareDocumentPosition(f.querySelector("[type=password]"))&4);})()`);
    expect(said,"the page does not say first what happens to this login");
    expect(!await evaluate(`!!document.querySelector("dialog[open]")`),"a dialog opened");
  });

  await check("A login goes only to the running request, and is wiped after a wrong password too",async()=>{
    await fill("bu-address","nas-lab.example.test");
    await press("#bu-look button");
    await until(`document.querySelector(".bu-login")?.dataset.kind==="linux"`);
    expect((await evaluate(`document.querySelector(".bu-login").innerText`)).includes(PRINT),"no fingerprint to compare");
    const secret = "typed-for-this-test";
    fixture.wrongPassword = true;
    await fill("bu-user-0","root");
    await fill("bu-pass-0",secret);
    await press(".bu-login button");
    await until(`document.querySelector("#bu-new-system .bu-line").textContent.includes("did not accept")`);
    const after = await evaluate(`({pass:$("bu-pass-0").value,user:$("bu-user-0").value,focus:document.activeElement.id})`);
    expect(after.pass==="" && after.user==="root" && after.focus==="bu-pass-0",JSON.stringify(after));
    fixture.wrongPassword = false;
    await fill("bu-pass-0",secret);
    await press(".bu-login button");
    await until(`BU.system.endsWith("|server")`);
    expect(fixture.logins.length===2 && fixture.logins[1].fields.password===secret,"the login did not reach the running request");
    expect(!JSON.stringify(fixture.connects).includes(secret),"the login is in a request");
    const task = fixture.connects.at(-1);
    expect(task.op==="add-system" && task.kind==="linux" && task.fingerprint===PRINT && task.revision==="r1",JSON.stringify(task));
  });

  await check("A server that takes only a key asks for it on the page, and nothing typed stays behind",async()=>{
    await open(true);
    await fill("bu-address","keys.example.test");
    await press("#bu-look button");
    await until(`document.querySelector(".bu-login")`);
    await fill("bu-user-0","admin"); await fill("bu-pass-0","typed-sudo");
    await press(".bu-login button");
    await until(`document.querySelector(".bu-ask textarea")`);
    const seen = await evaluate(`({text:document.querySelector(".bu-ask").innerText,focus:document.activeElement.tagName,
      pass:document.querySelector(".bu-ask [type=password]").value,named:[...document.querySelectorAll(".bu-ask :is(input,textarea)")].every(e=>e.labels.length===1)})`);
    expect(seen.text.includes("only with a key") && seen.focus==="TEXTAREA" && seen.pass==="typed-sudo" && seen.named,JSON.stringify(seen));
    await fill("bu-ask-0","typed-key-line-1\ntyped-key-line-2");
    await press(".bu-ask [type=submit]");
    await until(`BU.system.endsWith("|server")`);
    const {fields} = fixture.logins.at(-1);
    expect(fields.private_key==="typed-key-line-1\ntyped-key-line-2" && fields.password==="typed-sudo",Object.keys(fields).join());
    expect(!/typed-/.test(JSON.stringify(fixture.connects)) && !await evaluate(`!!document.querySelector(".bu-ask")`),"the login was kept");
  });

  await check("A connection changed in another window is read again, so the next try works",async()=>{
    await open(true);
    fixture.many = true;
    await fill("bu-address","vc.example.test");
    await press("#bu-look button");
    await until(`document.querySelector(".bu-login")`);
    fixture.revision = "r2";
    await fill("bu-user-0","backup"); await fill("bu-pass-0","typed-vc");
    await press(".bu-login button");
    await until(`document.querySelector("#bu-new-system .bu-line").textContent.includes("changed meanwhile") && BU.data.revision==="r2"`);
    await fill("bu-pass-0","typed-vc");
    await press(".bu-login button");
    // A vCenter brings many systems, and the person chooses among them.
    await until(`$("bu-said-system").innerText.includes("Connected.")`);
    expect(await evaluate(`BU.system==="" && $("bu-said-system").innerText.includes("expires after 90 days")`),"a system was chosen for the person, or what it should know was dropped");
  });

  await check("A password typed before never accepts an identity: the page shows it and waits for a click",async()=>{
    await open(true);
    const print = "SHA256:"+"h".repeat(43);
    fixture.identity = {prompt:"Airgap also signs in over SSH.",identity:{what:"SSH key of pve.example.test",fingerprint:print},fields:[{name:"password",label:"Password"}]};
    await fill("bu-address","nas-lab.example.test");
    await press("#bu-look button");
    await until(`document.querySelector(".bu-login")`);
    await fill("bu-user-0","root"); await fill("bu-pass-0","typed-once");
    await press(".bu-login button");
    await until(`document.querySelector(".bu-ask")`);
    await sleep(600);
    expect(fixture.answers.length===1 && !("accept" in fixture.answers[0]),"the identity was accepted without a click");
    const seen = await evaluate(`({text:document.querySelector(".bu-ask").innerText,focus:document.activeElement.tagName})`);
    expect(seen.text.includes("SSH key of pve.example.test") && seen.text.includes(print) && seen.text.includes("Yes, continue") && seen.focus==="H3",JSON.stringify(seen));
    await fill("bu-ask-0","typed-again");
    // A refusal keeps the question and what was typed.
    fixture.refuse = "Type the password again.";
    await press(".bu-ask [type=submit]");
    await until(`document.querySelector("#bu-new-system .bu-line").textContent==="Type the password again."`);
    expect(await evaluate(`$("bu-ask-0").value==="typed-again"`),"a refused answer was thrown away");
    await press(".bu-ask [type=submit]");
    await until(`BU.system.endsWith("|server")`);
    const last = fixture.answers.at(-1);
    expect(last.accept===print && last.question.endsWith("-q1") && fixture.logins.length===2,Object.keys(last).join());
    // The first question may carry an identity as well, and a password is in the form by then.
    await open(true);
    fixture.identity = null;
    const auto = await evaluate(`(async()=>{
      const sent=[], real=api, asked={id:"q",prompt:"p",until:0,identity:{what:"Key",fingerprint:"F"},fields:[{name:"password",label:"Password"}]};
      let ends=false;
      api=async(path,opts)=>{ if (path.endsWith("/secret")) { sent.push(opts.body); return {accepted:true}; } return ends ? {state:"ok",connect:{},message:""} : {state:"running",awaiting_secret:{...asked}}; };
      try {
        const step=buWatch($("bu-new-system"),"20261225T000000-abcdef",()=>({password:"typed-first"}));
        await sleep(1200);
        const shown=!!document.querySelector(".bu-ask"), n=sent.length;
        // Answered in another window: the step asks the next question, and the old form goes.
        asked.id="q2";
        await sleep(3000);
        const next=[...document.querySelectorAll(".bu-ask")].map(x=>x.dataset.question).join();
        ends=true;
        await step;
        return {shown,n,next,gone:!document.querySelector(".bu-ask")};
      } finally { api=real; }
    })()`);
    expect(auto.shown && auto.n===0 && auto.next==="q2" && auto.gone,JSON.stringify(auto));
  });

  await check("Stop ends a step at its question, and nothing typed is sent",async()=>{
    await open(true);
    await fill("bu-address","keys.example.test");
    await press("#bu-look button");
    await until(`document.querySelector(".bu-login")`);
    await fill("bu-user-0","admin"); await fill("bu-pass-0","typed-sudo");
    await press(".bu-login button");
    await until(`document.querySelector(".bu-ask textarea")`);
    await press("[data-bu-stop]");
    await until(`document.querySelector("#bu-new-system .bu-line").textContent.includes("You stopped this")`);
    expect(fixture.answers.length===1 && fixture.answers[0].cancel===true && !JSON.stringify(fixture.answers).includes("typed-") && await evaluate(`!document.querySelector(".bu-ask")`),JSON.stringify(fixture.answers));
  });

  await check("After a reload the page finds the step that waits, and its answer still counts",async()=>{
    await open();
    const n = fixture.connects.length;
    const id = fixture.action({kind:"connect",task:{op:"add-system",address:"nas-lab.example.test",kind:"linux",username:"root",fingerprint:PRINT,name:"nas-lab",revision:"r1"}});
    fixture.open = [{id,task:fixture.connects.at(-1)}];
    // What a person is typing in that panel is never replaced.
    await press("#bu-add-system");
    await fill("bu-address","other");
    await evaluate("buLoad()");
    expect(await evaluate(`$("bu-address").value==="other" && !BU.watched.size`),"the open form was replaced");
    await fill("bu-address","");
    await evaluate(`document.activeElement.blur(),buLoad(),buLoad()`);
    await until(`document.querySelectorAll("#bu-new-system .bu-ask").length===1`);
    await fill("bu-ask-0","typed-after");
    fixture.open = [];
    await press(".bu-ask [type=submit]");
    await until(`BU.system.endsWith("|server")`);
    expect(fixture.connects.length===n+1 && fixture.logins.at(-1).fields.password==="typed-after" && fixture.logins.length===1,"the step was started again");
  });

  await check("Folders found on one server are never used on another, and its password goes nowhere else",async()=>{
    for (const change of [()=>fill("bu-host","nas-b.example.test"),()=>fill("bu-share-user","other"),
      ()=>evaluate(`(()=>{$("bu-protocol").value="nfs";$("bu-protocol").dispatchEvent(new Event("change",{bubbles:true}));})()`)]) {
      await open(true);
      await press('[data-bu-kind="share"]');
      await fill("bu-host","nas-a.example.test"); await fill("bu-share-user","backup"); await fill("bu-share-pass","typed-share");
      await press("#bu-share>button");
      await until(`$("bu-use-share")`);
      await change();
      expect(await evaluate(`!document.querySelector("[name=bu-folder]") && !$("bu-export")?.value && $("bu-share-pass").value==="" && BU.share===null`),"the folders or the password of the first server stayed");
    }
    // A form filled in without an event still sends only to the server that was searched.
    await open(true);
    await press('[data-bu-kind="share"]');
    await fill("bu-host","nas-a.example.test"); await fill("bu-share-user","backup"); await fill("bu-share-pass","typed-share");
    await press("#bu-share>button");
    await until(`$("bu-use-share")`);
    await evaluate(`$("bu-host").value="nas-b.example.test"`);
    await press("#bu-use-share button");
    await until(`BU.place==="dst-0a1b2c3d"`);
    expect(fixture.connects.filter(t=>t.address).every(t=>t.address==="nas-a.example.test"),JSON.stringify(fixture.connects));
  });

  await check("The exported folder of an NFS server can always be typed, and goes only to the server it was found on",async()=>{
    const nfs = async host=>{
      await open(true);
      await press('[data-bu-kind="share"]');
      await evaluate(`(()=>{$("bu-protocol").value="nfs";$("bu-protocol").dispatchEvent(new Event("change",{bubbles:true}));})()`);
      if (host) await fill("bu-host",host);
    };
    const used = ()=>fixture.connects.filter(t=>t.op==="use-share");
    await nfs("");
    await fill("bu-export","/export/hidden");
    await press("#bu-use-share button");
    expect(!fixture.connects.length && await evaluate(`document.activeElement===$("bu-host")`),"it began without an address");
    // This server keeps its list to itself, before and after it is asked.
    fixture.unlisted = true;
    await fill("bu-host","nas-a.example.test");
    await press("#bu-share>button");
    await until(`document.querySelector("#bu-new-place .bu-line").textContent.includes("does not list its NFS folders")`);
    expect(await evaluate(`$("bu-export").value==="/export/hidden"`),"what was typed is gone");
    await press("#bu-use-share button");
    await until(`BU.place==="dst-0a1b2c3d"`);
    expect(used().length===1 && used()[0].share==="/export/hidden" && used()[0].address==="nas-a.example.test" && used()[0].protocol==="nfs" && used()[0].username==="",JSON.stringify(used()));
    // One that was found is written in the field, and leaves it with its server.
    fixture.unlisted = false;
    await nfs("nas-a.example.test");
    await press("#bu-share>button");
    await until(`$("bu-export").value==="/export/backups"`);
    await evaluate(`document.querySelectorAll("[name=bu-folder]")[1].click()`);
    expect(await evaluate(`$("bu-export").value`)==="/export/media",await evaluate(`$("bu-export").value`));
    await fill("bu-export","/export/other");
    expect(!(await evaluate(`document.querySelector("[name=bu-folder]:checked")`)),"another folder still looks chosen");
    await fill("bu-host","nas-b.example.test");
    expect(await evaluate(`$("bu-export").value==="" && !document.querySelector("[name=bu-folder]")`),"a folder of the first server stayed");
  });

  await check("A place on the same machine as the first is said to be lost with it",async()=>{
    await open();
    fixture.lost = true;
    await evaluate("buLoad()");
    await until(`$("bu-places").innerText.includes("Office NAS")`);
    const rows = await evaluate(`[...document.querySelectorAll("#bu-places label")].map(l=>l.innerText).filter(t=>t.includes("both are lost"))`);
    expect(rows.length===1 && rows[0].includes("On the same machine as NAS: if that machine is lost, both are lost"),JSON.stringify(rows));
  });

  await check("Only a backup that was made and checked is called one in the list",async()=>{
    await open();
    const job = run=>({job:{id:"airgap-job@0123456789abcdef",name:"Backup of web01",run},in_jobs:[]});
    const now = Math.floor(Date.now()/1000);
    for (const [shown,given] of [
      ["Set up, no backup yet",job(null)],["Backing up now",job({state:"starting"})],["Backing up now",job({state:"running"})],
      ["Last backup failed",job({state:"failed",finished:now})],["Making its backup",job({state:"sent"})],["Backed up ",job({state:"done",finished:now-60})],
      ["In “Nightly”",{in_jobs:[{name:"Nightly",state:null}]}],["In “Nightly”",{in_jobs:[{name:"Nightly",state:"running"}]}],
      ["Failed in “Nightly”",{in_jobs:[{name:"Nightly",state:"failed"}]}],
      ["Backed up by “Weekly”",{in_jobs:[{name:"Nightly",state:"failed"},{name:"Weekly",state:"done"}]}],
    ]) {
      fixture.runs = {web01:given};
      await evaluate("buLoad()");
      const seen = await evaluate(`(()=>{const s=[...document.querySelectorAll("#bu-systems label")].find(l=>l.querySelector("b").textContent==="web01").querySelector(".bu-state");return [s.textContent,s.classList.contains("ok")];})()`);
      expect(seen[0].startsWith(shown) && seen[1]===shown.startsWith("Backed up"),shown+": "+seen.join());
    }
  });

  await check("The job made for one system goes with it, and any other job is linked instead",async()=>{
    await open();
    const own = {id:"airgap-job@0123456789abcdef",name:"Backup of web01",only_this:true}, night = {id:"airgap-job@00000000000000aa",name:"Nightly",only_this:false};
    const manage = async uses=>{
      fixture.uses = {"sys-1a2b3c4d":uses};
      await evaluate("buLoad()");
      await evaluate(`$("bu-own-system").open=true`);
      await press('[data-bu-own="sys-1a2b3c4d"]');
      return evaluate(`({text:$("bu-manage-system").innerText,form:!!$("bu-remove-system"),links:[...document.querySelectorAll("[data-bu-job]")].map(b=>b.innerText)})`);
    };
    for (const uses of [[night],[own,night]]) {
      const seen = await manage(uses);
      expect(!seen.form && seen.links.length===uses.length && seen.text.includes("cannot be removed yet") && seen.text.includes("Backups already made are kept"),JSON.stringify(seen));
    }
    await press('[data-bu-job="airgap-job@00000000000000aa"]');
    expect(await evaluate(`W.view==="jobs" && JOBS_UI.selected==="airgap-job@00000000000000aa"`),"the link does not open the job");
    await evaluate(`JOBS_UI.selected="",go("start")`);
    const seen = await manage([own]);
    await evaluate(`(()=>{const was=D.protection; D.protection={jobs:[{id:"${own.id}",last:{copies:[{name:"Offsite",waiting:2},{name:"Second disk",waiting:0}]}}]};
      try { buManage("system","sys-1a2b3c4d"); } finally { D.protection=was; }})()`);
    expect(await evaluate(`$("bu-manage-system").innerText.includes("Its backups stay. 2 backups are not copied to Offsite yet, and those copies will not be made.")`),"the copies that are lost are not named");
    expect(seen.form && seen.text.includes("“Backup of web01” backs up only this system. It is stopped and deleted in the same step. Its backups stay.") && seen.text.includes("Remove web01 and its job"),JSON.stringify(seen));
    await fill("bu-remove-system","web01");
    await press('#bu-manage-system [value="remove-system"]');
    await until(`document.querySelector("#bu-manage-system .bu-ask")`);
    expect(fixture.connects.at(-1).job===own.id,JSON.stringify(fixture.connects.at(-1)));
    await press("#bu-manage-system [data-bu-stop]");
    await until(`$("bu-manage-system").innerText.includes("You stopped this")`);
    // Without a job, the request names none.
    await manage([]);
    await fill("bu-remove-system","web01");
    await press('#bu-manage-system [value="remove-system"]');
    await until(`document.querySelector("#bu-manage-system .bu-ask")`);
    expect(!("job" in fixture.connects.at(-1)),"a job was named that does not exist");
    await press("#bu-manage-system [data-bu-stop]");
    await until(`$("bu-manage-system").innerText.includes("You stopped this")`);
  });

  await check("A vCenter without machines says so and leaves the form for another address",async()=>{
    await open(true);
    fixture.none = true;
    await fill("bu-address","vc.example.test");
    await press("#bu-look button");
    await until(`document.querySelector(".bu-login")`);
    await fill("bu-user-0","backup"); await fill("bu-pass-0","typed-vc");
    await press(".bu-login button");
    await until(`$("bu-said-system").innerText.includes("Connected.")`);
    await until(`document.activeElement===$("bu-address")`);
    expect(await evaluate(`$("bu-address").value==="" && $("bu-address").offsetParent!==null && !document.querySelector(".bu-login")`),"nothing is left to go on with");
  });

  await check("A disk is formatted only when it is empty and the words were typed",async()=>{
    await open(true);
    fixture.systems = [NEW_SYSTEM];
    await evaluate("BU.adding.system=false,buLoad()");
    await until(`document.querySelector("#bu-systems input")`);
    await choose("nas-lab");
    await press('[data-bu-kind="disk"]');
    await until(`$("bu-disks")`);
    const seen = await evaluate(`({off:[...document.querySelectorAll("[name=bu-disk]")].map(i=>i.disabled),button:$("bu-use-disk").disabled})`);
    expect(seen.off.join()==="false,true" && seen.button,JSON.stringify(seen));
    expect(await evaluate(`["airgap-58cb6778","ag-58cb6778","Photos",null].map(label=>buDiskLabel({label}) || "").join()`)===",,Photos,","a disk goes by the label Airgap gave it");
    await evaluate(`document.querySelector("[name=bu-disk]").click()`);
    expect(await evaluate(`$("bu-use-disk").disabled`),"a disk could be formatted without a confirmation");
    await fill("bu-confirm","FORMAT sda");
    expect(await evaluate(`$("bu-use-disk").disabled`),"another disk's words were accepted");
    await fill("bu-confirm","FORMAT sdb");
    await press("#bu-use-disk");
    await until(`BU.place==="dst-0a1b2c3d" && BU.plan?.ready && $("bu-go")`);
    const task = fixture.connects.at(-1);
    expect(task.op==="use-disk" && task.disk==="sdb" && task.identity==="wwn-1" && task.format && task.confirm==="FORMAT sdb",JSON.stringify(task));
    expect(await evaluate(`$("bu-new-system").hidden && $("bu-new-place").hidden && !$("bu-go").disabled`),"the plan is not ready to start");
  });

  await check("A share and Backblaze B2 are connected on the page with their logins kept out of the request",async()=>{
    await open(true);
    await press('[data-bu-kind="share"]');
    await fill("bu-host","nas.example.test"); await fill("bu-share-user","backup"); await fill("bu-share-pass","typed-share");
    fixture.installing=true;
    await press("#bu-share>button");
    await until(`document.querySelector("#bu-new-place")?.textContent.includes("Installing what this server needs for it: cifs-utils, smbclient.")`);
    fixture.installing=false;
    await until(`$("bu-use-share")`);
    await press("#bu-use-share button");
    await until(`BU.place==="dst-0a1b2c3d"`);
    expect(fixture.connects.at(-1).share==="backups" && fixture.logins.length===2,JSON.stringify(fixture.connects));
    await open(true);
    await press('[data-bu-kind="b2"]');
    const bucket = await evaluate(`$("bu-bucket").value`);
    expect(/^airgap-[0-9a-f]{16}$/.test(bucket),"no name for the bucket: "+bucket);
    const told = await evaluate(`$("bu-b2").innerText`);
    expect(["at least 30 days","Backblaze bills your account","working copy of the backups on this server"].every(t=>told.includes(t)),"not told before the choice: "+told);
    await fill("bu-key-id","id"); await fill("bu-key","typed-key");
    await press("#bu-b2 button");
    await until(`BU.place==="dst-0a1b2c3d"`);
    expect(fixture.connects.at(-1).bucket===bucket && fixture.logins.at(-1).fields.application_key==="typed-key" && !/typed-/.test(JSON.stringify(fixture.connects)),JSON.stringify(fixture.connects));
  });

  await check("The page fits a phone and a desktop, and every control has a name and a size a finger can hit",async()=>{
    try {
      for (const [width,height] of [[320,640],[390,844],[1440,900]]) {
        await s("Emulation.setDeviceMetricsOverride",{width,height,deviceScaleFactor:1,mobile:width<700});
        await open();
        await choose("web01");
        await evaluate(`BU.place="nas",buPlan()`);
        await until(`BU.plan && $("bu-go")`);
        await press("#bu-add-place"); await press('[data-bu-kind="share"]');
        const bad = await evaluate(`(()=>{
          const root=$("v-start"), shown=[...root.querySelectorAll("button,input,select,summary")].filter(e=>e.checkVisibility());
          const name=e=>e.getAttribute("aria-label")||e.labels?.[0]?.innerText||e.innerText;
          return {over:document.documentElement.scrollWidth-innerWidth,
            small:shown.filter(e=>!e.closest(".bu-row")&&e.getBoundingClientRect().height<40).map(e=>e.id||e.outerHTML.slice(0,80)),
            unnamed:shown.filter(e=>!name(e)?.trim()).map(e=>e.id||e.outerHTML.slice(0,80))};
        })()`);
        expect(bad.over<=0 && !bad.small.length && !bad.unnamed.length,width+" "+JSON.stringify(bad));
      }
    } finally {
      await s("Emulation.clearDeviceMetricsOverride");
      fixture.reset();
      await evaluate(`clearTimeout(BU.timer),BU.run=null,go("home","all")`);
    }
  });

  await evaluate("window.setTimeout=realTimeout, 0");
}
