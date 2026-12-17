import fs from "node:fs";

const REQUEST = "20261215T104500-abcdef";
const SCHEDULE = "a".repeat(32);
const REVISION = "b".repeat(32);

export function reportingFixture(file) {
  if (!file) return null;
  const docs = JSON.parse(fs.readFileSync(file,"utf8"));
  const archiveMeta = {
    version:1, id:SCHEDULE+"-"+docs.now, schedule_name:"Saved backup report",
    schedule_id:SCHEDULE, slot:docs.now, generated:docs.now, delivery:"local_only",
  };
  let schedules = [];
  const requests = [];
  function windowReport(report, table, page) {
    return {
      ...report,
      tables:report.tables.map(section=>{
        const selected = section.key === table ? Number(page) : 0;
        return {...section, rows:section.rows.slice(selected*50, selected*50+50), page:selected};
      }),
    };
  }
  return {
    requests,
    useGallery() {
      docs.coverage = docs.gallery_coverage;
    },
    route(url, send) {
      if (!url.pathname.startsWith("/api/reports/")) return false;
      requests.push(url.pathname+url.search);
      const [, , , type, ...rest] = url.pathname.split("/");
      const params = url.searchParams;
      const json = data => send(200,"application/json",JSON.stringify(data));
      if (type === "schedules") {
        json({recipients_enabled:false,retention_days:90,schedules,archives:[archiveMeta],total_archives:1});
        return true;
      }
      if (type === "archive" && rest[0] === archiveMeta.id) {
        if (rest[1] === "print") json(docs.overview);
        else if (rest[1] === "export") send(200,"text/csv","Archived report\r\n");
        else json({meta:archiveMeta,report:windowReport(docs.overview,rest[1],rest[2])});
        return true;
      }
      const kind = params.get("kind") || "overview";
      const key = kind + (params.get("detail") ? "_detail" : kind === "jobs" && params.get("basis") === "engine" ? "_engine" : "");
      const report = docs[key];
      if (!report) {
        send(404,"application/json",JSON.stringify({error:"Report fixture route unavailable"}));
      } else if (type === "preview") json(windowReport(report,rest[0],rest[1]));
      else if (type === "print") json(report);
      else if (type === "export") send(200,"text/csv","Filtered report\r\n");
      else return false;
      return true;
    },
    action(action) {
      if (action.kind !== "report-schedule") return null;
      if (action.task.operation === "remove") {
        schedules = [];
      } else {
        schedules = [{
          id:SCHEDULE, revision:REVISION, spec:action.task.schedule, updated_at:docs.now,
          updated_by:"Reports fixture administrator", last_generated:null, last_error:null,
          next_utc:docs.now+3600,
        }];
      }
      return REQUEST;
    },
    result(id) {
      if (id === REQUEST) return {id,state:"ok",message:"Saved the recurring report schedule."};
    },
  };
}

export async function testReports({check, expect, evaluate, sleep, s, posted}, fixture) {
  if (!fixture) return;
  const until = async condition=>{
    for (let i=0; i<120; i++) {
      if (await evaluate(condition)) return;
      await sleep(50);
    }
    throw new Error("Reports did not reach the expected state: " + condition + " / " + await evaluate('$("report-status").textContent'));
  };

  await check("Reports run filtered views and open safe, pageable detail with CSV and print", async ()=>{
    await evaluate('go("reports")');
    await until('document.getElementById("report-result-title")?.textContent==="Backup operations overview"');
    expect(await evaluate('document.querySelector("#report-document [data-report-section=issues]")?.textContent.includes("Web-host <img src=x>") && !document.querySelector("#report-document img")'), "A workload label was not escaped");
    try {
      for (const width of [1680, 768, 375]) {
        await s("Emulation.setDeviceMetricsOverride",{width,height:900,deviceScaleFactor:1,mobile:width<600});
        const layout = await evaluate(`(() => {
          const rows = document.querySelectorAll("#report-document [data-report-section=issues] th[scope=row]");
          const cell = [...rows].find(th => th.textContent.endsWith("builder.vmx"));
          if (!cell) return null;
          const range = document.createRange();
          range.selectNodeContents(cell);
          const box = cell.getBoundingClientRect();
          const source = cell.nextElementSibling.getBoundingClientRect();
          const inside = [...range.getClientRects()].every(r => r.left >= box.left && r.right <= Math.min(box.right, source.left));
          const status = cell.parentElement.querySelector(".report-badge");
          range.selectNodeContents(status);
          const link = cell.parentElement.querySelector("[data-report-link]");
          const word = link.firstChild;
          const statusFits = range.getClientRects().length===1;
          range.setStart(word, 0);
          range.setEnd(word, word.textContent.indexOf(" "));
          const legible = statusFits && range.getClientRects().length===1 && box.width<innerWidth/2;
          return {inside, legible, fits:document.documentElement.scrollWidth<=innerWidth, width:box.width};
        })()`);
        expect(layout?.inside && layout.legible && layout.fits, `Report cell layout at ${width}px: ${JSON.stringify(layout)}`);
      }
    } finally {
      await s("Emulation.clearDeviceMetricsOverride");
    }
    await evaluate('document.querySelector("#report-document [data-report-section=issues] [data-report-link]").click()');
    await until('document.getElementById("report-result-title")?.textContent.includes("protection detail")');
    expect(await evaluate('document.activeElement.id === "report-result-title" && Boolean(document.querySelector("#report-document [data-report-section=point_evidence] th[scope=col]"))'), "Drilldown focus or accessible table headers are missing");
    await evaluate('document.querySelector("[data-report-back]").click()');
    await until('document.getElementById("report-result-title")?.textContent==="Backup operations overview"');

    await evaluate('const kind=$("report-kind"); kind.value="jobs"; kind.dispatchEvent(new Event("change")); $("report-filter").requestSubmit()');
    await until('document.getElementById("report-result-title")?.textContent==="Job performance"');
    await evaluate('document.querySelector("[data-report-table=sessions][data-report-direction=next]").click()');
    await until('document.querySelector("[data-report-table=sessions][data-report-direction=previous]")?.dataset.reportPage==="0"');

    await evaluate('$("report-basis").value="engine"; $("report-days").value="90"; $("report-filter").requestSubmit()');
    await until('document.querySelector("#report-document .report-chart figcaption")?.textContent.includes("Weekly observed success rate")');
    const url = await evaluate('new URL(document.querySelector("#report-document a[download]").href).searchParams.toString()');
    const selected = new URLSearchParams(url);
    expect(selected.get("days")==="90" && selected.get("basis")==="engine" && selected.get("kind")==="jobs", url);
    await evaluate('window.airgapPrintOriginal=window.print; window.print=()=>{window.airgapPrinted=document.body.classList.contains("printing-airgap-report") && $("report-print-sheet").textContent.includes("Job performance")}; document.querySelector("[data-report-print]").click()');
    try {
      await until('window.airgapPrinted && $("report-print-sheet").hidden');
      expect(fixture.requests.some(url=>url.startsWith("/api/reports/print?") && url.includes("basis=engine")), "Print request did not apply the same filter");
    } finally {
      await evaluate("window.print=window.airgapPrintOriginal");
    }
  });

  await check("Recurring report settings use the Console action and archived exports use the saved report", async ()=>{
    const before = posted.length;
    await evaluate('document.querySelector("[data-report-schedule]").click()');
    await until('$("report-schedule-dialog").open');
    expect(await evaluate('$("report-schedule-notify").disabled && !$("report-schedule-notify").checked'), "Site mail restriction was not presented");
    await evaluate('$("report-schedule-name").value="Weekly protection review"; $("report-schedule-repeat").value="monday"; $("report-schedule-time").value="09:40"; $("report-schedule-form").requestSubmit()');
    await until('!$("report-schedule-dialog").open && $("report-schedule-list").textContent.includes("Weekly protection review")');
    const action = posted[before];
    expect(action.kind==="report-schedule" && action.task.operation==="save" && action.task.schedule.recurrence==="monday" &&
      action.task.schedule.hour===9 && action.task.schedule.minute===40 && !action.task.schedule.notify &&
      action.task.schedule.filter.kind==="jobs" && action.task.schedule.filter.days===90 && action.task.schedule.filter.basis==="engine",
    JSON.stringify(action));
    await evaluate('document.querySelector("[data-report-archive]").click()');
    await until('document.querySelector(".report-archive-label")?.textContent.includes("Saved backup report")');
    expect(await evaluate('document.querySelector("#report-document a[download]").pathname.endsWith("/export") && document.querySelector("#report-document a[download]").pathname.includes("/archive/") && !document.querySelector("#report-document [data-report-link]")'), "Archived report controls used live data");
  });

  await check("Reports fit narrow screens and keep evidence tables keyboard scrollable", async ()=>{
    try {
      await s("Emulation.setDeviceMetricsOverride",{width:375,height:850,deviceScaleFactor:1,mobile:true});
      const layout = await evaluate('({width:document.documentElement.scrollWidth, viewport:innerWidth, scrollable:[...document.querySelectorAll(".report-table-region")].some(el=>el.tabIndex===0 && el.scrollWidth>el.clientWidth)})');
      expect(layout.width<=375 && layout.viewport===375 && layout.scrollable, JSON.stringify(layout));
    } finally {
      await s("Emulation.clearDeviceMetricsOverride");
      await evaluate('go("home")');
    }
  });

  await check("Replica evidence distinguishes an aging point from live placement and links to exact backup evidence", async ()=>{
    await evaluate('go("reports"); $("reports-explore").click(); $("report-kind").value="replicas"; $("report-kind").dispatchEvent(new Event("change")); $("report-filter").requestSubmit()');
    await until('document.querySelector("#report-document [data-report-section=replicas]")?.textContent.includes("West recovery")');
    expect(await evaluate('document.querySelector("#report-document [data-report-section=replicas]").textContent.includes("Overdue")'), "An aging source point was not flagged");
    await evaluate('document.querySelector("#report-document [data-report-section=replicas] [data-report-link]").click()');
    await until('document.activeElement.id==="report-result-title" && $("report-result-title").textContent.includes("replica detail")');
    expect(await evaluate('document.querySelector("#report-document [data-report-section=replica_point] th[scope=col]") && document.querySelector("#report-document [data-report-link]")?.textContent.includes("Workload detail")'), "Replica drilldown does not expose a labelled backup-evidence link");
    await evaluate('go("home")');
  });
}
