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
    expect(result.n===2 && result.subtitle.includes("2 workstation") && result.next.includes("UTC next") &&
      result.b2.includes("Partial or stale") && result.empty.every(x=>x==="—"),JSON.stringify(result));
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

  await check("all nine destinations remain reachable by mouse or keyboard from 320 to 1400 pixels",async()=>{
    try {
      for(const width of [320,360,390,610,900,992,993,1130,1375,1376,1400]){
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
            return r.left<0 || r.right>innerWidth+1 || r.height<40 || a.scrollWidth>a.clientWidth+1;
          }).map(a=>a.id);
          return {clipped,current:nav.querySelector('[aria-current="page"]')?.dataset.view,
            count:links.length,overflow:nav.scrollWidth>nav.clientWidth+1,focus:document.activeElement.id};
        });
        expect(status.count===9 && !status.overflow && !status.clipped.length && status.current==="inventory" &&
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
