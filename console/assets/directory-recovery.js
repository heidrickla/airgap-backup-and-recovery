(() => {
  const form = document.getElementById("directory-recovery-form");
  const field = document.getElementById("directory-plan");
  const status = document.getElementById("directory-recovery-status");
  const targets = document.getElementById("directory-recovery-targets");
  let request = 0;

  form?.addEventListener("submit", async event => {
    event.preventDefault();
    const current = ++request;
    const id = field.value.trim();
    targets.replaceChildren();
    targets.hidden = true;
    status.textContent = "Checking signed recovery plan…";
    try {
      const response = await fetch(`/api/directory-recovery/${encodeURIComponent(id)}`, { credentials: "same-origin" });
      const result = await response.json();
      if (current !== request) return;
      if (!response.ok) throw new Error(result.error || "Could not check the recovery plan");
      const plan = result.preview.plan;
      for (const target of plan.targets) {
        const item = document.createElement("li");
        const method = target.method.kind === "replica" ? `Promote from ${target.method.source}` : "Restore a selected first controller";
        item.textContent = `${target.computer_name} in ${target.domain} (${target.hardware}). ${method}.`;
        targets.append(item);
      }
      targets.hidden = false;
      const verified = result.review?.verified_domains;
      const passed = Array.isArray(verified) && verified.length > 0;
      if (passed) {
        for (const dc of result.review.retired_controllers || []) {
          const item = document.createElement("li");
          item.textContent = `Retired in the signed review: ${dc.controller} (${dc.controller_guid}).`;
          targets.append(item);
        }
      }
      status.textContent = passed
        ? `Replication verified in the isolated network for ${verified.join(", ")}.`
        : `Signed plan for ${plan.forest.dns_name}. Awaiting replication evidence.`;
    } catch (error) {
      if (current === request) status.textContent = error.message || "Could not check the recovery plan";
    }
  });
})();
