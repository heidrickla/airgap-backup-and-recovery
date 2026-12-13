// Simulate the same receipt returned by the privileged worker. No action leaves
// the page. The backend separately checks the OVF, VMDK and result ownership.
async function guestFixture(scenario) {
  const saved={D,route:currentRoute(),W:{...W,sel:{...W.sel}},GB:{...GB},runAndWait,load,query:$("rs-search").value};
  const stage="20261213T040000-123abc", vm="sales", point="20261213-020000";
  const disk="sales-data-1.vmdk",system="sales-os-0.vmdk", key="stage:"+stage;
  const image={id:stage,time:D.now,bytes:435213,vm_image:{vm,point,disks:[system,disk]}};
  const request="20261213T040001-123abd";
  const calls=[], assert=(condition,msg)=>{if (!condition) throw new Error(msg);};
  const select=(id,value)=>{ $(id).value=value; $(id).dispatchEvent(new Event("change",{bubbles:true})); };
  const normal=(a)=>({
    state:"ok",id:request,kind:a.kind,message:"Directory ready",
    recovery_point:a.stage ? {kind:"vm",key:a.vm+"|"+a.point} : {kind:"engine",key:a.snapshot},
    listing:{snapshot:a.stage||a.snapshot,disk:a.disk,path:a.path,entries:[
      {kind:"d",name:"folder & files"},
      {kind:"f",name:"budget.txt",size:1000},
      {kind:"f",name:"<b>file</b>.txt",size:5,lossy:true},
      {kind:"f",name:"a".repeat(210)+".db",size:403},
      {kind:"l",name:"readme",target:"../docs"}
    ]}
  });
  let response=normal;
  try {
    D=structuredClone(D);
    W.sel={};
    load=()=>{};
    runAndWait=(a,{onStart})=>{onStart(request);calls.push(a);return response(a);};
    D.inventory.b2.vms=[{name:vm,points:[{stamp:point,time:D.now-2,bytes:435213,complete:true}]}];
    D.inventory.disk.stages=[image,
      {id:"20261213T040000-123aba",time:D.now-1,bytes:435213},
      {...image,id:"20261213T040000-123abb",vm_image:{vm,point:"20261212-020000",disks:[system]}}];
    D.engine.points=[{vm,run:point,time:D.now-1,in_store:true,disks:["disk0"],snapshot:point+"_"+vm}];
    pick("vm",vm+"|"+point,vm);
    setView("restore");
    await scenario({image,vm,point,stage,disk,system,key,calls,assert,select,normal,
      respond:fn=>{response=fn;},open:()=>openGuestFiles(key)});
  } finally {
    load=saved.load;runAndWait=saved.runAndWait;D=saved.D;
    Object.assign(W,saved.W);
    clearGuestFiles();
    Object.assign(GB,saved.GB);
    $("rs-search").value=saved.query;
    renderTargets(D);
    renderBrowser(D);
    setView(...saved.route);
  }
}

export async function testStagedVm({check,evaluate,expect,s,posted}) {
  const run=(name,scenario,width=1280)=>check(name,async()=>{
    const before=posted.length;
    await s("Emulation.setDeviceMetricsOverride",{width,height:860,deviceScaleFactor:1,mobile:width<600});
    try {
      await evaluate("("+guestFixture.toString()+")("+scenario.toString()+")");
      expect(before===posted.length,"Opening the fixture posted an action");
    } finally {await s("Emulation.clearDeviceMetricsOverride");}
  });
  await run("Only the matching VM export opens from Restore and remains available after B2 rotation",
    async({stage,vm,point,system,key,calls,assert})=>{
      const matches=$("rs-act").querySelectorAll("[data-files-stage]");
      assert(matches.length===1 && matches[0].dataset.filesStage===stage,"Wrong receipt offered");
      matches[0].click();
      assert(W.kind==="files" && W.sel.files===key && $("gb-disk").value===system,"Stage is not selected");
      assert(document.activeElement===$("gb-disk") && !calls.length,"Unexpected mount or focus");
      D.inventory.b2.vms=[];
      renderRestore(D);
      assert(pointsOf(D,"files").length===3 && $("gb-snap").value===key,"Receipt lost or unverified stage shown");
      renderTargets(D);
      const button=$("targets").querySelector("[data-files-stage]");
      assert(button.dataset.filesVm===vm && button.dataset.filesPoint===point,"The destination lost its VM identity");
      button.click();
      assert(!calls.length && W.sel.files===key,"The storage link submitted a request");
    });
  await run("Phone file browser uses the selected VMDK, preserves literal names and filters the directory",
    async({open,vm,stage,point,disk,calls,select,assert})=>{
      open();
      select("gb-disk",disk);
      await readGuest("/test");
      const a=calls[0];
      assert(a.kind==="staged-vm-browse" && a.vm===vm && a.stage===stage && a.point===point && a.disk===disk && a.path==="/test","Wrong staged action");
      assert($("gb-disk").clientWidth>260,"The disk selector cuts off the filename at phone width");
      assert($("gb-list").textContent.includes("<b>file</b>") && !$("gb-list").querySelector("b"),"Unsafe or missing literal name");
      assert($("gb-list").querySelectorAll("[data-gbget]").length===2,"Lossy names should not be selectable");
      assert($("gb-list").querySelector('[data-gb="/docs"]'),"Relative link did not resolve inside guest");
      assert(document.documentElement.scrollWidth<=innerWidth && $("gb-list").parentElement.scrollWidth<=$("gb-list").parentElement.clientWidth+1,"Long names overflow the phone");
      $("gb-search").value="BuDgEt";$("gb-search").dispatchEvent(new Event("input"));
      assert($("gb-count").textContent.includes("1 of 5") && $("gb-list").querySelector("[data-gbget]").dataset.gbget==="/test/budget.txt","Wrong filtered result");
      assert(calls.length===1,"Filtering read the guest again");
    },360);
  await run("An expired or duplicated stage disables reads and never falls back to a different point",
    async({open,image,assert,calls})=>{
      open();await readGuest("/");
      assert(GB.listing,"No directory");
      D.inventory.disk.stages.push(structuredClone(image));
      renderRestore(D);
      assert(!GB.listing && $("rs-files").hidden && $("gb-open").disabled,"Ambiguous stage remained readable");
      D.inventory.disk.stages=[];
      renderRestore(D);
      await readGuest("/");
      assert(calls.length===1 && !$("gb-list").textContent && !$("gb-snap").value,"Stale stage fell back to another disk");
    });
  await run("A late directory result cannot replace a different disk, even after switching back",
    async({open,assert,select,disk,system,normal,respond})=>{
      open();
      let release;
      respond(a=>new Promise(resolve=>{release=()=>resolve(normal(a));}));
      const pending=readGuest("/");
      select("gb-disk",disk);select("gb-disk",system);
      release();await pending;
      assert(!GB.listing && !$("gb-list").textContent && !$("gb-open").disabled,"Stale directory returned");
    });
  await run("Mismatched receipts, paths and download metadata stay out of the file browser",
    async({open,assert,calls,normal,respond})=>{
      open();
      for (const change of [r=>r.id="other",r=>r.listing.path="/else",r=>r.listing.disk="other",r=>r.recovery_point.key="other"]) {
        respond(a=>{const r=normal(a);change(r);return r;});
        await readGuest("/");
        assert(!GB.listing && $("gb-status").textContent,"Ignored differing directory evidence");
      }
      respond(a=>({...normal(a),download:"different.file"}));
      await readGuest("/budget.txt","fetch");
      assert(calls.at(-1).kind==="staged-vm-fetch" && !$("gb-status").querySelector("a") && $("gb-status").textContent.includes("No matching"),"Wrong download");
    });
  await run("The same browser still opens local snapshots and clears the directory on exit",
    async({open,assert,calls,point,vm,select})=>{
      open();
      const snapshot=point+"_"+vm;
      select("gb-snap",snapshot);
      await readGuest("/");
      const a=calls[0];
      assert(GB.listing && a.kind==="engine-browse" && a.snapshot===snapshot && !a.stage && a.disk==="disk0","Wrong local request");
      setView("protect");
      assert(!$("gb-list").textContent && !GB.listing,"Directory exposed after navigation");
    });
}
