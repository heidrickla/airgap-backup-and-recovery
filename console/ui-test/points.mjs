// Uses only the overview fixture. Opening a point must not submit a request.
export async function testPoints({evaluate,check,expect,s,sleep,posted}) {
  const js = fn => evaluate(`(${fn.toString()})()`);
  const press = async key => {
    const windowsVirtualKeyCode = key === "Enter" ? 13 : 27;
    await s("Input.dispatchKeyEvent",{type:"keyDown",key,code:key,windowsVirtualKeyCode,text:key==="Enter" ? "\r" : ""});
    await s("Input.dispatchKeyEvent",{type:"keyUp",key,code:key,windowsVirtualKeyCode});
  };

  await check("Overview and Recovery points agree on history and keep unfinished VM images visible outside the count",async () => {
    const result=await js(()=>{
      const d=structuredClone(D);
      const inv=d.inventory;
      inv.ha.count=inv.ha.commits.length+406;
      const vm=inv.b2.vms[0];
      inv.b2.vms=[{...vm,points:[true,false,null].map((complete,i)=>({
        ...vm.points[0],stamp:"image-"+i,export_status:null,complete
      }))}];
      const other=1+inv.ha.count+inv.b2.vcenter.length+inv.ca.length+
        inv.mirrors.groups.flatMap(g=>g.repos).length;
      const counted=enginePoints(d).length+workstationRecoveryPoints(d).length+other;
      try {
        renderKpis(d);
        renderPoints(d);
        const summary=$("rp-sub").textContent;
        const breakdown=$("k-points-l").textContent;
        const matches=$("k-points").textContent===n0(counted) &&
          summary.includes(n0(counted)+" recovery points") && summary.includes(n0(counted-406)+" listed here") &&
          summary.includes("406 older") && summary.includes("2 VM images excluded") &&
          breakdown.includes(n0(other)+" other") &&
          $("rp-chips").querySelector('[data-rpt="vm"]').textContent.includes("3");
        inv.b2.vms[0].points.length=1;
        inv.ha.count=inv.ha.commits.length;
        renderKpis(d);
        renderPoints(d);
        const current=$("rp-sub").textContent;
        inv.ha.count=0;
        renderKpis(d);
        renderPoints(d);
        const listed=$("k-points").textContent===n0(counted-406) &&
          current===$("rp-sub").textContent && $("rp-older").hidden;
        return {matches,summary,breakdown,current,clean:listed && !current.includes("excluded") &&
          !current.includes("older") && current.includes($("k-points").textContent+" recovery points")};
      } finally {renderKpis(D);renderPoints(D);}
    });
    expect(result.matches && result.clean, JSON.stringify(result));
  });

  await check("workstation reports merge by host and run, with only an exact available Restore target",async () => {
    const before = posted.length;
    const result = await js(() => {
      go("points");
      const original = D, selection = {kind:W.kind,vm:W.vm,sel:{...W.sel}};
      try {
        D = structuredClone(original);
        const host = "Editing station";
        const recent = {run:"20261117-013008-6000e755",time:D.now-60};
        const utc=iso=>Date.parse(iso)/1000;
        const older = {run:"20261016-013008-6000e755",time:D.now-86400,rollup:{
          packs:12,bytes:3_500_000,inherited:4,inherited_bytes:1_500_000,
          until:utc("2026-11-15T01:30:08Z"),pack_until:utc("2027-01-14T01:30:08Z")
        }};
        const unpaired = {run:"20261115-013008-6000e755",time:D.now-172800};
        const server = {id:"workstation-1",report:host,platform:"server",label:"Renamed workstation",control:true,
          status:{fresh:true,busy:false,observed_at:D.now-15,points:[recent,older]}};
        D.infrastructure = {sources:[server]};
        D.backup_progress = {workstation_points:[{host,observed_at:D.now-90,points:[
          recent,recent,unpaired,{...older,rollup:{...older.rollup,bytes:99_000_000}}
        ]},{host:"Other",points:[recent]}]};
        D.recovery.left_out = [];
        renderPoints({...D,backup_progress:{workstation_points:[]},infrastructure:{sources:[]}});
        const totalBefore=$("rp-total").textContent;
        renderPoints(D);
        document.querySelector('[data-rpt="tree"]').click();
        const rows = () => [...document.querySelectorAll("#rp-table .rp-point")];
        const links = () => rows().flatMap(r => [...r.querySelectorAll("[data-pt]")]);
        const count = rows().length, targets = links().map(b => JSON.parse(b.dataset.pt).tree);
        const separate = rows().some(r => r.textContent.includes("Other") && !r.querySelector("[data-pt]"));
        const measured = rows().find(row=>row.textContent.includes(older.run));
        const sharedSize=measured.textContent.includes("3.5 MB referenced") && !measured.textContent.includes("99.0 MB");
        const unchangedTotal=$("rp-total").textContent===totalBefore;
        const captured=workstationRecoveryPoints(D).find(row=>row.run===older.run);
        const originalTime=captured.time===utc("2026-10-16T01:30:08Z") && captured.bytes===3_500_000;
        renderEnginePoints(D);
        const engine=$("eng-points").querySelector('[data-snap="'+older.run+'"]');
        const compact=engine.textContent.includes("Offsite committed") && engine.textContent.includes("Verified roll-up") &&
          engine.textContent.includes("Point lock expired") && engine.textContent.includes("Packs locked through") &&
          engine.textContent.includes("Oct 16, 2026") && !engine.querySelector("[data-eng],[data-menu-trigger]");
        const gaps = $("rp-total-l").title;
        renderTimeline(D);
        const line = name => [...document.querySelectorAll("#tl .row")].find(r=>r.querySelector("label").textContent===name);
        const dots = name => [...(line(name)?.querySelectorAll(".pt.w") || [])];
        const recentDots = [recent,unpaired].filter(p=>workstationRunTime(p.run) >= D.now-30*DAY).length;
        const timeline = {expected:recentDots + (workstationRunTime(older.run) >= D.now-30*DAY ? 1 : 0),
          drawn:dots(server.label).length, other:dots("Other").length,
          target:dots(server.label).map(b=>JSON.parse(b.dataset.pt).tree).includes("workstation-1|"+recent.run)};
        dots("Other")[0]?.click();
        timeline.unavailable = W.view;
        renderTimeline({...D,infrastructure:{sources:[]},backup_progress:{workstation_points:[]}});
        timeline.empty = !line(server.label) && !line("Other");
        go("points");
        const unavailable = [
          {...server,control:false}, {...server,status:{...server.status,busy:true}},
          {...server,status:{...server.status,fresh:false}}, {...server,available:false}
        ].map(source => {
          renderPoints({...D,infrastructure:{sources:[source]}});
          return [rows().length,links().length];
        });
        renderPoints({...D,infrastructure:{sources:[server,{...server,id:"another"}]}});
        const ambiguous = links().length;
        renderPoints(D);
        links()[1].focus();
        renderPoints(D);
        const focused = document.activeElement === links()[1];
        links()[1].click();
        const chosen = document.querySelector("#rs-points .prow.on")?.dataset.rp;
        return {timeline,count,targets,separate,gaps,unavailable,ambiguous,focused,chosen,kind:W.kind,view:W.view,
          sharedSize,unchangedTotal,originalTime,compact};
      } finally {
        D = original;
        Object.assign(W,selection);
        go("points");
        $("rp-clear").click();
      }
    });
    const keys = ["workstation-1|20261117-013008-6000e755","workstation-1|20261016-013008-6000e755"];
    expect(result.count===4 && result.separate && result.gaps.includes("Workstations"),JSON.stringify(result));
    expect(JSON.stringify(result.targets)===JSON.stringify(keys) && result.unavailable.every(([n,k]) => n===4 && !k) && !result.ambiguous,JSON.stringify(result));
    expect(result.focused && result.chosen===keys[1] && result.kind==="tree" && result.view==="restore",JSON.stringify(result));
    expect(result.timeline.drawn>0 && result.timeline.drawn===result.timeline.expected && result.timeline.other===1 &&
      result.timeline.target && result.timeline.unavailable==="points" && result.timeline.empty,JSON.stringify(result.timeline));
    expect(result.sharedSize && result.unchangedTotal && result.originalTime && result.compact,JSON.stringify(result));
    expect(posted.length===before,"Open in Restore submitted a request");
  });

  for (const width of [1400,390]) {
    await check(`Restore shows workstation roll-up proof and checks its exact source at ${width}px`,async()=>{
      const before=posted.length, run="20261016-013008-6000e755";
      await s("Emulation.setDeviceMetricsOverride",{width,height:844,deviceScaleFactor:1,mobile:width===390});
      await s("Emulation.setTouchEmulationEnabled",{enabled:width===390});
      try {
        const state=await evaluate(`(()=>{
          D=structuredClone(D);
          const source=D.infrastructure.sources.find(s=>s.report==="Design workstation");
          const run=${JSON.stringify(run)};
          source.status.rollup_requests=true;
          source.status.points.push({run,time:D.now-100,rollup:{
            packs:18,bytes:2_000_000,inherited:7,inherited_bytes:1_000_000,
            until:Date.parse("2026-11-15T01:30:08Z")/1000,pack_until:Date.parse("2027-01-14T01:30:08Z")/1000
          }});
          pick("tree",source.id+"|"+run);
          go("restore");
          const action=()=>$("rs-act").querySelector('[data-ra="tree-rollup"]');
          const proof=$("rs-act").innerText, row=$("rs-points").querySelector(".prow.on").innerText;
          const height=action().getBoundingClientRect().height;
          source.control=false;
          renderRestore(D);
          const noControl=!action();
          source.control=true;
          source.status.fresh=false;
          renderRestore(D);
          const stale=!action();
          source.status.fresh=true;
          renderRestore(D);
          const staleButton=action();
          D.infrastructure.sources.push({...source,id:"other-workstation"});
          staleButton.click();
          const denied=!$("ir-dialog").open && $("toast").textContent.includes("Multiple workstation sources");
          renderRestore(D);
          const ambiguous=!action();
          D.infrastructure.sources.pop();
          renderRestore(D);
          action().click();
          const modal=$("ir-dialog");
          const fits=modal.scrollWidth<=modal.clientWidth;
          $("iv-rollup-days").value="90";
          $("ir-ok").click();
          return {id:source.id,proof,row,height,noControl,stale,denied,ambiguous,fits,token:$("dlg-w").textContent};
        })()`);
        expect((width!==390 || state.height>=44) && state.fits && state.noControl && state.stale && state.denied &&
          state.ambiguous && state.token===run && state.proof.includes("7 packs") && state.proof.includes("Point lock expired") &&
          state.proof.includes("Packs locked through") && state.row.includes("Oct 16, 2026, 01:30 UTC") &&
          state.row.includes("2.0 MB referenced") && posted.length===before,JSON.stringify(state));
        await evaluate(`(()=>{
          $("dlg-in").value=${JSON.stringify(run)};
          $("dlg-in").dispatchEvent(new Event("input"));
          $("dlg-ok").click();
        })()`);
        await sleep(180);
        const action=posted[before];
        expect(posted.length===before+1 && action?.kind==="workstation" && action.source===state.id &&
          JSON.stringify(action.task)===JSON.stringify({op:"rollup",run,days:90,confirmation:run}),JSON.stringify(action));
      } finally {
        await evaluate('document.querySelectorAll("dialog[open]").forEach(d=>d.close())');
        await s("Emulation.setTouchEmulationEnabled",{enabled:false});
        await s("Emulation.clearDeviceMetricsOverride");
        await evaluate('load().then(()=>go("points"))');
      }
    });
  }

  await check("filters, folds and focus survive a refresh, Escape clears search on the same page",async () => {
    const search = await js(() => {
      go("points");
      const box = $("rp-search");
      const input = text => {
        box.value = text;
        box.dispatchEvent(new Event("input"));
      };
      const more = $("rp-table").querySelector('[data-more="ha"]');
      more.click();
      const expanded = $("rp-table").querySelector('[data-rpg="ha"]').closest("tbody").querySelectorAll(".rp-point").length===D.inventory.ha.commits.length;
      $("rp-fold").click();
      const collapsed = !$("rp-table").querySelector(".rp-point");
      box.focus();
      input("no such point xyz");
      const empty = $("rp-table").textContent.includes("No matching points");
      const commit = D.inventory.ha.commits.at(-1);
      input("HA " + commit.rev.toUpperCase());
      renderPoints(D);
      const rows = $("rp-table").querySelectorAll(".rp-point");
      return {expanded,collapsed,empty,focused:document.activeElement===box,count:rows.length,
        match:rows[0]?.textContent.includes(commit.rev.slice(0,8))};
    });
    expect(search.expanded && search.collapsed && search.empty && search.focused && search.count===1 && search.match,JSON.stringify(search));
    await press("Escape");
    const cleared = await js(() => {
      document.querySelector('[data-rpt="vm"]').click();
      const button = document.querySelector('[data-rpg="vm"] button');
      button.focus();
      return W.view==="points" && !$("rp-search").value && button.getAttribute("aria-expanded")==="true";
    });
    expect(cleared,"Escape did not clear the field and leave Recovery points open");
    await press("Enter");
    const result = await js(() => {
      renderPoints(D);
      const button = document.querySelector('[data-rpg="vm"] button');
      const folded = button===document.activeElement && button.getAttribute("aria-expanded")==="false" && !$("rp-table").querySelector(".rp-point");
      $("rp-clear").click();
      $("rp-capacity").open = true;
      $("rp-types").querySelector("details").open = true;
      $("rp-types").querySelector("summary").focus();
      renderPoints(D);
      const preserved = $("rp-types").querySelector("details").open && document.activeElement===$("rp-types").querySelector("summary");
      $("rp-types").querySelector("details").open = false;
      $("rp-capacity").open = false;
      go("home");
      return {folded,preserved};
    });
    expect(result.folded && result.preserved,JSON.stringify(result));
  });
}
