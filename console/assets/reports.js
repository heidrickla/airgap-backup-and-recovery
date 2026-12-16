// Reports read only the local ledger and retained documents. Schedules use Console actions.
(() => {
  const root = $("v-reports");
  const result = $("report-document");
  const sheet = $("report-print-sheet");
  const dialog = $("report-schedule-dialog");
  const status = $("report-status");
  const filters = $("report-filter");
  const fields = {kind:$("report-kind"),days:$("report-days"),state:$("report-state"),basis:$("report-basis")};
  const scheduleFields = {kind:$("report-schedule-kind"),days:$("report-schedule-days"),
    state:$("report-schedule-state"),basis:$("report-schedule-basis")};
  const filterKeys = Object.keys(fields);
  const initial = {kind:"overview", days:30, state:"all", basis:"all", q:"", detail:""};
  const state = {
    mode:"live", filter:{...initial}, previous:[], archive:null, revision:0,
    scheduleState:null, editing:null, scheduleFilter:null, archivePage:0, printing:false,
    observed:null,
  };
  const number = new Intl.NumberFormat(undefined, {maximumFractionDigits:1});
  const dateShort = new Intl.DateTimeFormat(undefined, {timeZone:"UTC", month:"short", day:"numeric"});
  const stateLabels = {
    protection_job:"Protection job", service:"Systemd service", engine:"Engine backup",
    engine_offsite:"Engine offsite copy", succeeded:"Succeeded", failed:"Failed", partial:"Partial",
    skipped:"Skipped", missed:"Missed",
    replica_missing:"Preparation missing", replica_pending:"Operation pending", replica_interrupted:"Operation interrupted",
    replica_unverified:"Provider state unverified", forest_reviewed:"Forest scope verified",
    selected_scope_reviewed:"Selected scope verified", unverified:"Unverified",
    enrolled:"Enrolled", audit:"Audit and alert", discovery_required:"Discovery required",
    mapping_required:"Mapping required", job_unavailable:"Job unavailable", job_inactive:"Job inactive",
    membership_unknown:"Membership unknown", outside_job:"Outside job", workload_unavailable:"Workload unavailable",
    unknown:"Unknown", not_observed:"Not observed", current:"Current", overdue:"Overdue", missing:"Missing",
    retention_gap:"Retention gap", backup_gap:"Backup gap", evidence_unknown:"Evidence unknown",
    inventory_unknown:"Inventory unknown", compliant:"Compliant", available:"Measured", low_space:"Low writable headroom",
    awaiting_confirmation:"Awaiting confirmation", console_action:"Console action", refused:"Refused",
    local_only:"Private archive", site_disabled:"Site email disabled", pending:"Notice pending",
    attempted:"Notice attempted", accepted:"Notice accepted", failed_delivery:"Notice failed",
  };

  function keyLabel(key) {
    if (Object.hasOwn(stateLabels,key)) return stateLabels[key];
    return String(key ?? "").replaceAll("_", " ").replace(/^./, c=>c.toUpperCase());
  }

  function timeValue(t) {
    return Number.isFinite(t) && t > 0 ? retentionDate(t) : "Unavailable";
  }

  function reportValue(value, format) {
    if (value == null) return "Unavailable";
    switch (format) {
      case "bool": return value ? "Yes" : "No";
      case "time": return timeValue(value);
      case "bytes": return gb(value);
      case "rate": return gb(value) + "/s";
      case "per_day": return (value < 0 ? "−" : "") + gb(Math.abs(value)) + "/day";
      case "growth": return (value < 0 ? "−" : value > 0 ? "+" : "") + gb(Math.abs(value));
      case "duration": return dur(Math.round(value));
      case "percent": return number.format(value) + "%";
      case "days": return number.format(value) + (value === 1 ? " day" : " days");
      case "number": return number.format(value);
      case "status": return keyLabel(value);
      default: return Object.hasOwn(stateLabels,value) ? stateLabels[value] : String(value);
    }
  }

  function badge(value, format) {
    const text = esc(reportValue(value, format));
    if (format !== "status") return text;
    let tone = "quiet";
    if (["succeeded","current","compliant","available","ok","pass","passed","forest_reviewed","enrolled"].includes(value)) tone = "good";
    if (["overdue","retention_gap","partial","skipped","awaiting_confirmation","unknown","evidence_unknown","inventory_unknown","replica_pending","replica_unverified","unverified","selected_scope_reviewed"].includes(value)) tone = "attention";
    if (["fail","failed","missing","missed","backup_gap","low_space","refused","replica_missing","replica_interrupted"].includes(value)) tone = "problem";
    return `<span class="report-badge ${tone}">${text}</span>`;
  }

  function reportAction(link, subject, printable) {
    if (!link || printable || state.mode === "archive") return "";
    return `<button type="button" class="report-link" data-report-link="${esc(link.kind)}" data-report-detail="${esc(link.detail)}" aria-label="${esc(link.label + " for " + subject)}">${esc(link.label)}</button>`;
  }

  function chartMarkup(chart) {
    if (!chart?.points?.length) return "";
    const points = chart.points;
    const first = points[0][0], last = points.at(-1)[0];
    const known = points.filter(([,v])=>Number.isFinite(v));
    if (!known.length || last <= first) return "";
    // A sparse history still spans real elapsed time. Leave enough space at
    // both ends for a full bar, using the closest pair for irregular series.
    const span = last - first;
    let slot = span;
    for (let i = 1; i < points.length; i++) {
      const gap = points[i][0] - points[i-1][0];
      if (gap > 0) slot = Math.min(slot, gap);
    }
    const width = 66 * slot / (span + slot);
    const scale = Math.max(1, chart.ceiling || 0, ...known.map(([,v])=>v));
    const dots = points.map(([at, value])=>{
      const x = Math.min(100, Math.max(0, (at - first + slot / 2) / (span + slot) * 100));
      const y = value == null ? 0 : Math.min(100, Math.max(0, value / scale * 100));
      return `<i class="${value == null ? "report-chart-missing" : ""}" style="--x:${x}%;--y:${y}%" title="${esc(timeValue(at) + " · " + reportValue(value, chart.format))}"></i>`;
    }).join("");
    const point = known.at(-1);
    return `<figure class="report-chart">
      <figcaption><h3>${esc(chart.title)}</h3><span>${esc(reportValue(point[1], chart.format))} on ${esc(dateShort.format(point[0] * 1000))}</span></figcaption>
      <div class="report-chart-area" style="--report-width:${width}%" aria-hidden="true">${dots}</div>
      <div class="report-chart-axis" aria-hidden="true"><span>${esc(dateShort.format(first * 1000))}</span><span>${esc(dateShort.format(last * 1000))} UTC</span></div>
    </figure>`;
  }

  function tableMarkup(table, printable) {
    const pageSize = 50;
    const start = table.page * pageSize;
    const showDetails = !printable && state.mode !== "archive" && table.rows.some(row=>row.link);
    const columns = table.columns.map(col=>`<th scope="col">${esc(col.label)}</th>`).join("");
    const id = (printable ? "print-table-" : "report-table-") + table.key;
    const body = table.rows.map(row=>{
      const cells = row.cells.map((cell,index)=>{
        const content = badge(cell, table.columns[index].format);
        return index === 0 ? `<th scope="row">${content}</th>` : `<td>${content}</td>`;
      }).join("");
      return `<tr>${cells}${showDetails ? "<td>" + reportAction(row.link, reportValue(row.cells[0], table.columns[0].format), false) + "</td>" : ""}</tr>`;
    }).join("");
    const pagination = !printable && table.total > pageSize ? `<div class="report-pager" aria-label="${esc(table.title)} pages">
      <span>${number.format(start + 1)}–${number.format(Math.min(start + pageSize, table.total))} of ${number.format(table.total)}</span>
      <button type="button" class="g" data-report-page="${table.page-1}" data-report-direction="previous" data-report-table="${esc(table.key)}"${table.page === 0 ? " disabled" : ""}>Previous</button>
      <button type="button" class="g" data-report-page="${table.page+1}" data-report-direction="next" data-report-table="${esc(table.key)}"${start + pageSize >= table.total ? " disabled" : ""}>Next</button>
    </div>` : "";
    const grid = body ? `<div class="report-table-region" role="region" tabindex="0" aria-labelledby="${esc(id)}">
      <table><caption class="report-visually-hidden">${esc(table.title)}</caption><thead><tr>${columns}${showDetails ? '<th scope="col">Details</th>' : ""}</tr></thead><tbody>${body}</tbody></table>
    </div>` : '<p class="report-empty">No matching observations.</p>';
    return `<section class="report-section" data-report-section="${esc(table.key)}">
      <h3 id="${esc(id)}" tabindex="-1">${esc(table.title)}</h3>
      <p class="report-caption">${esc(table.caption)}</p>${grid}${pagination}
    </section>`;
  }

  function reportUrl(type, table, page) {
    const archive = state.mode === "archive" && state.archive;
    let path = archive ? "/api/reports/archive/" + encodeURIComponent(state.archive) : "/api/reports/" + type;
    if (archive && type !== "preview") path += "/" + type;
    if (table) path += "/" + encodeURIComponent(table) + "/" + page;
    if (archive) return path;
    const entries = Object.entries(state.filter);
    return path + "?" + new URLSearchParams(entries);
  }

  function reportMarkup(report, printable = false, archive = null) {
    const cards = (report.cards || []).map(card=>`<section class="report-metric">
      <h3>${esc(card.label)}</h3><p class="report-metric-value">${esc(reportValue(card.value, card.format))}</p>
      <p>${esc(card.detail)}</p>${reportAction(card.link, card.label, printable)}
    </section>`).join("");
    const notes = report.notes.length ? `<ul class="report-notes">${report.notes.map(note=>"<li>" + esc(note) + "</li>").join("")}</ul>` : "";
    const goBack = state.mode === "archive" || state.previous.length > 0;
    const actions = printable ? "" : `<div class="report-actions">
      ${goBack ? '<button type="button" class="g" data-report-back>Back to list</button>' : ""}
      <a class="g" href="${esc(reportUrl("export"))}" download="airgap-report.csv">Download CSV</a>
      <button type="button" class="g" data-report-print>Print report</button>
      ${state.mode === "live" ? '<button type="button" class="g" data-report-schedule>Schedule</button>' : ""}
    </div>`;
    const archiveLabel = archive ? `<p class="report-archive-label">Archived ${esc(archive.schedule_name)} · ${esc(timeValue(archive.generated))}</p>` : "";
    return `<div class="report-document-heading">
      <div><h2 tabindex="-1" ${printable ? "" : 'id="report-result-title"'}>${esc(report.title)}</h2>
        ${archiveLabel}<p>Window ${esc(timeValue(report.from))} through ${esc(timeValue(report.generated))}</p>
        <p>Last observation ${esc(timeValue(report.observed))}${report.first_observed ? " · History started " + esc(timeValue(report.first_observed)) : ""}</p>
      </div>${actions}
    </div>${notes}${cards ? '<div class="report-card-grid">' + cards + "</div>" : ""}${chartMarkup(report.chart)}
    ${report.tables.map(table=>tableMarkup(table, printable)).join("")}`;
  }

  function setStatus(message, error = false) {
    status.textContent = message;
    status.classList.toggle("report-error", error);
  }

  function jobBasis(select, label) {
    const show = select.value === "jobs";
    label.hidden = !show;
    label.querySelector("select").disabled = !show;
  }

  function updateFilters(filter) {
    for (const key of filterKeys) fields[key].value = filter[key];
    $("report-search").value = filter.q;
    jobBasis($("report-kind"), $("report-basis-label"));
  }

  function setMode(mode) {
    state.mode = mode;
    $("report-explorer").hidden = mode !== "live";
    $("report-recurring-panel").hidden = mode !== "recurring";
    $("reports-explore").setAttribute("aria-pressed", String(mode === "live"));
    $("reports-recurring").setAttribute("aria-pressed", String(mode !== "live"));
    result.hidden = mode === "recurring";
    if (mode !== "archive") state.archive = null;
  }

  async function preview({table, page = 0, focus = false} = {}) {
    const version = ++state.revision;
    const active = document.activeElement;
    const mode = state.mode;
    setStatus(table ? "Loading page…" : "Loading report…");
    result.setAttribute("aria-busy","true");
    if (!table) result.replaceChildren();
    try {
      const data = await api(reportUrl("preview", table, page));
      if (state.revision !== version || W.view !== "reports") return;
      const archive = mode === "archive" ? data.meta : null;
      const report = mode === "archive" ? data.report : data;
      const preserveFocus = document.activeElement === active || document.activeElement === document.body;
      if (table && state.observed === report.observed) {
        const updated = report.tables.find(rows=>rows.key === table);
        const section = result.querySelector(`[data-report-section="${CSS.escape(table)}"]`);
        if (updated && section) {
          section.outerHTML = tableMarkup(updated, false);
          const after = result.querySelector(`[data-report-section="${CSS.escape(table)}"]`);
          const direction = active.dataset.reportDirection === "previous" ? "previous" : "next";
          if (preserveFocus) (after.querySelector(`[data-report-direction="${direction}"]:not(:disabled)`) || after.querySelector("h3")).focus({preventScroll:true});
        }
      } else {
        result.innerHTML = reportMarkup(report, false, archive);
        state.observed = report.observed;
        if ((focus || table) && preserveFocus) $("report-result-title")?.focus();
      }
      setStatus(table ? "Report page loaded." : "");
    } catch (error) {
      if (state.revision !== version) return;
      setStatus(error.message, true);
    } finally {
      if (state.revision === version) result.removeAttribute("aria-busy");
    }
  }

  function renderSchedules() {
    const doc = state.scheduleState;
    $("report-schedule-policy").textContent = doc.recipients_enabled
      ? "Times use UTC. An email notice can be sent to the site alert recipient."
      : "Times use UTC. Reports are saved to the private archive.";
    $("report-archive-policy").textContent = `Reports are kept for up to ${doc.retention_days} days under the archive storage limit.`;
    const rows = doc.schedules.map(row=>{
      const spec = row.spec;
      const time = [spec.hour,spec.minute].map(n=>String(n).padStart(2,"0")).join(":");
      const plan = `${keyLabel(spec.recurrence)} at ${time} UTC`;
      const last = row.last_error ? "Archiving failed on " + timeValue(row.last_error)
        : row.last_generated ? "Last generated " + timeValue(row.last_generated) : "Awaiting first run";
      const next = row.next_utc ? "Next " + timeValue(row.next_utc) : "Paused";
      return `<article class="report-schedule-row">
        <div><h3>${esc(spec.name)}</h3><p>${esc(plan)} · ${esc(next)}</p><p>${esc(last)}${spec.notify && !doc.recipients_enabled ? " · Site email disabled" : ""}</p></div>
        <div class="report-actions">
          <button type="button" class="g" data-report-edit="${esc(row.id)}" aria-label="${esc("Edit schedule " + spec.name)}">Edit</button>
          <button type="button" class="g" data-report-remove="${esc(row.id)}" aria-label="${esc("Remove schedule " + spec.name)}">Remove</button>
        </div>
      </article>`;
    }).join("");
    $("report-schedule-list").innerHTML = rows || '<p class="report-empty">No recurring schedules.</p>';
    renderArchiveList();
  }

  function renderArchiveList() {
    const doc = state.scheduleState;
    if (!doc) return;
    const query = $("report-archive-search").value.trim().toLowerCase();
    const pageSize = 15;
    const matches = doc.archives.filter(row=>row.schedule_name.toLowerCase().includes(query));
    state.archivePage = Math.min(state.archivePage, Math.max(0, Math.ceil(matches.length / pageSize) - 1));
    const start = state.archivePage * pageSize;
    const rows = matches.slice(start, start + pageSize).map(row=>{
      const delivery = row.delivery === "failed" ? "Notice failed" : keyLabel(row.delivery);
      return `<article class="report-schedule-row">
        <div><h3>${esc(row.schedule_name)}</h3><p>${esc(timeValue(row.generated))} · ${esc(delivery)}</p></div>
        <button type="button" class="g" data-report-archive="${esc(row.id)}" aria-label="${esc("View " + row.schedule_name + " generated " + timeValue(row.generated))}">View report</button>
      </article>`;
    }).join("");
    const pager = matches.length > pageSize ? `<div class="report-pager">
      <span>${start + 1}–${Math.min(start + pageSize,matches.length)} of ${matches.length}</span>
      <button type="button" class="g" data-report-archive-page="${state.archivePage-1}"${start ? "" : " disabled"}>Previous</button>
      <button type="button" class="g" data-report-archive-page="${state.archivePage+1}"${start+pageSize>=matches.length ? " disabled" : ""}>Next</button>
    </div>` : "";
    $("report-archive-list").innerHTML = (rows || '<p class="report-empty">No generated reports match.</p>') + pager;
  }

  async function schedules({quiet = false, focus = false} = {}) {
    const version = ++state.revision;
    if (!quiet) setStatus("Loading recurring reports…");
    try {
      const data = await api("/api/reports/schedules");
      if (state.revision !== version || state.mode !== "recurring") return;
      state.scheduleState = data;
      renderSchedules();
      if (!quiet) setStatus("");
      if (focus) {
        const heading = $("report-archive-heading");
        heading.tabIndex = -1;
        heading.focus({preventScroll:true});
      }
    } catch (error) {
      if (state.revision === version) setStatus(error.message, true);
    }
  }

  async function openSchedule(row = null) {
    try {
      if (!state.scheduleState || !row) state.scheduleState = await api("/api/reports/schedules");
    } catch (error) {
      return setStatus(error.message, true);
    }
    const spec = row?.spec;
    const filter = spec?.filter || state.filter;
    if (!row && filter.q.trim()) {
      return setStatus("Clear the free-text search and run the report again before scheduling. Status and drilldown filters can be scheduled.", true);
    }
    state.editing = row;
    state.scheduleFilter = {...filter};
    for (const key of filterKeys) {
      const to = scheduleFields[key];
      to.replaceChildren(...[...fields[key].options].map(option=>option.cloneNode(true)));
      to.value = filter[key];
    }
    const note = $("report-schedule-selection");
    note.textContent = "Report output is saved in the private Console archive.";
    $("report-schedule-title").textContent = row ? "Edit recurring report" : "Schedule recurring report";
    $("report-schedule-name").value = spec?.name || $("report-schedule-kind").selectedOptions[0].text;
    $("report-schedule-repeat").value = spec?.recurrence || "daily";
    $("report-schedule-time").value = [spec?.hour ?? 8,spec?.minute ?? 0].map(n=>String(n).padStart(2,"0")).join(":");
    $("report-schedule-enabled").checked = spec?.enabled ?? true;
    const siteNotify = state.scheduleState.recipients_enabled;
    $("report-schedule-notify").checked = Boolean(siteNotify && spec?.notify);
    $("report-schedule-notify").disabled = !siteNotify;
    $("report-notice-help").textContent = siteNotify ? "The recipient gets a notice to sign in and open the archive." : "The site has not enabled reports by email.";
    $("report-schedule-detail").checked = Boolean(filter.detail);
    scheduleKindChange();
    $("report-schedule-status").textContent = "";
    dialog.showModal();
    $("report-schedule-name").focus();
  }

  function scheduleKindChange() {
    const select = $("report-schedule-kind");
    jobBasis(select, $("report-schedule-basis-label"));
    $("report-schedule-detail-label").hidden = !state.scheduleFilter?.detail || state.scheduleFilter.kind !== select.value;
  }

  async function submitSchedule(task, targetStatus) {
    const set = (value, error = false)=>{
      targetStatus.textContent = value;
      targetStatus.classList.toggle("report-error", error);
    };
    set("Saving recurring report…");
    try {
      const outcome = await runAndWait({kind:"report-schedule",task}, {location:"Operations"});
      if (outcome?.state === "pending-approval") {
        const message = "Open Configuration to review the second approval.";
        if (dialog.open) dialog.close();
        setStatus(message);
        return;
      }
      if (outcome?.state !== "ok") throw new Error(outcome?.message || "The report schedule was not saved.");
      if (dialog.open) dialog.close();
      setStatus(outcome.message);
      setMode("recurring");
      await schedules({quiet:true});
      status.focus({preventScroll:true});
    } catch (error) {
      set(error.message, true);
    }
  }

  async function printReport(button) {
    if (state.printing) return;
    state.printing = true;
    button.disabled = true;
    try {
      const report = await api(reportUrl("print"));
      sheet.innerHTML = reportMarkup(report, true);
      document.body.classList.add("printing-airgap-report");
      sheet.hidden = false;
      window.print();
    } catch (error) {
      setStatus(error.message, true);
    } finally {
      sheet.hidden = true;
      sheet.replaceChildren();
      document.body.classList.remove("printing-airgap-report");
      button.disabled = false;
      state.printing = false;
    }
  }

  filters.addEventListener("submit", event=>{
    event.preventDefault();
    const form = new FormData(filters);
    const kind = form.get("kind");
    const detail = state.filter.kind === kind ? state.filter.detail : "";
    if (state.filter.kind !== kind) state.previous = [];
    state.filter = {kind, days:Number(form.get("days")), state:form.get("state"), basis:form.get("basis") || "all", q:form.get("q"), detail};
    preview({focus:true});
  });
  $("report-kind").addEventListener("change", ()=>jobBasis($("report-kind"), $("report-basis-label")));
  $("report-schedule-kind").addEventListener("change", scheduleKindChange);
  $("report-archive-search").addEventListener("input", ()=>{state.archivePage=0;renderArchiveList();});
  $("report-schedule-cancel").addEventListener("click", ()=>dialog.close());
  $("report-schedule-form").addEventListener("submit", async event=>{
    event.preventDefault();
    const form = new FormData(event.currentTarget);
    const [hour,minute] = String(form.get("time")).split(":").map(Number);
    const selectedKind = form.get("kind");
    const detail = state.scheduleFilter.kind === selectedKind && form.get("detail") ? state.scheduleFilter.detail : "";
    const spec = {
      name:String(form.get("name")).trim(),
      filter:{kind:selectedKind,days:Number(form.get("days")),state:form.get("state"),basis:form.get("basis") || "all",q:"",detail},
      recurrence:form.get("recurrence"),hour,minute,
      enabled:Boolean(form.get("enabled")),notify:Boolean(form.get("notify")),
    };
    const button = $("report-schedule-save");
    button.disabled = true;
    try {
      await submitSchedule({operation:"save",id:state.editing?.id ?? null,revision:state.editing?.revision ?? null,schedule:spec},$("report-schedule-status"));
    } finally {
      button.disabled = false;
    }
  });

  root.addEventListener("click", async event=>{
    const button = event.target.closest("button");
    if (!button || button.disabled) return;
    const data = button.dataset;
    if (data.reportMode === "live") {
      setMode("live");
      updateFilters(state.filter);
      preview();
    } else if (data.reportMode === "recurring") {
      setMode("recurring");
      schedules();
    } else if (data.reportLink) {
      state.previous.push({...state.filter});
      state.filter = {...initial,kind:data.reportLink,days:state.filter.days,detail:data.reportDetail};
      updateFilters(state.filter);
      preview({focus:true});
    } else if (data.reportBack !== undefined) {
      if (state.mode === "archive") {
        setMode("recurring");
        schedules({focus:true});
      } else if (state.previous.length) {
        state.filter = state.previous.pop();
        updateFilters(state.filter);
        preview({focus:true});
      }
    } else if (data.reportTable) {
      preview({table:data.reportTable,page:Number(data.reportPage)});
    } else if (data.reportPrint !== undefined) {
      printReport(button);
    } else if (data.reportSchedule !== undefined || button.id === "report-new-schedule") {
      openSchedule();
    } else if (data.reportArchive) {
      state.archive = data.reportArchive;
      setMode("archive");
      preview({focus:true});
    } else if (data.reportArchivePage !== undefined) {
      state.archivePage = Number(data.reportArchivePage);
      renderArchiveList();
      ($("report-archive-list").querySelector("[data-report-archive-page]:not(:disabled)") || $("report-archive-search")).focus({preventScroll:true});
    } else if (data.reportEdit || data.reportRemove) {
      const row = state.scheduleState?.schedules.find(item=>item.id === (data.reportEdit || data.reportRemove));
      if (!row) return;
      if (data.reportEdit) openSchedule(row);
      else if (await ask("Remove recurring schedule", "Remove " + row.spec.name + "? Its generated reports follow archive retention.", null, {ok:"Remove schedule"})) {
        button.disabled = true;
        try {
          await submitSchedule({operation:"remove",id:row.id,revision:row.revision},status);
        } finally {
          button.disabled = false;
        }
      }
    }
  });

  window.activateReports = () => {
    setMode(state.mode);
    if (state.mode === "recurring") schedules();
    else {
      updateFilters(state.filter);
      preview();
    }
  };
})();
