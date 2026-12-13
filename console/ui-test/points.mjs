// Uses only the overview fixture. Opening a point must not submit a request.
export async function testPoints({evaluate,check,expect,s,posted}) {
  const js = fn => evaluate(`(${fn.toString()})()`);
  const press = async key => {
    const windowsVirtualKeyCode = key === "Enter" ? 13 : 27;
    await s("Input.dispatchKeyEvent",{type:"keyDown",key,code:key,windowsVirtualKeyCode,text:key==="Enter" ? "\r" : ""});
    await s("Input.dispatchKeyEvent",{type:"keyUp",key,code:key,windowsVirtualKeyCode});
  };

  await check("workstation reports merge by host and run, with only an exact available Restore target",async () => {
    const before = posted.length;
    const result = await js(() => {
      go("points");
      const original = D, selection = {kind:W.kind,vm:W.vm,sel:{...W.sel}};
      try {
        D = structuredClone(original);
        const host = "Editing station";
        const recent = {run:"20261117-013008-6000e755",time:D.now-60};
        const older = {run:"20261116-013008-6000e755",time:D.now-86400};
        const unpaired = {run:"20261115-013008-6000e755",time:D.now-172800};
        const server = {id:"workstation-1",report:host,platform:"server",label:"Renamed workstation",control:true,
          status:{fresh:true,busy:false,points:[recent,older]}};
        D.infrastructure = {sources:[server]};
        D.backup_progress = {workstation_points:[{host,points:[recent,recent,unpaired]},{host:"Other",points:[recent]}]};
        D.recovery.left_out = [];
        renderPoints(D);
        document.querySelector('[data-rpt="tree"]').click();
        const rows = () => [...document.querySelectorAll("#rp-table .rp-point")];
        const links = () => rows().flatMap(r => [...r.querySelectorAll("[data-pt]")]);
        const count = rows().length, targets = links().map(b => JSON.parse(b.dataset.pt).tree);
        const separate = rows().some(r => r.textContent.includes("Other") && !r.querySelector("[data-pt]"));
        const gaps = $("rp-total-l").title;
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
        return {count,targets,separate,gaps,unavailable,ambiguous,focused,chosen,kind:W.kind,view:W.view};
      } finally {
        D = original;
        Object.assign(W,selection);
        go("points");
        $("rp-clear").click();
      }
    });
    const keys = ["workstation-1|20261117-013008-6000e755","workstation-1|20261116-013008-6000e755"];
    expect(result.count===4 && result.separate && result.gaps.includes("Workstations"),JSON.stringify(result));
    expect(JSON.stringify(result.targets)===JSON.stringify(keys) && result.unavailable.every(([n,k]) => n===4 && !k) && !result.ambiguous,JSON.stringify(result));
    expect(result.focused && result.chosen===keys[1] && result.kind==="tree" && result.view==="restore",JSON.stringify(result));
    expect(posted.length===before,"Open in Restore submitted a request");
  });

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
