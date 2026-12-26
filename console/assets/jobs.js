const JOBS_UI = { data:null, selected:null, refreshPicker:null, unused:false };
const JOB_KINDS = { managed:"Managed backup", engine:"VM backup", image:"VM image export", service:"Service job" };
const JOB_DAYS = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
const JOB_TRANSPORTS = [["auto","Automatic"],["vadp","VMware snapshot (VADP)"],["clone","Clone"]];
const JOB_READERS = [["auto","Automatic"],["hotadd","HotAdd proxy"],["nbdssl","NBDSSL"],["http","HTTP reader"]];
const JOB_ACCESS_STATES = { untested:"Not tested", ready:"Ready", limited:"Limited", failed:"Failed", blocked:"Blocked" };
const jobKey = (source, object) => JSON.stringify([source, object]);
const jobTeam = () => (D || JOBS_UI.data)?.protection;
const jobAdmin = () => jobTeam()?.admin === true;
const jobDate = value => storageDate(value) || "—";
const jobScheduleLabel = schedule => {
  const zone = schedule.zone === "local" ? "server time" : schedule.zone;
  return schedule.every_hours
    ? `Every ${schedule.every_hours} ${schedule.every_hours === 1 ? "hour" : "hours"} from ${schedule.time} (${zone})`
    : `At ${schedule.time} (${zone})`;
};

function jobSystems() {
  const systems = new Map();
  for (const source of (D || JOBS_UI.data)?.infrastructure?.sources || []) {
    for (const object of source.objects || []) systems.set(jobKey(source.id, object.id), { source, object });
  }
  return systems;
}

function jobAllows(kind, row, retained = false) {
  return !!row?.object.selection && (retained || row.object.job_available !== false) &&
    (kind === "image" ? row.object.job_type === "engine" : ["engine","job","workstation","storage","native"].includes(row.object.job_type));
}

function jobSystemType(object) {
  return object.job_type === "storage" ? "Storage media" : OBJECTS[object.kind] || object.kind;
}

function jobMember(row) {
  const {source, object} = row;
  return {source:source.id, object:object.id, selection:object.selection, name:object.name};
}

const JOB_RUNNING = ["Running","jb-running"];

function jobState(job) {
  if (job.running) return JOB_RUNNING;
  if (job.timer?.error) return ["Schedule error","bad"];
  if (!job.timer?.installed) return ["Manual",""];
  if (!job.timer.enabled) return ["Paused","warn"];
  return job.timer.active ? ["Scheduled","good"] : ["Timer inactive","warn"];
}

// A new server has the timers of features nobody set up there. They are not jobs to a person until
// one is switched on, given a system or run.
const jobUnused = job => job.kind !== "managed" && !job.running && !job.last && !job.membership_error &&
  !job.members?.length && !job.rules?.length && !job.timer?.error && !job.timer?.enabled && !timerSeconds(job.timer?.last);

function jobStatus(label, color) {
  return `<span class="jb-status ${color}">${esc(label)}</span>`;
}

function jobDays(days) {
  return `<div class="jb-week" role="group" aria-label="Scheduled days">${JOB_DAYS.map((day,index) =>
    `<span class="${days.includes(index + 1) ? "on" : ""}"><span aria-hidden="true">${day.slice(0,3)}</span><span class="jb-sr">${day}, ${days.includes(index + 1) ? "scheduled" : "off"}</span></span>`
  ).join("")}</div>`;
}

function jobAction(action, text, options = {}) {
  return `<button type="button" data-jb-action="${action}" class="${options.className || "g"}"${options.disabled ? " disabled" : ""}>${esc(text)}</button>`;
}

// A deleted job no longer makes the copies that its finished backups still wait for.
const jobUncopied = job => (job?.last?.copies || []).filter(copy => copy.waiting > 0).map(copy => copy.waiting === 1
  ? ` 1 backup is not copied to ${copy.name} yet, and that copy will not be made.`
  : ` ${copy.waiting} backups are not copied to ${copy.name} yet, and those copies will not be made.`).join("");

function jobResultState(job) {
  const last = job.last;
  if (!last) return null;
  if (last.unconfirmed) return ["Outcome unknown","warn"];
  const missing = last.missing?.length || 0;
  if (missing) return [(last.partial ? "Partial · " : "") + missing + " missing","bad"];
  if (last.partial) return ["Partial","warn"];
  if (last.submitted) return ["Awaiting confirmation","warn"];
  if (last.ok === true && last.copies?.some(copy => copy.state === "failed")) return ["Backed up, copy failed","warn"];
  if (last.ok === true && last.copies?.some(copy => copy.state === "copying")) return ["Backed up, copying","good"];
  if (last.ok === true && last.copies?.some(copy => copy.state === "absent")) return ["Backed up, not copied","warn"];
  if (last.ok === true) return ["Succeeded","good"];
  if (last.results?.some(row => ["waiting","running"].includes(row.state))) {
    return job.running ? null : ["Incomplete","warn"];
  }
  return last.ok === false ? ["Failed","bad"] : ["Outcome unknown","warn"];
}

function jobLatest(job) {
  const last = job.last;
  if (!last) return job.running ? "<p>Run in progress.</p>" : "<p>No recorded run.</p>";
  const badge = jobResultState(job) || JOB_RUNNING;
  const time = D?.now ?? Math.floor(Date.now()/1000);
  const note = last.until && !last.coverage && last.results?.some(r=>r.state==="missing" && r.member?.selection)
    ? time >= last.until ? "The backup window has ended."
      : last.scheduled && (!job.timer?.enabled || job.timer?.active === false) ? "Automatic retry is paused."
      : "Automatic retry until " + jobDate(last.until) + "."
    : "";
  return `<p>${jobStatus(...badge)} <small>${esc(jobDate(last.time))}</small></p>
    <p>${esc(last.message)}</p>${note ? `<p class="jb-warning">${esc(note)}</p>` : ""}`;
}

function jobOutcome(entry) {
  if (!entry) return "";
  const marker = entry.point;
  const kind = marker?.kind === "workstation" ? "tree" : marker?.kind;
  const pointId = kind === "tree" ? entry.member.source + "|" + marker.id :
    kind === "vm" ? entry.member.name + "|" + marker.id : marker?.id;
  const d = D || JOBS_UI.data;
  const point = marker && (kind==="native" ? ivNativePoints(d) : pointsOf(d,kind)).find(p => p.key === pointId &&
    (kind !== "vm" || (entry.state === "done" && p.raw.complete === true && !p.raw.export_status)));
  const receipt = /^\d{8}T\d{6}-[a-f0-9]{6}$/.test(entry.retry_action || "") ? entry.retry_action : null;
  return `${point ? `<button type="button" class="g" data-jb-point="${esc(JSON.stringify([kind,point.key]))}">${marker.kind==="tree" ? "Observed recovery point" : "Recovery point"} <span class="jb-sr">${esc(entry.member.name)}</span></button>` : ""}
    ${receipt ? `<button type="button" class="g" data-jb-receipt="${esc(receipt)}" data-jb-member="${esc(entry.member.name)}">Retry receipt <span class="jb-sr">${esc(entry.member.name)}</span></button>` : ""}`;
}

function jbJobDetail(job, admin, systems) {
  if (!job) return '<div class="ir-empty"><h3>Select a job</h3><p>Its schedule, systems, and latest result appear here.</p></div>';
  const timer = job.timer || {};
  const outcomes = new Map((job.last?.results || []).map(r => [jobKey(r.member.source,r.member.object),r]));
  const current = jobEffective(job);
  const renderedMember = (member, entry) => {
    const row = systems.get(jobKey(member.source, member.object));
    const available = jobAllows(job.kind, row);
    const state = entry?.state === "unconfirmed" ? ["Outcome unknown","warn"] : entry?.missed ? ["Missing","bad"]
      : ({done:["Backed up","good"],running:JOB_RUNNING,queued:["Queued","warn"],
          waiting:["Waiting",""],failed:["Failed","bad"],missing:["Missing","bad"]})[entry?.state];
    return `<li><div><strong>${esc(row?.object.name || member.name || member.object)}</strong><small>${esc(row?.source.label || member.source)}${row?.object.job_type === "storage" ? " · Storage media" : ""}</small>
        ${entry?.message ? `<small>${esc(entry.message)}</small>` : ""}${jobOutcome(entry)}</div>
      ${state ? jobStatus(...state) : available ? "" : jobStatus("Unavailable","warn")}</li>`;
  };
  const members = current.map(member => {
    const result = outcomes.get(jobKey(member.source,member.object));
    return renderedMember(member,result?.member.selection === member.selection ? result : null);
  });
  const earlier = (job.last?.results || []).filter(row => !current.some(m =>
    jobKey(m.source,m.object) === jobKey(row.member.source,row.member.object) && m.selection === row.member.selection));
  const outstanding = job.last?.outstanding || [];
  const schedule = timer.schedule
    ? `<p>${esc(jobScheduleLabel(timer.schedule))}</p>${jobDays(timer.schedule.days || [])}`
    : `<p>${esc(timer.calendar || "No schedule")}</p>`;
  const actions = admin ? `<div class="infra-tools jb-actions">
      ${jobAction("run","Run now",{className:"ir-primary",disabled:job.running})}
      ${jobAction("edit","Edit")}
      ${timer.installed ? jobAction("toggle",timer.enabled ? "Pause" : "Resume") : ""}
      ${job.kind !== "service" ? jobAction("clone","Clone") : ""}
      ${job.kind === "managed" ? jobAction("remove","Remove",{className:"d",disabled:job.running}) : ""}
    </div>` : "";
  return `<div class="jb-detail-head"><div><small>${esc(JOB_KINDS[job.kind] || job.kind)}</small><h2>${esc(job.name)}</h2></div>${jobStatus(...jobState(job))}</div>
    ${job.description ? `<p class="jb-description">${esc(job.description)}</p>` : ""}
    ${actions}
    <section class="jb-section"><h3>Schedule</h3>${schedule}
      ${job.kind==="service" ? "" : `<p>Missing systems can retry for ${esc(job.window_minutes ?? 240)} minutes after the job starts.</p>`}
      <dl class="jb-facts"><dt>Next run</dt><dd>${esc(jobDate(timer.next))}</dd><dt>Last timer run</dt><dd>${esc(jobDate(timer.last))}</dd>
      ${timer.jitter ? `<dt>Start delay</dt><dd>${esc(timer.jitter)}</dd>` : ""}</dl>
      ${timer.error ? `<p class="jb-warning">${esc(timer.error)}</p>` : ""}
    </section>
    ${jobRulesDetail(job)}
    ${jobCoverageSection(job, admin)}
    ${job.kind === "service" ? "" : `<section class="jb-section"><h3>Systems <small>${job.membership_error ? "Unknown" : members.length}</small></h3>
      ${members.length ? `<ul class="jb-members">${members.join("")}</ul>` : `<p>${job.membership_error ? "Current membership is unavailable." : "No systems match this job."}</p>`}
    </section>`}
    <section class="jb-section"><h3>Latest result</h3>
      ${job.last?.coverage ? "<p>Automatic coverage run</p>" : ""}
      ${jobLatest(job)}
      ${outstanding.length ? `<details><summary>Earlier attempts awaiting confirmation (${outstanding.length})</summary><ul class="jb-members">${outstanding.map(r => renderedMember(r.member,r)).join("")}</ul></details>` : ""}
      ${earlier.length ? `<details><summary>Systems outside current membership (${earlier.length})</summary><ul class="jb-members">${earlier.map(r => renderedMember(r.member,r)).join("")}</ul></details>` : ""}
      ${admin && job.retry?.members?.length && !job.running ? jobAction("retry","Retry unsuccessful systems") : ""}
    </section>`;
}

function jobReplace(region, html) {
  if (region.jbHTML === html) return;
  const active = region.contains(document.activeElement) ? document.activeElement : null;
  const focusKeys = ["jbJob","jbAction","jbPick","jbUnpick","jbPage","jbPoint","jbReceipt"];
  const key = focusKeys.find(name => active?.dataset[name] != null);
  const scroll = region.scrollTop;
  region.innerHTML = html;
  region.jbHTML = html;
  region.scrollTop = scroll;
  if (key) {
    const controls = [...region.querySelectorAll("button:not(:disabled),input:not(:disabled)")];
    (controls.find(control => control.dataset[key] === active.dataset[key] &&
      control.dataset.jbMember === active.dataset.jbMember) || controls[0])?.focus({preventScroll:true});
  }
}

function renderJobs(d) {
  const refreshed = JOBS_UI.data !== d;
  JOBS_UI.data = d;
  if (refreshed) JOBS_UI.refreshPicker?.();
  const root = $("jobs-root");
  if (!root) return;
  if (!$("jb-list")) {
    root.classList.add("infra","jb-root");
    root.innerHTML = `<div class="infra-top"><div><h1>Jobs</h1><p id="jb-count"></p></div><button class="ir-primary" id="jb-new" data-jb-action="new">New backup job</button></div>
      <p class="ir-note ir-warn" id="jb-error" role="status" hidden></p>
      <div class="jb-layout"><section class="ir-panel jb-catalog" aria-label="Job list">
        <div class="jb-toolbar"><input type="search" id="jb-search" aria-label="Search jobs" placeholder="Search jobs" autocomplete="off">
        <select id="jb-filter" aria-label="Filter jobs"><option value="all">All jobs</option>${irOptions(Object.entries(JOB_KINDS))}</select></div>
        <div id="jb-list" class="jb-list" role="group" aria-label="Matching jobs"></div>
        <button type="button" class="g" id="jb-unused" hidden></button>
      </section><section class="ir-panel jb-detail" id="jb-detail" aria-label="Selected job" tabindex="-1"></section></div>`;
    $("jb-search").oninput = $("jb-filter").onchange = () => renderJobs(JOBS_UI.data);
    root.onclick = event => {
      const button = event.target.closest("button");
      if (!button || button.disabled) return;
      if (button.id === "jb-unused") {
        JOBS_UI.unused = !JOBS_UI.unused;
        return renderJobs(JOBS_UI.data);
      }
      if (button.dataset.jbJob != null) {
        JOBS_UI.selected = button.dataset.jbJob;
        return renderJobs(JOBS_UI.data);
      }
      if (button.dataset.jbPoint) {
        const [kind,key] = JSON.parse(button.dataset.jbPoint);
          if (kind==="native") {
            const point=ivNativePoints(D || JOBS_UI.data).find(p=>p.key===key);
            return point ? ivNativeRecovery([point],key) : toast("The recovery point is unavailable. Refresh the job result.",true);
          }
        const point = pointsOf(D || JOBS_UI.data,kind).find(p => p.key === key);
        if (!point) return toast("The recovery point is unavailable. Refresh the job result.",true);
        pick(kind,key,point.vm);
        go("restore");
        document.querySelector(`[data-rp="${CSS.escape(key)}"]`)?.focus();
        return;
      }
      if (button.dataset.jbReceipt) return jobReceipt(button.dataset.jbReceipt);
      if (button.dataset.jbAction && jobAdmin()) jobClick(button.dataset.jbAction);
    };
  }
  const protection = d?.protection;
  const all = protection?.jobs || [];
  // One that something on another page points at is shown.
  const unused = all.filter(job => jobUnused(job) && job.id !== JOBS_UI.selected).length;
  const jobs = all.filter(job => JOBS_UI.unused || !jobUnused(job) || job.id === JOBS_UI.selected);
  $("jb-unused").hidden = !unused;
  $("jb-unused").setAttribute("aria-expanded",String(JOBS_UI.unused));
  $("jb-unused").textContent = `${JOBS_UI.unused ? "Hide" : "Show"} unused jobs (${unused})`;
  const admin = protection?.admin === true;
  $("jb-new").hidden = !admin;
  $("jb-error").hidden = !protection?.error;
  $("jb-error").textContent = protection?.error || "";
  const query = $("jb-search").value.trim().toLowerCase();
  const filter = $("jb-filter").value;
  const rows = jobs.filter(job => (filter === "all" || job.kind === filter) &&
    [job.name,job.description,JOB_KINDS[job.kind],...jobEffective(job).map(m => m.name),...(job.rules || []).map(r => r.label)]
      .some(value => (value || "").toLowerCase().includes(query)));
  const selected = rows.find(job => job.id === JOBS_UI.selected) || rows[0];
  if (selected && !jobs.some(job => job.id === JOBS_UI.selected)) JOBS_UI.selected = selected.id;
  $("jb-count").textContent = `${rows.length} ${rows.length === 1 ? "job" : "jobs"}${rows.length !== jobs.length ? " of " + jobs.length : ""}${jobs.some(job => job.running) ? " · " + jobs.filter(job => job.running).length + " running" : ""}`;
  jobReplace($("jb-list"), rows.length ? rows.map(job => {
    const result = !job.running && jobResultState(job);
    const size = jobEffective(job).length;
    return `<button type="button" class="jb-job${job.id === selected?.id ? " current" : ""}" aria-pressed="${job.id === selected?.id}" data-jb-job="${esc(job.id)}">
      <span><strong>${esc(job.name)}</strong><small>${esc(JOB_KINDS[job.kind] || job.kind)}${job.kind === "service" ? "" : ` · ${job.membership_error ? "Membership unavailable" : `${size} ${size === 1 ? "system" : "systems"}`}`}</small></span>
      <span class="jb-badges">${result ? jobStatus("Latest: " + result[0],result[1]) : ""}${jobStatus(...jobState(job))}</span><span class="jb-next"><small>Next run</small>${esc(jobDate(job.timer?.next))}</span></button>`;
  }).join("") : `<div class="ir-empty"><h3>${jobs.length ? "No matching jobs" : "No backup jobs available"}</h3>
    <p>${jobs.length ? "Change the search or job type." : admin ? "Create a job to schedule backups for inventory systems." : "Backup job administration is limited to site admins."}</p></div>`);
  const detail = $("jb-detail");
  irRefreshView(detail,() => null,detail,() =>
    jobReplace(detail,jbJobDetail(selected,admin,selected ? jobSystems() : new Map())));
}

function jobCurrent(job) {
  if (!jobAdmin()) throw new Error("Only site admins can administer jobs.");
  const current = jobTeam().jobs.find(row => row.id === job.id);
  if (!current || current.revision !== job.revision) throw new Error("This job changed. Reopen it to review the current settings.");
  return current;
}

function jobConfirmCurrent(task) {
  if (!jobAdmin()) throw new Error("Backup administration is unavailable. Refresh the page.");
  if (task.op === "service-recovery") return ivConfirmServiceLink(task);
  if (task.source) {
    const obj = jobSystems().get(jobKey(task.source,task.object))?.object;
    if (task.selection !== obj?.selection || task.revision !== obj?.access?.revision) {
      throw new Error("Backup access changed. Select the system again.");
    }
  } else if (task.id && jobTeam()?.jobs.find(row => row.id === task.id)?.revision !== task.revision) {
    throw new Error("The job changed. Refresh before editing it.");
  }
  if (task.op === "retry") {
    const current = jobTeam()?.jobs.find(row => row.id === task.id);
    if (current?.retry?.run !== task.run || !task.members.every(i => current.retry.members.includes(i))) {
      throw new Error("The backup run changed. Review the latest result before retrying.");
    }
  }
}

function jobSubmit(task, title, body, label, expected) {
  const action = {kind:"protection",task};
  return act(action,title,body,expected || null,{ok:label});
}

function jobClick(op) {
  if (op === "new") return jobEdit();
  const job = jobTeam()?.jobs.find(row => row.id === $("jb-list").querySelector(".current")?.dataset.jbJob);
  if (!job) return;
  if (op === "edit" || op === "clone") return jobEdit(job,{clone:op === "clone"});
  if (op === "retry") return jobRetry(job);
  if (op === "coverage") return jobCoverageEdit(job);
  const task = {op,id:job.id,revision:job.revision};
  if (op === "run") return jobSubmit(task,"Run backup job",`Start ${job.name} now.${job.rules?.length ? " Airgap will refresh inventory before applying the membership rules." : ""}`,"Run now");
  if (op === "toggle") {
    task.enabled = !job.timer?.enabled;
    return jobSubmit(task,task.enabled ? "Resume schedule" : "Pause schedule",task.enabled
      ? `Resume ${job.name}. If the timer is persistent, a missed run may start automatically.`
      : `Pause future scheduled runs of ${job.name}. An active run can finish.`,task.enabled ? "Resume" : "Pause");
  }
  if (op === "remove" && job.kind === "managed") {
    task.confirm = job.id;
    return jobSubmit(task,"Remove backup job",`Remove the schedule for ${job.name}? Existing backups are retained.${jobUncopied(job)}`,"Remove",job.name);
  }
}

function jobCoverageSection(job, admin) {
  if (!job.coverage || !["managed","engine"].includes(job.kind)) return "";
  const policy = job.coverage;
  const automation = policy.automatic ? job.timer?.active && job.timer.enabled ? "Automatic" : "Automatic paused" : "Audit";
  return `<section class="jb-section"><h3>Workload protection</h3>
    <dl class="jb-facts"><dt>Mode</dt><dd>${esc(automation)}</dd>
      <dt>Maximum point age</dt><dd>${esc(policy.max_age_hours)} hours</dd>
      <dt>Minimum history</dt><dd>${policy.retention_days ? esc(policy.retention_days) + " days" : "Off"}</dd></dl>
    ${admin && job.coverage_editable ? jobAction("coverage","Edit coverage policy") : ""}
  </section>`;
}

function jobCoverageEdit(job) {
  const policy = job.coverage;
  const permitted = job.timer?.active && job.timer.enabled;
  const fields = `<p>${esc(job.name)} uses its saved systems and membership rules.</p>
    ${irField("jb-coverage-mode","Mode", [["audit","Audit"],["automatic","Automatic"]])}
    <label>Maximum recovery point age in hours<input type="number" id="jb-coverage-age" min="1" max="8760" required value="${esc(policy.max_age_hours)}"></label>
    <label>Minimum history in days (0 to disable)<input type="number" id="jb-coverage-retention" min="0" max="3650" required value="${esc(policy.retention_days)}"></label>
    <p>${permitted ? "Automatic runs use this job to back up matching workloads with missing or overdue points." : "Enable the schedule to select Automatic."}</p>`;
  irDialog("Workload protection", fields, "Review policy", () => {
    const task = {op:"coverage", id:job.id, revision:job.revision, policy:{
      automatic:$("jb-coverage-mode").value === "automatic",
      max_age_hours:$("jb-coverage-age").valueAsNumber,
      retention_days:$("jb-coverage-retention").valueAsNumber,
    }};
    jobConfirmCurrent(task);
    const mode = task.policy.automatic ? "Automatic" : "Audit";
    return () => jobSubmit(task,"Save coverage policy",
      `Set ${job.name} to ${mode} with a maximum point age of ${task.policy.max_age_hours} hours and ${task.policy.retention_days} days of minimum history?`,
      "Save policy");
  });
  $("jb-coverage-mode").value = policy.automatic && permitted ? "automatic" : "audit";
  $("jb-coverage-mode").options[1].disabled = !permitted;
}

function jobRetry(job) {
  const members = job.retry?.members || [];
  if (!members.length) return;
  const rows = new Map(members.map(i => [i,job.last.results[i]]).filter(([,row]) => row));
  const fields = `<p>Choose systems to retry from the run started ${esc(jobDate(job.last.started))}. The job schedule stays in place.</p>
    <fieldset class="jb-field"><legend>Unsuccessful systems</legend>${[...rows].map(([i,row]) =>
      `<label class="jb-check"><input type="checkbox" value="${esc(i)}" data-jb-retry><span>${esc(row.member.name)} · ${esc(row.message)}</span></label>`).join("")}</fieldset>`;
  const selected = () => [...$("ir-fields").querySelectorAll("[data-jb-retry]:checked")].map(input => Number(input.value));
  irDialog("Retry unsuccessful systems",fields,"Review retry",() => {
    const task = {op:"retry",id:job.id,revision:job.revision,run:job.retry.run,members:selected()};
    jobConfirmCurrent(task);
    const names = task.members.map(i => rows.get(i).member.name);
    return () => jobSubmit(task,"Retry selected systems",`Retry ${names.join(", ")} in ${job.name}?`,"Retry now");
  });
  const inputs = [...$("ir-fields").querySelectorAll("[data-jb-retry]")];
  const ready = () => { $("ir-ok").disabled = selected().length === 0; };
  inputs.forEach(input => { input.onchange = ready; });
  ready();
  inputs[0]?.focus();
}

function jobReceipt(id) {
  irDialog("Retry receipt",'<pre id="jb-receipt-log" class="log" aria-live="polite">Loading receipt…</pre>',"Close");
  const output = $("jb-receipt-log");
  api(`/api/actions/${encodeURIComponent(id)}/log`).then(
    log => { output.textContent = log || "The receipt has no log output."; },
    error => { output.textContent = error.message; }
  );
}

function jobSetValue(id, value) {
  const element = $(id);
  if (![...element.options].some(option => option.value === value)) element.add(new Option(value,value));
  element.value = value;
}

function jobScheduleFields(job, clone) {
  const timer = job?.timer || {};
  const defaults = timer.schedule || {days:[1,2,3,4,5,6,7],time:"02:00",zone:"local",every_hours:0};
  const zones = Intl.supportedValuesOf ? Intl.supportedValuesOf("timeZone") : [TZ];
  const legacy = !timer.schedule && !!timer.calendar;
  const enabled = !clone && (job ? timer.enabled : true);
  return `<fieldset class="jb-field"><legend>Schedule</legend>
    ${legacy ? `<p class="jb-warning">Existing schedule: ${esc(timer.calendar)}. Choose whether to replace it.</p>
      <label class="jb-check"><input id="jb-replace" type="checkbox"> Replace the existing schedule</label>` : ""}
    <label class="jb-check"><input id="jb-scheduled" type="checkbox"${!job || timer.schedule || legacy ? " checked" : ""}> Run on a schedule</label>
    <p id="jb-scheduled-maps" class="jb-help" hidden>Scheduled VM and workstation backups automatically create full recovery maps and reuse stored blocks.</p>
    <div id="jb-schedule-fields" class="jb-schedule-fields">
      <div class="jb-day-picker" role="group" aria-label="Days of the week">${JOB_DAYS.map((day,index) =>
        `<label><input type="checkbox" value="${index + 1}" data-jb-day${defaults.days.includes(index + 1) ? " checked" : ""}><span aria-hidden="true">${day.slice(0,3)}</span><span class="jb-sr">${day}</span></label>`
      ).join("")}</div>
      <div class="jb-form-grid">
        <label>Start time<input id="jb-time" type="time" required value="${esc(defaults.time)}"></label>
        ${irField("jb-timezone","Time zone",[["local","Server time"],["UTC","UTC"],...zones.filter(zone => zone !== "UTC").map(zone => [zone,zone])])}
        ${irField("jb-repeat","Repeat",[[0,"Once on each selected day"],...[1,2,3,4,6,8,12].map(hours => [hours,`Every ${hours} ${hours === 1 ? "hour" : "hours"}`])])}
      </div>
      <label class="jb-check"><input id="jb-enabled" type="checkbox"${enabled ? " checked" : ""}> Enable schedule</label>
    </div></fieldset>`;
}

function jobReadSchedule() {
  if ($("jb-replace") && !$("jb-replace").checked) throw new Error("Confirm replacement of the existing schedule before saving.");
  if (!$("jb-scheduled").checked) return null;
  const days = [...$("jb-schedule-fields").querySelectorAll("[data-jb-day]:checked")].map(input => Number(input.value));
  if (!days.length) throw new Error("Choose at least one scheduled day.");
  return {days,time:$("jb-time").value,zone:$("jb-timezone").value,every_hours:Number($("jb-repeat").value)};
}

function jobEdit(job = null, {clone = false, member = null, include = true, rule = null} = {}) {
  if (!jobAdmin()) return;
  const kind = clone || !job ? "managed" : job.kind;
  const service = kind === "service";
  const showOptions = kind === "managed" || kind === "engine";
  const selected = new Map((job?.members || []).map(item => [jobKey(item.source,item.object),item]));
  if (member) {
    const key = jobKey(member.source,member.object);
    if (include) selected.set(key,member);
    else selected.delete(key);
  }
  const rules = (job?.rules || []).filter(r => !rule || jobRuleKey(r) !== jobRuleKey(rule));
  if (rule && !include) rules.push(rule);
  let ruleEditor;
  const readMembers = () => {
    const current = jobSystems();
    return service ? [] : [...selected].map(([key,item]) => {
      const row = current.get(key);
      const retained = !clone && job?.members.some(m => m.source === item.source &&
        m.object === item.object && m.selection === item.selection && m.name === item.name);
      if (!jobAllows(kind,row,retained)) throw new Error("Remove unavailable systems before saving.");
      if (item.selection !== row.object.selection || item.name !== row.object.name)
        throw new Error("Inventory identity changed. Remove and reselect the intended system.");
      return item;
    });
  };
  const name = clone ? `${job.name.slice(0,91)} copy` : job?.name || "";
  irDialog(clone ? "Clone backup job" : job ? "Edit backup job" : "New backup job",
    `<div class="jb-editor"><label>Job name<input id="jb-name" type="text" maxlength="96" value="${esc(name)}" required${service ? " readonly" : ""}></label>
      ${clone ? '<p class="jb-help">The copy is a managed backup job. Its schedule starts paused.</p>' : ""}
      ${service ? "" : `<label for="jb-window">Backup window in minutes</label>
      <input id="jb-window" type="number" inputmode="numeric" min="1" max="1440" step="1" required value="${esc(job?.window_minutes ?? 240)}" aria-describedby="jb-window-help">
      <p id="jb-window-help" class="jb-help">Airgap retries missing systems during this window, starting at the beginning of each run. Enter 1 to 1,440 minutes.</p>
      <fieldset class="jb-field"><legend>Systems</legend><div id="jb-selected"></div>
        <input id="jb-system-search" type="search" aria-label="Search inventory systems" placeholder="Find systems by name or source">
        <div class="jb-picker" id="jb-systems"></div>
        <div class="jb-picker-foot" id="jb-picker-foot"></div>
        <p class="jb-help">Removing a system from this job keeps its existing backups.</p></fieldset>`}
      ${!service && (rules.length || job?.rules?.length || jobRuleSources().length) ? jobRulesFields() : ""}
      ${jobScheduleFields(job,clone)}
      ${showOptions ? `<fieldset class="jb-field"><legend>Backup options</legend>
        <div class="jb-form-grid">${irField("jb-transport","Backup transport",JOB_TRANSPORTS)}${irField("jb-reader","Disk reader",JOB_READERS)}</div>
        <label class="jb-check"><input id="jb-verify" type="checkbox"${job?.options?.verify_full ? " checked" : ""}> Record whole-disk hashes</label></fieldset>` : ""}
    </div>`,
    "Review changes", () => {
      if (job && !clone) jobCurrent(job);
      const members = readMembers();
      const jobName = service ? job.name : $("jb-name").value.trim();
      if (!jobName) throw new Error("Enter a job name.");
      if (!service && !members.length && !rules.some(r => !r.exclude)) throw new Error(job && !clone && kind === "managed"
        ? "Choose a replacement system or remove this managed job." : "Choose at least one system.");
      const schedule = jobReadSchedule();
      const enabled = !!schedule && $("jb-enabled").checked;
      const options = service ? {} : {
        transport:showOptions ? $("jb-transport").value : job?.options?.transport || "auto",
        read:showOptions ? $("jb-reader").value : job?.options?.read || "auto",
        verify_full:showOptions ? $("jb-verify").checked : !!job?.options?.verify_full,
      };
      const task = {op:"save",id:job && !clone ? job.id : "",revision:job && !clone ? job.revision : "",name:jobName,members,schedule,enabled,options};
      const preview = ruleEditor?.review(members);
      if (preview) {
        task.rules = rules;
        task.membership_review = preview.token;
      }
      if (!service) task.window_minutes = $("jb-window").valueAsNumber;
      const timing = enabled ? `Schedule enabled. ${jobScheduleLabel(schedule)}.` : schedule ? "Schedule paused." : "Manual runs only.";
      const count = preview?.members.length ?? members.length;
      const systems = service ? "" : ` with ${count} ${count === 1 ? "system" : "systems"}`;
      const policy = rules.length ? " Membership refreshes before each run." : "";
      const resume = enabled && job && !clone && !job.timer?.enabled
        ? " If the timer is persistent, a missed run may start automatically." : "";
      return () => jobSubmit(task,"Save backup job",`Save ${jobName}${systems}. ${timing}${resume}${policy}`,"Save job");
    });
  const syncSchedule = () => {
    const active = $("jb-scheduled").checked;
    $("jb-schedule-fields").hidden = !active;
    $("jb-schedule-fields").querySelectorAll("input,select").forEach(input => input.disabled = !active);
    syncScheduledMaps();
  };
  const syncScheduledMaps = () => {
    const systems=jobSystems();
    const usesMaps=row=>["engine","workstation"].includes(row?.object.job_type);
    const included=new Set(rules.filter(rule=>!rule.exclude).map(rule=>rule.source));
    const managedMaps=kind==="managed" && (
      [...selected.keys()].some(key=>usesMaps(systems.get(key))) ||
      [...systems.values()].some(row=>included.has(row.source.id) && usesMaps(row))
    );
    $("jb-scheduled-maps").hidden=!$("jb-scheduled").checked || !(kind==="engine" || managedMaps);
  };
  jobSetValue("jb-timezone",job?.timer?.schedule?.zone || "local");
  $("jb-repeat").value = String(job?.timer?.schedule?.every_hours || 0);
  $("jb-scheduled").onchange = syncSchedule;
  syncSchedule();
  if (showOptions) {
    jobSetValue("jb-transport",job?.options?.transport || "auto");
    jobSetValue("jb-reader",job?.options?.read || "auto");
    $("jb-transport").onchange = () => {
      const cloneOnly = $("jb-transport").value === "clone";
      $("jb-reader").disabled = $("jb-verify").disabled = cloneOnly;
      if (cloneOnly) { $("jb-reader").value = "auto"; $("jb-verify").checked = false; }
    };
    $("jb-transport").onchange();
  }
  if ($("jb-rules")) ruleEditor = jobRuleEditor(job,clone,rules,readMembers,syncScheduledMaps);
  if (!service) jobPicker(kind,selected,() => {
    if (ruleEditor) ruleEditor.invalidate();
    else syncScheduledMaps();
  });
  $("jb-name").focus();
}

function jobPicker(kind, selected, changed) {
  let page = 0;
  const pageSize = 50;
  const search = $("jb-system-search");
  const systems = $("jb-systems");
  const selectedList = $("jb-selected");
  const footer = $("jb-picker-foot");
  const draw = () => {
    const live = jobSystems();
    const query = search.value.trim().toLowerCase();
    const entries = [...live].filter(([,row]) => jobAllows(kind,row) && [row.object.name,row.source.label,row.object.kind]
      .some(text => (text || "").toLowerCase().includes(query)))
      .sort(([,a],[,b]) => a.object.name.localeCompare(b.object.name) || a.source.label.localeCompare(b.source.label));
    page = Math.min(page,Math.max(0,Math.ceil(entries.length / pageSize) - 1));
    const first = page * pageSize;
    jobReplace(selectedList,`<p><strong>${selected.size} selected</strong></p>` + ([...selected].map(([key,item]) => {
      const row = live.get(key);
      return `<div class="jb-pick-current"><span>${esc(row?.object.name || item.name || item.object)} <small>${esc(row?.source.label || item.source)}</small>
        ${!jobAllows(kind,row,true) ? '<span class="jb-warning">Unavailable</span>' :
          row.object.selection !== item.selection || row.object.name !== item.name ? '<span class="jb-warning">Identity changed</span>' :
          row.object.job_available === false ? '<span class="jb-warning">Offline or awaiting refresh</span>' : ""}</span>
        <button type="button" class="g" data-jb-unpick="${esc(key)}" aria-label="Remove ${esc(row?.object.name || item.name || item.object)}">Remove</button></div>`;
    }).join("")));
    jobReplace(systems,entries.slice(first,first + pageSize).map(([key,row]) => `<label class="jb-pick-row">
      <input type="checkbox" data-jb-pick="${esc(key)}"${selected.has(key) ? " checked" : ""}>
      <span><strong>${esc(row.object.name)}</strong><small>${esc(row.source.label)} · ${esc(jobSystemType(row.object))}</small></span></label>`
    ).join("") || "<p>No eligible systems match.</p>");
    jobReplace(footer,`<small>${entries.length ? first + 1 : 0}–${Math.min(first + pageSize,entries.length)} of ${entries.length} ${entries.length === 1 ? "system" : "systems"}</small>` +
      (entries.length > pageSize ? `<span><button type="button" class="g" data-jb-page="-1"${page ? "" : " disabled"}>Previous</button>
      <button type="button" class="g" data-jb-page="1"${first + pageSize < entries.length ? "" : " disabled"}>Next</button></span>` : ""));
  };
  search.oninput = () => { page = 0; draw(); };
  systems.onchange = event => {
    const key = event.target.dataset.jbPick;
    if (!key) return;
    const row = jobSystems().get(key);
    if (event.target.checked && jobAllows(kind,row)) selected.set(key,jobMember(row));
    else selected.delete(key);
    changed();
    const scroll = systems.scrollTop;
    draw();
    systems.scrollTop = scroll;
    [...systems.querySelectorAll("input")].find(input => input.dataset.jbPick === key)?.focus({preventScroll:true});
  };
  selectedList.onclick = event => {
    const key = event.target.closest("button")?.dataset.jbUnpick;
    if (!key) return;
    selected.delete(key);
    changed();
    draw();
    search.focus({preventScroll:true});
  };
  footer.onclick = event => {
    const step = Number(event.target.closest("button")?.dataset.jbPage || 0);
    if (!step) return;
    page += step;
    draw();
    systems.scrollTop = 0;
    systems.querySelector("input")?.focus({preventScroll:true});
  };
  JOBS_UI.refreshPicker = () => {
    if ($("ir-dialog").open && $("jb-systems") === systems) draw();
    else JOBS_UI.refreshPicker = null;
  };
  draw();
}

function jobMembership(source, object) {
  if (!jobAdmin() || !object.selection) return;
  const key = jobKey(source.id,object.id);
  const live = jobSystems().get(key);
  const has = job => jobEffective(job).some(item => jobKey(item.source,item.object) === key);
  const canCreate = jobAllows("managed",live);
  const jobs = (jobTeam().jobs || []).filter(job => job.kind !== "service" && (has(job) || jobAllows(job.kind,live)));
  const label = job => `${job.name}${has(job) ? " (member)" : ""}`;
  irDialog(`Backup jobs for ${object.name}`,
    `<p>${esc(source.label)}. Removing this system from a job keeps its backups.</p>
      ${jobs.length ? irField("jb-membership-job","Backup job",jobs.map(job => [job.id,label(job)])) : "<p>No eligible jobs for this system.</p>"}
      <p id="jb-membership-note"></p>${canCreate ? '<button id="jb-membership-new" type="button" class="g">New backup job</button>' : ""}`,
    "Edit membership", jobs.length ? () => {
      const job = jobs.find(job => job.id === $("jb-membership-job").value);
      const row = jobSystems().get(key);
      if (!job || (!has(job) && !jobAllows(job.kind,row))) throw new Error("This inventory system is unavailable. Reopen membership after a refresh.");
      jobCurrent(job);
      const item = has(job) ? {source:source.id,object:object.id} : jobMember(row);
      const rule = job.rules?.length && row?.object.membership_exclusion
        ? {source:source.id,...row.object.membership_exclusion,exclude:true} : null;
      return () => jobEdit(job,{member:item,include:!has(job),rule});
    } : null);
  const update = () => {
    const job = jobs.find(job => job.id === $("jb-membership-job")?.value);
    $("jb-membership-note").textContent = !job ? "" : !has(job) ? "Continue to add this system to the job."
      : job.rules?.length && object.membership_exclusion ? "Continue to exclude this VM from the job."
      : job.members.length > 1 ? "Continue to remove this system from the job."
      : job.kind === "managed" ? "Replace the last system or remove the managed job."
      : "Choose a replacement before removing this job's last system.";
  };
  if (jobs.length) $("jb-membership-job").onchange = update;
  if (canCreate) $("jb-membership-new").onclick = () => {
    const row = jobSystems().get(key);
    if (!jobAllows("managed",row)) return;
    $("ir-dialog").close();
    jobEdit(null,{member:jobMember(row)});
  };
  update();
}

function jobPermissions(source, object) {
  if (!jobAdmin() || !object.selection) return;
  const key = jobKey(source.id,object.id);
  const row = jobSystems().get(key);
  if (!row?.object.selection) return;
  const access = row.object.access || {};
  const choices = access.choices || [];
  const active = choices.find(choice => choice.id === access.assigned);
  const checks = (access.checks || []).map(check => `<li>
    <span><strong>${esc(check.name)}</strong><small>${esc(check.message)}</small></span>
    ${jobStatus(check.ok == null ? "Not checked" : check.ok ? "Passed" : "Failed",check.ok == null ? "" : check.ok ? "good" : "bad")}</li>`).join("");
  const fresh = op => {
    const current = jobSystems().get(key);
    if (!jobAdmin() || current?.object.selection !== row.object.selection ||
      current.object.access?.revision !== access.revision || current.object.access?.assigned !== access.assigned) {
      throw new Error("Access settings changed. Reopen the dialog to review the current profile.");
    }
    return {op,source:current.source.id,object:current.object.id,selection:current.object.selection,revision:access.revision || ""};
  };
  irDialog(`Backup access for ${object.name}`,
    `<div class="jb-access"><p>${esc(source.label)}. Airgap uses the assigned site profile to connect to this system.</p>
      <div class="jb-access-result">
        <dl class="jb-facts"><dt>Service binding</dt><dd>${esc(active?.label || (access.assigned ? "Assigned profile unavailable" : "Default profile"))}</dd>
        <dt>Access test</dt><dd>${jobStatus(JOB_ACCESS_STATES[access.status] || "Not tested",access.status === "ready" ? "good" : ["failed","blocked"].includes(access.status) ? "bad" : access.status === "limited" ? "warn" : "")}</dd></dl>
        ${access.checked ? `<small>Last tested ${esc(jobDate(access.checked))}</small>` : ""}
        ${access.message ? `<p>${esc(access.message)}</p>` : ""}
        ${checks ? `<ul class="jb-members">${checks}</ul>` : ""}
      </div>
      ${choices.length ? `${irField("jb-access-profile","Connection profile",choices.map(choice => [choice.id,choice.label]))}
        <p id="jb-access-detail" class="jb-help"></p>
        <button id="jb-test-access" type="button" class="g">Test access</button><p class="jb-help">Test access checks the currently assigned profile.</p>`
      : "<p>No connection profiles are available for this system.</p>"}</div>`,
    "Save and test", choices.length ? () => {
      const task = fresh("access");
      const choice = choices.find(choice => choice.id === $("jb-access-profile").value);
      if (!choice) throw new Error("Choose a connection profile.");
      task.profile = choice.id;
      return () => jobSubmit(task,"Save and test backup access",`Assign ${choice.label} to ${object.name} and check the connection.`,"Save and test");
    } : null);
  if (!choices.length) return;
  const select = $("jb-access-profile");
  if (active) select.value = active.id;
  else {
    const placeholder = new Option("Choose a profile", "");
    placeholder.disabled = true;
    select.prepend(placeholder);
    placeholder.selected = true;
  }
  const update = () => {
    $("jb-access-detail").textContent = choices.find(choice => choice.id === select.value)?.detail || "";
  };
  select.onchange = update;
  update();
  $("jb-test-access").onclick = () => {
    try {
      const task = fresh("test-access");
      $("ir-dialog").close();
      jobSubmit(task,"Test backup access",`Check the profile assigned to ${object.name}.`,"Test access");
    } catch (error) {
      $("ir-error").textContent = error.message;
      $("ir-error").hidden = false;
    }
  };
}
