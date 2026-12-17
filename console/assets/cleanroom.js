const cleanroom = (() => {
  const panel = $("cleanroom");
  const picker = $("cleanroom-plan");
  const form = $("cleanroom-form");
  const steps = $("cleanroom-steps");
  const messages = $("cleanroom-status");
  const operations = $("cleanroom-operations");
  const operationButtons = [...operations.querySelectorAll("[data-cleanroom]")];
  const editable = new Set(["draft", "validated", "dry-run"]);
  const phaseLabels = {
    draft: "Draft", validated: "Validated", "dry-run": "Dry run verified",
    running: "Execution started", blocked: "Execution blocked",
    verified: "Recovery steps verified", containing: "Containment started",
    "containment-blocked": "Containment blocked", contained: "Copies contained"
  };
  const stepLabels = {
    waiting: "Waiting", intent: "Ownership recorded", materialized: "Copy identified",
    rechecking: "Awaiting recheck", verified: "Verified", contained: "Contained"
  };
  const requests = {
    execute: ["Request execution", "Restore the pinned VM points in plan order at the isolated recovery site.", "START"],
    resume: ["Request resume", "Recheck ownership and evidence, then continue from the saved checkpoint.", "RESUME"],
    contain: ["Request containment", "Stop the verified owned copies in reverse plan order. Recovery copies stay on disk.", "CONTAIN"]
  };
  let records = [];
  let catalog;
  let editing;
  let busy = false;
  let sequence = 0;
  let requestedReview;

  function options(select, prompt, items, selected = select.value) {
    const entries = [["", prompt], ...items];
    if (selected && !items.some(([id]) => id === selected)) {
      entries.push([selected, `${selected} (unavailable)`]);
    }
    if (select.options.length !== entries.length || entries.some(([id,label], index) =>
      select.options[index].value !== id || select.options[index].text !== label)) {
      select.replaceChildren(...entries.map(([id,label]) => new Option(label, id)));
    }
    if (select.value !== selected) select.value = selected || "";
  }

  function field(step, name) {
    return step.querySelector(`[name="${name}"]`);
  }

  function plans() {
    return (catalog?.infrastructure?.replication?.plans ?? [])
      .filter(plan => plan.active.side === "origin" && !plan.pending);
  }

  function points(step, selected) {
    const plan = plans().find(p => p.id === field(step, "replica").value);
    const choices = plan ? ivNativePoints(catalog).filter(point => replicaMatchesPoint(plan.origin, plan.active.guest, point)) : [];
    options(field(step, "snapshot"), "Choose a point", choices.map(p => [p.key, `${p.name} · ${when(p.time)} · ${p.key}`]), selected);
  }

  function choices(step, selectedPlan, selectedPoint) {
    options(field(step, "replica"), "Choose a replica plan",
      plans().map(p => [p.id, `${p.label} · ${p.origin.label} to ${p.recovery.label}`]), selectedPlan);
    points(step, selectedPoint);
  }

  function updateStepLabels() {
    const rows = [...steps.children];
    rows.forEach((step, index) => {
      const label = step.dataset.kind === "recover" ? "VM recovery" : "Active Directory gate";
      step.querySelector("legend").textContent = `Step ${index + 1} · ${label}`;
    });
    for (const id of ["cleanroom-add-restore", "cleanroom-add-directory"]) $(id).disabled = rows.length >= 24 || busy;
  }

  function addStep(kind, saved) {
    if (steps.children.length >= 24) return;
    const step = $("cleanroom-step-template").content.firstElementChild.cloneNode(true);
    step.dataset.kind = kind;
    const template = kind === "recover" ? "cleanroom-restore-template" : "cleanroom-directory-template";
    step.insertBefore($(template).content.cloneNode(true), step.lastElementChild);
    field(step, "id").value = saved?.id ?? "";
    field(step, "after").value = saved?.after.join(", ") ?? "";
    if (kind === "recover") {
      choices(step, saved?.selection.replica_plan, saved?.selection.snapshot);
      field(step, "replica").addEventListener("change", () => points(step, ""));
      field(step, "destination").value = saved?.selection.destination ?? "";
      field(step, "boot").checked = saved?.boot ?? false;
    } else {
      for (const name of ["plan", "sha256", "domain", "isolation"]) {
        field(step, name).value = saved?.directory[name] ?? "";
      }
    }
    step.querySelector("[data-remove]").addEventListener("click", () => {
      const next = step.nextElementSibling || step.previousElementSibling;
      step.remove();
      updateStepLabels();
      (next ? field(next, "id") : $("cleanroom-add-restore")).focus();
    });
    steps.append(step);
    updateStepLabels();
    if (!saved) field(step, "id").focus();
  }

  function readStep(step) {
    const value = name => field(step, name).value.trim();
    const after = value("after").split(",").map(id => id.trim()).filter(Boolean);
    const base = { kind: step.dataset.kind, id: value("id"), after };
    if (base.kind === "recover") {
      return { ...base, selection: { replica_plan: value("replica"), snapshot: value("snapshot"),
        destination: value("destination") }, boot: field(step, "boot").checked };
    }
    const entries = ["plan", "sha256", "domain", "isolation"].map(name => [name, value(name)]);
    return { ...base, directory: Object.fromEntries(entries) };
  }

  function draft(record) {
    editing = record ?? null;
    $("cleanroom-form-title").textContent = record ? `Edit ${record.label}` : "New cleanroom plan";
    $("cleanroom-label").value = record?.label ?? "";
    steps.replaceChildren();
    form.hidden = false;
    if (record) for (const row of record.rows) addStep(row.step.kind, row.step);
    else addStep("recover");
    $("cleanroom-label").focus();
  }

  function selected() {
    return records.find(row => row.id === picker.value);
  }

  function paint() {
    const record = selected();
    $("cleanroom-record").hidden = !record;
    $("cleanroom-edit").hidden = !record || !editable.has(record.phase);
    if (!record) return;
    const legacyProof = record.phase === "dry-run" && !record.dry_run?.import_checked;
    $("cleanroom-record-title").textContent = record.label;
    const phase = legacyProof ? "Run a new dry run" : phaseLabels[record.phase];
    $("cleanroom-progress").textContent = `${phase} · ${record.id}`;
    $("cleanroom-outcomes").replaceChildren(...record.rows.map(row => {
      const item = document.createElement("li");
      const step = row.step;
      const target = step.kind === "recover" ? step.selection.destination : step.directory.domain;
      const dependencies = step.after.length ? ` · After ${step.after.join(", ")}` : "";
      const status = row.error ? `Blocked · ${row.error}` : stepLabels[row.state];
      item.textContent = `${step.id} · ${target}${dependencies} · ${status}`;
      return item;
    }));
    const evidence = $("cleanroom-evidence");
    const report = JSON.stringify(record, null, 2);
    if (evidence.textContent !== report) evidence.textContent = report;
    const enabled = {
      validate: editable.has(record.phase),
      "dry-run": ["validated", "dry-run"].includes(record.phase),
      execute: record.phase === "dry-run" && !legacyProof,
      resume: ["running", "blocked"].includes(record.phase),
      contain: record.phase !== "contained" && record.rows.some(row => row.owner)
    };
    for (const button of operationButtons) button.hidden = !enabled[button.dataset.cleanroom];
  }

  async function refresh(wanted, revision) {
    const current = ++sequence;
    try {
      const data = await api("/api/cleanrooms");
      if (current !== sequence) return;
      requestedReview = null;
      records = data;
      const id = wanted ?? picker.value;
      options(picker, "Choose a plan", records.map(row => [row.id, `${row.label} · ${row.id}`]),
        records.some(row => row.id === id) ? id : "");
      paint();
      if (revision && selected()?.revision !== revision) messages.textContent = "The requested plan revision is no longer current.";
      else if (wanted && !selected()) messages.textContent = "The cleanroom plan is no longer available.";
    } catch (error) {
      if (current === sequence) {
        requestedReview = null;
        messages.textContent = error.message;
      }
    }
  }

  function working(value) {
    busy = value;
    for (const control of [...form.elements, ...operationButtons, picker, $("cleanroom-new"), $("cleanroom-edit")]) {
      control.disabled = value;
    }
    updateStepLabels();
  }

  async function submit(task, confirm) {
    if (busy) return;
    working(true);
    messages.textContent = "Submitting cleanroom action…";
    try {
      const result = await runAndWait({ kind: "cleanroom", task, ...(confirm ? { confirm } : {}) },
        { location: "Operations" });
      messages.textContent = result.message;
      if (task.op === "author" && result.state === "ok") {
        form.hidden = true;
        await refresh(task.plan ?? result.id);
        picker.focus();
      } else await refresh();
    } catch (error) {
      messages.textContent = error.message;
      await refresh();
    } finally {
      working(false);
    }
  }

  picker.addEventListener("change", () => {
    messages.textContent = "";
    paint();
  });
  $("cleanroom-refresh").addEventListener("click", () => refresh());
  $("cleanroom-new").addEventListener("click", () => draft());
  $("cleanroom-edit").addEventListener("click", () => draft(selected()));
  $("cleanroom-add-restore").addEventListener("click", () => addStep("recover"));
  $("cleanroom-add-directory").addEventListener("click", () => addStep("directory-evidence"));
  $("cleanroom-cancel").addEventListener("click", () => {
    form.hidden = true;
    $("cleanroom-new").focus();
  });
  panel.addEventListener("toggle", () => {
    if (panel.open && !requestedReview) refresh();
  });
  form.addEventListener("submit", event => {
    event.preventDefault();
    const rows = [...steps.children].map(readStep);
    if (!rows.some(row => row.kind === "recover")) {
      messages.textContent = "Add at least one VM recovery step.";
      $("cleanroom-add-restore").focus();
      return;
    }
    submit({ op: "author", plan: editing?.id ?? null, revision: editing?.revision ?? null,
      label: $("cleanroom-label").value.trim(), steps: rows });
  });
  operations.addEventListener("click", async event => {
    const op = event.target.closest("[data-cleanroom]")?.dataset.cleanroom;
    const record = selected();
    if (!op || !record || busy) return;
    const task = { op, plan: record.id, revision: record.revision };
    const request = requests[op];
    if (!request) return submit(task);
    if (op !== "contain") task.proof = record.dry_run.digest;
    const [title, purpose, verb] = request;
    const confirm = await ask(title, `${purpose} A different administrator approves the exact revision in Configuration.`,
      `${verb} ${record.id}`, { ok: "Request approval" });
    if (confirm != null) await submit(task, confirm);
  });

  return {
    update(data) {
      catalog = data;
      for (const step of steps.children) if (step.dataset.kind === "recover") choices(step);
      if (panel.open && document.body.dataset.view === "restore" && !busy && !requestedReview) refresh();
    },
    open(id, revision) {
      requestedReview = id;
      panel.open = true;
      panel.querySelector("summary").focus();
      refresh(id, revision);
    }
  };
})();
