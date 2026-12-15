const RepositorySetup = (() => {
  const form = $("repo-setup-form");
  const target = $("repo-setup-target");
  const prepare = $("repo-setup-prepare");
  const setupStatus = $("repo-setup-status");
  const reportSection = $("repo-setup-report");
  const approvalStatus = $("approval-status");
  const approvalList = $("approval-requests");
  const policy = $("approval-policy");
  const refresh = $("approval-refresh");
  let review;
  let targetSignature;
  let loadingApprovals = false;

  function element(tag, contents) {
    const node = document.createElement(tag);
    node.textContent = contents;
    return node;
  }

  function clearReview() {
    review = undefined;
    reportSection.hidden = true;
    prepare.hidden = true;
  }

  function renderTargets(data) {
    const choices = data.destinations || {};
    const mounts = choices.network?.setup_targets || (choices.network?.targets || []).filter(entry => entry.available);
    const targets = [
      ...mounts.map(entry => [entry.id, entry.label]),
      ...(choices.profiles || []).filter(entry => entry.provider === "b2").map(entry => [entry.id, entry.name + " · Backblaze B2"])
    ];
    const signature = JSON.stringify(targets);
    if (signature === targetSignature) return;
    targetSignature = signature;
    const previous = target.value;
    target.replaceChildren(new Option(targets.length ? "Choose storage" : "No available mounted storage or B2 profiles", ""));
    for (const [id, label] of targets) target.add(new Option(label, id));
    if (targets.some(([id]) => id === previous)) target.value = previous;
    if (target.value !== previous) clearReview();
  }

  function describe(report) {
    const flags = ["nosuid", "nodev", "noexec"].filter(flag => report[flag]).join(", ");
    const rows = report.object_lock_enabled === true
      ? [
          ["Object Lock", "Bucket reports Object Lock enabled"],
          ["Writer permissions", "Bucket and archive prefix restricted"],
          ["Archive listing", "Read access verified"],
          ["Retention for future copies", `${report.configured_mode}, at least ${report.minimum_retention_days} days, with a ${report.target_retention_days}-day target`],
          ["Stored object retention", "Use a verified archive receipt to confirm a specific copy"]
        ]
      : [
          ["Workspace", report.workspace],
          ["Writer identity", `UID ${report.uid}, GID ${report.gid}`],
          ["Private writer-owned directory", report.private_workspace ? "Verified" : "Required"],
          ["Write access", report.writable && !report.read_only_mount ? "Allowed by the current filesystem permissions" : "Unavailable"],
          ["Mount restrictions", flags || "No nosuid, nodev or noexec flags reported"],
          ["Free capacity", `${gb(report.free_bytes)} of ${gb(report.capacity_bytes)}`],
          ["Separate private key", report.separate_key_ready ? "Present on a different filesystem" : "Required on a different filesystem"],
          ["Destination", report.verified ? `Prepared and verified at ${report.destination}` : report.occupied ? "Already exists" : report.destination],
          ["Immutability", "Use a separately verified immutable copy. Local permissions and encryption do not prevent writer-side deletion."]
        ];
    $("repo-setup-facts").replaceChildren(...rows.flatMap(([label, value]) => [element("dt", label), element("dd", value)]));
    review = report.review ? {target: target.value, digest: report.review} : undefined;
    prepare.hidden = !review;
    reportSection.hidden = false;
    $("repo-setup-report-heading").focus();
  }

  async function operate(proposal) {
    const fields = form.querySelector("fieldset");
    fields.disabled = true;
    prepare.disabled = true;
    setupStatus.textContent = proposal.prepare ? "Submitting repository preparation…" : "Inspecting storage without writing…";
    try {
      const result = await runAndWait({kind:"repository-setup",...proposal}, {location:"Operations"});
      setupStatus.textContent = result.message;
      if (result.repository_setup) describe(result.repository_setup);
      if (result.state === "pending-approval") await refreshQueue();
    } catch (error) {
      setupStatus.textContent = error.message;
    } finally {
      fields.disabled = false;
      prepare.disabled = false;
    }
  }

  function record(row, open) {
    const detail = document.createElement("details");
    detail.dataset.approval = row.id;
    detail.open = open.has(row.id);
    const statuses = {pending:"Awaiting approval", approved:"Approval recorded", rejected:"Rejected", expired:"Expired"};
    detail.append(element("summary", row.summary + " · " + statuses[row.status]));
    detail.append(element("p", `Requested by ${row.requested_by} · Expires ${when(row.expires_at)}`));
    if (row.action.kind === "cleanroom") {
      const review = element("button", "Review cleanroom plan");
      review.type = "button";
      review.className = "g";
      review.addEventListener("click", () => {
        go("restore");
        cleanroom.open(row.action.task.plan, row.action.task.revision);
      });
      detail.append(review);
    }
    detail.append(element("pre", JSON.stringify(row.action, null, 2)));
    if (row.decided_by) detail.append(element("p", `${row.decided_by} · ${when(row.decided_at)} · Action receipt ${row.receipt}`));
    for (const [decision, available] of [["approve",row.can_approve],["reject",row.can_reject]]) {
      if (!available) continue;
      const label = decision === "approve" ? "Approve" : "Reject";
      const button = element("button", label);
      button.type = "button";
      button.className = "g";
      button.addEventListener("click", () => decide(row, decision, button));
      detail.append(button);
    }
    return detail;
  }

  async function refreshQueue() {
    if (loadingApprovals) return;
    loadingApprovals = true;
    refresh.disabled = true;
    try {
      const data = await api("/api/approvals");
      const requirements = data.policy.require;
      const names = {repository:"repository changes", retention:"retention and schedules", "live-recovery":"live recovery"};
      const configured = requirements.filter(name => name !== "cleanroom");
      policy.textContent = (configured.length
        ? `A different administrator reviews ${configured.map(name => names[name] || name).join(", ")} within ${data.policy.window_minutes} minutes. `
        : "") + "Cleanroom execution, resuming and containment always require a different administrator.";
      const open = new Set([...approvalList.querySelectorAll("details[open]")].map(row => row.dataset.approval));
      if (data.records.length) approvalList.replaceChildren(...data.records.map(row => record(row, open)));
      else approvalList.replaceChildren(element("p", "No requests to review."));
    } catch (error) {
      approvalStatus.textContent = error.message;
    } finally {
      refresh.disabled = false;
      loadingApprovals = false;
    }
  }

  async function decide(row, decision, button) {
    const approved = decision === "approve";
    const accepted = await ask(approved ? "Approve this request" : "Reject this request",
      approved ? row.summary + ". Approval releases this exact operation for execution." : row.summary + ". This closes the request.",
      null, {ok:button.textContent});
    if (!accepted) return;
    button.disabled = true;
    approvalStatus.textContent = "Submitting decision…";
    approvalStatus.tabIndex = -1;
    approvalStatus.focus();
    try {
      const result = await runAndWait({kind:"approval-decision",request:row.id,digest:row.digest,decision}, {location:"Operations"});
      approvalStatus.textContent = result.message;
      await refreshQueue();
    } catch (error) {
      approvalStatus.textContent = error.message;
    } finally {
      button.disabled = false;
    }
  }

  target.addEventListener("change", () => {
    clearReview();
    setupStatus.textContent = "";
  });
  form.addEventListener("submit", event => {
    event.preventDefault();
    clearReview();
    operate({target:target.value,prepare:false});
  });
  prepare.addEventListener("click", async () => {
    const inspected = review;
    if (!inspected) return;
    const accepted = await ask("Prepare isolated repository",
      "Create and verify an empty repository in the reviewed workspace. The active backup destination stays in service.",
      null, {ok:"Prepare"});
    if (!accepted || review !== inspected) return;
    clearReview();
    await operate({target:inspected.target,prepare:true,review:inspected.digest});
  });
  refresh.addEventListener("click", () => { approvalStatus.textContent = ""; refreshQueue(); });

  return {renderTargets, refreshQueue};
})();

const renderRepositoryTargets = RepositorySetup.renderTargets;
const refreshApprovalQueue = RepositorySetup.refreshQueue;
