const STORAGE_UI = {data:null, selected:new Map(), pending:new Set(), modal:null};
const STORAGE_PROVIDERS = {b2:"Backblaze B2", azure:"Azure Blob Archive"};
const STORAGE_SET_STATES = {
  online:["Online","ir-good"], offline:["Archived offline","ir-amber"],
  rehydrating:["Rehydrating","ir-amber"], unavailable:["Unavailable","ir-alert"],
  staged:["Staged for restore","ir-good"]
};
const storageProvider = provider => STORAGE_PROVIDERS[provider] || provider;
const storagePrimary = view => view.primary || view.network?.current || "";
const storageKey = (op, id = "", set = "") => JSON.stringify([op,id,set]);
const storageDate = value => typeof value === "number" && value > 0 ? when(value)
  : typeof value === "string" && value !== "n/a" ? value : "";

function storageButton(op, label, id = "", {set = "", disabled = false, primary = false} = {}) {
  const key = storageKey(op,id,set), pending = STORAGE_UI.pending.has(key);
  return `<button type="button" class="${primary ? "ir-primary" : "g"}" data-st-op="${op}" data-st-id="${esc(id)}" data-st-set="${esc(set)}" data-st-focus="${esc(key)}"${disabled ? " disabled" : ""}${pending ? ' aria-disabled="true"' : ""}>${esc(pending ? "Working…" : label)}</button>`;
}

function storageFacts(values) {
  return `<dl class="st-facts">${values.filter(([,value]) => value != null && value !== "")
    .map(([label,value]) => `<dt>${label}</dt><dd>${esc(value)}</dd>`).join("")}</dl>`;
}

function storageNetwork(view, primary) {
  const rows = (view.network?.targets || []).filter(target => target.id !== "local");
  const local = (view.network?.targets || []).find(target => target.id === "local") ||
    {id:"local",label:"Local backup disk",kind:"local",available:!view.network?.error};
  return `<section class="ir-panel st-panel" aria-labelledby="st-network-heading">
    <h2 id="st-network-heading">Local and network targets</h2>
    <p>Mount NFS or SMB on the backup server before using it here.</p>
    ${view.network?.error ? `<p class="ir-warn">${esc(view.network.error)}</p>` : ""}
    <ul class="st-network-list">${[local,...rows].map(target => {
      const active = target.id === primary;
      const type = target.id === "local" ? "Local disk" : String(target.kind || "Network mount").toUpperCase();
      return `<li><div><h3>${esc(target.label)}</h3><small>${esc([type,target.path].filter(Boolean).join(" · "))}</small>
        <p class="${target.available ? "ir-good" : "ir-warn"}">${active ? target.available ? "Primary target" : "Primary target unavailable" : target.available ? "Available" : "Unavailable"}</p></div>
        <div class="infra-tools">${storageButton("test","Test",target.id)}${storageButton("primary","Use as primary",target.id,{disabled:active || !target.available})}</div></li>`;
    }).join("")}</ul>
    ${rows.length ? "" : '<p class="st-note">No network mounts are registered.</p>'}
  </section>`;
}

function storageScheduleLabel(profile) {
  const timer = profile.timer || {}, schedule = timer.schedule;
  if (!schedule) return "Manual copies";
  const days = schedule.days.length === 7 ? "Daily" :
    schedule.days.map(day => JOB_DAYS[day-1]?.slice(0,3)).filter(Boolean).join(", ");
  return `${timer.enabled ? "Scheduled" : "Paused"}. ${days}. ${jobScheduleLabel(schedule)}`;
}

function storageSet(profile) {
  const sets = (profile.sets || []).toSorted((a,b) => b.created-a.created || a.id.localeCompare(b.id));
  if (!sets.length) {
    return `<div class="st-sets"><div class="ir-row"><h3>Archive sets</h3>${storageButton("list","Refresh archive sets",profile.id)}</div>
      <p>No archive sets are listed. Refresh to find copies already in this destination.</p></div>`;
  }
  const set = sets.find(point => point.id === STORAGE_UI.selected.get(profile.id)) || sets[0];
  STORAGE_UI.selected.set(profile.id,set.id);
  const [status,color] = STORAGE_SET_STATES[set.status] || ["Status unknown",""];
  const display = point => [storageDate(point.created) || point.id,point.bytes == null ? "" : gb(point.bytes)]
    .filter(Boolean).join(" · ");
  return `<div class="st-sets">
    <div class="ir-row"><h3>Archive sets</h3>${storageButton("list","Refresh archive sets",profile.id)}</div>
    <label class="st-set-picker">Recovery point<select data-st-select="${esc(profile.id)}" data-st-focus="${esc(storageKey("select",profile.id))}">
      ${sets.map(point => `<option value="${esc(point.id)}"${point.id === set.id ? " selected" : ""}>${esc(display(point))}</option>`).join("")}
    </select></label>
    <p class="${color}">${status}</p>
    ${storageFacts([["Set",set.id],["Objects",set.objects],["Staged at",set.destination]])}
    <div class="infra-tools">
      ${storageButton("status","Check status",profile.id,{set:set.id})}
      ${profile.provider === "azure" ? storageButton("rehydrate","Request rehydration",profile.id,{set:set.id,disabled:!["offline","rehydrating"].includes(set.status)}) : ""}
      ${storageButton("stage","Stage restore",profile.id,{set:set.id,disabled:set.status !== "online"})}
    </div>
    ${profile.provider === "azure" && set.status === "offline" ? "<p>Rehydrate this set before staging a restore.</p>" : ""}
  </div>`;
}

function storageProfile(profile, primary) {
  const active = primary === profile.id, timer = profile.timer || {};
  return `<article class="ir-panel st-panel st-profile">
    <div class="ir-row"><div><h3>${esc(profile.name)}</h3><small>${esc(storageProvider(profile.provider))}</small></div>
    ${active ? '<span class="ir-good st-primary-label">Primary target</span>' : ""}</div>
    ${storageFacts([["Account",profile.account],["Container",profile.container],["Prefix",profile.prefix]])}
    <div class="infra-tools">
      ${storageButton("test","Test",profile.id)}
      ${profile.provider === "b2" ? storageButton("primary","Use as primary",profile.id,{disabled:active}) : ""}
      ${storageButton("copy","Copy now",profile.id)}
      ${active ? "" : storageButton("schedule","Edit schedule",profile.id)}
      ${active || timer.enabled ? "" : storageButton("remove","Remove profile",profile.id)}
    </div>
    <div class="st-schedule"><p>${esc(active ? "Copies follow the engine backup schedule." : storageScheduleLabel(profile))}</p>
      ${timer.error ? `<p class="ir-warn">${esc(timer.error)}</p>` : ""}
      ${storageFacts([["Next scheduled copy",timer.enabled ? storageDate(timer.next) : ""],
        ["Last scheduled run",storageDate(timer.last)]])}
      ${profile.last ? `<p class="${profile.last.ok ? "ir-good" : "ir-warn"}">${esc(storageDate(profile.last.time))} ${esc(profile.last.message || (profile.last.ok ? "Completed" : "Failed"))}</p>` : ""}
    </div>
    ${storageSet(profile)}
  </article>`;
}

function renderStorage(d) {
  STORAGE_UI.data = d;
  const root = $("storage-root");
  if (!root) return;
  const modal = [$("ir-dialog"),$("dlg")].find(dialog => dialog?.open);
  if (modal && root.childElementCount) {
    if (STORAGE_UI.modal !== modal) {
      STORAGE_UI.modal = modal;
      modal.addEventListener("close", () => {
        STORAGE_UI.modal = null;
        renderStorage(STORAGE_UI.data);
      }, {once:true});
    }
    return;
  }
  const view = d?.destinations || {}, profiles = view.profiles || [];
  const primary = storagePrimary(view), cloud = profiles.find(profile => profile.id === primary);
  const network = (view.network?.targets || []).find(target => target.id === primary);
  const label = cloud?.name || network?.label || (primary === "local" ? "Local backup disk" : "Unavailable target");
  const active = document.activeElement;
  const focus = root.contains(active) ? active?.dataset.stFocus : null;
  const help = root.querySelector(".st-help")?.open;
  root.classList.add("st-root");
  root.innerHTML = `<div class="infra-top"><div><h1>Storage</h1><p>Choose a primary backup destination and schedule independent archive copies.</p></div>
    ${storageButton("add","Add archive","",{primary:true,disabled:!view.revision || !view.connections?.length})}</div>
    ${view.error ? `<p class="ir-warn st-note" role="status">${esc(view.error)}</p>` : ""}
    ${!view.revision && !view.error ? '<p class="st-note">Storage configuration is unavailable.</p>' : ""}
    <div class="st-layout">
      <div class="st-local">
        <section class="ir-panel st-panel st-current" aria-labelledby="st-primary-heading">
          <h2 id="st-primary-heading">Primary backup destination</h2>
          <p class="st-name">${esc(label)}</p>
          <p>${cloud ? "Engine backups require a verified B2 commit. A complete working copy stays on the backup server's local or network storage."
            : "Engine backups write to this storage. Cloud archive schedules run separately."}</p>
          <p>VM image exports and workstation backup paths are managed separately.</p>
        </section>
        ${storageNetwork(view,primary)}
      </div>
      <section class="st-archives" aria-labelledby="st-archives-heading">
        <h2 id="st-archives-heading">Cloud archive profiles</h2>
        ${profiles.length && !view.connections?.length ? '<p class="st-note">Provision a cloud connection on the backup server before adding another archive.</p>' : ""}
        ${profiles.length ? profiles.map(profile => storageProfile(profile,primary)).join("") :
          `<div class="ir-panel st-panel"><p>${view.connections?.length ? "Add an archive to copy completed engine backups to a cloud destination." : "Provision a Backblaze B2 or Azure connection on the backup server, then refresh."}</p></div>`}
      </section>
    </div>
    <details class="st-help"${help ? " open" : ""}><summary data-st-focus="connection-requirements">Connection requirements</summary>
      <dl class="st-facts">
        <dt>Network storage</dt><dd>Register the mounted NFS or SMB path on the backup server.</dd>
        <dt>Backblaze B2</dt><dd>Bind a backup service credential to the configured bucket and prefix. Enable Object Lock for protected copies.</dd>
        <dt>Azure Blob Archive</dt><dd>Bind a scoped HTTPS container SAS on the backup server. Use an Archive-capable account with active locked retention. Azure restores require rehydration to an online tier before staging.</dd>
      </dl>
    </details>`;
  root.onclick = event => {
    const button = event.target.closest("[data-st-op]");
    if (button && !button.disabled && button.getAttribute("aria-disabled") !== "true") {
      storageClick(button.dataset.stOp,button.dataset.stId,button.dataset.stSet);
    }
  };
  root.onchange = event => {
    const profile = event.target.dataset.stSelect;
    if (profile != null) {
      STORAGE_UI.selected.set(profile,event.target.value);
      renderStorage(STORAGE_UI.data);
    }
  };
  if (focus) {
    const buttons = [...root.querySelectorAll("[data-st-focus]")];
    const next = buttons.find(node => node.dataset.stFocus === focus && !node.disabled) ||
      buttons.find(node => !node.disabled);
    next?.focus({preventScroll:true});
  }
}

function storageTask(revision, op, fields = {}) {
  if (!revision || STORAGE_UI.data?.destinations?.revision !== revision) {
    throw new Error("Storage settings changed. Review the current settings before continuing.");
  }
  return {kind:"destination",task:{op,revision,...fields}};
}

function storageConfirm(action, title, body, label, expected = null) {
  return act(action,title,body,expected,{ok:label});
}

async function storageRead(action, success) {
  const {op,id,set} = action.task;
  const key = storageKey(op,id,set);
  if (STORAGE_UI.pending.has(key)) return;
  STORAGE_UI.pending.add(key);
  renderStorage(STORAGE_UI.data);
  try {
    const result = await runAndWait(action);
    if (result.state !== "ok") throw new Error(result.message || "Storage action failed.");
    toast(op === "test" ? result.message || success : success);
    await load();
  } catch (error) {
    toast(error.message,true);
  } finally {
    STORAGE_UI.pending.delete(key);
    renderStorage(STORAGE_UI.data);
  }
}

function storagePrefix(name) {
  const safe = name.toLowerCase().trim().replace(/[^a-z0-9]+/g,"-").replace(/^-+|-+$/g,"").slice(0,64);
  return `airgap-archives/${safe || "archive"}/`;
}

function storageAdd(view) {
  const connections = view.connections || [];
  irDialog("Add cloud archive",
    '<div class="st-form"><label>Profile name<input id="st-name" type="text" maxlength="80" required></label>' +
    irField("st-connection","Cloud connection",connections.map(c => [c.id,`${c.label} · ${storageProvider(c.provider)}`])) +
    `<label>Archive prefix<input id="st-prefix" type="text" maxlength="240" required value="${storagePrefix("")}"></label>
    <p>Use a separate prefix for this archive. Access credentials are provisioned on the backup server.</p></div>`,
    "Add archive", () => {
      const name = $("st-name").value.trim(), connection = $("st-connection").value;
      const prefix = $("st-prefix").value.trim().replace(/\/$/,"");
      if (!name || !connections.some(entry => entry.id === connection)) throw new Error("Enter a name and choose a provisioned connection.");
      if (!prefix || !/^[a-zA-Z0-9._/-]+$/.test(prefix) ||
          prefix.split("/").some(part => !part || part === "." || part === "..") ||
          prefix === "airgap-store" || prefix.startsWith("airgap-store/")) {
        throw new Error("Choose a separate archive prefix with letters, digits, slashes, dashes, periods or underscores.");
      }
      const action = storageTask(view.revision,"add",{name,connection,prefix:`${prefix}/`});
      return () => storageRead(action,"Archive profile added.");
    });
  let suggested = true;
  $("st-prefix").oninput = () => { suggested = false; };
  $("st-name").oninput = () => { if (suggested) $("st-prefix").value = storagePrefix($("st-name").value); };
}

function storageSchedule(view, profile) {
  const schedule = profile.timer?.schedule;
  irDialog("Edit archive schedule",
    `<div class="st-form"><p>${esc(profile.name)} copies committed engine backups independently of the backup schedule.</p>${jobScheduleFields(profile,false)}</div>`,
    "Review schedule", () => {
      const next = jobReadSchedule();
      const enabled = !!next && $("jb-enabled").checked;
      const action = storageTask(view.revision,"schedule",{id:profile.id,schedule:next,enabled});
      const detail = enabled ? `Enable the archive schedule. ${jobScheduleLabel(next)}. A missed run may start on resume.`
        : next ? "Pause future scheduled copies. An active copy can finish." : "Keep the profile available for manual copies.";
      return () => storageConfirm(action,"Save archive schedule",detail,"Save schedule");
    });
  jobSetValue("jb-timezone",schedule?.zone || "local");
  $("jb-repeat").value = String(schedule?.every_hours || 0);
  const sync = () => {
    const enabled = $("jb-scheduled").checked;
    const fields = $("jb-schedule-fields");
    fields.hidden = !enabled;
    fields.querySelectorAll("input,select").forEach(field => { field.disabled = !enabled; });
  };
  $("jb-scheduled").onchange = sync;
  sync();
}

function storageClick(op, id, setId) {
  const view = STORAGE_UI.data?.destinations;
  if (!view?.revision) return toast("Storage configuration is unavailable.",true);
  const profile = view.profiles?.find(entry => entry.id === id);
  const target = view.network?.targets?.find(entry => entry.id === id);
  const name = profile?.name || target?.label || "Local backup disk";
  const point = profile?.sets?.find(entry => entry.id === setId);
  const action = fields => storageTask(view.revision,op,fields);
  if (op === "add") return storageAdd(view);
  if (op === "schedule" && profile && storagePrimary(view) !== id) return storageSchedule(view,profile);
  if (op === "test") return storageRead(action({id}),"Connection test completed.");
  if (op === "list" && profile) return storageRead(action({id}),"Archive sets refreshed.");
  if (op === "status" && point) return storageRead(action({id,set:setId}),"Archive set status refreshed.");
  if (op === "primary" && storagePrimary(view) !== id && (profile?.provider === "b2" || target?.available || id === "local")) {
    const copy = `Airgap copies and verifies the full store before switching to ${name}. The existing copy stays in place.`;
    const b2 = profile ? " Engine backups require a verified B2 commit, with a full working copy kept on local or network storage." : "";
    return storageConfirm(action({id,confirm:id}),"Change primary backup destination",copy + b2,"Use as primary",name);
  }
  if (op === "copy" && profile) {
    const cost = profile.provider === "azure"
      ? "Each Azure copy creates a full archive set. Storage and later retrieval can incur charges."
      : "This sends stored backup data to B2 and can incur storage and operation charges.";
    return storageConfirm(action({id}),"Copy committed backups",`Copy committed engine backups to ${name}. ${cost}`,"Start copy");
  }
  if (op === "rehydrate" && point && profile.provider === "azure" && ["offline","rehydrating"].includes(point.status)) {
    return storageConfirm(action({id,set:setId}),"Request Azure rehydration",
      `Bring archive set ${setId} online for restore. Retrieval can incur charges. Check the set status before staging.`,"Request rehydration");
  }
  if (op === "stage" && point?.status === "online") {
    return storageConfirm(action({id,set:setId}),"Stage archive for restore",
      `Download and verify archive set ${setId} in a new directory on the backup server. Existing backups stay in place. Download and retrieval charges can apply.`,"Stage restore");
  }
  if (op === "remove" && profile && !profile.timer?.enabled && storagePrimary(view) !== id) {
    return storageConfirm(action({id,confirm:id}),"Remove archive profile",
      `Remove ${name} from the Console. Existing cloud data stays in place.`,"Remove profile",name);
  }
}
