const PRIMARY = "20261117T011000-000001";
const FOLDER = "a".repeat(64);
const CLUSTER = "b".repeat(64);
const TAG = "c".repeat(64);
const EXCLUSION = "d".repeat(64);

export function jobRulesFixture(overview) {
  const src = overview.infrastructure.sources.find(s => s.id === PRIMARY);
  src.rule_targets = [
    {kind:"folder",id:FOLDER,label:"/Datacenter/vm/Team"},
    {kind:"cluster",id:CLUSTER,label:"Compute cluster"},
    {kind:"tag",id:TAG,label:"Backup / Daily"},
    {kind:"vm",id:EXCLUSION,label:"Mail"}
  ];
}

export function membershipPreview(draft) {
  const system = (name, object) => ({name,object,source:PRIMARY,label:"Primary vCenter"});
  const mail = system("Mail","vm-1");
  const api = system("API","vm-2");
  const db = system("Database","vm-5");
  const exclude = draft.rules.some(r => r.kind === "vm" && r.id === EXCLUSION);
  return {
    baseline:draft.id ? "Last run" : "New job", token:`review-${draft.rules.length}`,
    members:exclude ? [api,db] : [mail,api,db], added:[db], removed:exclude ? [mail] : [],
    excluded:exclude ? [mail] : [], unavailable:[{system:db,reason:"The system or its host is offline"}]
  };
}

export async function testJobRules({check,expect,evaluate,s,sleep,posted}, serve) {
  const js = fn => evaluate(`(${fn.toString()})()`);
  const click = id => evaluate(`$(${JSON.stringify(id)}).click()`);
  const waitFor = async condition => {
    const end = Date.now() + 3000;
    while (!(await evaluate(condition))) {
      if (Date.now() >= end) throw new Error(`Timed out waiting for ${condition}`);
      await sleep(30);
    }
  };
  const select = (id,value) => evaluate(`(() => {
    const input = $(${JSON.stringify(id)});
    input.value = ${JSON.stringify(value)};
    input.dispatchEvent(new Event("change"));
  })()`);
  const key = async (key, code) => {
    await s("Input.dispatchKeyEvent",{type:"keyDown",key,code:key,windowsVirtualKeyCode:code,text:key === "Enter" ? "\r" : ""});
    await s("Input.dispatchKeyEvent",{type:"keyUp",key,code:key,windowsVirtualKeyCode:code});
  };
  const cancel = async () => js(() => {
    if ($("ir-dialog").open) $("ir-dialog").close();
    if ($("dlg").open) $("dlg-no").click();
  });
  const restore = serve(jobRulesFixture);
  try {
    await evaluate('load().then(()=>go("jobs"))');
    await check("membership preview names inaccessible vCenter registrations without merging lookalikes",async () => {
      const labels=await js(()=>{
        const source=D.infrastructure.sources.find(s=>s.platform==="vcenter");
        const name=encodeURIComponent("/vmfs/volumes/old/Build runner/Build runner.vmx");
        const object={id:"vm-141",name,display_name:"Build runner",state:"inaccessible",kind:"vm"};
        source.objects.push(object);
        try {
          const system={source:source.id,object:object.id,label:source.label,name};
          const unavailable=[system,{...system,object:"vm-142"}].map(system=>({system,reason:"VM identity is unavailable"}));
          const panel=document.createElement("div");
          panel.innerHTML=jobRuleReview({baseline:"New job",added:[],removed:[],members:[],excluded:[],unavailable});
          return [...panel.querySelectorAll("li")].map(li=>li.textContent);
        } finally { source.objects.pop(); }
      });
      expect(labels[0].startsWith("Build runner (vm-141)") && labels[0].includes("VM identity is unavailable") &&
        labels[1].startsWith("%2Fvmfs"),JSON.stringify(labels));
    });
    await check("a job previews automatic folder, cluster and tag selection with a VM exclusion before save", async () => {
      try {
        const n = posted.length;
        await evaluate('document.querySelector(\'[data-jb-job="nightly"]\').click(); document.querySelector(\'[data-jb-action="edit"]\').click()');
        expect(await evaluate('document.activeElement.id === "jb-name"'),"Editing did not focus the job name");
        await select("jb-rule-kind","folder");
        await select("jb-rule-target",FOLDER);
        await evaluate('$("jb-add-rule").focus()');
        await key("Enter",13);
        expect(await evaluate('document.activeElement.id === "jb-rule-effect"'),"Keyboard add did not return focus to the rule controls");
        await select("jb-rule-kind","cluster");
        await select("jb-rule-target",CLUSTER);
        await click("jb-add-rule");
        await select("jb-rule-kind","tag");
        await select("jb-rule-target",TAG);
        await click("jb-add-rule");
        await select("jb-rule-effect","exclude");
        await select("jb-rule-kind","vm");
        await select("jb-rule-target",EXCLUSION);
        await click("jb-add-rule");
        await click("ir-ok");
        expect(await evaluate('$("ir-dialog").open && !$("dlg").open && $("ir-error").innerText.includes("Preview the current membership")'),"Save was available without a current preview");
        await s("Emulation.setDeviceMetricsOverride",{width:375,height:800,deviceScaleFactor:1,mobile:true});
        expect(await js(() => $("jb-rules").scrollWidth <= $("jb-rules").clientWidth+1),"Rules overflow a 375px screen");
        await click("jb-preview-rules");
        await waitFor('$("jb-rule-preview").innerText.includes("Database")');
        const preview = await evaluate('$("jb-rule-preview").innerText');
        expect(["Additions (1)","Removals (1)","Excluded (1)","Unavailable (1)","Mail","host is offline"].every(text => preview.includes(text)),preview);
        expect(await evaluate('$("jb-rule-status").getAttribute("role") === "status"'),"Preview status is not announced");
        await evaluate('document.querySelector("[data-jb-drop-rule]").click()');
        await click("ir-ok");
        expect(await evaluate('!$("dlg").open && !$("jb-rule-preview").innerText'),"Changing a rule did not invalidate its review");
        await click("jb-preview-rules");
        await waitFor('$("jb-rule-preview").innerText.includes("Database")');
        await click("ir-ok");
        expect(await evaluate('$("dlg").open && $("dlg-b").innerText.includes("2 systems")'),"Confirmation did not show effective membership");
        await click("dlg-ok");
        const end = Date.now() + 3000;
        while (!posted[n] && Date.now() < end) await sleep(30);
        const task = posted[n]?.task;
        expect(task?.op === "save" && task.membership_review === "review-3" && task.rules.map(r => r.kind).join() === "cluster,tag,vm" && task.rules.every(r => r.source === PRIMARY),JSON.stringify(task));
      } finally {
        await s("Emulation.clearDeviceMetricsOverride");
        await cancel();
      }
    });
  } finally {
    restore();
    await evaluate("load()");
  }
}
