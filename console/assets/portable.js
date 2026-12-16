{
  const keyHeader = new TextEncoder().encode("AIRGAP-RECOVERY-KEY-1\n");
  const keyLength = keyHeader.length + 32;
  const exportForm = $("portable-export");
  const recoveryForm = $("portable-recovery");
  const exportKey = $("portable-export-key");
  const recoveryKey = $("portable-recovery-key");
  const archive = $("portable-archive");
  const exportStatus = $("portable-export-status");
  const recoveryStatus = $("portable-recovery-status");
  const preview = $("portable-preview");
  const prepare = $("portable-prepare");
  let previewId;

  function download(blob, name) {
    const url = URL.createObjectURL(blob);
    const link = document.createElement("a");
    link.href = url;
    link.download = name;
    link.click();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  }

  function keyFile(input) {
    const key = input.files[0];
    if (!key || key.size !== keyLength) throw new Error("Choose an Airgap recovery key file.");
    return key;
  }

  async function send(operation, payload) {
    const response = await fetch("/api/portable/" + operation, {
      method: "POST",
      headers: {"Content-Type": "application/octet-stream", "X-Airgap-Request": "1"},
      body: payload
    });
    if (!response.ok) {
      const detail = await response.json().catch(() => null);
      throw new Error(detail?.error || "The console could not complete the request.");
    }
    return response;
  }

  function progress(form, status, message, operation) {
    const fields = form.querySelector("fieldset");
    fields.disabled = true;
    status.textContent = message;
    return operation()
      .catch(error => { status.textContent = error.message; })
      .finally(() => { fields.disabled = false; });
  }

  function resetPreview() {
    previewId = undefined;
    preview.hidden = true;
  }

  function filePair() {
    const selected = archive.files[0];
    if (!selected || selected.size > 16 * 1024 * 1024 + 128) {
      throw new Error("Choose an Airgap archive within the 16 MiB configuration limit.");
    }
    return new Blob([keyFile(recoveryKey), selected]);
  }

  function list(element, values) {
    element.replaceChildren(...values.map(value => {
      const item = document.createElement("li");
      item.textContent = value;
      return item;
    }));
    element.hidden = values.length === 0;
  }

  $("portable-keygen").addEventListener("click", () => {
    const key = crypto.getRandomValues(new Uint8Array(32));
    download(new Blob([keyHeader, key]), "airgap-recovery.key");
    key.fill(0);
    exportStatus.textContent = "Recovery key downloaded. Store it separately from the archive.";
  });

  exportForm.addEventListener("submit", event => {
    event.preventDefault();
    progress(exportForm, exportStatus, "Encrypting configuration…", async () => {
      const response = await send("export", keyFile(exportKey));
      const day = new Date().toISOString().slice(0, 10);
      download(await response.blob(), "airgap-configuration-" + day + ".airgap");
      exportForm.reset();
      exportStatus.textContent = "Encrypted archive downloaded.";
    });
  });

  recoveryForm.addEventListener("change", () => {
    resetPreview();
    recoveryStatus.textContent = "";
  });

  recoveryForm.addEventListener("submit", event => {
    event.preventDefault();
    resetPreview();
    progress(recoveryForm, recoveryStatus, "Verifying the archive…", async () => {
      const response = await send("preview", filePair());
      const data = await response.json();
      previewId = data.id;
      $("portable-summary").textContent = `${data.jobs.length} job definitions, ${data.sources} inventory sources and ${data.destinations} archive destinations.`;
      list($("portable-files"), data.files);
      list($("portable-schedules"), Object.entries(data.schedules).map(([name, schedule]) => {
        const timing = schedule.calendar ? " · " + schedule.calendar : "";
        return name + ".timer" + timing + (schedule.enabled_at_source ? " · enabled on origin" : " · disabled on origin");
      }));
      preview.hidden = false;
      recoveryStatus.textContent = "Archive verified. Schedules in the recovery directory are inactive.";
      $("portable-preview-heading").focus();
    });
  });

  prepare.addEventListener("click", () => {
    if (!previewId) return;
    prepare.disabled = true;
    progress(recoveryForm, recoveryStatus, "Preparing a new recovery directory…", async () => {
      const response = await send("prepare/" + previewId, filePair());
      const {directory} = await response.json();
      recoveryForm.reset();
      resetPreview();
      recoveryStatus.textContent = "Recovery files prepared at " + directory + ".";
      recoveryStatus.tabIndex = -1;
      recoveryStatus.focus();
    }).finally(() => { prepare.disabled = false; });
  });
}

function renderUpdates(d) {
  const view = d.updates || {};
  const timer = view.timer || {};
  const state = view.status || {};
  const states = {updated:"Updated",updating:"Installing",failed:"Failed",interrupted:"Recovered after interruption",
    deferred:"Waiting for idle","recovery-required":"Recovery required","rolled-back":"Rolled back","no-update":"No new release"};
  const allowed = d.protection?.admin === true && view.enrolled && view.installed;
  const message = view.error || (!view.installed ? "Install the Airgap maintenance service to schedule updates."
    : !view.enrolled ? "Enroll this server with its local update policy and release signing key."
    : [states[state.state] || "No update result yet", state.message].filter(Boolean).join(" · "));
  if ($("patch-status").textContent !== message) $("patch-status").textContent = message;
  const workerLabels = (d.infrastructure?.sources || []).flatMap(s => {
    const worker = s.status?.updates;
    if (!worker) return [];
    return [[s.label, [states[worker.state] || "Unknown",worker.updated_at && jobDate(worker.updated_at),
      s.status.fresh ? "" : "Last known report"].filter(Boolean).join(" · ")]];
  });
  $("patch-details").innerHTML = ivFacts([
    ["Last check", state.updated_at && jobDate(state.updated_at)],
    ["Signed release",state.release_sequence && String(state.release_sequence)],
    ["OS packages",state.os_applied ? "Upgrade completed" : null],
    ["Reboot",state.reboot_required ? "Required · plan separately" : null],
    ["Schedule", timer.installed ? timer.active && timer.enabled ? "Enabled" : "Paused" : null],
    ["Window",timer.schedule ? timer.schedule.days.map(i=>JOB_DAYS[i-1].slice(0,3)).join(", ")+" · "+jobScheduleLabel(timer.schedule) : timer.calendar?.join(", ")],
    ["Next check", timer.active ? jobDate(timer.next) : null],
    ["Timer",timer.error], ...workerLabels
  ]);
  const run = $("patch-run"), schedule = $("patch-schedule");
  run.hidden = !allowed;
  run.disabled = state.state === "updating" && d.now-state.updated_at < 3 * 3600;
  schedule.hidden = !allowed || !timer.installed || !view.revision;
  run.onclick = () => act({kind:"maintenance",task:{op:"update-now"}},"Check and install updates",
    "Queue the enrolled software and system update policy. Busy backups defer installation. The console may reconnect.", "INSTALL UPDATES", {ok:"Queue check"});
  schedule.onclick = () => {
    irDialog("Software update schedule",
      "<p>The timer includes a random delay of up to 30 minutes. Busy backups defer the update.</p>"+jobScheduleFields({timer}, false),
      "Review schedule", () => {
        const next = jobReadSchedule();
        const enabled = !!next && $("jb-enabled").checked;
        const task = {op:"update-schedule",revision:view.revision,schedule:next,enabled};
        const summary = enabled ? "Schedule software updates. "+jobScheduleLabel(next)+"." : "Pause software updates. Running jobs will continue.";
        return () => act({kind:"maintenance",task},"Change update schedule",summary,"CHANGE SCHEDULE",{ok:"Save schedule"});
      });
    jobSetValue("jb-timezone",timer.schedule?.zone || "local");
    $("jb-repeat").value = String(timer.schedule?.every_hours || 0);
    const sync = () => {
      const active = $("jb-scheduled").checked;
      $("jb-schedule-fields").hidden = !active;
      $("jb-schedule-fields").querySelectorAll("input,select").forEach(input=>input.disabled = !active);
    };
    $("jb-scheduled").onchange = sync;
    sync();
  };
}
