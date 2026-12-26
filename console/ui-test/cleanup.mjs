// Clean up old backups. The documents, the question for a key included, come from the console's
// own code.
import fs from "node:fs";

const REMOVE = "20261117T020000-c1ea01";
const OTHER = "20261117T020000-c1ea02";

export function cleanupFixture(file) {
  if (!fs.existsSync(file)) return null;
  const {view,reviews,ask:question}=JSON.parse(fs.readFileSync(file,"utf8"));
  const state={view:structuredClone(view),posted:[],late:false,secret:null,asks:1,given:0,refuse:null};
  const asks=()=>"question-"+(state.given+1);
  const body=(req,done)=>{
    let text="";
    req.on("data",x=>{text+=x;});
    req.on("end",()=>done(JSON.parse(text)));
  };
  return {
    state,original:view,reviews,
    guide(user) {
      state.view=structuredClone(view);
      for (const x of [...state.view.queue,...state.view.receipts]) x.by=user;
      // The guide's picture shows one list that fits a window. The servers are for the checks below.
      const survey=state.view.survey, servers=["web01","nas","Media server","media","Build box"];
      survey.systems=survey.systems.filter(x=>!servers.includes(x.name));
    },
    route(req,url,send) {
      const json=(value,code=200)=>send(code,"application/json",JSON.stringify(value));
      const write=req.method==="POST" && req.headers["x-airgap-request"]==="1";
      if (url.pathname==="/api/cleanup") json(state.view);
      else if (url.pathname==="/api/cleanup/review" && write) body(req,ask=>{
        const key=JSON.stringify([...ask.points].sort());
        const found=reviews.find(r=>JSON.stringify([...r.ids].sort())===key);
        if (state.refuse || !found) json({error:state.refuse || "No review in the fixture"},400);
        else json(found.review);
      });
      else if (url.pathname===`/api/actions/${REMOVE}/secret` && write) body(req,ask=>{
        const names=Object.keys(ask.fields || {}).sort().join();
        if (ask.question===asks() && ask.cancel) { state.stopped=true; json({accepted:true}); }
        else if (ask.question!==asks()) json({accepted:false,error:"That does not answer this question."},400);
        else if (names!==question.fields.map(f=>f.name).sort().join() || Object.values(ask.fields).some(x=>!x)) json({accepted:false,error:"Paste both parts of the key."},400);
        else {
          state.given++;
          if (state.given>=state.asks) state.secret=Object.values(ask.fields).map(x=>x.length);
          json({accepted:true});
        }
      });
      else if (url.pathname===`/api/actions/${REMOVE}`) json(state.secret ?
        {id:REMOVE,state:"ok",message:"Removed 4 backups and freed 71 GB. 26 GB more goes between 19 Nov and 21 Nov."} :
        state.stopped ? {id:REMOVE,state:"failed",message:"You stopped this. Start it again when you are ready."} :
        state.late ? {id:REMOVE,state:"failed",message:"Nothing was entered in time. Start again when you are ready."} :
        {id:REMOVE,state:"running",awaiting_secret:state.given ? {...question,id:asks(),until:4102444801,prompt:"That key does not reach example-images. Paste one that may delete files there."} : {...question,id:asks(),until:4102444800}});
      else if (url.pathname===`/api/actions/${OTHER}`) json({id:OTHER,state:"ok",message:"Done."});
      else return false;
      return true;
    },
    action(action) {
      if (action.kind!=="cleanup") return null;
      state.posted.push(action.task);
      return action.task.do==="remove" ? REMOVE : OTHER;
    }
  };
}

export async function testCleanup({check,evaluate,expect,s,sleep},fixture) {
  const js=fn=>evaluate("("+fn+")()");
  const {state,original,reviews}=fixture;
  const until=async(expression,what)=>{
    const start=Date.now();
    while (!await evaluate(expression)) {
      if (Date.now()-start>6000) throw new Error("Timed out waiting for "+what);
      await sleep(40);
    }
  };
  const key=async(name,code,text)=>{
    await s("Input.dispatchKeyEvent",{type:"keyDown",key:name,code:name===" " ? "Space" : name,windowsVirtualKeyCode:code,text});
    await s("Input.dispatchKeyEvent",{type:"keyUp",key:name,code:name===" " ? "Space" : name,windowsVirtualKeyCode:code});
  };
  const open=async()=>{
    await evaluate('go("home");go("cleanup")');
    await until('!!document.querySelector("#cl-h-gone")',"the list");
  };
  const old=original.survey.systems.find(x=>x.name==="Old research");

  await check("Clean up is in the menu, is reached from the B2 archive and Storage and leads with systems no job covers",async()=>{
    const links=await js(()=>["v-backblaze","v-storage"].map(id=>!!$(id).querySelector('a[href="#/cleanup"]')));
    await open();
    const r=await js(()=>({title:document.title,current:$("nav-cleanup").getAttribute("aria-current"),
      first:document.querySelector('[aria-labelledby="cl-h-gone"] .cl-row').innerText,text:$("cl-root").innerText}));
    expect(links.every(Boolean) && r.title.startsWith("Clean up") && r.current==="page" && r.first.includes("Old research"),JSON.stringify(r));
    expect(r.first.includes("between 19 Nov and 21 Nov") && !/compliance|retention|prefix|pack\b|manifest/i.test(r.text),r.text);
  });

  await check("Taking a VM off Inventory offers its old backups, unless another VM has its name",async()=>{
    const r=await js(async()=>{
      const real=[ask,runAndWait,load,D], out={};
      D=structuredClone(D);
      const source=D.infrastructure.sources.find(x=>x.primary);
      source.removed=[{id:"gone-1",kind:"vm",name:"Old research",original:"Old research",at:D.now-60}];
      ask=async()=>true; load=async()=>renderInventory(D);
      runAndWait=async()=>({state:"ok",message:"Old research is off the list."});
      try {
        go("inventory");
        await ivHide({kind:"inventory-hide",source:source.id,object:"gone-1",selection:"t"},"Old research");
        out.notice=$("iv-notice").innerText;
        out.row=(document.querySelector("#iv-removed li") || {}).textContent;
        source.objects.push({id:"vm-new",kind:"vm",name:"old research",state:"poweredOn"});
        out.reused=ivBackupsLeft("Old research");
        source.objects.pop();
        Cleanup.open.clear();
        $("iv-notice").querySelector("a").click();
        await new Promise(done=>setTimeout(done,200));
        out.open=[...Cleanup.open]; out.hash=location.hash;
        return out;
      } finally { [ask,runAndWait,load,D]=real; ivNotice(""); Cleanup.open.clear(); renderInventory(D); }
    });
    const says=`It still has ${old.points.length} backup`;
    expect(r.notice.startsWith("Old research is off the list.") && r.notice.includes(says) && r.row.includes(says) &&
      r.reused==="" && r.open.join()===old.id && r.hash==="#/cleanup",JSON.stringify(r));
    await open();
  });

  await check("A blocked backup has no box and says why it stays",async()=>{
    await js(()=>{document.querySelector('[data-cl-open="rest"]').open=true;});
    await sleep(60);
    const r=await js(()=>{
      const system=Cleanup.data.survey.systems.find(x=>x.name==="CertManager");
      const row=document.querySelector(`[data-cl-row="${system.id}"]`);
      row.querySelector("details").open=true;
      return new Promise(done=>setTimeout(()=>done({stays:row.querySelector(".cl-stays").innerText,
        boxes:row.querySelectorAll("[data-cl-point]").length,free:system.points.filter(p=>!p.blocked).length,all:system.points.length}),60));
    });
    const whole=await js(()=>Cleanup.data.survey.systems.filter(x=>["covered","unsure"].includes(x.cover.state)).map(x=>{
      Cleanup.open.add(x.id);renderCleanup();
      const row=document.querySelector(`[data-cl-row="${x.id}"]`);
      return !!row && !row.querySelector("[data-cl-all],form[data-cl-rule]");
    }));
    expect(whole.length>1 && whole.every(Boolean),"a system that may still be backed up can be chosen as a whole");
    expect(r.stays.includes("newest backup") && r.stays.includes("Nightly backup") && r.boxes===r.free && r.free<r.all,JSON.stringify(r));
  });

  await check("Servers are told by their jobs: gone, backed up, added again, or not to be told",async()=>{
    const r=await js(()=>{
      renderCleanup();
      const of=name=>{
        const x=Cleanup.data.survey.systems.find(s=>s.name===name);
        Cleanup.open.add(x.id);renderCleanup();
        const row=document.querySelector(`[data-cl-row="${x.id}"]`);
        return {text:row.textContent,whole:!!row.querySelector("[data-cl-all]"),kept:!!row.closest('[data-cl-open="rest"]')};
      };
      return {gone:of("web01"),nas:of("nas"),again:of("media"),lost:of("Build box")};
    });
    expect(r.gone.whole && !r.gone.kept && r.gone.text.includes("No job backs it up"),JSON.stringify(r.gone));
    expect(!r.nas.whole && r.nas.kept && r.nas.text.includes("Backed up by Servers."),JSON.stringify(r.nas));
    expect(r.again.whole && r.again.text.includes("an earlier entry of Media server, which Servers backs up."),JSON.stringify(r.again));
    expect(!r.lost.whole && r.lost.kept && r.lost.text.includes("cannot tell whether Build box daily still backs this up"),JSON.stringify(r.lost));
  });

  await check("A choice survives a refresh, shows as half in its system and drops what is gone",async()=>{
    const id=old.points.find(p=>!p.blocked).id;
    const r=await js(`async()=>{
      Cleanup.chosen.clear();Cleanup.chosen.add(${JSON.stringify(id)});Cleanup.chosen.add("not-there-any-more");
      await loadCleanup();
      const box=document.querySelector('[data-cl-all="${old.id}"]');
      return {half:box.indeterminate,checked:box.checked,n:Cleanup.chosen.size,bar:!$("cl-bar").hidden,picked:$("cl-picked").innerText};
    }`);
    expect(r.half && !r.checked && r.n===1 && r.bar && r.picked==="1 backup of 1 system chosen",JSON.stringify(r));
    await evaluate("Cleanup.chosen.clear();clMarks()");
  });

  await check("The whole deletion works by keyboard: choose, review, type the name, paste the keys",async()=>{
    state.asks=2;
    await evaluate(`document.querySelector('[data-cl-all="${old.id}"]').focus()`);
    await key(" ",32," ");
    await evaluate('$("cl-review").focus()');
    await key("Enter",13,"\r");
    await until('$("cl-dialog").open',"the summary");
    const r=await js(()=>({text:$("cl-r-text").innerText,need:$("cl-r-need").innerText,make:!$("cl-r-make").hidden && !$("cl-r-make").open && $("cl-r-make").textContent.includes("readFileLegalHolds"),off:$("cl-delete").disabled,
      keep:!$("cl-keep-row").hidden,kept:$("cl-keep").checked,word:$("cl-word").innerText}));
    expect(r.off && r.keep && !r.kept && r.word==="Old research" && r.need.includes("cannot delete, on purpose") && r.need.includes("forgets yours") && r.make,JSON.stringify(r));
    expect(["Freed on this server now","Freed in B2 now","Removed from B2 on 19 Nov","Removed from B2 on 21 Nov","What stays"].every(x=>r.text.includes(x)),r.text);
    await evaluate('$("cl-typed").focus()');
    await s("Input.insertText",{text:"old research"});
    expect(await evaluate('$("cl-delete").disabled'),"a wrong name was accepted");
    await evaluate('$("cl-typed").value=""');
    await s("Input.insertText",{text:"Old research"});
    await key("Enter",13,"\r");
    await until('!$("cl-r-key").hidden',"the key form");
    const form=await js(()=>({focus:document.activeElement===$("cl-key-0"),text:$("cl-r-key").innerText,types:[...$("cl-key-fields").querySelectorAll("input")].map(x=>x.type).join()}));
    expect(form.focus && form.types==="text,password" && form.text.includes("Generate New Master Application Key") && form.text.includes("example-archive and example-images") && form.text.includes("does not keep the key you paste"),JSON.stringify(form));
    await s("Input.insertText",{text:"0010example"});
    await key("Tab",9);
    await s("Input.insertText",{text:"K001-made-for-this-test"});
    await key("Enter",13,"\r");
    // That key was one for a single bucket, so the form comes back for the other one.
    await until('$("cl-key-help").innerText.includes("does not reach example-images") && !$("cl-r-key").hidden',"the second question");
    expect(await js(()=>[...$("cl-key-fields").querySelectorAll("input")].every(x=>!x.value)),"the first key was still in the form");
    await s("Input.insertText",{text:"0020example"});
    await key("Tab",9);
    await s("Input.insertText",{text:"K002-made-for-this-test"});
    await key("Enter",13,"\r");
    await until('!$("cl-r-done").hidden',"the result");
    const end=await js(()=>({said:$("cl-r-message").innerText,left:[...$("cl-key-fields").querySelectorAll("input")].map(x=>x.value).join(""),
      page:document.documentElement.outerHTML.includes("K001-made"),chosen:Cleanup.chosen.size}));
    const task=state.posted.find(t=>t.do==="remove"), review=reviews.find(r=>r.review.confirm==="Old research").review;
    expect(end.said.includes("Removed 4 backups") && !end.left && !end.page && end.chosen===0,JSON.stringify(end));
    expect(task.digest===review.digest && task.confirm==="Old research" && task.keep_key===false && !JSON.stringify(state.posted).includes("K001"),JSON.stringify(task));
    await key("Enter",13,"\r");
    expect(!await evaluate('$("cl-dialog").open'),"Close did not close");
  });

  await check("A review the server refuses is said and nothing is sent",async()=>{
    const before=state.posted.length;
    state.refuse="Some of the backups you chose are no longer there. Look at the list again.";
    try {
      await evaluate(`document.querySelector('[data-cl-all="${old.id}"]').click();$("cl-review").click()`);
      await until('$("toast").innerText.includes("no longer there")',"the reason");
      expect(!await evaluate('$("cl-dialog").open') && state.posted.length===before,"the refusal was not final");
    } finally {
      state.refuse=null;
      await evaluate("Cleanup.chosen.clear();clMarks()");
    }
  });

  await check("With a second approval the summary says what happens when, and keeps no key",async()=>{
    state.view.approval=true;
    try {
      await evaluate("loadCleanup()");
      await until("Cleanup.data.approval","the setting");
      await evaluate(`document.querySelector('[data-cl-all="${old.id}"]').click();$("cl-review").click()`);
      await until('$("cl-dialog").open',"the summary");
      const r=await js(()=>({need:$("cl-r-need").innerText,keep:$("cl-keep-row").hidden,make:$("cl-r-make").hidden,
        when:["Freed on this server after approval","Freed in B2 when you finish"].every(x=>$("cl-r-text").innerText.includes(x)),button:$("cl-delete").innerText}));
      expect(r.when && r.button==="Ask for approval" && r.need.includes("Another administrator approves this first") && r.need.includes("Finish now") && r.keep && r.make,JSON.stringify(r));
    } finally {
      state.view.approval=false;
      await evaluate('$("cl-dialog").close();Cleanup.chosen.clear();loadCleanup()');
      await until("!Cleanup.data.approval","the setting to go");
    }
  });

  await check("Cancel in the key window ends the step at once",async()=>{
    Object.assign(state,{secret:null,asks:1,given:0});
    try {
      await evaluate(`document.querySelector('[data-cl-all="${old.id}"]').click();$("cl-review").click()`);
      await until('$("cl-dialog").open',"the summary");
      await evaluate('$("cl-typed").value="Old research";$("cl-r-form").requestSubmit()');
      await until('!$("cl-r-key").hidden',"the key form");
      await evaluate('$("cl-key-no").click()');
      await until('!Cleanup.action && !$("cl-dialog").open',"the end of the step");
      expect(state.stopped && await evaluate("Cleanup.chosen.size")>0,"the step was not told, or the choice is lost");
    } finally {
      state.stopped=false;
      await evaluate('$("cl-dialog").close();Cleanup.chosen.clear();clMarks()');
    }
  });

  await check("A key nobody pastes in time ends the step and says that it has to start again",async()=>{
    Object.assign(state,{secret:null,asks:1,given:0});
    try {
      await evaluate(`document.querySelector('[data-cl-all="${old.id}"]').click();$("cl-review").click()`);
      await until('$("cl-dialog").open',"the summary");
      await evaluate('$("cl-typed").value="Old research";$("cl-r-form").requestSubmit()');
      await until('!$("cl-r-key").hidden',"the key form");
      await until('document.querySelector("[data-cl-key]")',"the way back to the key form");
      // Closed and opened again before the browser tells the page about the first.
      await evaluate('$("cl-dialog").close();document.querySelector("[data-cl-key]").click()');
      await sleep(100);
      expect(await evaluate('$("cl-dialog").open && !$("cl-r-key").hidden && $("cl-key-fields").querySelectorAll("input").length===2'),"the key form did not come back");
      state.late=true;
      await until('!$("cl-r-done").hidden',"the end");
      const r=await js(()=>({title:$("cl-r-outcome").innerText,said:$("cl-r-message").innerText,chosen:Cleanup.chosen.size}));
      expect(r.title==="This did not finish" && r.said.includes("Start again") && r.chosen>0,JSON.stringify(r));
    } finally {
      state.late=false;
      await evaluate('$("cl-dialog").close();Cleanup.chosen.clear();clMarks()');
    }
  });

  await check("Waiting removals show every date, can be cancelled and ask for the key when due",async()=>{
    const r=await js(()=>[...document.querySelectorAll('[aria-labelledby="cl-h-queue"] .cl-list>li')].map(x=>x.innerText));
    expect(r[0].includes("between 20 Nov and 25 Nov") && r[0].includes("reminds you") && r[1].includes("waits for your Backblaze key"),JSON.stringify(r));
    await evaluate('document.querySelector("[data-cl-cancel]").click()');
    await until('$("dlg").open',"the question");
    await evaluate('$("dlg-ok").click()');
    await until('$("toast").innerText==="Done."',"the cancellation");
    expect(state.posted.at(-1).do==="cancel" && state.posted.at(-1).id==="20261111T020000-aaaaaa",JSON.stringify(state.posted.at(-1)));
  });

  await check("A standing rule is off until a person turns it on for one system",async()=>{
    await until("!Cleanup.action","the last step to end");
    const r=await js(`()=>{
      const row=document.querySelector('[data-cl-row="${old.id}"]');row.querySelector("details").open=true;
      return new Promise(done=>setTimeout(()=>{const f=row.querySelector("form[data-cl-rule]");
        const text=f.parentElement.textContent;f.querySelector("input").value="120";f.requestSubmit();done(text);},60));
    }`);
    expect(r.includes("newest good backup always stays") && r.includes("made later, without showing you a list") && !state.view.rules.length,r);
    await until('$("dlg").open',"the question");
    const asked=await evaluate('$("dlg").innerText');
    expect(["120 days","made after today","does not show you a list or ask you first","Earlier clean-ups"].every(x=>asked.includes(x)),asked);
    await evaluate('$("dlg-ok").click()');
    const start=Date.now();
    while (state.posted.at(-1).do!=="rule" && Date.now()-start<3000) await sleep(40);
    expect(JSON.stringify(state.posted.at(-1))===JSON.stringify({do:"rule",scope:old.id,days:120}),JSON.stringify(state.posted.at(-1)));
    await until("!Cleanup.action","the rule to be saved");
  });

  await check("Every rule can be turned off and what it removed is listed",async()=>{
    const covered=original.survey.systems.find(x=>x.cover.state==="covered");
    state.view.rules=[{scope:old.id,name:old.name,days:120,by:"sam",at:original.now},{scope:covered.id,name:covered.name,days:30,by:"sam",at:original.now},
      {scope:"gone",name:"Left the list",days:30,by:"sam",at:original.now}];
    try {
      await evaluate("loadCleanup()");
      await until('!!document.querySelector("#cl-h-rules")',"the rules");
      const r=await js(()=>({rules:[...document.querySelectorAll('[aria-labelledby="cl-h-rules"] li')].map(x=>x.innerText),
        removed:document.querySelector('[data-cl-open="receipts"]').textContent}));
      expect(r.rules.length===3 && !r.rules[0].includes("nothing now") && r.rules[1].includes("does nothing now") && r.rules[2].includes("Left the list"),JSON.stringify(r.rules));
      expect(r.removed.includes("Rule for Old copies in B2") && /Which backups are gone \(2\)CertManager, .*netbox, /s.test(r.removed),r.removed);
      await evaluate('document.querySelector(\'[data-cl-unrule="gone"]\').click()');
      const start=Date.now();
      while (state.posted.at(-1).do!=="unrule" && Date.now()-start<3000) await sleep(40);
      expect(state.posted.at(-1).scope==="gone",JSON.stringify(state.posted.at(-1)));
      await until("!Cleanup.action","the rule to go");
    } finally {
      state.view.rules=[];
      await evaluate("loadCleanup()");
      await until('!document.querySelector("#cl-h-rules")',"the rules to go");
    }
  });

  await check("Clean up fits a phone, with targets a thumb can hit",async()=>{
    try {
      for (const width of [320,390]) {
        await s("Emulation.setDeviceMetricsOverride",{width,height:844,deviceScaleFactor:1,mobile:true});
        await evaluate(`{const all=document.querySelector('[data-cl-all="${old.id}"]');if(!all.checked) all.click();}`);
        const r=await js(()=>({over:document.documentElement.scrollWidth-document.documentElement.clientWidth,
          small:[...document.querySelectorAll("#cl-bar button")].filter(b=>b.getBoundingClientRect().height<40).length}));
        expect(r.over<=0 && r.small===0,width+": "+JSON.stringify(r));
        await evaluate('$("cl-review").click()');
        await until('$("cl-dialog").open',"the summary");
        const d=await js(()=>({over:$("cl-dialog").scrollWidth-$("cl-dialog").clientWidth,right:$("cl-dialog").getBoundingClientRect().right<=innerWidth}));
        expect(d.over<=0 && d.right,width+" dialog: "+JSON.stringify(d));
        await evaluate('$("cl-dialog").close()');
      }
    } finally {
      await s("Emulation.clearDeviceMetricsOverride");
      await evaluate("Cleanup.chosen.clear();clMarks()");
    }
  });
}
