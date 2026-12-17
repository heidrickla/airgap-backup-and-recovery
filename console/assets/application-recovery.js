const appRecovery = (() => {
  const box = $("application-recovery");
  const heading = $("application-heading");
  const sourceLabel = $("application-source");
  const closeButton = $("application-close");
  const notice = $("application-status");
  const form = $("application-search");
  const tableSelect = $("application-table");
  const termInput = $("application-term");
  const scroll = $("application-scroll");
  const rowTable = $("application-rows");
  const controls = $("application-controls");
  const previous = $("application-prev");
  const next = $("application-next");
  const selectionCount = $("application-selection");
  const clearButton = $("application-clear");
  const exportButton = $("application-export");
  const maxSelection = 25;
  let session;

  function el(tag, content) {
    const element = document.createElement(tag);
    if (content != null) element.textContent = content;
    return element;
  }

  function hide() {
    box.hidden = true;
    form.hidden = true;
    scroll.hidden = true;
    controls.hidden = true;
    notice.replaceChildren();
    rowTable.replaceChildren();
    tableSelect.replaceChildren();
    termInput.value = "";
  }

  function busy(value) {
    if (!session) return;
    session.busy = value;
    for (const control of form.elements) control.disabled = value;
    closeButton.disabled = value;
    previous.disabled = value || !session.page?.offset;
    next.disabled = value || !session.page?.more;
    setSelectionState();
  }

  function setSelectionState() {
    if (!session) return;
    const size = session.selected.size;
    selectionCount.textContent = `${size} selected`;
    clearButton.disabled = session.busy || size === 0;
    exportButton.disabled = session.busy || size === 0;
    for (const input of rowTable.querySelectorAll("input[type=checkbox]")) {
      input.disabled = session.busy || (!input.checked && size >= maxSelection);
    }
  }

  function actOn(task, workspace) {
    workspace.pending = runAndWait({kind:"application-recovery", task}, {
      location:"Operations", onStart:id => {
        workspace.receipt = id;
        if (task.op === "stage") workspace.stage = id;
      }
    }).then(result => {
      workspace.receipt = undefined;
      if (result.state !== "ok") {
        throw new Error(result.message || "SQLite recovery failed.");
      }
      return result;
    });
    return workspace.pending;
  }

  async function display(task, message, render) {
    const workspace = session;
    busy(true);
    notice.textContent = message;
    try {
      const result = await actOn(task, workspace);
      if (!workspace.detached) render(result);
    } catch (error) {
      if (!workspace.detached) notice.textContent = error.message;
    } finally {
      if (!workspace.detached) busy(false);
    }
  }

  function draw(page) {
    const columns = el("tr");
    for (const label of ["Select", ...page.columns]) {
      const th = el("th", label);
      th.scope = "col";
      columns.append(th);
    }
    const head = el("thead");
    head.append(columns);
    const body = el("tbody");
    if (!page.rows.length) {
      const row = el("tr");
      const cell = el("td", "No matching records.");
      cell.colSpan = page.columns.length + 1;
      row.append(cell);
      body.append(row);
    }
    for (const [index, row] of page.rows.entries()) {
      const tr = el("tr");
      const pick = el("td");
      if (row.key) {
        const input = el("input");
        input.type = "checkbox";
        input.checked = session.selected.has(row.key);
        input.setAttribute("aria-label", `Select record ${page.offset + index + 1}`);
        input.addEventListener("change", () => {
          if (input.checked && session.selected.size < maxSelection) session.selected.add(row.key);
          else session.selected.delete(row.key);
          input.checked = session.selected.has(row.key);
          setSelectionState();
        });
        pick.append(input);
      } else {
        pick.append(el("small", "Key too large"));
      }
      tr.append(pick);
      for (const cell of row.cells) {
        const rendered = el("td");
        const sample = cell.storage === "null" ? "NULL"
          : cell.storage === "blob" ? `BLOB · ${cell.length} bytes` : cell.sample + (cell.truncated ? "…" : "");
        rendered.append(el(cell.storage === "text" ? "span" : "code", sample));
        tr.append(rendered);
      }
      body.append(tr);
    }
    rowTable.replaceChildren(head, body);
    scroll.hidden = false;
    controls.hidden = false;
    setSelectionState();
  }

  async function browse(offset, search = session?.search || "") {
    if (!session?.stage || session.busy || !tableSelect.value) return;
    const stage = session.stage;
    const table = tableSelect.value;
    await display({op:"page",stage,table,search,offset}, "Reading records…", result => {
      const data = result.application;
      if (!data || data.stage !== stage || data.table !== table || data.page.offset !== offset) {
        throw new Error("The SQLite page did not match the selected recovery point.");
      }
      session.page = data.page;
      session.search = search;
      draw(data.page);
      notice.textContent = data.page.rows.length
        ? `Records ${offset + 1}–${offset + data.page.rows.length}`
        : "No matching records.";
    });
  }

  async function open(path) {
    const point = currentSource(D,$("gb-snap").value);
    const disk = $("gb-disk").value;
    if (!point || !disk || GB.source !== guestIdentity(point,disk)) return;
    if (session?.stage || session?.busy || session?.detached) {
      toast("Close the current SQLite workspace before opening another.");
      if (!box.hidden) closeButton.focus();
      return;
    }
    hide();
    const workspace = session = {selected:new Set()};
    box.hidden = false;
    sourceLabel.textContent = `${point.label} · ${disk} · ${path}`;
    heading.focus();
    const guest = point.stage
      ? {origin:"vm-export",stage:point.stage,vm:point.vm,point:point.point,disk,path}
      : {origin:"engine",snapshot:point.snapshot,disk,path};
    await display({op:"stage",guest}, "Checking the SQLite database and its sidecar…", result => {
      const data = result.application;
      const expected = point.stage ? {kind:"vm",key:point.vm+"|"+point.point}
        : {kind:"engine",key:point.snapshot};
      if (!data || data.stage !== result.id || result.id !== workspace.stage || !Array.isArray(data.tables)
        || result.recovery_point?.kind !== expected.kind || result.recovery_point?.key !== expected.key) {
        throw new Error("No verified SQLite workspace was returned.");
      }
      sourceLabel.textContent += data.has_wal
        ? ` · WAL included (${data.wal_commits} committed frame groups)`
        : " · Main database only";
      notice.textContent = data.tables.length ? result.message : "No supported tables are available.";
      tableSelect.replaceChildren(...data.tables.map(table => new Option(table, table)));
      form.hidden = !data.tables.length;
    });
    if (!workspace.detached && tableSelect.value) await browse(0, "");
  }

  async function close(focus = false) {
    const workspace = session;
    if (!workspace) return;
    if (!focus) hide();
    if (workspace.closing) return;
    workspace.detached = true;
    workspace.closing = true;
    busy(true);
    notice.textContent = "Closing SQLite workspace…";
    try {
      await workspace.pending?.catch(() => {});
      // An accepted action can still hold or create the workspace after polling fails.
      if (workspace.receipt) await waitForAction(workspace.receipt);
      if (workspace.stage) await actOn({op:"close",stage:workspace.stage}, workspace);
      session = undefined;
      if (focus && !box.hidden) $("gb-open").focus();
      hide();
    } catch (error) {
      workspace.closing = false;
      hide();
      box.hidden = false;
      notice.textContent = error.message;
      closeButton.disabled = false;
    }
  }

  form.addEventListener("submit", event => {
    event.preventDefault();
    browse(0, termInput.value);
  });
  tableSelect.addEventListener("change", () => {
    session.selected.clear();
    session.page = undefined;
    session.search = "";
    termInput.value = "";
    scroll.hidden = true;
    controls.hidden = true;
    browse(0, "");
  });
  previous.addEventListener("click", () => browse(session.page.offset - 25));
  next.addEventListener("click", () => browse(session.page.offset + 25));
  clearButton.addEventListener("click", () => {
    session.selected.clear();
    draw(session.page);
  });
  closeButton.addEventListener("click", () => close(true));
  exportButton.addEventListener("click", () => {
    const task = {op:"export",stage:session.stage,table:tableSelect.value,keys:[...session.selected]};
    display(task, "Preparing a new SQLite database…", result => {
      if (result.download !== result.id + ".file") throw new Error("No verified SQLite download was returned.");
      const link = el("a", "Download SQLite database");
      link.href = "/api/download/" + encodeURIComponent(result.id);
      notice.replaceChildren(result.message + " ", link);
      link.focus();
    });
  });

  return {open,close};
})();

const openApplicationRecovery = appRecovery.open;
const closeApplicationRecovery = appRecovery.close;
