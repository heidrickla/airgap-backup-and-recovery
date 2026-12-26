// The same page on two servers: one that backs up everything Airgap knows, with an inventory
// written by hand and in America/Chicago, and one that has only ever backed up one Linux server,
// in UTC. What the second leaves out must never be missing on the first.
import fs from "node:fs";
import path from "node:path";

export async function testNewcomer({evaluate,check,expect,s,sleep,pageErrors}, serve, fixture) {
  const until=async(expression,why)=>{
    for (let i=0;i<100;i++) {
      if (await evaluate(`!!(${expression})`)) return;
      await sleep(50);
    }
    throw new Error(why || "waited in vain for "+expression);
  };
  // The number makes each address a new page: the same one again would only move the fragment.
  let visit=0;
  const open=async zone=>{
    const search=`?zone=${encodeURIComponent(zone)}&visit=${++visit}`, origin=await evaluate("location.origin");
    await s("Page.navigate",{url:`${origin}/${search}#/home`});
    await until(`location.search===${JSON.stringify(search)} && typeof D!=="undefined" && D`);
  };
  const view=async(name,panel)=>{ await evaluate(`go(${JSON.stringify(name)}${panel ? ","+JSON.stringify(panel) : ""})`); await sleep(80); };
  const text=id=>evaluate(`$(${JSON.stringify(id)}).textContent`);
  const errors=pageErrors().length;

  const disk={mount:"/var/backups/vmimages",total:4e12,avail:3e12};

  // ---------- a server that is set up already ----------

  await check("a server that backs up everything keeps every kind, count and zone name",async()=>{
    const restore=serve(d=>{
      delete d.inventory.monitored;
      // Its backups are on a share, and this disk only serves exports and restores.
      Object.assign(d.inventory.disk,{filesystems:[disk],restore_bytes:3e9});
      d.destinations={...d.destinations,network:{current:"nas",targets:[{id:"local",path:disk.mount},{id:"nas",path:"/mnt/nas/airgap"}]}};
      if (d.engine.systems?.length) throw new Error("this fixture must have no connected system");
    });
    try {
      await open("America/Chicago");
      const had=await evaluate(`(()=>{
        const inv=D.inventory, images=inv.b2.vms.flatMap(v=>v.points).filter(p=>p.complete===true).length;
        const other=images+inv.b2.vcenter.length+inv.mirrors.groups.reduce((n,g)=>n+g.repos.length,0)+Math.max(inv.ha.count,inv.ha.commits.length)+inv.ca.length;
        const local=D.engine.points.filter(p=>p.in_store).length, stations=workstationRecoveryPoints(D).length;
        return {local,stations,other,assets:D.assets.map(a=>[a.name,a.kind]),kinds:KINDS.map(k=>k.name)};
      })()`);
      expect(had.local && had.other && had.assets.length>2,"the fixture has too little: "+JSON.stringify(had));
      const n=x=>x.toLocaleString("en-US");
      expect(await text("k-points")===n(had.local+had.stations+had.other),"points: "+await text("k-points"));
      expect(await text("k-points-l")===`${n(had.local)} VM · ${n(had.stations)} computer · ${n(had.other)} other`,await text("k-points-l"));
      const rows=await evaluate(`[...$("assets").querySelectorAll("tbody tr td:first-child")].map(c=>[c.querySelector("b").textContent,c.querySelector("small").textContent])`);
      expect(JSON.stringify(rows)===JSON.stringify(had.assets),JSON.stringify(rows));
      expect((await evaluate(`$("activity-title").textContent`))==="VM backupsLast 14 days · CT",await text("activity-title"));
      expect((await evaluate(`document.querySelector(".clock").textContent`)).endsWith(" CT"),"clock");
      expect(/ CT · Updated .* CT · /.test(await text("foot")),await text("foot"));
      const lanes=await evaluate(`[...$("tl").querySelectorAll(".row label")].map(x=>x.textContent)`);
      for (const lane of ["vCenter","HA config","Root CA"]) expect(lanes.includes(lane),"the timeline lost "+lane+": "+lanes);
      expect(await evaluate(`[...document.querySelectorAll("h2")].some(h=>h.textContent==="Schedule24 h, Central")`),"schedule heading");

      const disks=await text("targets");
      expect(disks.includes("Working space for VM exports and the files being restored · 3.0 GB restored") && !disks.includes("Holds the backups"),disks);

      await view("restore");
      const kinds=await evaluate(`[...document.querySelectorAll("#rs-kinds [data-rk] > span:nth-child(2)")].map(x=>x.firstChild.textContent)`);
      expect(kinds.length===9 && JSON.stringify(kinds)===JSON.stringify(had.kinds),"kinds: "+kinds);
      const page=await evaluate(`({others:$("rs-others").hidden,clean:$("cleanroom").hidden,first:W.kind,all:$("rs-machine").options[0]?.textContent})`);
      expect(page.others && !page.clean && page.first==="vm" && page.all==="All VMs",JSON.stringify(page));

      await view("points");
      const chips=await evaluate(`[...$("rp-chips").querySelectorAll("[data-rpt]")].map(x=>x.dataset.rpt)`);
      expect(chips.join()==="all,tree,vm,engine,vcenter,repo,ha,ca","chips: "+chips);
      expect(await evaluate(`$("rp-table").querySelector("th:nth-child(2)").textContent`)==="Time (Central)","time heading");
      expect((await text("rp-sub")).endsWith(" Central."),await text("rp-sub"));
    } finally { restore(); }
  });

  await check("a server that finds out by itself what it backs up hides only what it never had",async()=>{
    const restore=serve(d=>{
      const inv=d.inventory;
      inv.monitored={exports:true,vcenter:true,mirrors:true,ha:true,ca:true,history:true,store:true,local_disk:true,scratch:true};
      inv.ca=[];
    });
    try {
      await open("America/Chicago");
      await view("restore");
      const kinds=()=>evaluate(`[...document.querySelectorAll("#rs-kinds [data-rk]")].map(x=>x.dataset.rk).join()`);
      expect((await kinds()).split(",").includes("ca"),"a kind that is set up and still empty is missing: "+await kinds());
    } finally { restore(); }
  });

  // ---------- a newcomer's server ----------

  const doc=JSON.parse(fs.readFileSync(path.join(path.dirname(fixture),"newcomer.json"),"utf8"));
  const [newest,older]=doc.engine.systems;
  const restore=serve(d=>{
    for (const key of Object.keys(d)) delete d[key];
    Object.assign(d,doc);
    d.inventory.disk.filesystems=[disk];
  });
  try {
    await open("UTC");
    await check("a connected server is one protected system by name on the Overview",async()=>{
      const row=await evaluate(`[...$("assets").querySelectorAll("tbody tr")].map(r=>[...r.cells].map(c=>c.innerText.trim().replace(/\\s+/g," ")))`);
      expect(row.length===1,JSON.stringify(row));
      expect(row[0][0]==="web01 Linux server · 10.77.0.11" && row[0][1].endsWith("On target") && row[0][2]==="2 d" && row[0][3]==="2",JSON.stringify(row));
      expect(await text("ring-n")==="1/1",await text("ring-n"));
      expect(await text("k-points")==="2" && await text("k-points-l")==="0 VM · 2 computer · 0 other",await text("k-points-l"));
      expect(await text("day-summary")==="2 backups in 14 days",await text("day-summary"));
      expect(/ · 2\.5 GB backed up · 2 runs$/.test(await evaluate(`[...$("activity-days").children].find(b=>!b.className).title`)),await evaluate(`[...$("activity-days").children].find(b=>!b.className).title`));
      const disks=await evaluate(`[...$("targets").querySelectorAll("span")].map(x=>x.textContent)`);
      expect(disks.includes("Holds the backups and the files being restored") && !/scratch|staged|OVF/.test(disks.join()),disks.join());
      const away=await evaluate(`(()=>{
        const d=structuredClone(D);
        d.inventory.disk.filesystems=[{mount:"/var/backups/vmimages",total:0,avail:0,mounted:false}];
        const seen=()=>{ renderTargets(d); return $("targets").textContent; }, here=seen();
        d.destinations.network.current="elsewhere";
        const there=seen();
        renderTargets(D);
        return {here,there};
      })()`);
      expect(away.here.includes("Not connected") && !away.there.includes("/var/backups/vmimages"),JSON.stringify(away));
      expect((await text("activity-title")).startsWith("Backups"),await text("activity-title"));
      expect(await evaluate(`[...$("activity-days").children].filter(b=>!b.className && b.querySelector("i").getBoundingClientRect().height>5).length`)===1,"the day with two backups has no bar");
      expect(await text("alert-count")==="No active alerts",await text("alerts"));
      expect(!(await evaluate(`document.body.innerHTML.includes(">native-")`)),"a store name is on the page");
      expect((await text("k-b2-l"))==="Free for backups · 15 GB is kept free",await text("k-b2-l"));
      const lanes=await evaluate(`[...$("tl").querySelectorAll(".row label")].map(x=>x.textContent)`);
      expect(lanes.join()==="web01","timeline: "+lanes);
      expect(await evaluate(`$("eng-points").querySelectorAll("tbody").length===2 && $("eng-points").textContent.includes("web01") && !$("eng-points").textContent.includes("No engine snapshot")`),"engine points card");
    });

    await check("every time is in the server's own zone",async()=>{
      const said=await evaluate(`({clock:document.querySelector(".clock").textContent,foot:$("foot").textContent,title:$("activity-title").textContent,when:when(D.now)})`);
      expect(said.clock.endsWith(" UTC") && said.foot.includes(" UTC ·") && said.title.endsWith("· UTC") && said.when.endsWith("12:00"),JSON.stringify(said));
      expect(!(await evaluate(`/\\bCT\\b|Central/.test(document.body.innerText)`)),"a Central time label is left");
      const names=await evaluate(`[zoneAt(D.now),zoneLong()]`);
      expect(names.join()==="UTC,UTC",names.join());
    });

    await check("the points of a connected server open its files",async()=>{
      await view("points");
      const chips=await evaluate(`[...$("rp-chips").querySelectorAll("[data-rpt]")].map(x=>x.textContent.trim())`);
      expect(chips.includes("Servers and other systems 2"),chips.join());
      expect(await evaluate(`$("rp-table").querySelectorAll("tr.rp-point").length`)===2,"points listed");
      // The older one, since the newest is chosen without a click.
      await evaluate(`[...$("rp-table").querySelectorAll("[data-pt]")].at(-1).click()`);
      await until(`W.view==="restore" && W.kind==="files"`);
      expect(await evaluate(`W.sel.files`)===older.snapshot,"another point is chosen");
      await view("home");
      await evaluate(`document.querySelector("#assets [data-asset]").click()`);
      await until(`W.view==="restore" && W.vm==="web01" && W.kind==="files"`);
    });

    await check("Try getting a file back ends at the files of that one backup",async()=>{
      await evaluate(`(async()=>{ BU.plan={method:{method:"native",source:${JSON.stringify(newest.source)},object:"server"}}; await buRestore(); })()`);
      await until(`W.view==="restore"`);
      const page=await evaluate(`({points:[...document.querySelectorAll("#rs-points .prow")].map(x=>x.dataset.rp),act:$("rs-act").innerText,warn:!!$("rs-act").querySelector(".ir-warn"),
        files:$("rs-files").hidden,browse:$("gb-open").disabled,title:document.querySelector("#rs-points .prow b").textContent,sub:document.querySelector("#rs-points .prow b + span").textContent})`);
      expect(JSON.stringify(page.points)===JSON.stringify([newest.snapshot,older.snapshot]),"points: "+page.points);
      expect(!page.warn && !page.files && !page.browse,JSON.stringify(page));
      expect(page.title==="web01" && page.sub.includes("10.77.0.11"),JSON.stringify(page));
    });

    await check("One press of Browse files opens the files",async()=>{
      await evaluate(`(()=>{
        window.browseSaved=runAndWait; window.browsed=[];
        runAndWait=async(action,options)=>{
          browsed.push(action.task); options.onStart("r1");
          return {id:"r1",kind:action.kind,state:"ok",message:"Opened.",recovery_point:{kind:"native",key:action.task.snapshot},
            listing:{snapshot:action.task.snapshot,disk:"files",path:action.task.path,truncated:false,entries:[{name:"etc",kind:"d",size:0,mtime:1,target:null,lossy:false}]}};
        };
        clearGuestFiles(); pick("files",${JSON.stringify(older.snapshot)},"web01"); go("restore");
      })()`);
      try {
        await evaluate(`document.querySelector('[data-ra="browse"]').click()`);
        await until(`$("gb-list").textContent.includes("etc/")`);
        const seen=await evaluate(`({asked:browsed,focus:document.activeElement.id})`);
        expect(seen.asked.length===1 && seen.asked[0].op==="browse" && seen.asked[0].path==="/" && seen.asked[0].snapshot===older.snapshot && seen.focus==="gb-search",JSON.stringify(seen));
      } finally { await evaluate("runAndWait=browseSaved;clearGuestFiles();0"); }
    });

    await check("Jobs leaves out what nobody set up, behind one button",async()=>{
      await view("jobs");
      const [made]=await evaluate("D.protection.jobs");
      const paused=(id,kind,more={})=>({...made,id,kind,name:id,members:[],rules:[],running:false,last:null,retry:null,timer:{installed:true,enabled:false,active:false},...more});
      const seen=async jobs=>{
        await evaluate(`JOBS_UI.selected=null,JOBS_UI.unused=false,renderJobs({...D,protection:{...D.protection,jobs:${JSON.stringify(jobs)}}})`);
        return evaluate(`({names:[...document.querySelectorAll("[data-jb-job]")].map(x=>x.dataset.jbJob).join(),button:$("jb-unused").hidden ? "" : $("jb-unused").textContent,count:$("jb-count").textContent})`);
      };
      const idle=[paused("vm","engine"),paused("checks","service"),paused("export","image")];
      const first=await seen([idle[0],made,...idle.slice(1)]);
      expect(first.names===made.id && first.button==="Show unused jobs (3)" && first.count==="1 job",JSON.stringify(first));
      await evaluate(`$("jb-unused").click()`);
      const all=await evaluate(`[document.querySelectorAll("[data-jb-job]").length,$("jb-unused").textContent,$("jb-unused").getAttribute("aria-expanded")].join()`);
      expect(all==="4,Hide unused jobs (3),true",all);
      // Anything a person did with one keeps it on the list.
      const used=[["enabled",{timer:{installed:true,enabled:true,active:true}}],["ran",{last:{time:1,ok:true,message:"Done"}}],["fired",{timer:{installed:true,enabled:false,last:"Sat 2026-12-19 02:00:00 UTC"}}],
        ["members",{members:made.members}],["rules",{rules:[{source:"x",label:"All"}]}],["running",{running:true}],["broken",{timer:{installed:true,enabled:false,error:"Systemd cannot load this timer."}}]]
        .map(([id,more])=>paused(id,"service",more));
      const kept=await seen([...used,paused("own","managed")]);
      expect(kept.names==="enabled,ran,fired,members,rules,running,broken,own" && kept.button==="",JSON.stringify(kept));
      await evaluate("JOBS_UI.selected=null,renderJobs(D)");
    });

    await check("Restore shows what this server has and the rest on request",async()=>{
      await open("UTC");
      await view("restore");
      const seen=()=>evaluate(`({kinds:[...document.querySelectorAll("#rs-kinds [data-rk]")].map(x=>x.dataset.rk).join(),compact:$("rs-compact").options.length,
        clean:$("cleanroom").hidden,button:$("rs-others").hidden ? "" : $("rs-others").textContent,chosen:W.kind})`);
      const first=await seen();
      expect(first.kinds==="files" && first.compact===1 && first.chosen==="files" && first.clean && first.button==="Show other kinds",JSON.stringify(first));
      await evaluate(`$("rs-others").click()`);
      const all=await seen();
      expect(all.kinds.split(",").length===9 && !all.clean && all.button==="Show fewer kinds",JSON.stringify(all));
      await evaluate(`document.querySelector('[data-rk="repo"]').click(); $("rs-others").click()`);
      const kept=await seen();
      expect(kept.kinds==="files,repo" && kept.chosen==="repo","the chosen kind went away: "+JSON.stringify(kept));
    });
  } finally { restore(); }

  // A zone's letters, its long name, and what systemd writes for a timer there.
  for (const [zone,short,long,times] of [
    ["America/Chicago","CT","Central",[["Sat 2026-12-26 02:00:00 CST","2026-12-26T08:00:00Z"],["Wed 2026-07-01 02:00:00 CDT","2026-07-01T07:00:00Z"],
      ["Sun 2026-11-01 01:30:00 CDT","2026-11-01T06:30:00Z"],["Sun 2026-11-01 01:30:00 CST","2026-11-01T07:30:00Z"],["Sat 2026-12-26 02:00:00 UTC","2026-12-26T02:00:00Z"]]],
    ["Europe/Berlin","CET","CET",[["Sat 2026-12-26 02:00:00 CET","2026-12-26T01:00:00Z"]]],
    ["America/Sao_Paulo","GMT-3","GMT-3",[["Sat 2026-12-26 02:00:00 -03","2026-12-26T05:00:00Z"]]],
    ["Asia/Kolkata","IST","IST",[["Sat 2026-12-26 02:00:00 IST","2026-12-25T20:30:00Z"]]]]) {
    await open(zone);
    await check(`${zone} is named ${short}`,async()=>{
      const names=await evaluate("zoneNames(1798200000)");
      expect(names.short===short && names.long===long,JSON.stringify(names));
    });
    await check(`the next run is read as systemd writes it in ${zone}`,async()=>{
      for (const [said,at] of times) {
        const got=await evaluate(`timerSeconds(${JSON.stringify(said)})`);
        expect(got===Date.parse(at)/1000,`${said} was read as ${got && new Date(got*1000).toISOString()}`);
      }
      expect(await evaluate(`["n/a","tomorrow","",null].map(timerSeconds).every(t=>t===null)`),"something that is no time was read as one");
    });
  }

  await check("the page brings its own icon",async()=>{
    // Without one the browser asks for /favicon.ico, which is not there.
    expect(await evaluate(`document.querySelector('link[rel="icon"]')?.href.startsWith("data:image/svg+xml,")`),"no icon in the page");
  });
  await evaluate(`location.assign(location.origin+"/")`);
  await until(`!location.search && typeof D!=="undefined" && D`);
  await check("the newcomer checks leave no error in the page",async()=>expect(pageErrors().length===errors,pageErrors().slice(errors).join("\n")));
}
