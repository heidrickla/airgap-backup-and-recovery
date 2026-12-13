// Run each scenario in one browser task. Deferred fixture reads complete only when
// the scenario releases them, so refresh and response ordering are deterministic.
async function historyFixture(scenario, previewSize) {
  const original = {api, act, data:D, workspace:{...W}, search:$("rs-search").value,
    page:historyPage, pending:historyPending, error:historyError};
  const route = currentRoute();
  const reads = [], reviews = [];
  const commit = n => ({rev:n.toString(16).padStart(8,"0")+"d".repeat(32),
    time:original.data.now-10000+n, subject:"Configuration "+n});
  const rows = (start,count) => Array.from({length:count},(_,i)=>commit(start-i));
  const assert = (condition,message) => { if (!condition) throw new Error(message); };
  const selected = () => document.querySelector("#rs-points [aria-pressed=true]")?.dataset.rp;
  const action = kind => $("rs-act").querySelector('[data-ra="'+kind+'"]');
  const click = id => $(id).click();
  const refresh = () => renderRestore(D);
  const calls = kind => reads.filter(r=>r.kind===kind);
  const finish = async (request, value) => {
    assert(request && !request.done,"Expected an outstanding fixture request");
    request.done=true;
    if (value instanceof Error) request.reject(value);
    else request.resolve(value);
    await Promise.resolve();
  };
  const page = (anchor,commits,next_offset=null) => ({anchor,commits,next_offset});
  const failures = new Map(haFailures);
  let posts = 0;
  try {
    D = structuredClone(original.data);
    D.inventory.ha.commits=rows(503,previewSize);
    D.inventory.ha.count=503;
    W.sel={}; W.haFiles={}; W.haFile={};
    api = (path,options) => {
      const url=new URL(path,location.href);
      if (url.pathname==="/api/actions" && options?.method==="POST") {
        posts++;
        return Promise.reject(new Error("Unexpected action submission"));
      }
      const kind={"/api/ha/history":"history","/api/ha/files":"files"}[url.pathname];
      if (!kind) return original.api(path,options);
      return new Promise((resolve,reject)=>reads.push({kind,resolve,reject,
        rev:url.searchParams.get("rev"),anchor:url.searchParams.get("anchor"),
        offset:Number(url.searchParams.get("offset"))}));
    };
    act=(request,...args)=>{ reviews.push(request); return original.act(request,...args); };
    pick("ha",commit(503).rev);
    setView("restore");
    await scenario({commit,rows,assert,selected,action,click,refresh,calls,finish,page,reviews});
    assert(!posts,"Reading or canceling a review submitted an action");
  } finally {
    if ($("dlg").open) click("dlg-no");
    resetHistory();
    for (const request of reads.filter(r=>!r.done)) await finish(request,[]);
    api=original.api; act=original.act; D=original.data;
    Object.assign(W,original.workspace);
    $("rs-search").value=original.search;
    historyPage=original.page; historyPending=original.pending; historyError=original.error;
    haFailures.clear();
    for (const [key,message] of failures) haFailures.set(key,message);
    setView(...route);
  }
}

export async function testRestoreHa({check,evaluate,expect,posted}) {
  const run = (name,previewSize,scenario) => check(name,async()=>{
    const before=posted.length;
    await evaluate('('+historyFixture.toString()+')('+scenario.toString()+','+previewSize+')');
    expect(posted.length===before,"HA history changed the action queue");
  });

  await run("HA history pins older and newer pages while the latest inventory advances",400,
    async ({commit,rows,assert,selected,click,refresh,calls,finish,page})=>{
      const anchor=commit(503).rev;
      click("rs-history-next");
      const older=calls("history")[0];
      assert(older.anchor===anchor && older.offset===400,"First older page used the wrong cursor");
      D.inventory.ha.commits=rows(504,400); D.inventory.ha.count++;
      refresh();
      await finish(older,page(anchor,rows(103,100),500));
      assert(selected()===commit(103).rev && $("rs-page").textContent.includes("Inventory changed"),"A newer backup displaced the anchored selection");
      click("rs-history-next");
      const oldest=calls("history")[1];
      assert(oldest.anchor===anchor && oldest.offset===500,"Oldest page drifted from the anchor");
      await finish(oldest,page(anchor,rows(3,3)));
      assert(selected()===commit(3).rev && $("rs-history-next").disabled,"The final page or its boundary is wrong");
      click("rs-history-prev");
      const newer=calls("history")[2];
      assert(newer.anchor===anchor && newer.offset===400,"Newer skipped the adjacent historical page");
      await finish(newer,page(anchor,rows(103,100),500));
      assert(selected()===commit(103).rev,"Newer selected the wrong revision");
      click("rs-history-prev");
      assert(selected()===anchor && $("rs-history-prev").disabled && !$("rs-history-first").disabled,
        "Newer did not return to the original preview before Latest");
      click("rs-history-first");
      assert(selected()===commit(504).rev && $("rs-history-prev").disabled,"Latest did not reopen the current preview");
      assert(calls("history").length===3,"Latest unexpectedly reloaded a historical page");
    });

  await run("HA history offers an explicit retry and ignores a canceled page that arrives late",2,
    async ({commit,assert,selected,action,click,refresh,calls,finish,page})=>{
      const anchor=commit(503).rev;
      await finish(calls("files")[0],["configuration.yaml"]);
      assert(!action("hroll").disabled,"Fixture preview has no reviewable file");
      click("rs-history-next");
      assert(action("hdiff").disabled && action("hroll").disabled,"A pending page still exposes the previous revision's file actions");
      refresh(); click("rs-history-next");
      assert(calls("history").length===1,"Repeated rendering duplicated a pending page read");
      await finish(calls("history")[0],new Error("Fixture history unavailable"));
      refresh(); refresh();
      assert($("rs-page").textContent.includes("Fixture history unavailable") && calls("history").length===1,"History failure was hidden or retried automatically");
      click("rs-history-next");
      const canceled=calls("history")[1];
      click("rs-history-first"); click("rs-history-next");
      const current=calls("history")[2];
      assert(canceled.anchor===current.anchor && current.offset===2,"Retry changed the requested page");
      await finish(current,page(anchor,[commit(501)]));
      await finish(canceled,new Error("Obsolete history failure"));
      refresh();
      assert(selected()===commit(501).rev && !$("rs-page").textContent.includes("Obsolete"),"A late failure replaced a newer response");
      assert(calls("history").length===3,"Rerender retried a completed history request");
    });

  await run("HA file-list retries and out-of-order responses keep the exact revision and file in rollback review",2,
    async ({commit,assert,selected,action,click,refresh,calls,finish,page,reviews})=>{
      const anchor=commit(503).rev, target=commit(501).rev;
      const recent=calls("files")[0];
      click("rs-history-next");
      await finish(calls("history")[0],page(anchor,[commit(501)]));
      const failed=calls("files")[1];
      assert(recent.rev===anchor && failed.rev===target && action("hroll").disabled,"Pending file actions had the wrong target or were enabled");
      await finish(failed,new Error("Fixture file list unavailable"));
      refresh(); refresh();
      assert(action("retry") && action("hdiff").disabled && action("hroll").disabled && calls("files").length===2,"File failure was retried automatically or left an action enabled");
      action("retry").click(); refresh(); refresh();
      assert(calls("files").length===3 && calls("files")[2].rev===target,"File retry did not stay on its revision");
      await finish(calls("files")[2],["configuration.yaml","rooms/entry.yaml"]);
      $("rs-hafile").value="rooms/entry.yaml";
      $("rs-hafile").dispatchEvent(new Event("change",{bubbles:true}));
      await finish(recent,["stale.yaml"]); refresh();
      assert(selected()===target && $("rs-hafile").value==="rooms/entry.yaml" && !$("rs-hafile").textContent.includes("stale.yaml"),"An old response replaced the selected file");
      action("hroll").click();
      assert(reviews.length===1 && reviews[0].kind==="ha-rollback" && reviews[0].rev===target &&
        reviews[0].path==="rooms/entry.yaml" && $("dlg").open && $("dlg-ok").disabled &&
        $("dlg-w").textContent==="rooms/entry.yaml","The confirmation did not require the exact selected file and revision");
      click("dlg-no");
    });
}
