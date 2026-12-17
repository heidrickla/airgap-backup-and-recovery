import fs from "node:fs";

export const applicationFixtureDownload = "20261214T031300-abcdef";

async function applicationScenario(fixture, exported) {
  const saved = { D, route: currentRoute(), W: { ...W, sel: { ...W.sel } }, GB: { ...GB }, runAndWait, waitForAction, load };
  const snapshot = "20261214-010000_recorder";
  const disk = "disk0";
  const file = "/home-assistant_v2.db";
  const queued = "20261214T031200-abcdef";
  const calls = [];
  let release;
  let delay;
  let failClose = false;
  let loseStagePoll = false;
  let failStage = false;
  let resumed;
  let inFlight;
  const lifecycleErrors = [];
  const pause = async (op, options) => {
    if (delay !== op) return true;
    inFlight = op;
    await new Promise(resolve => { release = resolve; });
    inFlight = undefined;
    return !options.active || options.active();
  };
  const until = async (predicate, message) => {
    for (let attempt = 0; attempt < 30; attempt++) {
      if (predicate()) return;
      await new Promise(resolve => setTimeout(resolve, 25));
    }
    throw new Error(message);
  };
  const expect = (condition, message) => { if (!condition) throw new Error(message); };
  const boxes = () => [...$("application-rows").querySelectorAll("input[type=checkbox]")];
  try {
    D = structuredClone(D);
    D.engine.points = [{ vm: "recorder", run: "20261214-010000", time: D.now - 1, in_store: true, disks: [disk,"disk1"], snapshot }];
    W.sel = {};
    load = () => {};
    waitForAction = async id => {
      expect(id === fixture.stage, "The accepted stage receipt was lost after a polling failure");
      resumed = id;
      return {state:"ok", id};
    };
    runAndWait = async (action, options) => {
      calls.push(action);
      const ok = { state: "ok", id: queued, kind: action.kind };
      options.onStart?.(action.task?.op === "stage" ? fixture.stage : queued);
      if (action.kind === "engine-browse") {
        return {
          ...ok, recovery_point: { kind: "engine", key: snapshot },
          listing: { snapshot, disk: action.disk, path: action.path, entries: [{ kind: "f", name: file.slice(1), size: 4096 }] },
        };
      }
      expect(action.kind === "application-recovery", "Unexpected action");
      const task = action.task;
      if (task.op === "stage") {
        if (!await pause("stage", options)) return null;
        if (loseStagePoll) throw new Error("Temporary polling failure");
        if (failStage) return {...ok, state:"failed", message:"Stage interrupted"};
        expect(task.guest.origin === "engine" && task.guest.snapshot === snapshot &&
          task.guest.disk === disk && task.guest.path === file, "Stage lost the selected guest recovery point");
        return {
          ...ok, id: fixture.stage, message: "SQLite is ready", recovery_point: { kind: "engine", key: snapshot },
          application: { stage: fixture.stage, tables: fixture.tables, has_wal: false, wal_commits: 0 },
        };
      }
      expect(task.stage === fixture.stage, "The workspace ID did not carry through");
      if (task.op === "page") {
        expect(task.table === "states", "The table selection did not carry through");
        if (!await pause("page", options)) return null;
        const page = task.search === "sample 31" ? fixture.search : task.offset === 25 ? fixture.second : fixture.first;
        return { ...ok, application: { stage: fixture.stage, table: task.table, page } };
      }
      if (task.op === "export") {
        expect(task.table === "states" && task.keys.length === 2 &&
          task.keys[0] === fixture.first.rows[0].key && task.keys[1] === fixture.search.rows[0].key,
          "Export lost the exact two selected records");
        return { ...ok, id: exported, download: exported + ".file", message: "Two records verified." };
      }
      expect(task.op === "close", "Unexpected recovery request");
      expect(!inFlight, "A workspace was closed while another action was using it");
      if (failClose) {
        failClose = false;
        return { ...ok, state: "failed", message: "Workspace busy; retry close." };
      }
      return ok;
    };

    openGuestFiles(snapshot);
    await readGuest("/");
    $("gb-list").querySelector("[data-gb-records]").click();
    await until(() => boxes().length === 25 && !$("application-next").disabled, "The initial SQLite page did not load");
    expect($("application-source").textContent.includes(file), "The database path is absent");
    expect($("application-rows").textContent.includes("Home <ab-tag>") && !document.querySelector("ab-tag"), "The SQLite text was not displayed literally");
    expect($("application-rows").textContent.includes("BLOB"), "The SQLite BLOB was not marked");
    boxes()[0].click();
    $("application-next").click();
    await until(() => boxes().length === 6 && !$("application-prev").disabled, "Pagination did not reach the next page");
    expect($("application-selection").textContent === "1 selected", "Changing page lost the selection");
    $("application-term").value = "sample 31";
    $("application-search").requestSubmit();
    await until(() => boxes().length === 1 && !boxes()[0].disabled, "Search did not produce the matching record");
    expect($("application-rows").textContent.includes("sample 31"), "Wrong search result");
    boxes()[0].click();
    $("application-export").click();
    await until(() => $("application-status").querySelector("a"), "The verified download did not become available");
    const href = $("application-status").querySelector("a").getAttribute("href");
    expect(href === "/api/download/" + exported, "The new database download path is wrong");
    const download = await fetch(href);
    const header = new TextDecoder().decode((await download.arrayBuffer()).slice(0, 16));
    expect(download.ok && header === "SQLite format 3\0", "The download did not return a SQLite database");
    failClose = true;
    $("application-close").click();
    await until(() => !$("application-recovery").hidden && $("application-status").textContent.includes("retry close") && !$("application-close").disabled, "Failed close lost its retry control")
      .catch(error => lifecycleErrors.push(error.message));
    $("application-close").click();
    await until(() => $("application-recovery").hidden, "Close did not remove the workspace from the page");
    expect(calls.at(-1).task.op === "close", "Close did not send a request");

    for (const op of ["page", "stage"]) {
      delay = op;
      release = undefined;
      const before = calls.filter(action => action.task?.op === "close").length;
      $("gb-list").querySelector("[data-gb-records]").click();
      await until(() => release, "The delayed " + op + " was not requested");
      $("gb-disk").value = "disk1";
      $("gb-disk").dispatchEvent(new Event("change"));
      release();
      await until(() => calls.filter(action => action.task?.op === "close").length === before + 1 && $("application-recovery").hidden, "Changing disks lost the workspace during " + op)
        .catch(error => lifecycleErrors.push(error.message));
      expect(!boxes().length, "An older work page repainted the newly selected disk");
      $("gb-disk").value = disk;
      $("gb-disk").dispatchEvent(new Event("change"));
      await readGuest("/");
    }
    expect(!lifecycleErrors.length, lifecycleErrors.join(". "));
    delay = undefined;
    loseStagePoll = true;
    $("gb-list").querySelector("[data-gb-records]").click();
    await until(() => $("application-status").textContent.includes("Temporary polling failure"), "The polling failure was not reported");
    const beforeRetry = calls.filter(action => action.task?.op === "close").length;
    $("gb-disk").value = "disk1";
    $("gb-disk").dispatchEvent(new Event("change"));
    await until(() => resumed === fixture.stage && calls.filter(action => action.task?.op === "close").length === beforeRetry + 1 && $("application-recovery").hidden, "The accepted workspace was not closed after interrupted polling");
    $("gb-disk").value = disk;
    $("gb-disk").dispatchEvent(new Event("change"));
    await readGuest("/");
    loseStagePoll = false;
    failStage = true;
    $("gb-list").querySelector("[data-gb-records]").click();
    await until(() => $("application-status").textContent.includes("Stage interrupted"), "The interrupted Stage was not reported");
    $("application-close").click();
    await until(() => calls.filter(action => action.task?.op === "close").length === beforeRetry + 2 && $("application-recovery").hidden, "The interrupted Stage lost its accepted workspace ID");
  } finally {
    load = saved.load;
    runAndWait = saved.runAndWait;
    waitForAction = saved.waitForAction;
    D = saved.D;
    Object.assign(W, saved.W);
    clearGuestFiles();
    Object.assign(GB, saved.GB);
    renderTargets(D);
    renderBrowser(D);
    setView(...saved.route);
  }
}

export async function testApplicationRecovery({ check, evaluate, expect, s, posted }) {
  const filename = process.env.AIRGAP_APPLICATION_UI;
  if (!filename) return;
  const fixture = JSON.parse(fs.readFileSync(filename, "utf8"));
  const database = fs.readFileSync(filename.replace(/\.json$/, ".sqlite"));
  await check("Guest SQLite recovery can browse, search, select, export and close an exact recovery point", async () => {
    expect(database.subarray(0, 16).toString() === "SQLite format 3\0", "The fixture contains no verified SQLite database");
    const before = posted.length;
    await s("Emulation.setDeviceMetricsOverride", { width: 375, height: 860, deviceScaleFactor: 1, mobile: true });
    try {
      await evaluate("(" + applicationScenario.toString() + ")(..." + JSON.stringify([fixture, applicationFixtureDownload]) + ")");
      expect(before === posted.length, "A guest action escaped the SQLite fixture");
    } finally {
      await s("Emulation.clearDeviceMetricsOverride");
    }
  });
}
