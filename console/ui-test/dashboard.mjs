// Real hit boxes and focus after a refresh, including the narrowest supported phone.
export async function testWorkspaceAccess({check,evaluate,expect,s,posted}) {
  const before=posted.length;
  const js=fn=>evaluate("("+fn+")()");
  const resize=async width=>{
    await s("Emulation.setDeviceMetricsOverride",{width,height:800,deviceScaleFactor:1,mobile:width<700});
    await evaluate("new Promise(done=>requestAnimationFrame(()=>requestAnimationFrame(()=>done(true))))");
  };
  await check("a new site is led to one page and can still prepare its disk under Storage",async()=>{
    const result=await js(()=>{
      go("home","summary");
      const inv={...D.inventory,monitored:{store:false,exports:false},b2:{vms:[],vcenter:[]},
        mirrors:{groups:[]},ha:{count:0,commits:[]},ca:[]};
      const fresh={...D,inventory:inv,engine:{points:[]},infrastructure:{sources:[]},backup_progress:{},
        destinations:{...D.destinations,primary:"local",network:{current:"local",targets:[]}},
        maintenance:[{task:{op:"store-init"},disabled:null}]};
      const panel=$("first-backup"), disk='[data-st-op="initialize"]';
      try {
        renderFirstBackup(fresh);
        const links=[...panel.querySelectorAll("a")].map(a=>a.hash);
        const visible=!panel.hidden;
        renderStorage(fresh);
        const ready=!!$("storage-root").querySelector(disk);
        fresh.maintenance[0].disabled="Check the repository and its permissions.";
        renderStorage(fresh);
        const blocked=!$("storage-root").querySelector(disk) && $("storage-root").textContent.includes(fresh.maintenance[0].disabled);
        fresh.destinations.network.capacity={pack_bytes:268435456};
        fresh.maintenance[0].disabled=null;
        const existing=!firstDisk(fresh);
        fresh.engine.points=[{in_store:true}];
        renderFirstBackup(fresh);
        return {visible,links,ready,blocked,existing,finished:panel.hidden};
      } finally {
        renderFirstBackup(D);
        renderStorage(D);
      }
    });
    expect(result.visible && result.ready && result.blocked && result.existing && result.finished &&
      result.links.join(",")==="#/start",JSON.stringify(result));
  });
  await check("one running backup shows its entire estimate without a nested scroll on phones",async()=>{
    try {
      await evaluate('go("home","summary")');
      for(const width of [320,390,412,1440]){
        await resize(width);
        const status=await js(()=>{
          const job=D.backup_progress.jobs.find(j=>j.name==="Project files");
          if(!job) throw new Error("Missing active job with a completion estimate");
          renderBackupProgress({...D,backup_progress:{jobs:[job],unavailable:[]}});
          const list=$("active-backups");
          return {eta:list.innerText.includes("Backup ETA"),height:list.clientHeight,content:list.scrollHeight,
            width:list.clientWidth,required:list.scrollWidth};
        });
        expect(status.eta && status.height>0 && status.height>=status.content && status.width>=status.required,
          JSON.stringify({viewport:width,...status}));
      }
    } finally {
      await s("Emulation.clearDeviceMetricsOverride");
      await evaluate("renderBackupProgress(D)");
    }
  });
  await check("a keyboard can scroll backup progress, alerts and B2 uploads through a refresh",async()=>{
    const result=await js(()=>{
      go("home","summary");
      const rows=Array.from({length:16},(_,i)=>({name:"Backup "+i,host:"Demo",phase:"running",observed_at:D.now}));
      const state={...D,backup_progress:{jobs:rows,unavailable:[]},alerts:rows.map(job=>({title:job.name,level:"warn",detail:"Review",time:D.now}))};
      const test=(el,refresh)=>{
        if(!el || el.tabIndex!==0 || el.scrollHeight<=el.clientHeight) return false;
        el.focus();
        el.scrollTop=75;
        refresh(state);
        return el===document.activeElement && el.scrollTop===75;
      };
      try {
        renderBackupProgress(state);renderAlerts(state);
        const backups=test(document.querySelector(".backup-progress-list"),renderBackupProgress);
        const alerts=test($("alerts"),renderAlerts);
        go("backblaze");
        const uploads=$("b2-uploads").parentElement;
        uploads.focus();
        return {backups,alerts,uploads:uploads.tabIndex===0 && document.activeElement===uploads};
      } finally { renderBackupProgress(D);renderAlerts(D);go("home","summary"); }
    });
    expect(result.backups && result.alerts && result.uploads,JSON.stringify(result));
  });
  await check("B2 storage labels fit the card at every width and a single sample shows only its own date",async()=>{
    try {
      await evaluate('go("backblaze")');
      for(const width of [1440,320,390,970]){
        await resize(width);
        const status=await js(()=>{
          const svg=$("b2-chart").querySelector("svg");
          const bounds=svg.getBoundingClientRect();
          const labels=[...svg.querySelectorAll("text")];
          const fit=labels.length>=6 && labels.every(label=>{
            const r=label.getBoundingClientRect();
            const style=getComputedStyle(label);
            return parseFloat(style.fontSize)*label.getScreenCTM().a>=11 && style.fill!=="rgb(74, 91, 109)" &&
              r.left>=bounds.left-1 && r.right<=bounds.right+1 && r.top>=bounds.top-1 && r.bottom<=bounds.bottom+1;
          });
          const day=D.now;
          const node=document.createElement("div");
          node.innerHTML=storageChart({b2meta:{history:[{time:day,bucket:"<test>",bytes:2e12}]}}).svg;
          const tick=node.querySelectorAll("text");
          const legend=node.querySelector(".ckey");
          return {fit,one:tick.length===6 && tick[5].textContent===fmtDay.format(new Date(day*1000)),
            summary:legend.textContent.includes("<test>") && legend.textContent.includes("2.00 TB") && !legend.querySelector("test")};
        });
        expect(Object.values(status).every(Boolean),JSON.stringify({width,status}));
      }
      expect(before===posted.length,"chart resize submitted an action");
    } finally {
      await s("Emulation.clearDeviceMetricsOverride");
      await evaluate('go("home","summary")');
    }
  });
  await check("date buttons, tree toggles and B2 links have usable targets and uniquely named panels",async()=>{
    try {
      for(const width of [320,390,970,1440]){
        await resize(width);
        const status=await js(()=>{
          const sized=sel=>{
            const all=[...document.querySelectorAll(sel)].map(el=>el.getBoundingClientRect()).filter(r=>r.width);
            return all.length>0 && all.every(r=>r.width>=24 && r.height>=24 && r.left>=0 && r.right<=innerWidth+1);
          };
          go("home","summary");
          const chart=$("activity-days");
          const days=sized("#activity-days button") && chart.children.length===14 &&
            chart.querySelectorAll("button[tabindex='0'][aria-pressed='true']").length===1;
          const rows=[...chart.children].filter((b,i)=>i===0 || b.offsetTop!==chart.children[i-1].offsetTop);
          const labelsVisible=rows.every(b=>getComputedStyle(b.querySelector("small")).visibility==="visible");
          go("backblaze");
          const links=sized("#b2-caps .links a");
          const buckets=[...document.querySelectorAll("#b2-buckets, .bkt, .bkt .use div, .ckey")]
            .every(el=>el.clientWidth && el.scrollWidth<=el.clientWidth+1);
          go("inventory");
          const tree=$("iv-scope-select").clientWidth>0 ?
            sized("#iv-scope-select") : sized("button.iv-exp");
          go("protect");
          const labels=[...document.querySelectorAll(".jobs th")].map(th=>th.textContent.trim());
          go("jobs");
          const panels=$("jb-list").getAttribute("role")==="group" && !document.querySelector("main aside:is(#iv-detail,#jb-detail)") &&
            $("v-jobs").getAttribute("aria-label")!==document.querySelector(".jb-catalog")?.getAttribute("aria-label");
          return {days,labelsVisible,links,buckets,tree,panels,headers:labels.length>0 && labels.every(Boolean)};
        });
        expect(Object.values(status).every(Boolean),JSON.stringify({width,status}));
        if(width===320) {
          await evaluate('go("home","summary"); $("activity-days").lastElementChild.focus()');
          for(const [key,code,index] of [["ArrowUp",38,6],["ArrowDown",40,13],["Home",36,0],["End",35,13]]) {
            for(const type of ["keyDown","keyUp"]) await s("Input.dispatchKeyEvent",{type,key,code:key,windowsVirtualKeyCode:code});
            expect(await evaluate('document.activeElement===$("activity-days").children['+index+'] && document.activeElement.tabIndex===0'),key);
          }
        }
      }
      expect(before===posted.length,"navigation submitted an action");
    } finally {
      await s("Emulation.clearDeviceMetricsOverride");
      await evaluate('go("home","summary");$("main").focus()');
    }
  });
}

// Browser checks for the overview, including the compact navigation at real breakpoints.
export async function testDashboard({check, expect, evaluate, s, posted, sleep, centre, click}) {
  const js = f => evaluate("("+f.toString()+")()");
  const key = async key => {
    for (const type of ["keyDown","keyUp"]) await s("Input.dispatchKeyEvent",{type,key,code:key,windowsVirtualKeyCode:{Escape:27,Enter:13,ArrowLeft:37}[key]});
  };
  const visit = async selector => {
    const p=await centre(selector);
    expect(p,selector);
    await click(p.x,p.y);
  };
  const settle = () => evaluate("new Promise(done=>requestAnimationFrame(()=>requestAnimationFrame(()=>done(true))))");
  const before=posted.length;
  await check("Summary opens first, all cards remain reachable, and browser navigation preserves the selected panel",async()=>{
    const result=await js(()=>{
      const grid=$("dashboard");
      const cards=()=>[...grid.querySelectorAll(":scope > [data-card]:not([hidden])")].map(x=>x.dataset.card);
      const visible=cards(), summary=lastPanel;
      const groups=[...document.querySelectorAll("#board-bar a")].slice(0,-1).flatMap(a=>{
        a.click();
        return cards();
      });
      const active=$("panel-picker").value;
      $("panel-picker").value="all";
      $("panel-picker").dispatchEvent(new Event("change"));
      return {summary,visible,active,all:cards(),missing:cards().filter(id=>!groups.includes(id)),
        uri:location.hash,shown:$("board-bar").querySelector("a[aria-current]")?.dataset.panel};
    });
    expect(result.summary==="summary" && result.visible.includes("activity-chart") && !result.visible.includes("run-history") &&
      result.active==="infra" && result.all.length>20 && !result.missing.length &&
      result.shown==="all" && result.uri==="#/home/all",JSON.stringify(result));
    await visit('[data-panel="activity"]');
    await visit("#nav-jobs");
    expect(await evaluate('document.activeElement.id==="main" && location.hash==="#/jobs" && $("board-bar").hidden'),"Jobs did not receive focus");
    await evaluate("history.back()");
    for(let i=0;i<20 && !(await evaluate('W.view==="home" && lastPanel==="activity"'));i++) await sleep(40);
    expect(await evaluate('location.hash==="#/home/activity" && !document.querySelector("[data-card=run-history]").hidden'),"Back lost the activity panel");
    await evaluate('go("home","summary")');
  });

  await check("overview counts both committed workstation points once, excludes disabled schedules and labels partial B2 data",async()=>{
    const result=await js(()=>{
      const points=[{run:"point-one",time:123},{run:"point-two",time:456}];
      const d={...D, now:1797156000, backup_progress:{}, infrastructure:{sources:[]},
        protection:{jobs:[
          {name:"Paused",timer:{enabled:false,next:1797163220}},
          {name:"Inactive",timer:{enabled:true,active:false,next:1797163220}},
          {name:"Over",timer:{enabled:true,next:1797162500}},
          {name:"UTC next",timer:{enabled:true,next:"Sun 2026-12-13 11:00:00 UTC"}},
          {name:"Later",timer:{enabled:true,next:1797200000}}
        ]}, b2meta:{buckets:[{usage:{value:{bytes:40000}}},{error:"offline"}]}};
      const count=()=>Number($("k-points").textContent.replace(/\D/g,""));
      try {
        renderKpis(d);
        const base=count();
        d.backup_progress.workstation_points=[{host:"demo",points}];
        d.infrastructure.sources=[{platform:"server",report:"demo",status:{points:points.slice(0,1)}}];
        renderKpis(d);
        const n=count()-base, subtitle=$("k-points-l").textContent, next=$("k-next-l").textContent, b2=$("k-b2-l").textContent;
        renderKpis({...d,b2meta:null,protection:null});
        return {n,subtitle,next,b2,empty:[$("k-next").textContent,$("k-b2").textContent]};
      } finally { renderKpis(D); }
    });
    expect(result.n===2 && result.subtitle.includes("2 computer") && result.next.includes("UTC next") &&
      result.b2.includes("Partial or stale") && result.empty.every(x=>x==="—"),JSON.stringify(result));
  });

  await check("a new server lists only what it has, and a set-up server keeps every row",async()=>{
    const result=await js(()=>{
      const names=()=>[...$("targets").querySelectorAll(".tgt b:first-child")].map(b=>b.textContent).join("|")+
        "|"+[...$("tl").querySelectorAll(".row label")].map(l=>l.textContent).join("|");
      const draw=d=>{ renderTargets(d); renderTimeline(d); renderAssets(d); renderProtect(d); return names(); };
      const words=["Backblaze","Git mirrors","Home Assistant","vCenter","HA config","Root CA"];
      const d=structuredClone(D), inv=d.inventory, off=Object.fromEntries(
        ["exports","vcenter","mirrors","ha","ca","history","store","local_disk","scratch"].map(k=>[k,false]));
      try {
        const full=draw(d);
        // Copies that are still there keep their row after the thing itself is switched off.
        const kept=draw({...d,inventory:{...inv,monitored:off,b2:{...inv.b2,total_bytes:1}}});
        const unit={job:"airgap-vm-images",description:"airgap-vm-images.service",enabled:"",next:null};
        const empty=draw({...d,assets:[],units:[unit],inventory:{...inv,monitored:off,b2:{...inv.b2,vms:[],vcenter:[],total_bytes:0},
          mirrors:{...inv.mirrors,groups:[]},ha:{...inv.ha,count:0,commits:[]},ca:[],disk:{...inv.disk,mirrors_bytes:0,ca_bytes:0}}});
        return {full:words.filter(w=>!full.includes(w)),kept:kept.includes("Backblaze"),empty:words.filter(w=>empty.includes(w)),
          assets:$("assets").textContent.includes("Nothing is backed up yet"),jobs:$("pane-protect").textContent.includes("No service jobs are installed")};
      } finally { draw(D); }
    });
    expect(JSON.stringify(result)===JSON.stringify({full:[],kept:true,empty:[],assets:true,jobs:true}),JSON.stringify(result));
  });

  await check("the engine chart keeps daily totals, failure labels, selected date and keyboard focus across a refresh",async()=>{
    await evaluate('go("home","summary")');
    try {
      const stats=await js(()=>{
        const now=Date.parse("2026-12-13T08:00:00Z")/1000;
        const runs=[{started:now-200,stored_bytes:123,ok:true},{started:now-100,ok:false},
          {started:now-9000,ok:true},{started:now+1,stored_bytes:999},{started:now-15*86400,stored_bytes:500}];
        renderActivityChart({now,engine:{runs}});
        const chart=$("activity-days");
        chart.lastElementChild.focus();
        return {n:chart.childElementCount,total:$("day-summary").textContent,today:$("day-detail").textContent,
          size:chart.lastElementChild.querySelector("i").getBoundingClientRect().height};
      });
      expect(stats.n===14 && stats.today.includes("1 failed") && stats.total.includes("3 runs") &&
        stats.today.includes("123") && stats.size>20,JSON.stringify(stats));
      await key("ArrowLeft");
      const selected=await js(()=>{
        renderActivityChart({now:Date.parse("2026-12-13T08:00:00Z")/1000,engine:{runs:[]}});
        return [document.activeElement.dataset.day,document.activeElement.getAttribute("aria-pressed"),$("day-summary").textContent];
      });
      expect(selected[0]==="2026-12-12" && selected[1]==="true" && selected[2].includes("No runs reported"),JSON.stringify(selected));
    } finally {
      await evaluate('selectedDay=null;renderActivityChart(D);$("main").focus()');
    }
  });

  await check("all twelve destinations remain reachable by mouse or keyboard from 320 to 1400 pixels",async()=>{
    try {
      for(const width of [320,360,390,610,900,992,993,1088,1089,1130,1247,1248,1280,1375,1376,1400]){
        await s("Emulation.setDeviceMetricsOverride",{width,height:800,deviceScaleFactor:1,mobile:width<700});
        await settle();
        await evaluate('go("inventory")');
        const small=await evaluate("mobileNav.matches");
        if(small) await visit("#open-nav");
        const status=await js(()=>{
          const nav=$("main-nav");
          const links=[...nav.querySelectorAll("a[href]")];
          const clipped=links.filter(a=>{
            const r=a.getBoundingClientRect();
            const icon=a.querySelector("svg[aria-hidden=true]");
            return !icon || r.left<0 || r.right>innerWidth+1 || r.height<40 || a.scrollWidth>a.clientWidth+1;
          }).map(a=>a.id);
          return {clipped,current:nav.querySelector('[aria-current="page"]')?.dataset.view,
            count:links.length,overflow:nav.scrollWidth>nav.clientWidth+1,focus:document.activeElement.id};
        });
        expect(status.count===12 && !status.overflow && !status.clipped.length && status.current==="inventory" &&
          (!small || status.focus==="nav-inventory"),JSON.stringify({width,status}));
        if(width===390){
          await key("Escape");
          await settle();
          expect(await evaluate('W.view==="inventory" && !$("main-nav").matches(":popover-open") && $("open-nav").getAttribute("aria-expanded")==="false"'),"Escape changed the destination");
          await visit("#open-nav");
        }
        await evaluate('$("nav-points").focus()');
        await key("Enter");
        await settle();
        expect(await evaluate('W.view==="points" && !$("main-nav").matches(":popover-open") && $("nav-points").hasAttribute("aria-current")'),"Enter did not navigate at "+width);
      }
      expect(before===posted.length,"a navigation posted an action");
    } finally {
      await s("Emulation.clearDeviceMetricsOverride");
      await settle();
      await evaluate('go("home","summary")');
    }
  });
}
