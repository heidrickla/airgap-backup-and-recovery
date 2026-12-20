// Join only the current inventory object. Discovery names and service job titles
// are for display. Neither one identifies a backup.
function ivProtectionIndex(d) {
  const rows = new Map();
  for (const row of d.workload_protection?.rows || []) {
    if (!row.source || !row.object || row.status === "not_observed") continue;
    const key = jobKey(row.source,row.object);
    rows.set(key,rows.has(key) ? null : row);
  }
  const assignments = jobAssignments(d.protection?.jobs || []);
  const now = ivOverviewTime(d);
  IV.expires = Infinity;
  IV.overview = d;
  return r => {
    const {src,obj} = r;
    const row = rows.get(jobKey(src.id,obj.id));
    const same = (a,b) => (a ?? null) === (b ?? null);
    const match = row && row.name === obj.name && row.kind === obj.kind && row.platform === src.platform &&
      same(row.selection,obj.selection) && same(row.identity,obj.identity) && same(row.scope,src.instance);
    r.jobs = assignments(src,obj);
    r.coverage = match ? row : null;
    const ws = r.coverage?.workstation_recovery;
    if (ws?.fresh && ws.valid_until != null && ws.valid_until >= now) {
      IV.expires = Math.min(IV.expires,ws.valid_until);
    }
    r.services = src.current && src.platform === "vcenter" && obj.kind === "vm" && obj.selection
      ? (r.coverage?.service_recovery || []).filter(e => e.linked && e.target?.source === src.id &&
          e.target.object === obj.id && e.target.selection === obj.selection) : [];
    r.backup = ivBackupSummary(r,now);
  };
}

const ivServiceMethod = e => e.service === "vcenter" ? "Offsite vCenter archive" : "Home Assistant configuration";

function ivOverviewTime(d) {
  return d.now + (Number.isFinite(d.sent) ? (performance.now() - d.sent) / 1000 : 0);
}

function ivReportCurrent(ws,now) {
  return ws.fresh && (ws.valid_until == null || now <= ws.valid_until);
}

function ivBackupRecords(r,now) {
  const c = r.coverage;
  const records = [];
  const add = (method,time,known,scope="system") => records.push({method,time,known,scope});
  // The coverage index excludes failed boot checks and damaged or unreadable points.
  // Raw history remains available for inspection, including older storage slots.
  if (c?.latest) {
    const point = c.latest;
    const method = point.kind === "engine" ? "VM backup" : r.history.find(p => p.key === point.id)?.format || "Native backup";
    if (c.configuration_only) add("Kubernetes configuration",point.time,c.configuration_recorded === true,"configuration");
    else add(method,point.time,c.status === "current" || c.status === "overdue");
  }
  if (c?.media_recovery?.latest) add("Storage snapshot",c.media_recovery.latest.time,true);
  const ws = c?.workstation_recovery;
  if (ws?.latest) add("Workstation backup",ws.latest.captured_at,ivReportCurrent(ws,now));
  const image = c?.image_recovery;
  if (image?.latest && image.status === "confirmed") add("VM image export",image.latest.time,true);
  for (const e of r.services) {
    if (e.point) add(ivServiceMethod(e),e.point.time,e.evidence_status === "current",
      e.service === "vcenter" ? "appliance" : "configuration");
  }
  return records.sort(newestPointFirst);
}

function ivBackupSummary(r,now) {
  const c = r.coverage;
  const records = ivBackupRecords(r,now);
  const known = records.filter(p => p.known);
  const latest = known[0] || records[0];
  const knownPoint = known.length > 0;
  const limited = knownPoint && known.every(p => p.scope !== "system");
  const template = r.kind === "template";
  const uncertain = !c || c.status === "unknown" || r.services.some(e => e.evidence_status !== "missing");
  const issues = [];
  const image = c?.image_recovery;
  if (image?.status === "unconfirmed") issues.push(ivImageNote(image.reason));
  if (c?.retention_met === false) issues.push("Short history");
  if (records.some(p => !p.known) && knownPoint) issues.push("Check other evidence");
  if (r.services.some(e => e.overdue)) issues.push("Service overdue");
  if (r.services.some(e => e.latest_result && e.latest_result !== "success")) issues.push("Last service run failed");
  let status;
  if (template) status = "Reference only";
  else if (c?.status === "overdue") status = "Overdue";
  else if (limited) status = known.length > 1 ? "Service backups only" :
    known[0].scope === "appliance" ? "Appliance only" : "Configuration only";
  else if (knownPoint) status = "Backed up";
  else if (latest) status = "Last known";
  else if (r.history.length || image) status = "Check recovery";
  else status = uncertain ? "Check evidence" : "No backup found";

  const methods = new Set(records.map(p => p.method));
  for (const e of r.services) if (!e.point) methods.add(ivServiceMethod(e));
  for (const job of r.jobs) {
    const [state] = jobState(job);
    if (state === "Scheduled" && (job.kind === "engine" && c?.latest?.kind === "engine" ||
        job.kind === "image" && image?.status === "confirmed")) continue;
    methods.add(job.name + " · " + state.toLowerCase());
  }
  const detail = [...methods,...issues].join(" · ") || (template ? "" :
    r.src.report ? "Workstation report" : c?.status === "missing" ? "No assigned job" : "Review source");
  const warning = issues.length || c?.status === "overdue" || !knownPoint;
  const assigned = [...r.jobs.map(j => j.name),...r.services.map(ivServiceMethod)];
  return {status,detail,knownPoint,limited,assigned:assigned.length > 0,latest:latest?.time ?? null,records,
    tone:template ? "" : warning ? "ir-amber" : limited ? "iv-limited" : "ir-good",
    search:[status,detail,...assigned].join(" ").toLowerCase()};
}

function ivImageNote(reason) {
  return ({name_only:"Image name match only",stale_listing:"Refresh image list",stale_point:"Old image",
    stale_source:"Refresh VMware inventory",ambiguous_archive:"Check duplicate images",
    ambiguous_identity:"Check image identity",incomplete_archive:"Incomplete image"})[reason] || "Check VM image";
}

function ivBackupCells(r) {
  if (!r.workload) return `<span>Group</span><span>${r.count} workloads</span>`;
  const b = r.backup;
  const retained = r.history[0];
  const stamp = b.latest ? when(b.latest) : retained ? ivPointTime(retained) : "—";
  const extra = !b.knownPoint ? (b.latest ? "Last known" : retained ? "Unconfirmed" : "") :
    b.records.length > 1 ? b.records.find(p => p.time === b.latest)?.method :
    r.coverage?.workstation_recovery?.latest?.rollup ? "Verified roll-up" :
    r.coverage?.latest?.boot_check === "pass" ? "Boot check passed" : "";
  return `<span class="iv-method"><strong class="${b.tone}">${esc(b.status)}</strong><small>${esc(b.detail)}</small></span>
    <span class="iv-stamp">${esc(stamp)}${extra ? `<small>${esc(extra)}</small>` : ""}</span>`;
}

function ivServiceInfo(entry) {
  const job = D.protection?.jobs?.find(j => j.kind === "service" && j.id === entry.job);
  const action = job ? `<button type="button" class="g" data-coverage-job="${esc(job.id)}">${esc(job.name)}</button>` : "";
  const link = ivServiceEntry(entry.service);
  const edit = link && (link.linked || link.can_link) ?
    `<button type="button" class="g" data-link-service="${esc(entry.service)}">${entry.linked ? "Edit VM link" : "Link to VM"}</button>` : "";
  const current = entry.evidence_status === "current";
  const type = entry.service === "vcenter" ? "Appliance archive" : "Configuration revision";
  const status = entry.point ? (current ? type : "Last known · " + type.toLowerCase()) :
    entry.evidence_status === "missing" ? "No point found" : "Check evidence";
  const statusClass = current && entry.point && !entry.overdue ? "iv-limited" : "ir-amber";
  const key = entry.point && JSON.stringify([entry.point.kind,entry.point.id]);
  const result = entry.latest_result && entry.latest_result !== "success" ? `<small class="ir-amber">Last run failed</small>` : "";
  const success = entry.latest_success_at ? `<small>Last successful ${entry.service === "vcenter" ? "run" : "sync"} · ${esc(when(entry.latest_success_at))}</small>` : "";
  return `<div class="iv-service">
    <strong>${esc(entry.name)}</strong>
    <div class="iv-service-point"><span class="${statusClass}">${esc(status)}</span>
      ${key ? `<button type="button" class="g" data-coverage-point="${esc(key)}" aria-label="View ${esc(entry.name)} point from ${esc(jobDate(entry.point.time))}">${esc(when(entry.point.time))}</button>` : ""}</div>
    ${entry.overdue ? '<small class="ir-amber">Service backup overdue</small>' : ""}${result}${success}
    ${entry.linked && !entry.target ? '<small class="ir-amber">Linked VM unavailable. Check its identity.</small>' : ""}
    <div class="infra-tools">${action}${edit}</div>
  </div>`;
}

function ivOtherBackups(d,loads) {
  const panel = $("iv-other-backups");
  const doc = d.workload_protection?.service_recovery;
  const linked = new Set(loads.flatMap(r => r.services.map(s => s.service)));
  const jobs = new Set((d.protection?.jobs || []).filter(j => j.kind === "service").map(j => j.id));
  const services = (doc?.entries || []).filter(e => !linked.has(e.service) &&
    (e.linked || e.point || e.latest_success_at || jobs.has(e.job)));
  panel.hidden = !services.length && !doc?.error;
  panel.innerHTML = panel.hidden ? "" : doc?.error ? `<p class="ir-amber">${esc(doc.error)}</p>` :
    `<p>Service backups without a VM link · These cover the application separately from VM disks.</p>
      <div class="iv-services">${services.map(ivServiceInfo).join("")}</div>`;
}

// Workload objectives apply to their own recovery scope. Show other evidence
// beside an unmet objective without making it count as a VM disk backup.
function ivAdditionalCoverage(row) {
  const image = row.image_recovery;
  const details = [];
  if (image?.status === "confirmed" && image.latest) details.push(ivCoveragePoint(image.latest));
  else if (image) details.push(`<small>${esc(ivImageNote(image.reason))}</small>`);
  if (row.media_recovery?.latest) details.push(ivCoveragePoint(row.media_recovery.latest));
  const ws = row.workstation_recovery;
  if (ws?.latest) {
    const id = row.source + "|" + ws.latest.run;
    return `<small>Workstation${ivReportCurrent(ws,ivOverviewTime(D)) ? "" : " · last known"}</small>${ivCoveragePoint({kind:"tree",id,time:ws.latest.captured_at})}`;
  }
  return details.join("") + (row.service_recovery || []).map(e => {
    const label = ivServiceMethod(e);
    const tag = e.evidence_status !== "current" ? " · check evidence" : e.overdue ? " · overdue" : "";
    return `<small>${esc(label+tag)}</small>${e.point ? ivCoveragePoint(e.point) : ""}`;
  }).join("");
}
