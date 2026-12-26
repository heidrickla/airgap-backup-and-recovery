const REVISION = "destination-revision-1";

export function withDestinations(overview) {
  const d = JSON.parse(overview);
  const timer = (days,time,every_hours,enabled = true) => ({
    installed:true,enabled,active:enabled,schedule:{days,time,zone:"UTC",every_hours},
    next:enabled ? d.now+3600 : null,last:d.now-3600
  });
  const point = (id,status,age) => ({id,status,created:d.now-age,bytes:2_500_000_000,objects:14});
  d.inventory.disk.stages.push({id:"20261117T030405-a1b2c3",bytes:4194304,time:d.now-1,
    archive:{profile:"00000000000000ae",name:"Removed archive",provider:"azure",set:"1700000000-0123456789abcdef0123456789abcdef"}});
  d.destinations = {
    revision:REVISION,primary:"local",error:null,
    network:{current:"local",targets:[
      {id:"local",name:"local",label:"Local backup disk",kind:"local",available:true},
      {id:"nas",label:"Backup NAS",kind:"nfs",path:"/mnt/backup/exports/engine",available:true},
      {id:"offline-nas",label:"Disconnected share",kind:"smb",path:"/mnt/offline/smb",available:false}
    ]},
    connections:[
      {id:"object-store",label:"B2 site connection",provider:"b2"},
      {id:"deep-store",label:"Azure site connection",provider:"azure"}
    ],
    profiles:[
      {id:"b2-archive",name:"Independent B2",provider:"b2",truncated:true,prefix:"archives/offsite-b2/",
        timer:timer([1,3,5],"03:15",6),last:{time:d.now-3600,ok:true,message:"Verified committed set."},
        sets:[point("b2-new","online",300),point("b2-old","online",900)]},
      {id:"azure-archive",name:"Quarterly Azure",provider:"azure",account:"fixturesyntheticarchiveaccount",container:"recovery",
        prefix:"archives/quarterly/archive-fixture-long-prefix-that-must-wrap-at-phone-width/",
        timer:timer([2],"05:05",0),last:{time:d.now-7200,ok:false,message:"Archive inspection needs attention."},
        sets:[point("azure-offline","offline",120),point("azure-rehydrating","rehydrating",320),
          point("azure-online","online",520),point("azure-unavailable","unavailable",620)]},
      {id:"retired-archive",name:"Retired profile",provider:"b2",prefix:"archives/retired/",
        timer:timer([7],"04:00",0,false),sets:[]}
    ]
  };
  return JSON.stringify(d);
}

export async function testDestinations({evaluate,check:checkCase,expect,s,sleep,posted,pageErrors}) {
  const beforeErrors = pageErrors().length;
  const js = fn => evaluate(`(${fn.toString()})()`);
  const click = (op,id = "") => evaluate(`document.querySelector(${JSON.stringify(`[data-st-op="${op}"][data-st-id="${id}"]`)}).click()`);
  const pick = (id,set) => evaluate(`(() => {
    const select = document.querySelector(${JSON.stringify(`[data-st-select="${id}"]`)});
    select.focus();
    select.value=${JSON.stringify(set)};
    select.dispatchEvent(new Event("change",{bubbles:true}));
  })()`);
  const close = (id,button) => evaluate(`(async () => {
    const dialog = $(${JSON.stringify(id)}), button = $(${JSON.stringify(button)});
    if (!dialog.open) return false;
    if (button.disabled) throw new Error("Action button is disabled: " + button.textContent);
    const closed = new Promise(resolve => dialog.addEventListener("close",resolve,{once:true}));
    button.click();
    await closed;
    return true;
  })()`);
  const confirm = async () => expect(await close("dlg","dlg-ok"),"confirmation dialog did not open");
  const cleanup = async () => { await close("ir-dialog","ir-cancel"); await close("dlg","dlg-no"); };
  const check = (name,fn) => checkCase(name,async () => {
    try { await fn(); }
    finally { await cleanup(); }
  });
  const until = async (ready,why) => {
    const deadline = Date.now()+3500;
    while (!(await ready())) {
      if (Date.now() >= deadline) throw new Error(why);
      await sleep(25);
    }
  };
  const action = async (index,task,{pending = false} = {}) => {
    await until(() => !!posted[index],"no request for " + JSON.stringify(task));
    expect(posted[index].kind === "destination" && Object.entries({revision:REVISION,...task}).every(([key,value]) =>
      JSON.stringify(posted[index].task?.[key]) === JSON.stringify(value)),JSON.stringify({task,actual:posted[index]}));
    expect(!Object.hasOwn(posted[index],"confirm"),JSON.stringify(posted[index]));
    if (pending) await until(() => evaluate("STORAGE_UI.pending.size === 0"),"storage operation stayed pending");
    await evaluate("load()");
    return posted[index];
  };
  const enter = value => evaluate(`$("dlg-in").value=${JSON.stringify(value)}; $("dlg-in").dispatchEvent(new Event("input"))`);

  await evaluate('load().then(()=>$("nav-storage").click())');

  await check("Storage distinguishes the primary repository from each independent archive schedule",async () => {
    const n = posted.length;
    const dom = await js(() => {
      const root = $("storage-root");
      const b = (op,id) => root.querySelector(`[data-st-op="${op}"][data-st-id="${id}"]`);
      const visible = !($("v-storage").hidden || W.view !== "storage");
      const result = {visible,primary:root.querySelector(".st-current .st-name").textContent,
        schedules:[...root.querySelectorAll(".st-schedule p:first-child")].map(el=>el.textContent),
        local:b("primary","local").disabled,unavailable:b("primary","offline-nas").disabled,
        azurePrimary:!!b("primary","azure-archive"),scheduledRemoval:!!b("remove","b2-archive"),
        badStage:b("stage","azure-archive").disabled,
        labels:[...root.querySelectorAll("button")].every(button=>button.textContent.trim()),
        fields:[...root.querySelectorAll("select")].every(select=>select.labels?.length)};
      b("primary","offline-nas").click();
      b("stage","azure-archive").click();
      return result;
    });
    expect(dom.visible && dom.primary === "Local backup disk" && dom.schedules.some(line=>line.includes("Mon, Wed, Fri") && line.includes("03:15")) &&
      dom.schedules.some(line=>line.includes("Tue") && line.includes("05:05")) &&
      dom.local && dom.unavailable && !dom.azurePrimary && !dom.scheduledRemoval && dom.badStage && dom.labels && dom.fields &&
      posted.length === n,JSON.stringify(dom));
  });

  await check("Add archive requires a provisioned connection and rejects the current store prefix",async () => {
    const n = posted.length;
    const unavailable = await js(() => {
      const original = D;
      D = structuredClone(D);
      D.destinations.connections = [];
      renderStorage(D);
      const button = document.querySelector('[data-st-op="add"]');
      button.click();
      const guarded = button.disabled && !$('ir-dialog').open && $('storage-root').textContent.includes("Provision a cloud connection");
      D = original;
      renderStorage(D);
      return guarded;
    });
    expect(unavailable && posted.length === n,"Add archive was available without a provisioned connection");
    await click("add");
    const draft = await js(() => {
      const form = $("ir-fields");
      $("st-name").value="Restore history";
      $("st-name").dispatchEvent(new Event("input"));
      const suggestion=$("st-prefix").value;
      $("st-connection").value="deep-store";
      $("st-prefix").value="airgap-store/";
      $("st-prefix").dispatchEvent(new Event("input"));
      $("ir-ok").click();
      const rejected=$("ir-error").textContent;
      $("st-prefix").value="restore/history";
      const title = $($("ir-dialog").getAttribute("aria-labelledby")).textContent;
      const bound = $("st-connection").labels[0].control === $("st-connection");
      return {suggestion,rejected,title,bound,passwords:form.querySelectorAll('input[type="password"]').length,open:$("ir-dialog").open};
    });
    expect(draft.open && !draft.passwords && draft.bound && draft.title === "Add cloud archive" &&
      draft.suggestion === "airgap-archives/restore-history/" && draft.rejected.includes("separate archive folder") &&
      posted.length === n,JSON.stringify(draft));
    expect(await close("ir-dialog","ir-ok"),"archive form did not submit");
    await action(n,{op:"add",connection:"deep-store",name:"Restore history",prefix:"restore/history/"},{pending:true});
  });

  await check("Storage tests network and cloud targets and refreshes the selected archive status",async () => {
    let n = posted.length;
    await click("test","nas");
    const pending = await js(() => {
      const button=document.querySelector('[data-st-op="test"][data-st-id="nas"]');
      button.click();
      return {disabled:button.getAttribute("aria-disabled"),text:button.textContent};
    });
    await action(n++,{op:"test",id:"nas"},{pending:true});
    expect(pending.disabled === "true" && pending.text === "Working…" && posted.length === n,JSON.stringify({pending,actions:posted.slice(n-1)}));
    await click("test","b2-archive");
    await action(n++,{op:"test",id:"b2-archive"},{pending:true});
    await pick("b2-archive","b2-old");
    await click("list","b2-archive");
    await action(n++,{op:"list",id:"b2-archive"},{pending:true});
    const selected = await js(() => document.querySelector('[data-st-select="b2-archive"]').value);
    await click("status","b2-archive");
    await action(n,{op:"status",id:"b2-archive",set:"b2-old"},{pending:true});
    expect(selected === "b2-old",selected);
  });

  await check("a typed primary change identifies the network or B2 target without releasing the current copy",async () => {
    let n = posted.length;
    for (const [id,name] of [["nas","Backup NAS"],["b2-archive","Independent B2"]]) {
      await click("primary",id);
      await enter(id);
      const dialog = await js(() => ({typed:$("dlg-w").textContent,blocked:$("dlg-ok").disabled,message:$("dlg-b").textContent}));
      expect(dialog.typed === name && dialog.blocked && dialog.message.includes("copies and verifies the full store"),JSON.stringify(dialog));
      await enter(name);
      await confirm();
      await action(n++,{op:"primary",id,confirm:id});
    }
    const isolated = await js(() => {
      const original = D;
      const newer = structuredClone(D);
      newer.destinations.primary="b2-archive";
      D=newer;
      renderStorage(D);
      const row=document.querySelector('[data-st-op="copy"][data-st-id="b2-archive"]').closest(".st-profile");
      const result={primary:$("storage-root").querySelector(".st-current").innerText,
        selects:!!row.querySelector("[data-st-op=schedule]"),remove:!!row.querySelector("[data-st-op=remove]"),
        primaryDisabled:row.querySelector("[data-st-op=primary]").disabled};
      D=original;
      renderStorage(D);
      return result;
    });
    expect(isolated.primary.includes("once Backblaze B2 has it") && isolated.primaryDisabled && !isolated.selects && !isolated.remove,JSON.stringify(isolated));
  });

  await check("copy, Azure rehydration and staging submit the selected profile and exact set",async () => {
    let n = posted.length;
    for (const id of ["b2-archive","azure-archive"]) {
      await click("copy",id);
      const cost = await js(() => $("dlg-b").textContent);
      expect(cost.includes(id === "azure-archive" ? "full archive set" : "operation charges"),cost);
      await confirm();
      await action(n++,{op:"copy",id});
    }
    await pick("azure-archive","azure-unavailable");
    const unavailable = await js(() => ["stage","rehydrate"].every(op =>
      document.querySelector(`[data-st-op="${op}"][data-st-id="azure-archive"][data-st-set="azure-unavailable"]`)?.disabled));
    await pick("azure-archive","azure-rehydrating");
    const rehydrating = await js(() => document.querySelector('[data-st-op="stage"][data-st-id="azure-archive"]').disabled);
    await pick("azure-archive","azure-offline");
    await click("rehydrate","azure-archive");
    const cost = await js(() => $("dlg-b").textContent);
    await confirm();
    await action(n++,{op:"rehydrate",id:"azure-archive",set:"azure-offline"});
    await pick("azure-archive","azure-online");
    await click("stage","azure-archive");
    await confirm();
    await action(n++,{op:"stage",id:"azure-archive",set:"azure-online"});
    await pick("b2-archive","b2-old");
    await click("stage","b2-archive");
    await confirm();
    await action(n,{op:"stage",id:"b2-archive",set:"b2-old"});
    expect(unavailable && rehydrating && cost.includes("Retrieval can incur charges"),JSON.stringify({unavailable,rehydrating,cost}));
  });

  await check("archive schedules retain edits through refresh and pause or resume independently",async () => {
    let n = posted.length;
    await click("schedule","azure-archive");
    const draft = await js(async () => {
      const origin = {time:$("jb-time").value,days:[...document.querySelectorAll("[data-jb-day]:checked")].map(day=>day.value)};
      const time = $("jb-time");
      time.value="06:45";
      time.focus();
      $("jb-repeat").value="8";
      $("jb-enabled").checked=false;
      await load();
      return {origin,time:time.value,same:$("jb-time") === time,focus:document.activeElement.id};
    });
    expect(draft.same && draft.focus === "jb-time" && draft.origin.time === "05:05" &&
      draft.origin.days.join(",") === "2" && draft.time === "06:45",JSON.stringify(draft));
    expect(await close("ir-dialog","ir-ok"),"schedule form did not proceed");
    const body = await js(() => $("dlg-b").textContent);
    await confirm();
    await action(n,{op:"schedule",id:"azure-archive",enabled:false});
    const schedule = posted[n].task.schedule;
    expect(body.includes("Pause future scheduled copies") && schedule.days.join(",") === "2" &&
      schedule.time === "06:45" && schedule.zone === "UTC" && schedule.every_hours === 8,JSON.stringify({body,schedule}));
    await click("schedule","retired-archive");
    const wasPaused = await js(() => {
      const enabled = $("jb-enabled");
      const paused = !enabled.checked;
      enabled.checked = true;
      return paused;
    });
    expect(wasPaused && await close("ir-dialog","ir-ok"),"paused archive schedule did not proceed");
    const resume = await js(() => $("dlg-b").textContent);
    await confirm();
    await action(++n,{op:"schedule",id:"retired-archive",enabled:true,schedule:{days:[7],time:"04:00",zone:"UTC",every_hours:0}});
    expect(resume.includes("A missed run may start on resume"),resume);
  });

  await check("only an inactive archive profile can be removed, with the displayed name typed",async () => {
    const n = posted.length;
    await click("remove","retired-archive");
    await enter("retired-archive");
    const guarded = await js(() => ({blocked:$("dlg-ok").disabled,body:$("dlg-b").textContent}));
    await enter("Retired profile");
    await confirm();
    await action(n,{op:"remove",id:"retired-archive",confirm:"retired-archive"});
    expect(guarded.blocked && guarded.body.includes("Existing cloud data stays in place"),JSON.stringify(guarded));
  });

  await check("a refreshed Storage revision rejects an open schedule and a typed primary confirmation",async () => {
    const n = posted.length;
    const newer = () => js(() => {
      D=structuredClone(D);
      D.destinations.revision="changed-revision";
      renderStorage(D);
    });
    await click("schedule","b2-archive");
    await newer();
    const stale = await js(() => {
      $("ir-ok").click();
      return {open:$("ir-dialog").open,error:$("ir-error").textContent};
    });
    expect(stale.open && stale.error.includes("Storage settings changed") && posted.length === n,JSON.stringify(stale));
    await cleanup();
    await evaluate("load()");
    await click("primary","b2-archive");
    await newer();
    await enter("Independent B2");
    const blocked = await js(() => $("dlg-ok").disabled);
    if (!blocked) await confirm();
    await sleep(180);
    const notice = await js(() => $("toast").textContent);
    await cleanup();
    await evaluate("load()");
    expect(posted.length === n && (blocked || notice.includes("Storage settings changed")),JSON.stringify({notice,submitted:posted[n]}));
  });

  await check("Find set validates an older ID and asks the selected provider without changing profiles",async () => {
    const n=posted.length;
    await click("find","b2-archive");
    await evaluate('$("st-find-id").value="../outside"; $("ir-ok").click()');
    expect(await js(()=>$("ir-dialog").open && !!$("ir-error").textContent) && posted.length===n,"accepted invalid ID");
    await evaluate('$("st-find-id").value="older-commit"; $("ir-ok").click()');
    await action(n,{op:"status",id:"b2-archive",set:"older-commit"},{pending:true});
    expect(await js(()=>!!document.querySelector(".st-profile .st-note")?.textContent.includes("older copies")),"no truncated-list note");
  });

  await check("Staged archives read the selected stage after its profile is gone, review restore and offer a matching download",async()=>{
    const n=posted.length, stage="20261117T030405-a1b2c3", point="20261117-010101_database";
    const press=op=>evaluate(`document.querySelector('[data-archive="${op}"]').click()`);
    const waiting=async op=>until(()=>evaluate(`!!document.querySelector('[data-archive="${op}"]:not([aria-disabled])')`),"no ready "+op);
    try {
      await s("Emulation.setDeviceMetricsOverride",{width:390,height:850,deviceScaleFactor:1,mobile:true});
      await js(()=>{const b=document.querySelector('[data-st-op="open"]'); b.focus(); b.click();});
      await waiting("files");
      await press("verify");
      await until(()=>js(()=>$("st-browser-status").textContent==="Point checked"),"no verification receipt");
      await press("files");
      await waiting("restore");
      const state=await js(async ()=>{
        const target=document.querySelector('[data-archive="restore"]');
        target.focus(); await load();
        return {retained:document.activeElement===target, noOverflow:$("ir-dialog").scrollWidth <= $("ir-dialog").clientWidth+1,
          text:$("st-browser-view").textContent, escaped:!$("st-browser-view").querySelector("img")};
      });
      expect(state.retained && state.noOverflow && state.escaped && state.text.includes("raw<img>"),JSON.stringify(state));
      await press("restore");
      expect(await close("dlg","dlg-no") && posted.length===n+3,"cancel sent an action");
      await press("restore");
      await confirm();
      await until(()=>js(()=>!!$("st-browser-download").querySelector('a[href="/api/download/20261117T020000-cccccc"]')),"no download link");
      const sent=posted.slice(n);
      expect(sent.length===4 && sent.every(a=>a.kind==="archive-recovery" && a.stage===stage) &&
        sent.map(a=>a.task.op).join(",")==="list,verify,files,restore" &&
        sent.slice(1).every(a=>a.task.snapshot===point) && sent[3].task.index===0 && sent[3].task.bytes===4194304 && sent[3].task.name.endsWith("raw<img>"),JSON.stringify(sent));
      await press("back"); await waiting("files");
      await close("ir-dialog","ir-cancel");
      expect(await js(()=>document.activeElement?.dataset.stOp==="open"),"stage opener lost focus");
    } finally {
      await s("Emulation.clearDeviceMetricsOverride");
    }
  });

  await check("Storage keeps unexpired archive downloads and copy outcomes after a refresh",async () => {
    const result=await js(()=>{
      const copy=structuredClone(D), id="20261117T020000-cccccc";
      copy.inventory.disk.stages=[];
      copy.destinations.primary="b2-archive";
      copy.destinations.primary_receipt={time:copy.now-90,ok:true,committed:false};
      copy.destinations.profiles[0].last_copy={time:copy.now-50,ok:false,message:"Copy failed before test"};
      const finished={id,state:"ok",download:id+".archive",download_name:"disk<img>.raw",finished:copy.now-100,
        archive_operation:{stage:"20261117T030405-a1b2c3",snapshot:"20261117-010101_database",member:0}};
      copy.archive_actions=[finished,{...finished,id:"20261117T020001-cccccc",state:"running",finished:null}];
      try {
        renderStorage(copy);
        const root=$("storage-root"), a=root.querySelector(".st-stages a");
        const state={href:a?.getAttribute("href"),name:a?.textContent,clean:!root.querySelector(".st-stages img"),
          unconfirmed:root.textContent.includes("Commit unconfirmed"), copy:root.textContent.includes("Copy failed before test"),
          running:root.textContent.includes("Running"), count:root.querySelectorAll(".st-stages a").length};
        a?.focus();
        renderStorage(copy);
        state.focus=document.activeElement?.getAttribute("href")===state.href;
        copy.now+=7100;
        copy.destinations.primary_receipt.committed=true;
        renderStorage(copy);
        state.expired=!root.querySelector(".st-stages a");
        state.verified=root.textContent.includes("Commit verified");
        return state;
      } finally { renderStorage(D); }
    });
    expect(result.href==="/api/download/20261117T020000-cccccc" && result.name==="Download disk<img>.raw" &&
      result.count===1 && result.unconfirmed && result.copy && result.clean && result.running && result.expired &&
      result.verified && result.focus,JSON.stringify(result));
  });

  await check("Storage retains selected set and focus and fits the page and dialogs at phone widths",async () => {
    await pick("b2-archive","b2-old");
    const retained = await js(async () => {
      await load();
      const select = document.querySelector('[data-st-select="b2-archive"]');
      return [select.value,document.activeElement===select,$("v-storage").getAttribute("aria-label")];
    });
    expect(retained[0] === "b2-old" && retained[1] && retained[2],JSON.stringify(retained));
    try {
      for (const width of [1440,900,650,390,320]) {
        await s("Emulation.setDeviceMetricsOverride",{width,height:900,deviceScaleFactor:1,mobile:width<600});
        const layout = await js(() => {
          const area = $("storage-root");
          const region = area.getBoundingClientRect();
          const outside=[...area.querySelectorAll("button,dd,select")].filter(el=>{
            const rect=el.getBoundingClientRect();
            return rect.width && (rect.left < region.left-1 || rect.right > region.right+1 || (el.tagName==="DD" && el.scrollWidth > el.clientWidth+1));
          }).map(el=>el.textContent.trim());
          area.querySelector('[data-st-op="add"]').click();
          const dialog=$("ir-dialog");
          return {outside,page:document.documentElement.scrollWidth-document.documentElement.clientWidth,
            modal:dialog.scrollWidth-dialog.clientWidth,label:$($(dialog.id).getAttribute("aria-labelledby")).textContent};
        });
        await cleanup();
        expect(!layout.outside.length && layout.modal<=1 && layout.page<=0 && layout.label === "Add cloud archive",width+" "+JSON.stringify(layout));
      }
    } finally {
      await s("Emulation.clearDeviceMetricsOverride");
    }
    expect(pageErrors().length === beforeErrors,JSON.stringify(pageErrors().slice(beforeErrors)));
  });
  await evaluate('go("home")');
}
