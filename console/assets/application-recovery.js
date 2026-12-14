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
  let revision = 0;

  function el(tag, content) {
    const element = document.createElement(tag);
    if (content != null) element.textContent = content;
    return element;
  }

  function clear() {
    ++revision;
    session = undefined;
    box.hidden = true;
    form.hidden = true;
    scroll.hidden = true;
    controls.hidden = true;
    notice.replaceChildren();
    sourceLabel.replaceChildren();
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

  async function actOn(task, live, location = "Operations") {
    const result = await runAndWait({kind:"application-recovery", task}, {active:live, location});
    if (result && result.state !== "ok") throw new Error(result.message || "SQLite recovery failed.");
    return result;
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
    const live = () => session && session.revision === revisionAtStart;
    const revisionAtStart = session.revision;
    const stage = session.stage;
    const table = tableSelect.value;
    busy(true);
    notice.textContent = "Reading records…";
    try {
      const result = await actOn({op:"page",stage,table,search,offset}, live);
      if (!result || !live()) return;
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
    } catch (error) {
      if (live()) notice.textContent = error.message;
    } finally {
      if (live()) busy(false);
    }
  }

  async function open(path) {
    const point = currentSource(D,$("gb-snap").value);
    const disk = $("gb-disk").value;
    if (!point || !disk || GB.source !== guestIdentity(point,disk)) return;
    if (session?.stage || session?.busy) {
      notice.textContent = "Close this workspace before opening another SQLite file.";
      heading.focus();
      return;
    }
    clear();
    const current = ++revision;
    const live = () => revision === current;
    session = {revision:current,selected:new Set()};
    box.hidden = false;
    busy(true);
    sourceLabel.textContent = `${point.label} · ${disk} · ${path}`;
    notice.textContent = "Checking the SQLite database and its sidecar…";
    heading.focus();
    const guest = point.stage
      ? {origin:"vm-export",stage:point.stage,vm:point.vm,point:point.point,disk,path}
      : {origin:"engine",snapshot:point.snapshot,disk,path};
    try {
      const result = await actOn({op:"stage",guest}, live);
      if (!result || !live()) return;
      const data = result.application;
      const expected = point.stage ? {kind:"vm",key:point.vm+"|"+point.point}
        : {kind:"engine",key:point.snapshot};
      if (!data || data.stage !== result.id || !Array.isArray(data.tables)
        || result.recovery_point?.kind !== expected.kind || result.recovery_point?.key !== expected.key) {
        throw new Error("No verified SQLite workspace was returned.");
      }
      session.stage = data.stage;
      sourceLabel.textContent += data.has_wal
        ? ` · WAL included (${data.wal_commits} committed frame groups)`
        : " · Main database only";
      notice.textContent = data.tables.length ? result.message : "No supported tables are available.";
      tableSelect.replaceChildren(...data.tables.map(table => new Option(table, table)));
      form.hidden = !data.tables.length;
    } catch (error) {
      if (live()) notice.textContent = error.message;
    } finally {
      if (live()) busy(false);
    }
    if (live() && session.stage && tableSelect.value) await browse(0, "");
  }

  async function close() {
    if (!session?.stage) return clear();
    const current = session.revision;
    const live = () => revision === current;
    busy(true);
    try {
      await actOn({op:"close",stage:session.stage}, live);
      if (live()) {
        clear();
        $("gb-open").focus();
      }
    } catch (error) {
      if (live()) {
        clear();
        $("gb-status").textContent = error.message;
      }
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
  closeButton.addEventListener("click", close);
  exportButton.addEventListener("click", async () => {
    const current = session.revision;
    const live = () => revision === current;
    busy(true);
    notice.textContent = "Preparing a new SQLite database…";
    try {
      const result = await actOn({op:"export",stage:session.stage,table:tableSelect.value,keys:[...session.selected]}, live);
      if (!result || !live()) return;
      if (result.download !== result.id + ".file") throw new Error("No verified SQLite download was returned.");
      const link = el("a", "Download SQLite database");
      link.href = "/api/download/" + encodeURIComponent(result.id);
      notice.replaceChildren(result.message + " ", link);
      link.focus();
    } catch (error) {
      if (live()) notice.textContent = error.message;
    } finally {
      if (live()) busy(false);
    }
  });

  return {open,clear};
})();

const openApplicationRecovery = appRecovery.open;
const clearApplicationRecovery = appRecovery.clear;
