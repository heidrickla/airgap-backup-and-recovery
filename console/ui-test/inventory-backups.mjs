// Build the same identity-qualified rows as the overview with synthetic sources only.
export function withBackupList(d) {
  const src = d.infrastructure.sources.find(s => s.primary);
  const ws = d.infrastructure.sources.find(s => s.report);
  const services = [
    ["vm-6","Home Assistant","home-assistant","ha-config-sync","Home Assistant configuration",
      {kind:"ha",id:d.inventory.ha.commits[0].rev,time:d.inventory.ha.commits[0].time}],
    ["vm-7","Management appliance","vcenter","vcsa-offsite","vCenter appliance",
      {kind:"vcenter",id:d.inventory.b2.vcenter[0].name,time:d.inventory.b2.vcenter[0].time}]
  ];
  const coverage = d.workload_protection;
  const identity = (s,o) => ({
    source:s.id,source_label:s.label,platform:s.platform,scope:s.instance,object:o.id,identity:o.identity,
    selection:o.selection,name:o.name,kind:o.kind
  });
  const link = ([id,name,service,job,title,point],i) => {
    const obj = {id,name,kind:"vm",identity:`a1234567-1234-4678-9000-00000000000${i}`,selection:"select-"+id,
      parent:"host-20",state:"poweredOn"};
    src.objects.push(obj);
    const value = {name:title,service,job,can_link:true,linked:true,revision:"same-"+service,
      target:{source:src.id,object:id,selection:obj.selection},point,observed_at:d.now-40,
      evidence_status:"current",latest_result:"success",latest_success_at:Math.min(d.now,point.time+20),overdue:false};
    return value;
  };
  coverage.service_recovery = {admin:true,entries:services.map(link)};
  coverage.rows = d.infrastructure.sources.flatMap(s => s.objects
    .filter(o => ["vm","server","container","volume"].includes(o.kind))
    .map(o => {
      const existing = coverage.rows.find(r => r.source === s.id && r.name === o.name);
      const jobs = d.protection.jobs.filter(job => job.members?.some(m => m.source === s.id && m.object === o.id))
        .map(({id,name})=>({id,name}));
      const row = {status:"missing",reason:"No qualifying point matches this workload identity.",
        ...existing,...identity(s,o),jobs};
      if (s === src) row.service_recovery = coverage.service_recovery.entries.filter(e=>e.target.object===o.id);
      if (s === ws) {
        const point = ws.status.points[0];
        row.status = "unknown";
        row.reason = "Workstation history is reported separately.";
        row.workstation_recovery = {fresh:true,observed_at:d.now-30,valid_until:d.now+90,
          latest:{run:point.run,captured_at:Date.parse("2026-11-17T01:30:08Z")/1000,committed_at:point.time}};
      }
      return row;
    }));
  coverage.counts = {};
  for (const row of coverage.rows) coverage.counts[row.status]=(coverage.counts[row.status] || 0)+1;
}

export async function testBackupList({evaluate,check,expect,s,posted},serve) {
  const js = fn => evaluate(`(${fn.toString()})()`);
  const width = w => s("Emulation.setDeviceMetricsOverride",{width:w,height:960,deviceScaleFactor:1,mobile:w<600});
  const n = posted.length;
  const reset = serve(d => {
    withBackupList(d);
    const src = d.infrastructure.sources.find(s=>s.primary);
    src.objects.push({...src.objects.find(o=>o.id==="vm-6"),id:"vm-8",name:"Home Assistant Clone",selection:"clone"});
    for (const entry of d.workload_protection.service_recovery.entries) {
      d.protection.jobs.push({id:entry.job,name:entry.name,kind:"service",members:[],timer:{installed:true,active:true,enabled:true}});
    }
  });
  try {
    await width(1440);
    await evaluate('load().then(()=>{go("inventory");ivNavigate("")})');
    await check("The systems list shows how each system is protected without opening details",async()=>{
      const result=await js(()=>{
        const initial=document.querySelectorAll("#iv-list [data-row]").length;
        const summary=$("iv-summary").innerText;
        const automatic=$("iv-size").value==="auto";
        const text = name => {
          const r = IV.rows.find(r=>r.name===name);
          return document.querySelector(`[data-row="${r.key}"]`).innerText;
        };
        const methods = ["Home Assistant","Management appliance","Home Assistant Clone","Design workstation","CertManager"].map(text);
        const search = $("iv-search");
        const filter = $("iv-filter");
        const results = () => ivSearchRows().map(r=>r.name);
        search.value="configuration";
        search.dispatchEvent(new Event("input"));
        const actual=results();
        search.value="";
        filter.value="limited";
        const limited=results();
        filter.value="assigned";
        const assigned=results();
        filter.value="all";
        filter.dispatchEvent(new Event("change"));
        return {methods,actual,limited,assigned,initial,summary,automatic,all:document.querySelectorAll("#iv-list [data-row]").length,
          count:ivSearchRows().length,unlinked:$("iv-other-backups").hidden};
      });
      const [ha,vc,clone,ws,vm]=result.methods;
      expect(result.automatic && result.initial===result.count && result.summary.startsWith(result.count+" systems") &&
        result.all===result.count && result.all>8 && result.unlinked &&
        ha.includes("Configuration only") && ha.includes("Home Assistant configuration") &&
        vc.includes("Appliance only") && vc.includes("Offsite vCenter archive") &&
        !clone.includes("Configuration only") && !clone.includes("Backed up") &&
        ws.includes("Workstation backup") && ws.includes("16 Nov, 19:30") && vm.includes("VM backup") &&
        result.actual.join()==="Home Assistant" && result.limited.join()==="Home Assistant,Management appliance" &&
        result.assigned.includes("Runner") && !result.assigned.includes("Home Assistant"),JSON.stringify(result));
    });
    await check("A 41-system site opens as one list and larger sites can switch from pages to one list",async()=>{
      const result=await js(()=>{
        const original=D;
        try {
          D=structuredClone(D);
          const source=D.infrastructure.sources.find(s=>s.primary);
          const size=$("iv-size");
          const count=()=>document.querySelectorAll("#iv-list [data-row]").length;
          const add=n=>source.objects.push(...Array.from({length:n},(_,i)=>({
            id:"extra-"+source.objects.length+"-"+i,name:"Extra "+i,kind:"vm",state:"poweredOn"
          })));
          source.objects.push({id:"template-1",name:"Template",kind:"template"});
          const systems=ivSearchRows().length;
          add(41-systems);
          ivNavigate("");
          const initial=count(), summary=$("iv-summary").innerText, label=$("iv-count").innerText;
          $("iv-filter").value="template";
          $("iv-filter").dispatchEvent(new Event("change"));
          const templates=count();
          add(10);
          ivNavigate("");
          const paged=count(), hasPages=!$("iv-paging").hidden;
          size.value="all";
          size.dispatchEvent(new Event("change"));
          return {initial, summary, label, templates, paged, hasPages, all:count()};
        } finally {
          D=original;
          $("iv-size").value="auto";
          ivNavigate("");
        }
      });
      expect(result.initial===41 && result.label==="41 systems" && result.summary.startsWith("41 systems") &&
        result.templates===1 && result.paged===8 && result.hasPages && result.all===51,JSON.stringify(result));
    });
    await check("Configuration opens the exact revision after an older Restore page and service jobs open directly",async()=>{
      const result=await js(()=>{
        const row=IV.rows.find(r=>r.name==="Home Assistant");
        document.querySelector(`[data-row="${row.key}"]`).click();
        const detail=$("iv-detail").innerText;
        historyPage={commits:[{rev:"previous-page",time:D.now-1800}]};
        $("iv-detail").querySelector("[data-coverage-point]").click();
        const opened=W.view==="restore" && W.kind==="ha" && W.sel.ha===D.inventory.ha.commits[0].rev && !historyPage;
        go("inventory");
        $("iv-detail").querySelector("[data-coverage-job]").click();
        const job=W.view==="jobs" && JOBS_UI.selected==="ha-config-sync";
        go("inventory");
        return {detail,opened,job};
      });
      expect(result.detail.includes("No VM disk recovery point") && result.detail.includes("Last successful sync") &&
        result.opened && result.job && posted.length===n,JSON.stringify(result));
    });
    await check("Polling cannot transfer evidence to a replacement or promote stale, failed or name-only points",async()=>{
      const result=await js(()=>{
        const original=D;
        D=structuredClone(D);
        const src=D.infrastructure.sources.find(s=>s.primary);
        const coverage=D.workload_protection;
        const ha=coverage.rows.find(r=>r.object==="vm-6");
        const vc=coverage.rows.find(r=>r.object==="vm-7");
        const vm=coverage.rows.find(r=>r.object==="vm-1");
        const summary = id=>IV.tree.get(src.id+"|"+id).backup;
        ha.service_recovery[0].evidence_status="stale";
        vc.service_recovery[0].overdue=true;
        vm.latest=null;
        vm.status="missing";
        vm.image_recovery={status:"unconfirmed",reason:"name_only",latest:{time:D.now-10}};
        renderInventory(D);
        const stale=summary("vm-6").status==="Last known" && !summary("vm-6").knownPoint;
        const aged=summary("vm-7").detail.includes("overdue") && summary("vm-7").tone==="ir-amber";
        const unrelated=summary("vm-1").detail.includes("name match only") && !summary("vm-1").knownPoint;
        src.objects.find(o=>o.id==="vm-6").identity="replacement";
        ha.service_recovery[0].evidence_status="current";
        vc.service_recovery[0].latest_result="exit-code";
        vm.image_recovery={status:"confirmed",reason:"receipt_match",latest:{kind:"vm",time:D.now-60,id:"export|stamp"}};
        renderInventory(D);
        const replaced=!summary("vm-6").limited && !summary("vm-6").knownPoint && !$("iv-other-backups").hidden;
        const failed=summary("vm-7").detail.includes("Last service run failed");
        const image=summary("vm-1").knownPoint && summary("vm-1").detail.includes("VM image export");
        D=original;
        renderInventory(D);
        return {stale,aged,unrelated,replaced,failed,image};
      });
      expect(Object.values(result).every(Boolean),JSON.stringify(result));
    });
    await check("An expiring workstation report leaves its recovery date visible without a successful refresh",async()=>{
      const result=await js(()=>{
        const original=D;
        D=structuredClone(D);
        const workstation=()=>IV.rows.find(r=>r.src.report && r.workload).backup;
        renderInventory(D);
        const before=workstation();
        D.sent=performance.now()-125000;
        staleCheck();
        const after=workstation();
        D=original;
        renderInventory(D);
        return {before:before.status,after:after.status,sameTime:after.latest===before.latest};
      });
      expect(result.before==="Backed up" && result.after==="Last known" && result.sameTime,JSON.stringify(result));
    });
    await check("Backup scope, date and actions fit the system list on phones and desktop",async()=>{
      for(const w of [1440,1024,768,390,320]) {
        await width(w);
        const problems=await js(()=>{
          const visible=[...document.querySelectorAll("#iv-list [data-row]")];
          return {rows:visible.length,overflow:document.documentElement.scrollWidth>innerWidth,
            broken:visible.filter(b=>b.scrollWidth>b.clientWidth+1 || [...b.children].some(cell=>cell.scrollWidth>cell.clientWidth+1)).map(b=>b.dataset.row)};
        });
        expect(problems.rows>8 && !problems.overflow && !problems.broken.length,JSON.stringify({w,problems}));
      }
    });
  } finally {
    reset();
    await s("Emulation.clearDeviceMetricsOverride");
    await evaluate('load().then(()=>{$("iv-size").value="auto";ivNavigate("");go("home");})');
  }
}
