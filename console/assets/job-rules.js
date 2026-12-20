const JOB_RULE_KINDS = {cluster:"Cluster",folder:"Folder",tag:"Tag",vm:"Virtual machine"};
const jobEffective = job => job.effective_members ?? job.members ?? [];
// Match the server's effective assignment, including the current selection after a rescan.
function jobAssignments(jobs) {
  const byMember = new Map();
  const key = (source,object,selection,name) => JSON.stringify([source,object,selection,name]);
  for (const job of jobs) {
    if (!["engine","image","managed"].includes(job.kind) || job.membership_error != null) continue;
    const members = job.effective_members ?? (job.rules?.length ? [] : job.members);
    if (!Array.isArray(members)) continue;
    for (const m of members) {
      if (!m.selection) continue;
      const id = key(m.source,m.object,m.selection,m.name);
      if (!byMember.has(id)) byMember.set(id,new Set());
      byMember.get(id).add(job);
    }
  }
  return (source,object) => [...(byMember.get(key(source.id,object.id,object.selection,object.name)) || [])];
}
const jobRuleSources = () => ((D || JOBS_UI.data)?.infrastructure?.sources || []).filter(s => s.platform === "vcenter");
const jobRuleKey = rule => JSON.stringify([rule.source,rule.kind,rule.id,rule.exclude]);

function jobRuleLabel(rule) {
  const source = jobRuleSources().find(s => s.id === rule.source);
  const target = source?.rule_targets?.find(t => t.kind === rule.kind && t.id === rule.id);
  return `${rule.exclude ? "Exclude" : "Include"} ${JOB_RULE_KINDS[rule.kind].toLowerCase()} ${target?.label || rule.label}`;
}

function jobRulesDetail(job) {
  if (!job.rules?.length) return "";
  return `<section class="jb-section"><h3>Automatic membership</h3>
    <p>Membership refreshes before each run. Edits and removals keep existing recovery points.</p>
    <ul class="jb-members">${job.rules.map(r => `<li><div>${esc(jobRuleLabel(r))}<small>${esc(jobRuleSources().find(s => s.id === r.source)?.label || r.source)}</small></div></li>`).join("")}</ul>
    ${job.membership_error ? `<p class="jb-warning">${esc(job.membership_error)}</p>` : ""}</section>`;
}

function jobRulesFields() {
  return `<fieldset id="jb-rules" class="jb-field"><legend>Automatic membership</legend>
    <p class="jb-help">Include VMs by vCenter cluster, folder or tag. Exclusions override both inclusion rules and selected systems.</p>
    <ul id="jb-rule-list" class="jb-members"></ul>
    <div class="jb-form-grid jb-rule-fields">
      <label>Effect<select id="jb-rule-effect">${irOptions([["include","Include"],["exclude","Exclude"]])}</select></label>
      <label>vCenter source<select id="jb-rule-source"></select></label>
      <label>Match by<select id="jb-rule-kind"></select></label>
      <label>Filter targets<input id="jb-rule-search" type="search" placeholder="Find by name"></label>
      <label>Rule target<select id="jb-rule-target" aria-describedby="jb-rule-count"></select></label>
    </div>
    <p id="jb-rule-count" class="jb-help" role="status"></p>
    <div class="infra-tools jb-rule-actions"><button id="jb-add-rule" type="button" class="g">Add rule</button>
    <button id="jb-preview-rules" type="button" class="g">Preview membership</button></div>
    <p id="jb-rule-status" class="jb-help" role="status"></p>
    <div id="jb-rule-preview" class="jb-rule-preview"></div></fieldset>`;
}

function jobRuleReview(plan) {
  const systems = jobSystems();
  const section = (label, rows, open = false) => rows.length ? `<details${open ? " open" : ""}>
    <summary>${label} (${rows.length})</summary><ul>${rows.map(row => {
      const system = row.system || row;
      const match = systems.get(jobKey(system.source,system.object));
      const alias = match?.source.platform === "vcenter" && match.object.name === system.name && ivPlaceholderName(match.object);
      const label = alias ? `${alias} (${system.object})` : system.name;
      return `<li>${esc(label)} <small>${esc(system.label)}${row.reason ? " · " + esc(row.reason) : ""}</small></li>`;
    }).join("")}</ul></details>` : "";
  return `<p>Compared with ${esc(plan.baseline.toLowerCase())}. Existing recovery points stay available.</p>
    ${plan.members.length ? "" : '<p class="jb-warning">No systems currently match. An empty run starts no backups.</p>'}
    ${section("Additions",plan.added,true)}${section("Removals",plan.removed,true)}
    ${section("Excluded",plan.excluded,true)}${section("Unavailable",plan.unavailable,true)}${section("Matched systems",plan.members)}`;
}

function jobRuleEditor(job, clone, rules, getMembers, changed) {
  const dlg = $("ir-dialog"), list = $("jb-rule-list"), effect = $("jb-rule-effect"), source = $("jb-rule-source");
  const kind = $("jb-rule-kind"), search = $("jb-rule-search"), target = $("jb-rule-target");
  const add = $("jb-add-rule"), preview = $("jb-preview-rules"), status = $("jb-rule-status"), panel = $("jb-rule-preview");
  let reviewed = null, loading = null;
  const invalidate = () => {
    loading?.abort();
    loading = reviewed = null;
    panel.replaceChildren();
    status.classList.remove("jb-warning");
    status.textContent = rules.length || (!clone && job?.rules?.length) ? "Preview membership before reviewing changes." : "";
    preview.disabled = !status.textContent;
    changed();
  };
  const drawTargets = () => {
    const from = jobRuleSources().find(s => s.id === source.value);
    const query = search.value.trim().toLowerCase();
    const candidates = (from?.rule_targets || []).filter(t => t.kind === kind.value && t.label.toLowerCase().includes(query));
    const keep = target.value;
    target.innerHTML = irOptions([["","Choose a target"],...candidates.slice(0,100).map(t => [t.id,t.label])]);
    if ([...target.options].some(o => o.value === keep)) target.value = keep;
    target.disabled = !from?.current || candidates.length === 0;
    add.disabled = target.disabled || !target.value || rules.length >= 32;
    $("jb-rule-count").textContent = !from ? "Add a vCenter source in Inventory to choose rule targets."
      : !from.current ? "Refresh this source in Inventory to choose rule targets."
      : !candidates.length ? "No targets match. Try another rule type or search."
      : candidates.length > 100 ? `Showing 100 of ${candidates.length} targets. Refine the filter.` : "";
  };
  const drawKinds = () => {
    const keep = kind.value || "folder";
    kind.innerHTML = irOptions(Object.entries(JOB_RULE_KINDS).filter(([id]) => id !== "vm" || effect.value === "exclude"));
    kind.value = [...kind.options].some(o => o.value === keep) ? keep : "folder";
    drawTargets();
  };
  const drawRules = () => {
    list.innerHTML = rules.map((r,i) => `<li><div>${esc(jobRuleLabel(r))}<small>${esc(jobRuleSources().find(s => s.id === r.source)?.label || r.source)}</small></div>
      <button class="g" type="button" data-jb-drop-rule="${i}" aria-label="Remove rule: ${esc(jobRuleLabel(r))}">Remove</button></li>`).join("");
    drawTargets();
    invalidate();
  };
  const request = members => ({id:clone ? "" : job?.id || "",revision:clone ? "" : job?.revision || "",members,rules});
  source.innerHTML = irOptions(jobRuleSources().map(s => [s.id,`${s.label} (${s.address})`]));
  effect.onchange = drawKinds;
  source.onchange = kind.onchange = search.oninput = target.onchange = drawTargets;
  drawKinds();
  drawRules();
  add.onclick = () => {
    const from = jobRuleSources().find(s => s.id === source.value);
    const match = from?.rule_targets?.find(t => t.kind === kind.value && t.id === target.value);
    if (!match || !from.current) return;
    const rule = {source:from.id,kind:match.kind,id:match.id,label:match.label,exclude:effect.value === "exclude"};
    if (rules.some(r => jobRuleKey(r) === jobRuleKey(rule))) {
      status.textContent = "That rule is already in the job.";
      return;
    }
    rules.push(rule);
    drawRules();
    effect.focus();
  };
  list.onclick = event => {
    const index = event.target.closest("button")?.dataset.jbDropRule;
    if (index == null) return;
    rules.splice(Number(index),1);
    drawRules();
    (list.querySelectorAll("button")[index] || list.lastElementChild?.querySelector("button") || effect).focus();
  };
  dlg.addEventListener("close", () => loading?.abort(), {once:true});
  preview.onclick = async () => {
    invalidate();
    const controller = new AbortController();
    loading = controller;
    status.textContent = "Checking membership against the latest inventory…";
    try {
      const signature = JSON.stringify(request(getMembers()));
      const plan = await api("/api/jobs/membership-preview", {method:"POST",headers:{"Content-Type":"application/json","X-Airgap-Request":"1"},body:signature,signal:controller.signal});
      if (loading !== controller || !dlg.open || $("jb-rule-preview") !== panel) return;
      reviewed = {signature,plan};
      status.textContent = `${plan.members.length} matched, ${plan.added.length} added, ${plan.removed.length} removed, ${plan.excluded.length} excluded, ${plan.unavailable.length} unavailable.`;
      panel.innerHTML = jobRuleReview(plan);
    } catch (error) {
      if (loading !== controller || !dlg.open || $("jb-rule-preview") !== panel) return;
      status.classList.add("jb-warning");
      status.textContent = error.message;
    } finally {
      if (loading === controller) loading = null;
    }
  };
  return { invalidate, review(members) {
    if (!rules.length && (clone || !job?.rules?.length)) return null;
    if (reviewed?.signature !== JSON.stringify(request(members))) {
      preview.focus();
      throw new Error("Preview the current membership before reviewing changes.");
    }
    return reviewed.plan;
  } };
}
