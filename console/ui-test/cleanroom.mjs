const PLAN = "20261215T170000-001abc";
const REPLICA = "20261215T170000-001abe";
const POINT = "20261215-120003_demo";
const PROOF = "d".repeat(64);
const revision = number => `20261215T170100-${String(number).padStart(6,"0")}`;

// Both the interactive test and the guide use the current server receipt.
export function checkedDryRun(checked_at) {
  return {digest:PROOF, checked_at, import_checked:true, evidence:[{slot_available:true}]};
}

export function cleanroomFixture() {
  let record;
  let pending;
  let sequence = 1;
  const responses = new Map();
  const respond = (id, state, message) => {
    responses.set(id, { id, state, message });
    return id;
  };
  return {
    list: () => record ? [record] : [],
    action(action) {
      if (action.kind !== "cleanroom") return;
      const task = action.task;
      const id = revision(sequence++);
      if (task.op === "author") {
        record = { id, label:task.label, revision:id, phase:"draft", rows:task.steps.map(step=>({step,state:"waiting"})) };
        return respond(id,"ok","Saved cleanroom plan");
      }
      if (record.id !== task.plan || record.revision !== task.revision) return respond(id,"failed","Cleanroom changed");
      if (task.op === "validate") {
        record = { ...record, revision:id, phase:"validated" };
        return respond(id,"ok","Cleanroom plan validated");
      }
      if (task.op === "dry-run") {
        record = { ...record, revision:id, phase:"dry-run", dry_run:checkedDryRun(Math.floor(Date.now()/1000)) };
        return respond(id,"ok","Dry run verified and ready for separate approval");
      }
      pending = { id, action, digest:"c".repeat(64), summary:"Cleanroom action", status:"pending",
        requested_by:"Fixture requester", expires_at:1800000000, can_approve:false, can_reject:true };
      return respond(id,"pending-approval","Awaiting a different administrator in Configuration > Approvals.");
    },
    result: id => responses.get(id),
    queue: () => pending ? [pending] : [],
    interrupt() {
      record = { ...record, revision:revision(sequence++), phase:"blocked", rows:[
        {...record.rows[0], owner:PLAN, state:"verified", evidence:{proof:{isolated:true}}},
        {...record.rows[1], error:"Signed directory review not verified"}
      ] };
    },
    reset() {
      record = null;
      pending = null;
      responses.clear();
    }
  };
}

export async function testCleanroom({check,expect,evaluate,s,sleep,posted,pageErrors}, serve, fixture) {
  const source = "synthetic-east", instance = "east-cluster", identity = "a".repeat(20);
  const point = {snapshot:POINT, time:"2026-12-15T12:00:03Z", source, instance, platform:"proxmox", object:"qemu:100", identity, name:"Ledger"};
  const dispose = serve(doc=>{
    doc.infrastructure.replication = {sites:[],plans:[{
      id:REPLICA, label:"Ledger replication", origin:{source, instance, label:"East"},
      recovery:{instance:"west-cluster", label:"West"}, active:{side:"origin",guest:{vmid:"100",uid:identity}},pending:null
    }]};
    doc.infrastructure.native_points = [point,{...point,snapshot:"20261215-120004_other",identity:"b".repeat(20)}];
  });
  const until = async expression => {
    for (let attempt=0; attempt<100; ++attempt) {
      if (await evaluate(expression)) return;
      await sleep(40);
    }
    throw new Error(`Cleanroom state did not appear: ${expression}`);
  };
  const action = op => evaluate(`document.querySelector('[data-cleanroom="${op}"]').click()`);
  const visible = op => `!document.querySelector('[data-cleanroom="${op}"]').hidden && !document.querySelector('[data-cleanroom="${op}"]').disabled`;
  const typed = value => evaluate(`(() => {
    $("dlg-in").value = ${JSON.stringify(value)};
    $("dlg-in").dispatchEvent(new Event("input"));
    return !$("dlg-ok").disabled;
  })()`);
  const errors = pageErrors().length;
  try {
    await check("Cleanroom authors ordered exact-point recovery, requires dry-run proof and resumes through separate approval", async () => {
      await evaluate('load().then(()=>{go("restore"); $("cleanroom").open=true; $("cleanroom-new").click();})');
      await s("Emulation.setDeviceMetricsOverride",{width:390,height:844,deviceScaleFactor:1,mobile:true});
      try {
        const form = await evaluate(`(() => {
          const first = $("cleanroom-steps").firstElementChild;
          const choose = first.querySelector('[name="replica"]');
          choose.value = ${JSON.stringify(REPLICA)};
          choose.dispatchEvent(new Event("change"));
          const snapshot = first.querySelector('[name="snapshot"]');
          snapshot.value = ${JSON.stringify(POINT)};
          first.querySelector('[name="destination"]').value = "300";
          first.querySelector('[name="id"]').value = "seed";
          first.querySelector('[name="boot"]').checked = true;
          $("cleanroom-label").value = "Ledger cleanroom";
          $("cleanroom-add-directory").click();
          const gate = $("cleanroom-steps").lastElementChild;
          for (const [name,value] of Object.entries({id:"active-directory",after:"seed",
            plan:"signed-plan",sha256:"a".repeat(64),domain:"corp.example",isolation:"offline"})) {
            gate.querySelector('[name="'+name+'"]').value=value;
          }
          return {valid:$("cleanroom-form").checkValidity(), points:[...snapshot.options].map(option=>option.value),
            scroll:document.documentElement.scrollWidth-document.documentElement.clientWidth};
        })()`);
        expect(form.valid && form.points.join() === ","+POINT && form.scroll === 0, JSON.stringify(form));
        await evaluate('$("cleanroom-form").requestSubmit()');
        await until(visible("validate"));
        let draft = posted.at(-1);
        expect(draft.kind==="cleanroom" && draft.task.steps[0].selection.snapshot===POINT &&
          draft.task.steps[0].boot && draft.task.steps[1].after.join()==="seed", JSON.stringify(draft));
        await action("validate");
        await until(visible("dry-run"));
        expect(await evaluate('document.querySelector(\'[data-cleanroom="execute"]\').hidden'), "execution available before dry run");
        await action("dry-run");
        await until(visible("execute"));
        const receipt = fixture.list()[0].dry_run;
        delete receipt.import_checked;
        await evaluate('$("cleanroom-refresh").click()');
        await until('$("cleanroom-progress").textContent.includes("Run a new dry run")');
        expect(await evaluate('document.querySelector(\'[data-cleanroom="execute"]\').hidden'), "old receipt allowed execution");
        await action("dry-run");
        await until(visible("execute"));
        await action("execute");
        expect(!(await typed("START wrong")), "the wrong confirmation enabled execution");
        const id = fixture.list()[0].id;
        expect(await typed("START "+id), "the correct confirmation failed");
        await evaluate('$("dlg-ok").click()');
        await until('$("cleanroom-status").textContent.includes("Awaiting a different administrator")');
        let approved = posted.at(-1);
        expect(approved.confirm==="START "+id && approved.task.proof===PROOF && approved.task.revision===fixture.list()[0].revision, JSON.stringify(approved));
        await evaluate('go("configuration")');
        await until('[...document.querySelectorAll("#approval-requests button")].some(b=>b.textContent==="Review cleanroom plan")');
        await evaluate('[...document.querySelectorAll("#approval-requests button")].find(b=>b.textContent==="Review cleanroom plan").click()');
        await until('document.body.dataset.view==="restore" && $("cleanroom-evidence").textContent.includes("slot_available")');
        fixture.interrupt();
        await evaluate('$("cleanroom-refresh").click()');
        await until(visible("resume"));
        expect(await evaluate('$("cleanroom-outcomes").textContent.includes("Signed directory review not verified")'), "blocked evidence was hidden");
        await action("resume");
        expect(await typed("RESUME "+id), "resume has no exact confirmation");
        await evaluate('$("dlg-ok").click()');
        await until('$("cleanroom-status").textContent.includes("Awaiting a different administrator")');
        const resume = posted.at(-1);
        expect(resume.task.op==="resume" && resume.task.proof===PROOF && resume.task.revision===fixture.list()[0].revision, JSON.stringify(resume));
        expect(pageErrors().length===errors, pageErrors().slice(errors).join("\n"));
      } finally {
        await s("Emulation.clearDeviceMetricsOverride");
      }
    });
  } finally {
    fixture.reset();
    dispose();
    await evaluate('$("cleanroom").open=false; load()');
  }
}
