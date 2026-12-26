const PRIMARY = "20261117T011000-000001";
const EDGE = "20261117T011000-000002";
const STORAGE = "20261117T011000-000007";

export function withJobs(overview) {
  const d = JSON.parse(overview);
  const main = d.infrastructure.sources.find(source => source.id === PRIMARY);
  const edge = d.infrastructure.sources.find(source => source.id === EDGE);
  const target = {driver:"zfs",name:"Projects",target:"tank/projects"};
  const archive = {id:"filesystem",kind:"volume",name:"Projects",state:"mounted",selection:"select-projects",job_type:"storage"};
  const scope = (object,type,receipt,profile,status) => Object.assign(object, {
    job_type:type, selection:receipt,
    access:{
      choices:[
        {id:profile,label:profile === "main" ? "Primary backup service" : "Edge backup service",detail:"Site-managed backup access."},
        {id:profile+"-alternate",label:"Alternate backup service",detail:"Read-only inspection is available."}
      ],
      assigned:profile,revision:"access-"+receipt,status,checked:d.now-180,message:"One check needs attention.",
      checks:[{name:"Read disk",ok:false,message:"The service account cannot read this disk."}]
    }
  });
  for (const item of main.objects.filter(object => object.kind === "vm")) scope(item,"engine","select-"+item.id,"main","limited");
  scope(edge.objects.find(object => object.name === "Netbox"),"job","select-edge-netbox","edge","ready");
  d.infrastructure.sources.push({
    id:STORAGE,platform:"storage",connection:"projects",label:"Projects pool",address:"backup.example.test",
    current:true,available:true,attempted:d.now-60,scanned:d.now-60,storage:target,
    objects:[archive]
  });
  const member = (source, id) => {
    const object = source.objects.find(object => object.id === id);
    return {source:source.id,object:id,name:object.name,selection:object.selection};
  };
  const options = {transport:"auto",read:"auto",verify_full:false};
  const coverage = {max_age_hours:24,retention_days:0,automatic:false};
  const timer = (enabled = true) => ({
    installed:true,enabled,active:enabled,calendar:"Mon..Fri 01:00 UTC",
    schedule:{days:[1,2,3,4,5],time:"01:00",zone:"UTC",every_hours:0},
    next:enabled ? d.now+3600 : null,last:d.now-3600,jitter:"5 min"
  });
  d.protection = {admin:true,jobs:[
    {id:"nightly",name:"Nightly workloads",kind:"managed",description:"Primary site",revision:"job-nightly-r1",window_minutes:120,
      coverage,coverage_editable:true,
      members:[member(main,"vm-1"),member(main,"vm-2")],options,timer:timer(),running:false,
      last:{time:d.now-3600,ok:true,message:"Completed both systems."}},
    {id:"lone",name:"Single runner",kind:"managed",description:"Paused by an administrator",revision:"job-lone-r1",
      members:[member(main,"vm-5")],options,timer:timer(false),running:false,last:null},
    {id:"image",name:"Image export",kind:"image",revision:"job-image-r1",members:[member(main,"vm-1")],options,timer:timer(),running:false,last:null},
    {id:"local",name:"Repository scrub",kind:"service",revision:"job-local-r1",members:[],options:{},timer:timer(),running:false,last:null},
    {id:"stale",name:"Retired application",kind:"engine",revision:"job-stale-r1",members:[
      {source:"retired",object:"previous",selection:"retired-receipt",name:"Missing VM"}
    ],options,timer:timer(false),running:false,last:null}
  ]};
  const point = d.engine.points.find(point => point.in_store && point.vm === "CertManager");
  d.workload_protection = {
    counts:{current:1,missing:1,not_observed:1},repository_available:true,
    forests:[{
      id:"example",dns_name:"corp.example.test",policy:{...coverage,retention_days:14},job:"nightly",
      backup_compliance:"backup_gap",ad_recovery_verified:null,total:2,mapped:1,compliant:0,
      observed_at:d.now-600,inventory_complete:true,
      domains:[{dns_name:"corp.example.test",complete:true,unresolved:[],controllers:[
        {name:"dc1.corp.example.test",status:"current",reason:"A committed point meets the recovery age objective.",
          latest:{id:point.snapshot,kind:"engine",time:point.time,boot_check:"pass"},retention_met:false,mapped:true,powered_on:true},
        {name:"rodc1.corp.example.test",status:"unknown",reason:"A unique, authorized VMware identity is unavailable.",
          read_only:true,mapped:false},
      ]}],
    }],
    rows:[
      {name:"CertManager",source:PRIMARY, source_label:"Main site",platform:"vcenter",status:"current",reason:"A committed point meets the recovery age objective.",
        latest:{id:point.snapshot,kind:"engine",time:point.time,boot_check:"pass"},policy:coverage,jobs:[]},
      {name:"Netbox",source:PRIMARY, source_label:"Main site",platform:"vcenter",status:"missing",reason:"No qualifying point matches this workload identity.",
        domain_controller:true,policy:coverage,jobs:[{id:"nightly",name:"Nightly workloads"}]},
      {name:"Expected controller",source:EDGE,source_label:"Edge server",platform:"esxi",status:"not_observed",reason:"The configured domain controller identity is absent from the inventory.",
        domain_controller:true,policy:coverage,jobs:[]},
    ]
  };
  return JSON.stringify(d);
}

export async function testJobs({evaluate,check:checkCase,expect,s,sleep,posted,pageErrors}, serve) {
  const errors = pageErrors().length;
  const js = fn => evaluate(`(${fn.toString()})()`);
  const settle = async n => {
    const deadline = Date.now() + 2200;
    while (!posted[n] && Date.now() < deadline) await sleep(25);
    return posted[n];
  };
  const checkAction = async (n, expected) => {
    const response = await settle(n);
    expect(response && Object.entries(expected).every(([key,value]) =>
      JSON.stringify(response.task?.[key]) === JSON.stringify(value)),JSON.stringify({expected,response:response || null}));
    expect(response.kind === "protection",JSON.stringify(response));
    await evaluate("load()");
    return response;
  };
  const selectJob = id => evaluate(`document.querySelector('[data-jb-job="${id}"]').click()`);
  const useAction = action => evaluate(`document.querySelector('#jb-detail [data-jb-action="${action}"]').click()`);
  const confirm = () => js(async () => {
    const dialog = $("dlg");
    const button = $("dlg-ok");
    if (!dialog.open || button.disabled) throw new Error("Confirmation is not ready: " + $("dlg-t").textContent);
    const closed = new Promise(resolve => dialog.addEventListener("close",resolve,{once:true}));
    button.click();
    await closed;
  });
  const submit = () => evaluate('$("ir-ok").click()');
  const cancel = () => js(async () => {
    for (const [id,button] of [["ir-dialog","ir-cancel"],["dlg","dlg-no"]]) {
      const dialog = $(id);
      if (!dialog.open) continue;
      const closed = new Promise(resolve => dialog.addEventListener("close",resolve,{once:true}));
      $(button).click();
      await closed;
    }
  });
  const check = (name, fn) => checkCase(name, async () => {
    try { await fn(); }
    finally { await cancel(); }
  });
  const inventory = (source,id) => evaluate(`go("inventory"); ivNavigate(${JSON.stringify(source)}); document.querySelector(${JSON.stringify(`[data-row="${source}|${id}"]`)}).click()`);

  await evaluate('load().then(()=>go("inventory"))');
  await check("Inventory presents only current workload assignments and keeps the VMware recovery point", async () => {
    const n = posted.length;
    await inventory(PRIMARY,"vm-1");
    const view = await js(() => {
      const guest = IV.tree.get(IV.selected);
      const member = {source:guest.src.id,object:guest.obj.id,name:guest.obj.name,selection:guest.obj.selection};
      const other = D.infrastructure.sources.find(s => s.platform === "esxi");
      const timer = {installed:true,enabled:true,active:true};
      D = structuredClone(D);
      D.protection.jobs.push(
        {id:"vcsa-offsite",name:"Offsite vCenter backup",kind:"service",members:[member],timer},
        {id:"ha-config-sync",name:"Home Assistant configuration",kind:"service",effective_members:[member],timer},
        {id:"stale-vm",name:"Previous VM identity",kind:"managed",members:[{...member,selection:"replaced"}],timer},
        {id:"other-vm",name:"VM from a different source",kind:"engine",members:[{...member,source:other.id}],timer},
        {id:"dynamic-unknown",name:"Unavailable rule expansion",kind:"managed",members:[member],membership_error:"Inventory refresh needed",timer},
        {id:"current-engine",name:"Engine guest backup",kind:"engine",members:[member],timer}
      );
      renderInventory(D);
      const detail = $("iv-detail");
      return {
        jobs:[...detail.querySelectorAll('[data-iv="job-open"]')].map(button => button.dataset.jobId).sort(),
        enginePoint:[...$("iv-point").options].some(option => option.textContent.includes("VM backup")),
        servicePoints:pointsOf(D,"vcenter").length > 0 && pointsOf(D,"ha").length > 0
      };
    });
    expect(view.enginePoint && view.servicePoints && JSON.stringify(view.jobs) === JSON.stringify(["current-engine","image","nightly"]) &&
      posted.length === n, JSON.stringify(view));
    await evaluate("load()");
  });

  await check("Inventory keeps points without an exact VMware identity outside guest history", async () => {
    const view = await js(() => {
      D = structuredClone(D);
      const source = D.infrastructure.sources.find(s => s.primary);
      const vm = source.objects.find(o => o.id === "vm-1");
      const duplicate = {...source,id:"alternate-vcenter",label:"Alternate vCenter",instance:undefined,
        objects:[{...vm,parent:null,identity:undefined}]};
      D.infrastructure.sources.push(duplicate);
      D.engine.points.push({snapshot:"20261117-010002_incomplete",vm:vm.name,time:D.now-5,in_store:true,
        vmware_identity:{object:vm.id}});
      const point = D.engine.points.find(p => p.vmware_identity?.object === vm.id);
      D.engine.points.push({...point,snapshot:"20261117-010003_foreign",
        vmware_identity:{...point.vmware_identity,instance:"99999999-9999-4999-8999-999999999999"}});
      renderInventory(D);
      return {
        real:IV.tree.get(source.id+"|"+vm.id).history.map(p=>p.key),
        incomplete:IV.tree.get(duplicate.id+"|"+vm.id).history.map(p=>p.key)
      };
    });
    expect(view.real.length > 0 && view.real.every(key => !key.endsWith("_foreign") && !key.endsWith("_incomplete")) &&
      view.incomplete.length === 0, JSON.stringify(view));
    await evaluate("load()");
  });

  const serviceFixture = (entryChanges = {}, admin = true) => serve(d => {
    const primary = d.infrastructure.sources.find(source => source.id === PRIMARY);
    const first = primary.objects.find(guest => guest.id === "vm-1");
    const second = primary.objects.find(guest => guest.id === "vm-2");
    const ambiguous = primary.objects.find(guest => guest.id === "vm-4");
    first.identity = "11111111-1111-4111-8111-111111111111";
    second.identity = "22222222-2222-4222-8222-222222222222";
    ambiguous.identity = "44444444-4444-4444-8444-444444444444";
    primary.objects.push({...first,id:"vm-40",kind:"template",name:"Template",
      identity:"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"});
    const edge = d.infrastructure.sources.find(source => source.id === EDGE);
    edge.instance = "99999999-9999-4999-8999-999999999999";
    edge.objects.find(guest => guest.id === "vm-1").identity = first.identity;
    d.infrastructure.sources.push(
      {...primary,id:"20261117T011000-000008",label:"Duplicate observation",primary:false,
        objects:[{...ambiguous,parent:null,selection:"alternate-selection"}]},
      {...primary,id:"20261117T011000-000009",label:"Stale vCenter",current:false,primary:false,
        instance:"99999999-9999-4999-8999-999999999999",objects:[{...second,parent:null}]}
    );
    d.workload_protection.service_recovery = {
      admin,
      entries:[{
        service:"home-assistant",name:"Home Assistant configuration",job:"ha-config-sync",
        revision:"service-ha-review",linked:false,target:null,can_link:true,evidence_status:"current",
        point:{kind:"ha",id:"config-fixture",time:d.now-60},...entryChanges
      }]
    };
  });

  await check("Service recovery links an explicitly selected current guest after review", async () => {
    const n = posted.length;
    const reset = serviceFixture({linked:true,target:{source:PRIMARY,object:"vm-2",selection:"select-vm-2"}});
    try {
      await evaluate('load().then(()=>go("inventory"))');
      const form = await js(() => {
        ivLinkService("home-assistant");
        const field = $("iv-service-guest");
        const view = {
          current:$("ir-fields").innerText, options:[...field.options].map(option=>option.textContent),
          unchecked:!field.value && $("ir-ok").disabled
        };
        field.value = "unavailable";
        field.dispatchEvent(new Event("change"));
        view.invalidDisabled = $("ir-ok").disabled;
        $("ir-ok").disabled = false;
        $("ir-ok").click();
        // Required controls block a native submit. Exercise the handler too.
        view.nativeRejected = !field.validity.valid && $("ir-dialog").open && !$("dlg").open;
        $("ir-form").dispatchEvent(new Event("submit",{cancelable:true}));
        view.invalidRejected = $("ir-dialog").open && !$("dlg").open && $("ir-error").textContent.includes("Choose a current VMware guest");
        field.value = field.options[1].value;
        field.dispatchEvent(new Event("change"));
        $("ir-ok").click();
        view.review = $("dlg").open && $("dlg-b").textContent;
        return view;
      });
      expect(form.unchecked && form.invalidDisabled && form.nativeRejected && form.invalidRejected &&
        form.current.includes("Netbox · Main site · vm-2") && form.current.includes("last successful sync") &&
        JSON.stringify(form.options) === JSON.stringify(["Choose a VMware guest","CertManager · Main site · vm-1"]) &&
        form.review.includes("CertManager · Main site · vm-1") && posted.length === n, JSON.stringify(form));
      await confirm();
      await checkAction(n,{
        op:"service-recovery",service:"home-assistant",revision:"service-ha-review",
        target:{source:PRIMARY,object:"vm-1",selection:"select-vm-1"}
      });
    } finally {
      await cancel();
      reset();
      await evaluate("load()");
    }
  });

  await check("Service recovery lets an administrator remove a stale link without new evidence", async () => {
    const n = posted.length;
    const denied = serviceFixture({},false);
    try {
      await evaluate('load().then(()=>go("inventory"))');
      expect(await js(() => { ivLinkService("home-assistant"); return !$("ir-dialog").open; }),
        "A non-admin service projection opened the dialog");
    } finally { denied(); }
    const reset = serviceFixture({linked:true,target:null,can_link:false,evidence_status:"stale"});
    try {
      await evaluate("load()");
      const form = await js(() => {
        ivLinkService("home-assistant");
        const view = {text:$("ir-fields").innerText,hasChoices:!!$("iv-service-guest"),linkHidden:$("ir-ok").hidden};
        $("iv-service-unlink").click();
        return {...view,review:$("dlg").open && $("dlg-b").textContent};
      });
      expect(form.text.includes("linked guest is unavailable") && !form.hasChoices && form.linkHidden &&
        form.review.includes("Remove the guest link") && posted.length === n, JSON.stringify(form));
      await confirm();
      await checkAction(n,{op:"service-recovery",service:"home-assistant",revision:"service-ha-review",target:null});
    } finally {
      await cancel();
      reset();
      await evaluate("load()");
    }
  });

  await check("Service recovery rejects a changed link or a guest replaced during review", async () => {
    const n = posted.length;
    const reset = serviceFixture();
    const select = () => js(() => {
      ivLinkService("home-assistant");
      const field = $("iv-service-guest");
      field.value = field.options[1].value;
      field.dispatchEvent(new Event("change"));
    });
    try {
      await evaluate('load().then(()=>go("inventory"))');
      await select();
      const changed = serve(d => { d.workload_protection.service_recovery.entries[0].revision = "replaced-link"; });
      try { await evaluate("load()"); } finally { changed(); }
      await submit();
      expect(await js(() => $("ir-dialog").open && !$("dlg").open &&
        $("ir-error").textContent.includes("service recovery link changed")) &&
        posted.length === n, "A stale link reached review or submission");
      await cancel();

      await evaluate("load()");
      await select();
      await submit();
      const replaced = serve(d => {
        const guest = d.infrastructure.sources.find(s=>s.id===PRIMARY).objects.find(o=>o.id==="vm-1");
        guest.identity = "33333333-3333-4333-8333-333333333333";
        guest.selection = "replacement-selection";
      });
      try {
        await evaluate("load()");
        await confirm();
        expect(await js(() => $("toast").textContent.includes("selected VMware guest changed")) &&
          posted.length === n, "A replaced guest reached submission");
      } finally { replaced(); }
    } finally {
      await cancel();
      reset();
      await evaluate("load()");
    }
  });

  await check("workload coverage filters controllers and opens the assigned job before an automatic policy can be saved", async () => {
    const n = posted.length;
    await s("Emulation.setDeviceMetricsOverride",{width:390,height:844,deviceScaleFactor:1,mobile:true});
    try {
      const view = await js(() => {
        $("iv-coverage-toggle").click();
        const latest = document.querySelector("[data-coverage-point]");
        const original = latest.textContent;
        $("iv-coverage-dc").click();
        const rows = [...document.querySelectorAll("#iv-coverage-rows .iv-coverage-row")].map(row => row.innerText);
        const overflow = document.documentElement.scrollWidth > innerWidth;
        document.querySelector("[data-coverage-job]").click();
        return {original,rows,overflow,job:$("jb-detail").innerText};
      });
      expect(view.original && view.rows.length === 2 && !view.overflow &&
        view.rows.some(row => row.includes("Missing point")) && view.rows.some(row => row.includes("Identity absent")) &&
        view.job.includes("Nightly workloads") && view.job.includes("Audit"),JSON.stringify(view));
      expect(posted.length === n,"Browsing coverage should not submit an action");
      await useAction("coverage");
      await evaluate('$("jb-coverage-mode").value="automatic";$("jb-coverage-age").value="12";$("jb-coverage-retention").value="14"');
      await submit();
      await confirm();
      await checkAction(n,{op:"coverage",id:"nightly",revision:"job-nightly-r1",
        policy:{automatic:true,max_age_hours:12,retention_days:14}});
    } finally {
      await s("Emulation.clearDeviceMetricsOverride");
      await js(() => {
        $("iv-coverage-dc").checked = false;
        $("iv-coverage").open = false;
      });
    }
  });
  await check("forest coverage shows every controller, history gaps and separate recovery evidence on a phone", async () => {
    const n = posted.length;
    await s("Emulation.setDeviceMetricsOverride",{width:390,height:844,deviceScaleFactor:1,mobile:true});
    try {
      const view = await js(() => {
        go("inventory");
        $("iv-coverage").open = true;
        document.querySelector(".iv-forest > summary").click();
        const forest = $("iv-forests");
        return {text:forest.innerText,rows:forest.querySelectorAll(".iv-coverage-row").length,
          overflow:document.documentElement.scrollWidth > innerWidth};
      });
      expect(view.rows === 2 && !view.overflow && view.text.includes("Read-only controller") &&
        view.text.includes("Unmapped") && view.text.includes("History below objective") &&
        view.text.includes("AD recovery unverified") && view.text.includes("Audit and alert") &&
        posted.length === n,JSON.stringify(view));
    } finally {
      await s("Emulation.clearDeviceMetricsOverride");
      await js(() => { $("iv-coverage").open = false; });
    }
  });
  await check("Inventory access shows binding, access evidence, and tests the active assignment before the Jobs tab opens",async () => {
    const n = posted.length;
    await inventory(PRIMARY,"vm-2");
    const dom = await js(() => {
      document.querySelector('[data-iv="access"]').click();
      const fields = $("ir-fields");
      const result = {table:fields.querySelector(".jb-access-result").innerText, active:$("jb-access-profile").value,
        passwords:fields.querySelectorAll('input[type="password"]').length, jobsVisible:!$("v-jobs").hidden};
      $("jb-access-profile").value = "main-alternate";
      $("jb-access-profile").dispatchEvent(new Event("change"));
      $("jb-test-access").click();
      $("dlg-ok").click();
      return result;
    });
    const action = await checkAction(n,{op:"test-access",source:PRIMARY,object:"vm-2",selection:"select-vm-2",revision:"access-select-vm-2"});
    expect(!dom.jobsVisible && !dom.passwords && dom.active === "main" && dom.table.includes("Service binding") &&
      dom.table.includes("Primary backup service") && dom.table.includes("Access test") && dom.table.includes("Read disk") &&
      dom.table.includes("cannot read this disk") && dom.table.includes("Last tested") && !("profile" in action.task),JSON.stringify([dom,action]));
  });

  await check("backup access Save and test stays scoped to the Edge object with the same name",async () => {
    const n = posted.length;
    await inventory(EDGE,"vm-1");
    const dom = await js(() => {
      document.querySelector('[data-iv="access"]').click();
      const current = $("jb-access-profile").value;
      $("jb-access-profile").value = "edge-alternate";
      $("jb-access-profile").dispatchEvent(new Event("change"));
      const detail = $("jb-access-detail").innerText;
      $("ir-ok").click();
      $("dlg-ok").click();
      return {current,detail};
    });
    expect(dom.current === "edge" && dom.detail.includes("Read-only inspection"),JSON.stringify(dom));
    await checkAction(n,{op:"access",source:EDGE,object:"vm-1",selection:"select-edge-netbox",revision:"access-select-edge-netbox",profile:"edge-alternate"});
  });

  await check("Inventory job membership tracks the same live state as Jobs",async () => {
    await inventory(PRIMARY,"vm-2");
    const labels = await js(() => {
      const job = D.protection.jobs.find(j=>j.id==="nightly");
      const previous = {...job};
      const read = () => {
        renderInventory(D);
        return document.querySelector('[data-iv="job-open"][data-job-id="nightly"]').textContent;
      };
      try {
        job.running=true;
        const running=read();
        job.running=false;
        const scheduled=read();
        job.timer={...job.timer,enabled:false};
        return [running,scheduled,read()];
      } finally { Object.assign(job,previous);renderInventory(D); }
    });
    expect(labels.join("/")==="Nightly workloads · Running/Nightly workloads · Scheduled/Nightly workloads · Paused",JSON.stringify(labels));
  });

  await check("changing a selection while access is open requires reselecting before a test",async () => {
    await evaluate('go("jobs")');
    await inventory(PRIMARY,"vm-2");
    const n = posted.length;
    const dom = await js(() => {
      document.querySelector('[data-iv="access"]').click();
      D = structuredClone(D);
      const vm = D.infrastructure.sources[0].objects.find(object => object.id === "vm-2");
      vm.selection = "replacement-selection";
      renderInventory(D);
      $("jb-test-access").click();
      return {error:$("ir-error").innerText,open:$("ir-dialog").open,review:$("dlg").open};
    });
    await cancel();
    await evaluate("load()");
    expect(dom.open && !dom.review && dom.error.includes("Access settings changed") && posted.length === n,JSON.stringify([dom,posted[n]]));
  });

  await check("a schedule edit retains an offline member and refuses to substitute a replacement",async () => {
    const n = posted.length;
    await evaluate('go("jobs")');
    await selectJob("nightly");
    await js(() => {
      D = structuredClone(D);
      D.infrastructure.sources[0].objects.find(o => o.id === "vm-2").job_available = false;
      renderJobs(D);
    });
    await useAction("edit");
    const offline = await js(() => $("jb-selected").innerText);
    await submit();
    await confirm();
    const saved = await checkAction(n,{op:"save",id:"nightly"});
    expect(offline.includes("awaiting refresh") && saved.task.members[1].selection === "select-vm-2",JSON.stringify([offline,saved]));
    await selectJob("nightly");
    await useAction("edit");
    const changed = await js(() => {
      D = structuredClone(D);
      D.infrastructure.sources[0].objects.find(o => o.id === "vm-2").selection = "changed";
      renderJobs(D);
      $("ir-ok").click();
      return {open:$("ir-dialog").open,review:$("dlg").open,message:$("ir-error").textContent};
    });
    await cancel();
    await evaluate("load()");
    expect(changed.open && !changed.review && changed.message.includes("identity changed") && posted.length === n+1,JSON.stringify(changed));
  });

  await check("Jobs preserves the selected editor draft and submits the edited schedule",async () => {
    const n = posted.length;
    await evaluate('$("nav-jobs").click()');
    await selectJob("nightly");
    await useAction("edit");
    const dom = await js(async () => {
      const originalWindow = $("jb-window").value;
      $("jb-name").value = "Nightly applications";
      $("jb-time").value = "03:41";
      $("jb-repeat").value = "4";
      $("jb-timezone").value = "UTC";
      $("jb-window").value = "240";
      for (const box of document.querySelectorAll("[data-jb-day]")) box.checked = [1,5].includes(Number(box.value));
      $("jb-name").focus();
      const input = $("jb-time");
      await load();
      const draft = {same:input === $("jb-time"),time:input.value,focused:document.activeElement.id,open:$("ir-dialog").open,
        originalWindow,window:$("jb-window").value};
      $("ir-ok").click();
      $("dlg-ok").click();
      return draft;
    });
    const action = await checkAction(n,{op:"save",id:"nightly",revision:"job-nightly-r1",name:"Nightly applications",enabled:true,window_minutes:240});
    const schedule = action.task.schedule;
    expect(dom.same && dom.open && dom.focused === "jb-name" && dom.time === "03:41" && dom.originalWindow === "120" && dom.window === "240" &&
      schedule.time === "03:41" && schedule.zone === "UTC" && schedule.every_hours === 4 &&
      JSON.stringify(schedule.days) === "[1,5]" && action.task.members.length === 2,JSON.stringify([dom,action]));
  });

  await check("Jobs can create one backup job with systems from two sources",async () => {
    const n = posted.length;
    const dom = await js(() => {
      $("jb-new").click();
      $("jb-name").value = "Mixed jobs";
      const select = (source,object) => {
        const key = JSON.stringify([source,object]);
        [...$("jb-systems").querySelectorAll("input")].find(input => input.dataset.jbPick === key).click();
      };
      select(D.infrastructure.sources[0].id,"vm-2");
      select(D.infrastructure.sources.find(source => source.platform === "storage").id,"filesystem");
      const evidence = {selected:$("jb-selected").innerText,schedule:$("jb-enabled").checked,window:$("jb-window").value,
        storage:$("jb-systems").innerText.includes("Storage media")};
      $("ir-ok").click();
      $("dlg-ok").click();
      return evidence;
    });
    const action = await checkAction(n,{op:"save",id:"",revision:"",name:"Mixed jobs",enabled:true,window_minutes:240});
    expect(dom.storage && dom.schedule && dom.window === "240" && dom.selected.includes("2 selected") &&
      action.task.members.some(member => member.source === PRIMARY && member.object === "vm-2" && member.selection === "select-vm-2") &&
      action.task.members.some(member => member.source === STORAGE && member.object === "filesystem" && member.selection === "select-projects"),JSON.stringify([dom,action]));
  });

  await check("Jobs shows a missed system until its specific receipt, including while queued and after expiry",async () => {
    await evaluate('go("jobs")');
    await selectJob("nightly");
    const seen = await js(() => {
      const j=D.protection.jobs.find(row=>row.id==="nightly"), original=j.last;
      const results=j.members.map((member,i)=>({member,state:i?"missing":"done",missed:!!i,message:i?"Host offline":"Committed"}));
      const read=()=>{
        renderJobs(D);
        return {status:[...document.querySelectorAll("#jb-detail .jb-members .jb-status")].map(e=>e.innerText),
          detail:$("jb-detail").innerText,badge:document.querySelector('[data-jb-job="nightly"] .jb-status').innerText};
      };
      j.last={results,partial:true,ok:false,message:"1 of 2 systems backed up.",time:D.now,scheduled:true,missing:["Netbox"],until:D.now+60};
      const first=read();
      j.last.until=D.now-1;
      const expired=read();
      results[1].state="queued";
      results[1].message="Awaiting confirmation";
      j.last.submitted=true;
      const queued=read();
      Object.assign(results[1],{state:"done",missed:false,message:"Committed"});
      j.last={...j.last,message:"2 of 2 systems backed up.",ok:true,submitted:false,partial:false,missing:[]};
      const final=read();
      j.last=original;
      renderJobs(D);
      return {first,expired,queued,final};
    });
    expect(seen.first.status.join("/") === "Backed up/Missing" && seen.first.detail.includes("Automatic retry until") &&
      seen.first.badge.includes("missing") && seen.expired.detail.includes("window has ended") &&
      seen.queued.status[1]==="Missing" && seen.final.status.join("/")==="Backed up/Backed up" &&
      !seen.final.badge.includes("missing") && seen.final.detail.includes("Succeeded"),JSON.stringify(seen));
  });

  await check("Jobs shows each latest result independently of its timer",async () => {
    const actual = await js(() => {
      const job = D.protection.jobs.find(j => j.id === "nightly");
      const previous = {timer:job.timer,last:job.last,running:job.running};
      const cases = [
        {ok:false}, {ok:false,partial:true}, {ok:false,unconfirmed:1}, {ok:false,submitted:true},
        {ok:false,results:[{member:job.members[0],state:"waiting"}]}, {ok:true}, null,
        {ok:true,copies:[{state:"copied"},{state:"failed"}]}, {ok:true,copies:[{state:"copying"}]},
        {ok:true,copies:[{state:"copied"},{state:"absent"}]}, {ok:false,copies:[{state:"failed"}]}
      ];
      try {
        return cases.map((last,index) => {
          job.last = last;
          job.running = false;
          job.timer = {...previous.timer,enabled:index !== 1};
          renderJobs(D);
          return [...document.querySelectorAll('[data-jb-job="nightly"] .jb-status')].map(el=>el.textContent);
        });
      } finally { Object.assign(job,previous); renderJobs(D); }
    });
    expect(JSON.stringify(actual) === JSON.stringify([
      ["Latest: Failed","Scheduled"],["Latest: Partial","Paused"],["Latest: Outcome unknown","Scheduled"],
      ["Latest: Awaiting confirmation","Scheduled"],["Latest: Incomplete","Scheduled"],
      ["Latest: Succeeded","Scheduled"],["Scheduled"],
      ["Latest: Backed up, copy failed","Scheduled"],["Latest: Backed up, copying","Scheduled"],
      ["Latest: Backed up, not copied","Scheduled"],
      ["Latest: Failed","Scheduled"]
    ]),JSON.stringify(actual));
  });

  await check("Running replaces timer badges and fits on one line until the job finishes",async () => {
    await selectJob("local");
    try {
      for (const width of [1920,1280,900,390,320]) {
        await s("Emulation.setDeviceMetricsOverride",{width,height:900,deviceScaleFactor:1,mobile:width<600});
        const seen = await js(() => {
          const job = D.protection.jobs.find(j => j.id === "local");
          const previous = {...job};
          const labels = () => {
            renderJobs(D);
            return [...document.querySelectorAll(".jb-job.current .jb-status,.jb-detail-head .jb-status")].map(el => el.textContent);
          };
          try {
            Object.assign(job,{name:"Offsite repository copy",running:true,last:{ok:true,time:D.now-120}});
            const active = labels();
            const fits = [...document.querySelectorAll(".jb-job.current .jb-status,.jb-detail-head .jb-status")].every(el => {
              const text = document.createRange();
              text.selectNodeContents(el);
              const box = el.getBoundingClientRect();
              const parent = el.closest(".jb-job,.jb-detail-head").getBoundingClientRect();
              return text.getClientRects().length === 1 && text.getBoundingClientRect().right <= box.right+1 &&
                box.top >= parent.top-1 && box.bottom <= parent.bottom+1 && box.right <= parent.right+1;
            });
            job.running = false;
            const done = labels();
            job.timer = {...previous.timer,enabled:false};
            return {active,fits,done,paused:labels()};
          } finally { Object.assign(job,previous); renderJobs(D); }
        });
        expect(seen.fits && seen.active.join("/") === "Running/Running" &&
          seen.done.join("/") === "Latest: Succeeded/Scheduled/Scheduled" &&
          seen.paused.join("/") === "Latest: Succeeded/Paused/Paused",width+" "+JSON.stringify(seen));
      }
    } finally {
      await s("Emulation.clearDeviceMetricsOverride");
      await selectJob("nightly");
    }
  });

  await check("Run now uses the job shown after filtering and refresh",async () => {
    await selectJob("nightly");
    const n = posted.length;
    try {
      const visible = await js(async () => {
        $("jb-search").value = "Repository scrub";
        $("jb-search").dispatchEvent(new Event("input"));
        await load();
        return [$("jb-list").querySelector(".current")?.dataset.jbJob,$("jb-detail").querySelector("h2")?.textContent];
      });
      expect(JSON.stringify(visible) === '["local","Repository scrub"]',JSON.stringify(visible));
      await useAction("run");
      await confirm();
      await checkAction(n,{op:"run",id:"local",revision:"job-local-r1"});
    } finally { await evaluate('$("jb-search").value=""; renderJobs(D)'); }
  });

  await check("Jobs run, pause and resume carry the job revision and explain a possible missed run",async () => {
    let n = posted.length;
    await selectJob("nightly");
    await useAction("run");
    await confirm();
    await checkAction(n++,{op:"run",id:"nightly",revision:"job-nightly-r1"});
    await useAction("toggle");
    await confirm();
    await checkAction(n++,{op:"toggle",id:"nightly",revision:"job-nightly-r1",enabled:false});
    await selectJob("lone");
    await useAction("toggle");
    const warning = await js(() => ({open:$("dlg").open,title:$("dlg-t").textContent,body:$("dlg-b").textContent}));
    await confirm();
    await checkAction(n,{op:"toggle",id:"lone",revision:"job-lone-r1",enabled:true});
    expect(warning.open && warning.title === "Resume schedule" && warning.body.includes("missed run may start automatically"),JSON.stringify(warning));
  });

  await check("Jobs clones as a paused managed job and requires the displayed name to remove a managed job",async () => {
    let n = posted.length;
    await selectJob("image");
    await useAction("clone");
    const clone = await js(() => ({name:$("jb-name").value,enabled:$("jb-enabled").checked,systems:$("jb-selected").innerText}));
    await submit();
    await confirm();
    const cloned = await checkAction(n++,{op:"save",id:"",revision:"",name:"Image export copy",enabled:false});
    expect(!clone.enabled && clone.name === "Image export copy" && clone.systems.includes("CertManager") &&
      cloned.task.members[0].selection === "select-vm-1",JSON.stringify([clone,cloned]));
    await selectJob("nightly");
    await js(() => { const job=D.protection.jobs.find(j=>j.id==="nightly"); job.last={...job.last,copies:[{name:"Offsite",waiting:1}]}; });
    await useAction("remove");
    expect(await js(() => $("dlg-b").textContent.includes("1 backup is not copied to Offsite yet, and that copy will not be made.")),"the lost copy is not named");
    const guard = await js(() => {
      const field=$("dlg-in"), button=$("dlg-ok"), initial=button.disabled;
      field.value="nightly";
      field.dispatchEvent(new Event("input"));
      const rejectsId=button.disabled;
      field.value="Nightly workloads";
      field.dispatchEvent(new Event("input"));
      const acceptsName=!button.disabled;
      return {initial,rejectsId,acceptsName};
    });
    await confirm();
    const action = await checkAction(n,{op:"remove",id:"nightly",revision:"job-nightly-r1",confirm:"nightly"});
    expect(guard.initial && guard.rejectsId && guard.acceptsName && !("confirm" in action),JSON.stringify([guard,action]));
  });

  await check("Inventory membership adds and removes the selected object while retaining its backups",async () => {
    let n = posted.length;
    await inventory(PRIMARY,"vm-5");
    const membership = id => evaluate(`document.querySelector('[data-iv="membership"]').click(); $("jb-membership-job").value=${JSON.stringify(id)}; $("jb-membership-job").dispatchEvent(new Event("change")); $("ir-ok").click()`);
    await membership("nightly");
    await submit();
    await confirm();
    const added = await checkAction(n++,{op:"save",id:"nightly",revision:"job-nightly-r1"});
    expect(added.task.members.length === 3 && added.task.members.some(member => member.selection === "select-vm-5"),JSON.stringify(added));
    await inventory(PRIMARY,"vm-2");
    await membership("nightly");
    const note = await js(() => $("ir-fields").innerText);
    await submit();
    await confirm();
    const removed = await checkAction(n,{op:"save",id:"nightly",revision:"job-nightly-r1"});
    expect(note.includes("keeps its existing backups") && removed.task.members.length === 1 &&
      removed.task.members[0].selection === "select-vm-1",JSON.stringify([note,removed]));
  });

  await check("Jobs refuses one-member removal, shows unavailable members, and limits image candidates",async () => {
    const n = posted.length;
    await inventory(PRIMARY,"vm-5");
    const guidance = await js(() => {
      document.querySelector('[data-iv="membership"]').click();
      $("jb-membership-job").value = "lone";
      $("jb-membership-job").dispatchEvent(new Event("change"));
      const message = $("jb-membership-note").innerText;
      $("ir-ok").click();
      $("ir-ok").click();
      return [message,$("ir-error").innerText];
    });
    await cancel();
    await evaluate('go("jobs")');
    await selectJob("stale");
    await useAction("edit");
    const stale = await js(() => $("jb-selected").innerText);
    await submit();
    const staleError = await js(() => $("ir-error").innerText);
    await cancel();
    await selectJob("image");
    await useAction("edit");
    const image = await js(() => $("jb-systems").innerText);
    await cancel();
    expect(guidance.every(text => text.includes("replacement") || text.includes("Replace the last")) &&
      stale.includes("Missing VM") && stale.includes("Unavailable") && staleError.includes("Remove unavailable") &&
      image.includes("CertManager") && !image.includes("Storage media") && !image.includes("Edge server") &&
      posted.length === n,JSON.stringify({guidance,stale,staleError,image,action:posted[n]}));
  });

  await check("a service job can edit its schedule without changing membership or engine options",async () => {
    const n = posted.length;
    await selectJob("local");
    const service = await js(() => ({
      clone:!!document.querySelector('#jb-detail [data-jb-action="clone"]'),
      remove:!!document.querySelector('#jb-detail [data-jb-action="remove"]')
    }));
    await useAction("edit");
    const edit = await js(() => ({
      name:$("jb-name").readOnly, members:!!$("jb-systems"), engine:!!$("jb-transport")
    }));
    await submit();
    await confirm();
    await checkAction(n,{op:"save",id:"local",revision:"job-local-r1",name:"Repository scrub",members:[],options:{}});
    expect(!service.clone && !service.remove && edit.name && !edit.members && !edit.engine,JSON.stringify([service,edit]));
  });

  await check("scheduled Engine and managed workstation jobs describe full recovery maps and block reuse",async()=>{
    const before=posted.length;
    const result=await js(()=>{
      const original=D;
      try {
        D=structuredClone(D);
        go("jobs");
        const note=()=>$("jb-scheduled-maps");
        const close=()=>$("ir-dialog").close();
        jobEdit(D.protection.jobs.find(job=>job.kind==="engine"));
        const engine=!note().hidden && note().textContent.includes("automatically create full recovery maps") &&
          note().textContent.includes("reuse stored blocks");
        close();
        jobEdit(D.protection.jobs.find(job=>job.id==="nightly"));
        const managedEngine=!note().hidden;
        $("jb-scheduled").click();
        const manual=note().hidden;
        close();
        jobEdit(D.protection.jobs.find(job=>job.kind==="service"));
        const service=note().hidden;
        close();
        jobEdit(D.protection.jobs.find(job=>job.kind==="image"));
        const image=note().hidden;
        close();
        const workstation=D.infrastructure.sources.find(s=>s.report==="Design workstation");
        Object.assign(workstation.objects[0],{selection:"workstation-fixture",job_type:"workstation"});
        jobEdit();
        const empty=note().hidden;
        const pick=$("jb-systems").querySelector('input[data-jb-pick*="'+workstation.id+'"]');
        pick.click();
        const managedWorkstation=!note().hidden;
        $("jb-selected").querySelector("[data-jb-unpick]").click();
        const removed=note().hidden;
        return {engine,managedEngine,manual,service,image,empty,managedWorkstation,removed};
      } finally {
        if ($("ir-dialog").open) $("ir-dialog").close();
        D=original;
        renderJobs(D);
      }
    });
    expect(Object.values(result).every(Boolean) && posted.length===before,JSON.stringify(result));
  });

  await check("Inventory Add storage describes native drivers and posts the registered dataset only",async () => {
    const n = posted.length;
    await evaluate('go("inventory")');
    const dom = await js(() => {
      $("iv-storage").click();
      const options = [...$("iv-driver").options].map(option => option.value);
      $("iv-driver").value = "zfs";
      $("iv-driver").dispatchEvent(new Event("change"));
      const hint = $("iv-storage-hint").innerText;
      $("iv-volume-name").value = "Docs";
      $("iv-target").value = "tank/docs";
      $("ir-ok").click();
      return {options,hint};
    });
    const action = await settle(n);
    expect(JSON.stringify(dom.options) === '["rbd","cephfs","lvm","zfs"]' &&
      dom.hint.includes("Mounted filesystem dataset") && action?.kind === "storage-add" &&
      action.target.name === "Docs" && action.target.driver === "zfs" &&
      action.target.target === "tank/docs" && Object.keys(action.target).length === 3,JSON.stringify([dom,action]));
    await sleep(1050);
  });

  await check("the Jobs list and editor fit phone widths and keep search and selection across refresh",async () => {
    await evaluate('go("jobs")');
    await selectJob("nightly");
    const refresh = await js(async () => {
      const search = $("jb-search");
      search.value = "Nightly";
      search.dispatchEvent(new Event("input"));
      search.focus();
      await load();
      return [search.value,document.activeElement.id,$("jb-list").querySelector(".current")?.dataset.jbJob];
    });
    expect(JSON.stringify(refresh) === '["Nightly","jb-search","nightly"]',JSON.stringify(refresh));
    try {
      for (const width of [1280,900,390,320]) {
        await s("Emulation.setDeviceMetricsOverride",{width,height:900,deviceScaleFactor:1,mobile:width<600});
        const size = await js(() => {
          const root = $("v-jobs");
          const region = root.getBoundingClientRect();
          const outside = [...root.querySelectorAll("button")].filter(button => {
            const box = button.getBoundingClientRect();
            return box.width && (box.left < region.left - 1 || box.right > region.right + 1);
          }).map(button => button.innerText);
          $("jb-new").click();
          const dialog = $("ir-dialog");
          const overflow = dialog.scrollWidth - dialog.clientWidth;
          $("ir-cancel").click();
          return {outside,overflow,page:document.documentElement.scrollWidth-document.documentElement.clientWidth};
        });
        expect(!size.outside.length && size.overflow <= 1 && size.page <= 0,width+" "+JSON.stringify(size));
      }
    } finally {
      await s("Emulation.clearDeviceMetricsOverride");
      await evaluate('$("jb-search").value=""; renderJobs(D)');
    }
    expect(pageErrors().length === errors,JSON.stringify(pageErrors().slice(errors)));
  });

  await check("Jobs retries reviewed unsuccessful members and links the exact outcome",async()=>{
    // Serve the scenario to every overview request, including the post-action
    // refresh. Mutating only D let a real refresh erase the retry button.
    const snapshot=await js(()=>pointsOf(D,"engine")[0].key);
    let restore=()=>{};
    const stage = async run => {
      restore();
      restore=serve(d=>{
        const job = d.protection.jobs.find(row=>row.id==="nightly");
        const [first,second] = job.members;
        const finished = {...first,name:"Finished guest",object:"finished"};
        const waiting = {...first,name:"In-flight guest",object:"queued"};
        const point = snapshot;
        job.members = [first,second,finished,waiting];
        job.last = {started:d.now-60,time:d.now,partial:true,message:"One system completed.",results:[
          {member:first,state:"failed",message:"Fixture failure",retry_action:"20261117T020000-aaaaaa"},
          {member:second,state:"missing",message:"Fixture unavailable"},
          {member:finished,state:"done",message:"Fixture finished",point:{kind:"engine",id:point}},
          {member:waiting,state:"queued",message:"Awaiting confirmation"}
        ]};
        job.retry = {run,members:[0,1]};
      });
      await evaluate('load().then(()=>go("jobs"))');
      await selectJob("nightly");
    };
    try {
      const press = async (key, code, text) => {
        await s("Input.dispatchKeyEvent",{type:"keyDown",key,code:key,windowsVirtualKeyCode:code,text});
        await s("Input.dispatchKeyEvent",{type:"keyUp",key,code:key,windowsVirtualKeyCode:code});
      };
      const n = posted.length;
      for (const width of [1400,390]) {
        try {
          await s("Emulation.setDeviceMetricsOverride",{width,height:844,deviceScaleFactor:1,mobile:width===390});
          await stage("fixture-run");
          await js(() => document.querySelector('[data-jb-action="retry"]').focus());
          await press("Enter",13,"\r");
          const form = await js(()=>({
            focus:document.activeElement.value,count:$("ir-fields").querySelectorAll("input").length,
            disabled:$("ir-ok").disabled,content:$("ir-fields").innerText
          }));
          expect(form.focus==="0" && form.count===2 && form.disabled && !/Finished guest|In-flight guest/.test(form.content),JSON.stringify(form));
          await js(()=>{ D=structuredClone(D); D.now+=1; renderJobs(D); });
          await press("Escape",27);
          await sleep(100);
          expect(await js(()=>document.activeElement.dataset.jbAction==="retry" && !$("ir-dialog").open),
            "Escape lost retry focus at "+width+"px");
          expect(posted.length===n,"Closing retry submitted an action");
        } finally { await s("Emulation.clearDeviceMetricsOverride"); }
      }

      await stage("fixture-run");
      await evaluate("load()");
      await useAction("retry");
      await js(() => $("ir-fields").querySelector('input[value="1"]').click());
      await submit();
      const review = await js(()=>$("dlg").open && $("dlg-b").textContent);
      expect(review.includes("Netbox") && !review.includes("CertManager"),JSON.stringify(review));
      await confirm();
      await checkAction(n,{op:"retry",id:"nightly",revision:"job-nightly-r1",run:"fixture-run",members:[1]});

      await stage("another-run");
      await useAction("retry");
      await js(()=>$("ir-fields").querySelector("input").click());
      const changed=serve(d=>{ d.protection.jobs.find(row=>row.id==="nightly").retry.run="new-run"; });
      try { await evaluate("load()"); } finally { changed(); }
      await submit();
      expect(await js(()=>$("ir-dialog").open && !$("dlg").open && $("ir-error").textContent.includes("backup run changed")) &&
        posted.length===n+1,"A stale run reached review or submission");
      await cancel();

      await stage("evidence");
      await js(()=>document.querySelector("[data-jb-receipt]").click());
      for (let i=0;i<30 && !await js(()=>$("jb-receipt-log").textContent.includes("line two"));i++) await sleep(25);
      expect(await js(()=>$("jb-receipt-log").textContent.includes("line two")),"Retry receipt log failed");
      await cancel();
      const exact = await js(()=>{
        const button = document.querySelector("[data-jb-point]");
        const [,id] = JSON.parse(button.dataset.jbPoint);
        button.click();
        return {view:W.view,kind:W.kind,selected:W.sel.engine,focus:document.activeElement.dataset.rp,id};
      });
      expect(exact.view==="restore" && exact.kind==="engine" && exact.selected===exact.id && exact.focus===exact.id,JSON.stringify(exact));
      expect(pageErrors().length===errors,JSON.stringify(pageErrors().slice(errors)));
    } finally { restore(); await evaluate("load()"); }
  });
  await check("Jobs distinguishes a confirmed workstation receipt from an observed point",async()=>{
    for (const correlated of [false,true]) {
      const row = await evaluate(`(() => {
        D = structuredClone(D);
        const source = D.infrastructure.sources.find(row=>row.report);
        const job = D.protection.jobs.find(row=>row.id==="nightly");
        const name = source.label;
        const member = {source:source.id,object:"server",selection:"fixture",name};
        const point = source.status.points[0].run;
        const ok = ${correlated};
        job.members = [member];
        job.last = {started:D.now-70,time:D.now,ok,unconfirmed:ok ? 0 : 1,message:"Workstation fixture",results:[
          {member,state:ok ? "done" : "unconfirmed",point:{kind:ok ? "workstation" : "tree",id:point}}
        ]};
        go("jobs");
        document.querySelector('[data-jb-job="nightly"]').click();
        const visible = $("jb-detail").innerText;
        const button = document.querySelector('[data-jb-point]');
        const label = button.innerText;
        button.click();
        return {visible,label,view:W.view,selected:W.sel.tree,point:source.id+"|"+point};
      })()`);
      expect(row.visible.includes(correlated ? "Backed up" : "Outcome unknown") &&
        row.label.includes("Observed recovery point") !== correlated &&
        row.view==="restore" && row.selected===row.point,JSON.stringify(row));
    }
  });
  await cancel();
  await evaluate("load()");
  await evaluate('go("home")');
}
