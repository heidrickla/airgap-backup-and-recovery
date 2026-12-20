function ivServiceEntry(service) {
  const links = D?.workload_protection?.service_recovery;
  if (!jobAdmin() || links?.admin !== true) return null;
  const matches = (links.entries || []).filter(entry => entry.service === service);
  return matches.length === 1 && matches[0].revision ? matches[0] : null;
}

function ivServiceTargets() {
  const sourceCount = new Map(), objectCount = new Map(), identityCount = new Map();
  const increment = (counts, key) => counts.set(key, (counts.get(key) || 0) + 1);
  const uuid = value => typeof value === "string" &&
    /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(value);
  const candidates = [];
  for (const source of D?.infrastructure?.sources || []) {
    increment(sourceCount, source.id);
    if (source.platform !== "vcenter" || source.current !== true || typeof source.id !== "string" ||
        !/^\d{8}T\d{6}-[0-9a-f]{6}$/.test(source.id) || !uuid(source.instance)) continue;
    for (const guest of source.objects || []) {
      if (guest.kind !== "vm" || typeof guest.id !== "string" || !/^vm-\d{1,20}$/.test(guest.id) ||
          !uuid(guest.identity) || typeof guest.selection !== "string" || !guest.selection) continue;
      const key = jobKey(source.id, guest.id);
      const identity = JSON.stringify([source.instance.toLowerCase(), guest.id, guest.identity.toLowerCase()]);
      increment(objectCount, key);
      increment(identityCount, identity);
      candidates.push({key, identity, selection:{source:source.id, object:guest.id, selection:guest.selection}});
    }
  }
  return new Map(candidates
    .filter(({key, identity, selection}) =>
      sourceCount.get(selection.source) === 1 && objectCount.get(key) === 1 && identityCount.get(identity) === 1)
    .map(({key, selection}) => [key, selection]));
}

function ivConfirmServiceLink(task) {
  const entry = ivServiceEntry(task.service);
  if (!entry || entry.revision !== task.revision) {
    throw new Error("The service recovery link changed. Reopen it to review the current link.");
  }
  if (task.target === null) {
    if (!entry.linked) throw new Error("There is no service recovery link to remove.");
    return;
  }
  if (!entry.can_link) {
    throw new Error("Service recovery evidence changed. Refresh it before linking a guest.");
  }
  const target = task.target && ivServiceTargets().get(jobKey(task.target.source, task.target.object));
  if (!target || target.selection !== task.target.selection) {
    throw new Error("The selected VMware guest changed. Reopen the link and choose the current guest.");
  }
}

function ivLinkService(service) {
  const entry = ivServiceEntry(service);
  if (!entry) return;
  const targets = ivServiceTargets();
  const label = row => `${row.displayName} · ${row.src.label} · ${row.obj.id}`;
  const current = IV.rows.find(row => row.src.id === entry.target?.source &&
    row.obj.id === entry.target.object && row.obj.selection === entry.target.selection);
  const choices = new Map();
  if (entry.can_link) {
    for (const row of IV.rows) {
      const key = jobKey(row.src.id, row.obj.id);
      const target = targets.get(key);
      if (target && target.selection === row.obj.selection && row !== current) {
        choices.set(key, {target, label:label(row)});
      }
    }
  }
  const currentLabel = !entry.linked ? "No guest linked." : current ? label(current) :
    entry.target ? `Linked VMware guest ${entry.target.object}. Refresh Inventory to view it.` :
      "The linked guest is unavailable. Relink to a current guest or remove this link.";
  const scope = service === "vcenter" ? "Shows VAMI recovery points for the vCenter appliance." :
    "Shows Home Assistant configuration versions and the last successful sync.";
  const point = entry.point ? jobDate(entry.point.time) : null;
  const pointLabel = entry.evidence_status === "current" ? "Latest recovery point" : "Last known recovery point";
  const review = (target, guest) => {
    const task = {op:"service-recovery", service, revision:entry.revision, target};
    ivConfirmServiceLink(task);
    return () => target
      ? jobSubmit(task,"Link service recovery",`Show ${entry.name} recovery evidence on ${guest}.`,"Link guest")
      : jobSubmit(task,"Remove service recovery link",`Remove the guest link for ${entry.name} recovery evidence.`,"Remove link");
  };
  irDialog(`Service recovery for ${entry.name}`,
    `<p>${esc(scope)} Link this evidence to the VMware guest that runs the service.</p>
      <dl class="jb-facts"><dt>Current link</dt><dd>${esc(currentLabel)}</dd>
      ${point ? `<dt>${esc(pointLabel)}</dt><dd>${esc(point)}</dd>` : ""}</dl>
      ${choices.size ? irField("iv-service-guest","VMware guest",
        [["","Choose a VMware guest"], ...Array.from(choices, ([key, guest]) => [key, guest.label])])
        : `<p>${entry.can_link ? "No eligible guests are available to link." : "Refresh service recovery evidence before linking a guest."}</p>`}
      ${entry.linked ? '<button type="button" class="g" id="iv-service-unlink">Remove link</button>' : ""}`,
    "Review link", choices.size ? () => {
      const guest = choices.get($("iv-service-guest").value);
      if (!guest) throw new Error("Choose a current VMware guest.");
      return review(guest.target, guest.label);
    } : null);
  if (choices.size) {
    const field = $("iv-service-guest");
    field.value = "";
    $("ir-ok").disabled = true;
    field.onchange = () => { $("ir-ok").disabled = !choices.has(field.value); };
  }
  if (entry.linked) {
    $("iv-service-unlink").onclick = () => {
      try {
        const confirm = review(null);
        $("ir-dialog").close();
        confirm();
      } catch (error) {
        $("ir-error").textContent = error.message;
      }
    };
  }
}
