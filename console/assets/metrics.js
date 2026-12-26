// The Backblaze page (#/backblaze) and the recovery points page (#/points), drawn from the same
// overview as the dashboard: b2meta and backblaze for the first, recovery for the ring and
// per-type figures of the second, with the points themselves from the inventory. Every figure is
// a measurement (measure.rs) whose currency is judged here, against the page's own clock.

// The recovery point types in the colors the timeline key gives them.
const RP_TYPES = [
  { id: "tree", name: "Workstations", color: "#ffb547" },
  { id: "vm", name: "VM images", color: "#9a7bff" },
  { id: "engine", name: "Engine", color: "#3fd8ff" },
  { id: "system", name: "Servers and other systems", color: "#ff9d6b", quiet: true },
  { id: "vcenter", name: "vCenter", color: "#2ef0c0" },
  { id: "repo", name: "Repositories", color: "#5b8cff" },
  { id: "ha", name: "HA config", color: "#ff7ad9" },
  { id: "ca", name: "CA backups", color: "#b6f36b" },
];
const rpColor = (id) => (RP_TYPES.find((x) => x.id === id) || {}).color || "#7f93a8";
const CAPS_URL = "https://secure.backblaze.com/b2_caps_alerts.htm";
const DOCS = [
  ["Caps and alerts are set in the web console", "https://www.backblaze.com/docs/cloud-storage-create-and-manage-caps-and-alerts"],
  ["Usage reports: web console and Partner API only", "https://www.backblaze.com/docs/cloud-storage-use-partner-api-reports"],
  ["b2_authorize_account", "https://www.backblaze.com/apidocs/b2-authorize-account"],
  ["b2_list_buckets", "https://www.backblaze.com/apidocs/b2-list-buckets"],
  ["b2_list_file_versions", "https://www.backblaze.com/apidocs/b2-list-file-versions"],
];
const tb = (b) => (b >= 1e12 ? (b / 1e12).toFixed(2) + " TB" : gb(b));
const n0 = (x) => (x == null ? "-" : Number(x).toLocaleString("en-US"));
const usd = (x) => "$" + x.toFixed(2);
const tag = (cls, t, title) => `<span class="tag ${cls}"${title ? ` title="${esc(title)}"` : ""}>${esc(t)}</span>`;

// A measurement is current when it is known and was read within its own interval, judged at
// d.now, the moment the server served the overview; past d.valid_until the whole view is stale.
const fresh = (m, now) => !!m && m.value != null && m.at != null && now - m.at <= m.every;
// Nothing when current; else stale with when it was read, or unknown with why.
function mTag(m, now) {
  if (fresh(m, now)) return "";
  if (m && m.value != null) return tag("a", "stale", `read ${when(m.at)} by ${m.by}, expected every ${dur(m.every)}${m.why ? "; " + m.why : ""}`);
  return tag("g", "unknown", (m && m.why) || "not read");
}
// The words for a measurement that is not current, for the lists of what a total leaves out.
const mGap = (label, m) => (m && m.value != null ? `${label}: stale, read ${when(m.at)}` : `${label}: unknown (${(m && m.why) || "not read"})`);

// One bucket setting: its value with the key family that read it, or unknown (never off).
function field(m, show, now) {
  if (!m || m.value == null) return tag("g", "unknown", ((m && m.why) || "not read") + ". Unknown is not off.");
  return `${show(m.value)} <span class="calm">via ${esc(m.by)}_*</span> ${mTag(m, now)}`;
}

function bucketCard(b, now) {
  const lock = field(b.object_lock, (v) => (v.enabled ? tag("t", "enabled") + (v.default_mode ? ` default ${esc(v.default_mode)} ${esc(v.default_period)}` : " no default retention") : tag("a", "off")), now);
  const enc = field(b.encryption, (v) => `${esc(v.mode)}${v.algorithm ? " " + esc(v.algorithm) : ""}`, now);
  const life = field(b.lifecycle, (v) =>
    v.length ? v.map((r) => `${r.prefix ? esc(r.prefix) : "every file"}: ${r.days_from_uploading_to_hiding != null ? `hide after ${r.days_from_uploading_to_hiding} d, ` : ""}${r.days_from_hiding_to_deleting != null ? `delete ${r.days_from_hiding_to_deleting} d after hiding` : "hidden kept"}`).join("<br>") : "none: every version is kept",
  now);
  const m = b.usage || {}, u = m.value;
  const use = u
    ? `<div class="use"><div><b>${esc(tb(u.bytes))}</b><span>stored</span></div><div><b>${esc(n0(u.files))}</b><span>files</span></div><div><b>${esc(n0(u.versions))}</b><span>versions</span></div></div>
       <div class="calm">${esc(tb(u.current_bytes))} in current versions, ${esc(tb(Math.max(0, u.bytes - u.current_bytes)))} in older ones; ${esc(n0(u.hidden))} hidden${u.unfinished ? `; large uploads unfinished: ${esc(n0(u.unfinished))} (their parts are not counted)` : ""}. Listed whole by ${esc(m.by)}_* ${esc(when(m.at))} ${mTag(m, now)}${m.why ? ` <span style="color:var(--amber)">${esc(m.why)}</span>` : ""}</div>`
    : `<div class="why" style="font:11px var(--mono);color:var(--amber)">Usage unknown: ${esc(m.why || "no listing yet")}</div>`;
  const access = (kind) => kind === "allPrivate" ? "Private" : kind === "allPublic" ? "Public" : esc(kind);
  const extraKeys = b.keys.filter((k) => b.bucket_type?.value == null || k !== b.bucket_type.by);
  return `<div class="bkt"><h3>${esc(b.name)}</h3><div class="caps">${field(b.bucket_type, access, now)}${extraKeys.map((k) => tag("g", k + "_*", "Other key family that sees this bucket")).join("")}</div>
    ${use}
    <div class="kv">
      <span>Object Lock</span><b>${lock}</b>
      <span>Encryption</span><b>${enc}</b>
      <span>Lifecycle</span><b>${life}</b>
      <span>Replication</span><b>${field(b.replication, (v) => (v.length ? v.map(esc).join("<br>") : "none"), now)}</b>
      <span>CORS rules</span><b>${field(b.cors_rules, (v) => esc(String(v)), now)}</b>
      <span>Bucket info</span><b>${field(b.info, (v) => { const e = Object.entries(v); return e.length ? e.map(([k, x]) => `${esc(k)}=${esc(x)}`).join(", ") : "none"; }, now)}</b>
      <span>Options</span><b>${field(b.options, (v) => (v.length ? v.map(esc).join(", ") : "none"), now)}${b.revision != null ? `; revision ${b.revision}` : ""}</b>
    </div>${b.error ? `<div class="why" style="font:11px var(--mono);color:var(--amber)">${esc(b.error)}</div>` : ""}</div>`;
}

// One line per bucket from the daily samples, and the local store after each engine run, dashed.
// Bucket names and ids come from Backblaze, so they key a Map, never a plain object.
function storageChart(d) {
  const meta = d.b2meta || {};
  const series = new Map();
  for (const s of meta.history || []) {
    const k = s.bucket_id || s.bucket;
    if (!series.has(k)) series.set(k, { name: s.bucket, pts: [] });
    series.get(k).pts.push([s.time, s.bytes]);
  }
  const store = ((d.engine && d.engine.store_sizes) || []).map((x) => [x[0], x[1]]);
  const lines = [...series.values()].map((l, i) => ({ name: l.name, pts: l.pts, color: ["#9a7bff", "#2ef0c0", "#5b8cff", "#ff7ad9"][i % 4], dash: "" }));
  if (store.length) lines.push({ name: "local engine store, after each run", pts: store, color: "#3fd8ff", dash: "4 4" });
  const all = lines.flatMap((l) => l.pts);
  if (!all.length) return { svg: '<div class="calm">No storage reading yet: airgap-b2-metrics records one whole-bucket sample per bucket per day.</div>', note: "" };
  const t0 = Math.min(...all.map((p) => p[0])), t1 = Math.max(...all.map((p) => p[0]));
  const max = Math.max(...all.map((p) => p[1]), 0);
  const W = $("b2-chart").clientWidth || 640, H = 210, L = 78, R = 9, T = 12, B = 29;
  const x = (t) => L + (t0 === t1 ? 0.5 : (t - t0) / (t1 - t0)) * (W - L - R);
  const y = (v) => T + (1 - v / (max || 1)) * (H - T - B);
  const label = 'fill="var(--dim)" font-size="12" font-family="var(--sans)"';
  const size = (n) => n < 1000 ? Math.round(n) + " B" : n >= 1e15 ? (n / 1e15).toFixed(1) + " PB" : tb(n);
  const levels = max >= 4 ? [0, 0.25, 0.5, 0.75, 1] : max ? [0, 1] : [0];
  const grid = levels.map((f) => `<line x1="${L}" x2="${W - R}" y1="${y(max * f)}" y2="${y(max * f)}" stroke="rgba(90,200,255,.15)"/><text x="${L - 7}" y="${y(max * f) + 4}" text-anchor="end" ${label}>${esc(size(max * f))}</text>`).join("");
  const day = (t) => fmtDay.format(new Date(t * 1000));
  const mid = (t0 + t1) / 2;
  const dates = day(t0) === day(t1) ? [[mid, "middle"]] : [[t0, "start"], [t1, "end"]];
  if (W >= 440 && t1 - t0 >= 2 * DAY) dates.splice(1, 0, [mid, "middle"]);
  const ticks = dates.map(([t, anchor]) => `<text x="${x(t)}" y="${H - 8}" text-anchor="${anchor}" ${label}>${esc(day(t))}</text>`).join("");
  const paths = lines.map((l) => {
    l.pts.sort((a, b) => a[0] - b[0]);
    const pts = l.pts.map((p) => `${x(p[0]).toFixed(1)},${y(p[1]).toFixed(1)}`).join(" ");
    const dots = l.pts.length < 40 ? l.pts.map((p) => `<circle cx="${x(p[0]).toFixed(1)}" cy="${y(p[1]).toFixed(1)}" r="2.5" fill="${l.color}"><title>${esc(l.name)} ${esc(tb(p[1]))} ${esc(when(p[0]))}</title></circle>`).join("") : "";
    return `<polyline fill="none" stroke="${l.color}" stroke-width="1.6" stroke-dasharray="${l.dash}" points="${pts}" style="filter:drop-shadow(0 0 4px ${l.color})"/>${dots}`;
  }).join("");
  const key = lines.map((l) => {
    const [time, bytes] = l.pts.at(-1);
    const swatch = l.dash ? `repeating-linear-gradient(90deg,${l.color} 0 4px,transparent 4px 8px)` : l.color;
    return `<li><i style="background:${swatch}"></i><span>${esc(l.name)}</span><strong>${esc(size(bytes))}</strong><small>${esc(at(time))}</small></li>`;
  }).join("");
  const svg = `<svg class="chart" viewBox="0 0 ${W} ${H}" role="img" aria-label="Storage, ${day(t0) === day(t1) ? esc(day(t0)) : esc(day(t0)) + " to " + esc(day(t1))}">${grid}${ticks}${paths}</svg>`;
  return { svg: svg + `<ul class="ckey" aria-label="Latest storage readings">${key}</ul>`, note: `${series.size} bucket${series.size === 1 ? "" : "s"}, one whole-bucket sample a day for 90 days` };
}

function paintStorageChart(d) {
  const ch = storageChart(d);
  $("b2-chart").innerHTML = ch.svg;
  $("b2-chart-r").textContent = ch.note;
}

// Reflow the axes instead of scaling text down with the whole chart.
new ResizeObserver(() => {
  const box = $("b2-chart");
  const svg = box.querySelector("svg");
  if (D && box.clientWidth && svg && box.clientWidth !== svg.viewBox.baseVal.width) paintStorageChart(D);
}).observe($("b2-chart"));

function renderBackblaze(d) {
  renderArchive(d);
  const meta = d.b2meta || {};
  meta.keys = meta.keys || [];
  meta.buckets = meta.buckets || [];
  const now = d.now;
  const read = meta.at != null;
  const current = read && now - meta.at <= meta.every;
  const est = d.backblaze || {};
  const E = d.engine || {};
  const notRead = `not read: ${meta.why || "no reading yet"}`;
  $("b2-sub").innerHTML = read
    ? `Updated ${esc(at(meta.at))} · Hourly from B2 ${current ? "" : tag("a","stale","expected every " + dur(meta.every))}${meta.why ? " "+esc(meta.why):""}`
    : esc(notRead);
  // Whole-bucket listings only: a key limited to a prefix never lists a bucket's total.
  const whole = meta.buckets.filter((b) => b.usage && b.usage.value != null);
  const bytes = whole.reduce((n, b) => n + b.usage.value.bytes, 0);
  const gaps = meta.buckets.filter((b) => !fresh(b.usage, now)).map((b) => mGap(b.name, b.usage));
  $("b2-k-bytes").innerHTML = whole.length ? `${esc(tb(bytes).split(" ")[0])}<small>${esc(tb(bytes).split(" ")[1])}</small>` : "-";
  $("b2-k-bytes-l").innerHTML=n0(whole.reduce((n,b)=>n+b.usage.value.files,0))+" files · "+
    n0(whole.reduce((n,b)=>n+b.usage.value.versions,0))+" versions"+
    (gaps.length?" "+tag("a",gaps.length+" not current",gaps.join("\n")):"");
  const left = est.left_out || [];
  $("b2-k-cost").innerHTML = est.usd_per_month != null ? `${esc(usd(est.usd_per_month))}<small>/ month</small>` : "-";
  $("b2-k-cost-l").textContent=est.usd_per_month!=null
    ? (left.length ? "Partial estimate · "+left.length+" excluded" : "Based on "+tb(est.bytes))
    : "No estimate available";
  $("b2-rates").innerHTML=est.usd_per_month!=null ?
    `<p>${esc(tb(est.bytes))} across ${esc(est.accounts)} account${est.accounts===1?"":"s"}. Each includes ${esc(gb(est.free_bytes))} free. The estimate applies $${esc(est.price_usd_per_tb_month)}/TB-month to the balance.</p>
      <p><a class="dl" href="${esc(est.price_url)}" target="_blank" rel="noopener">Backblaze pricing</a> since ${esc(est.price_since)}, checked ${esc(est.price_read)}. Inputs from ${esc(at(est.inputs_at))}.</p>`:"";
  if (left.length) $("b2-rates").innerHTML+="<p>Excluded from the estimate · "+esc(left.join(", "))+"</p>";
  const okKeys = meta.keys.filter((k) => k.ok).length;
  $("b2-k-keys").innerHTML = !meta.keys.length ? "-" : `${okKeys}<small>of ${meta.keys.length}</small>`;
  const discovery=meta.keys.filter(k=>k.discovery).length;
  $("b2-k-keys-l").textContent=!meta.keys.length ? "No keys reported" :
    (okKeys!==meta.keys.length ? "Sign-in incomplete" : discovery ? "Bucket discovery incomplete" : "Signed in")+
    (current ? "" : " · Last known");
  // The production copy: the newest run the engine recorded as production, from the whole history.
  const offs = E.offsite_runs || [];
  const last = E.offsite_production;
  if (last) {
    const [n, u] = ago(last.started, now);
    $("b2-k-off").innerHTML = `${n}<small>${u}</small>`;
    $("b2-k-off-l").textContent=(last.ok ? "Succeeded" : "Failed")+" · "+n0(last.uploaded)+" objects"+
      (last.uploaded_bytes!=null?" · "+gb(last.uploaded_bytes):"");
    const where=last.bucket+"/"+last.prefix;
    $("b2-k-off-l").title=where;
    $("b2-production").textContent=where+", the production copy · "+at(last.started);
  } else {
    $("b2-k-off").textContent = "-";
    $("b2-k-off-l").textContent="No production run recorded";
    $("b2-k-off-l").removeAttribute("title");
    $("b2-production").textContent="";
  }

  $("b2-buckets").innerHTML = meta.buckets.length ? meta.buckets.map((b) => bucketCard(b, now)).join("") : `<div class="calm">${esc(notRead)}</div>`;

  paintStorageChart(d);

  $("b2-caps").innerHTML = `<div class="stmt">Caps, alerts and usage reports are kept in the Backblaze web console; the B2 API does not expose them. The console shows the closest data it has: storage per bucket over time from its own daily listings, the engine's uploads from its run history, and the API calls the console itself makes.</div>
    <div class="links"><a href="${CAPS_URL}" target="_blank" rel="noopener">Caps &amp; Alerts in the web console</a><a href="https://secure.backblaze.com/" target="_blank" rel="noopener">Web console: Reports, under B2 Cloud Storage</a>${DOCS.map(([t, u]) => `<a href="${esc(u)}" target="_blank" rel="noopener">${esc(t)}</a>`).join("")}</div>`;

  const scopeTag = { production: ["t", "production"], test: ["g", "test subset"], other: ["a", "other destination"], unknown: ["g", "destination not recorded"] };
  $("b2-uploads").innerHTML = offs.length
    ? `<tr><th>Run</th><th>Started</th><th>Result</th><th>Uploaded</th><th>Bytes</th><th>Rate</th><th>Verified</th><th title="objects whose Object Lock retention the run extended">Retention extended</th><th>Pending</th></tr>` +
      offs.map((r) => `<tr><td class="m">${esc(r.run)} ${tag(...(scopeTag[r.scope] || ["g", r.scope]))}<div class="calm" style="font-size:10px">${esc(r.bucket ? r.bucket + "/" + r.prefix : r.prefix)}</div></td><td class="m">${esc(when(r.started))}</td><td><span class="tag ${r.ok ? "t" : r.ok === false ? "x" : "g"}" title="${esc(r.errors ? r.errors + " errors" : "")}">${r.ok ? "ok" : r.ok === false ? `failed, ${r.errors} errors` : "?"}</span></td><td class="m">${esc(n0(r.uploaded))}</td><td class="m">${r.uploaded_bytes != null ? esc(gb(r.uploaded_bytes)) : "-"}</td><td class="m">${r.mb_per_s ? esc(r.mb_per_s.toFixed(1)) + " MB/s" : "-"}</td><td class="m">${esc(n0(r.verified))}</td><td class="m">${esc(n0(r.extended))}</td><td class="m">${esc(n0(r.pending))}</td></tr>`).join("")
    : '<tr><td class="calm">No offsite run recorded in runs.jsonl.</td></tr>';
  $("b2-calls").textContent = read
    ? `The console's own B2 calls: ${meta.calls} in its last reading (authorize, bucket and file listings), once an hour. The image job's rclone listings and uploads are not counted here.`
    : "";

  $("b2-keys").innerHTML = meta.keys.length
    ? meta.keys.map((k) => `<div class="mkready" style="margin:0 0 10px"><div style="display:flex;gap:8px;align-items:center;flex-wrap:wrap"><b style="font:600 13px var(--mono)">${esc(k.label)}_*</b><span class="tag ${k.ok ? "t" : "x"}">${k.ok ? "signed in" : "did not sign in"}</span><span class="calm" style="font-size:11px">for ${esc(k.bucket || "-")}${k.account ? `, account ${esc(k.account)}` : ""}</span></div>
        ${k.error ? `<div class="why" style="font:11px var(--mono);color:var(--amber);margin:6px 0">${esc(k.error)}</div>` : ""}${k.discovery ? `<div class="why" style="font:11px var(--mono);color:var(--amber);margin:6px 0">Bucket discovery failed: ${esc(k.discovery)}</div>` : ""}
        <div class="kv" style="margin-top:8px"><span>Buckets</span><b>${k.allowed_buckets ? k.allowed_buckets.map(esc).join(", ") || "none named" : k.ok ? "every bucket of the account" : "-"}</b>
        <span>Name prefix</span><b>${esc(k.name_prefix || "none")}</b>
        <span>Part sizes</span><b>${k.recommended_part_size ? esc(gb(k.recommended_part_size)) + " recommended, " + (k.absolute_minimum_part_size ? esc(gb(k.absolute_minimum_part_size)) : "unknown") + " minimum" : "-"}</b>
        <span>API</span><b>${esc((k.api_url || "-").replace("https://", ""))}</b>
        <span>S3 endpoint</span><b>${esc((k.s3_api_url || "-").replace("https://", ""))}</b>
        <span>Expires</span><b>${k.expires ? esc(new Date(k.expires * 1000).toISOString().slice(0, 10)) : k.ok ? "never" : "-"}</b></div>
        <div class="caps" style="margin-top:8px">${(k.capabilities || []).map((c) => `<span class="tag g">${esc(c)}</span>`).join("")}</div></div>`).join("")
    : `<div class="calm">${esc(notRead)}</div>`;
}

// ---------- Recovery points ----------

// The arcs and the gaps between them laid out together within the circumference C: each arc's
// minimum and each gap are reserved first, and the rest is shared by fraction, so every arc shows
// and the whole never exceeds the ring.
const ARC_MIN = 3, ARC_GAP = 2;
function ringLayout(arcs, C) {
  const gap = arcs.length > 1 ? ARC_GAP : 0;
  const free = Math.max(0, C - arcs.length * (ARC_MIN + gap));
  let at = 0;
  return arcs.map((a) => {
    const len = ARC_MIN + a.frac * free;
    const r = { id: a.id, frac: a.frac, start: at, len };
    at += len + gap;
    return r;
  });
}

function ringSvg(rv) {
  const C = 2 * Math.PI * 88;
  let out = `<circle cx="110" cy="110" r="88" stroke="rgba(255,255,255,.06)" stroke-width="16" fill="none"/>`;
  for (const a of ringLayout(rv.arcs, C)) {
    const col = rpColor(a.id);
    const t = rv.types.find((x) => x.id === a.id) || {};
    out += `<circle cx="110" cy="110" r="88" stroke="${col}" stroke-width="16" fill="none" stroke-dasharray="${a.len.toFixed(2)} ${C.toFixed(2)}" stroke-dashoffset="${(-a.start).toFixed(2)}" transform="rotate(-90 110 110)" data-arc="${esc(a.id)}"><title>${esc(t.label || a.id)}: ${esc(tb((t.bytes && t.bytes.value) || 0))}, ${(a.frac * 100).toFixed(1)}%</title></circle>`;
  }
  return out;
}

// Both views use the configured report label. The inventory display name can change.
// A journal commit alone identifies no Restore target. Only the paired report supplies one.
function workstationRecoveryPoints(d) {
  const commits = new Map();
  const unavailable = new Set((d.backup_progress?.unavailable || []).map(r => r.host));
  function include(host, points, observed, source) {
    if (!host || typeof host !== "string" || !Array.isArray(points)) return;
    for (const p of points) {
      if (!p?.run || typeof p.run !== "string") continue;
      const id = JSON.stringify([host, p.run]);
      const row = commits.get(id) || {host,run:p.run,reportedAt:-Infinity,rollup:null,sources:new Set()};
      const reportTime = Number.isFinite(observed) ? observed : Number.isFinite(p.time) ? p.time : -Infinity;
      if (reportTime > row.reportedAt || (reportTime === row.reportedAt && !row.rollup)) {
        row.reportedAt = reportTime;
        row.rollup = p.rollup ?? null;
      }
      if (source) row.sources.add(source);
      commits.set(id,row);
    }
  }
  for (const report of d.backup_progress?.workstation_points || []) include(report.host,report.points,report.observed_at);
  for (const source of d.infrastructure?.sources || []) {
    if (source.platform === "server") include(source.report,source.status?.points,source.status?.observed_at,source);
  }
  return [...commits.values()].map(({host,run,rollup,sources}) => {
    const [source] = sources;
    let reason = "";
    if (sources.size > 1) reason = "Multiple sources";
    else if (unavailable.has(host) || (source && source.status.fresh !== true)) reason = "Report stale";
    else if (!source?.id || source.control !== true || source.available === false) reason = "Report only";
    else if (source.status.busy !== false) reason = "Waiting for idle";
    return {host,label:sources.size===1 && source.label || host,run,time:workstationRunTime(run),rollup,bytes:rollup?.bytes ?? null,reason,key:reason ? null : source.id + "|" + run};
  }).sort(newestPointFirst);
}

// Overview counts complete VM images and the full Home Assistant history.
// The table also shows unfinished exports but only the latest config commits.
function recoveryPointCounts(d, workstations=workstationRecoveryPoints(d)) {
  const inv=d.inventory;
  let complete=0, excluded=0;
  for (const vm of inv.b2.vms) {
    for (const point of vm.points) {
      if (point.complete===true) complete++;
      else excluded++;
    }
  }
  const engine=enginePoints(d).length;
  const mirrors=inv.mirrors.groups.reduce((n,g)=>n+g.repos.length,0);
  const history=Math.max(0,inv.ha.count-inv.ha.commits.length);
  const versions=inv.ha.commits.length+history;
  // A connected system counts as what it is.
  const systems=systemPoints(d), of=group=>systems.filter(p=>p.group===group).length;
  const vms=engine+of("vm"), computers=workstations.length+of("computer");
  const other=complete+inv.b2.vcenter.length+mirrors+versions+inv.ca.length+of("other");
  return {engine,workstations:workstations.length,systems:systems.length,vms,computers,complete,excluded,mirrors,versions,history,other,
    total:vms+computers+other};
}

const renderPoints = (() => {
  const date = new Intl.DateTimeFormat("en-CA",{timeZone:TZ,year:"numeric",month:"2-digit",day:"2-digit"});
  const search = $("rp-search"), reset = $("rp-clear"), fold = $("rp-fold");
  const expanded = new Set(), shut = new Set();
  let collapseAll = true;
  let selected = "all", groups = [], total = 0;

  function allPoints(d,workstations) {
    const inv = d.inventory, E = d.engine || {};
    const meta = d.b2meta || { keys: [] };
    const bucketOf = (label) => ((meta.keys || []).find((k) => k.label === label) || {}).bucket;
    const vmBucket = bucketOf("B2_VMIMAGES");
    const inB2 = (path) => (vmBucket ? `B2 ${vmBucket}, ` : "B2, ") + "vmcrypt:" + path;
    const rv = d.recovery || { types: [] };
    const inferred = rv.types.find(t => t.id === "engine")?.count?.value == null;
    const out = [];
    for (const v of inv.b2.vms)
      for (const p of v.points)
        out.push({ type: "vm", time: p.time, title: v.name, sub: p.stamp, size: gb(p.bytes), loc: inB2(`${v.name}/${p.stamp}`), done: vmTransferLabel(p) ? tag("pending", vmTransferLabel(p)) : p.complete ? tag("t", "complete") : p.complete === false ? tag("a", "incomplete", "a file the .ovf names is missing or has no size") : tag("g", "unknown", "B2 could not be read for it"), pt: { vm: v.name, point: p.stamp } });
    const target = bucketOf("B2_AIRGAP");
    for (const p of enginePoints(d))
      out.push({ type: "engine", time: p.time || 0, title: p.vm, sub: p.run, size: "shared", sizeTip: `Snapshots share deduplicated chunks; this run stored ${p.stored_bytes != null ? gb(p.stored_bytes) : "?"} new of ${p.logical_bytes != null ? gb(p.logical_bytes) : "?"}.`, loc: `${E.store?.path || "Engine store"}${target ? ` (B2 target ${target})` : ""}`, done: tag(p.ok === false ? "x" : inferred ? "a" : "t", p.ok === false ? "failed" : inferred ? "in store, inferred" : "in store", inferred ? "The store was not listed; membership comes from the engine's state files." : "") + (p.bootcheck ? " " + tag(p.bootcheck === "pass" ? "t" : p.bootcheck === "fail" ? "x" : "g", "boot " + p.bootcheck) : ""), pt: { snapshot: p.snapshot } });
    for (const p of systemPoints(d))
      out.push({ type:"system", time:p.time || 0, title:p.name, sub:[p.kind,p.address].filter(Boolean).join(" · "), size:gb(p.bytes),
        sizeTip:"The size of the system. Its backups share what did not change.", loc:E.store?.path || "Engine store", done:tag("t","in store"),
        pt:{system:p.snapshot}, open:p.files ? "Open in Restore" : "Open in Inventory" });
    for (const a of inv.b2.vcenter) out.push({ type: "vcenter", time: a.time, title: "vCenter " + (a.version || ""), sub: a.name, size: gb(a.bytes), loc: inB2("vcenter-dr/" + a.name), done: tag("t", "in B2"), pt: { archive: a.name } });
    for (const g of inv.mirrors.groups)
      for (const m of g.repos) out.push({ type: "repo", time: m.fetched || 0, title: m.name, sub: g.key, size: gb(m.stored_bytes), loc: "/srv/git-mirrors/" + m.path, done: tag("t", "mirror", "a bare mirror with every ref; git fsck checks it"), pt: { mirror: m.path } });
    for (const c of inv.ha.commits) out.push({ type: "ha", time: c.time, title: c.rev.slice(0, 8), sub: c.subject, size: "shared", sizeTip: "Versions share one .git.", loc: "/opt/ha-config at " + c.rev.slice(0, 8), done: tag("t", "commit"), pt: { rev: c.rev } });
    for (const c of inv.ca) out.push({ type: "ca", time: c.time || 0, title: c.file, sub: "", size: gb(c.bytes), loc: "/var/backups/ucm/" + c.file, done: tag("t", "file"), pt: { ca: c.file } });
    for (const p of workstations) {
      out.push({type:"tree", time:p.time, title:p.host, sub:p.run,
        size:p.bytes==null ? "Unknown" : `${gb(p.bytes)} referenced`,
        sizeTip:p.bytes==null ? "" : "Recovery points can reference the same stored packs.",
        loc:"Offsite",
        done:tag("t","committed"), pt:p.key ? {tree:p.key} : null, reason:p.reason});
    }
    return out.sort((a, b) => b.time - a.time);
  }

  function capacity(d, workstations) {
    const rv = d.recovery || {types:[], arcs:[]};
    const gaps = [...(rv.left_out || [])];
    if (workstations.length) gaps.push("Workstations: unique stored size unknown. Recovery points can reference the same stored packs.");
    const measured = rv.types.filter(t => t.bytes?.value != null).length;
    const hasBytes = measured && rv.total_bytes != null;
    $("rp-ring").innerHTML = ringSvg(rv);
    $("rp-total").textContent = hasBytes ? tb(rv.total_bytes) : "Unknown";
    const label = $("rp-total-l");
    label.textContent = !hasBytes ? "NOT READ" : gaps.length ? "KNOWN, NOT ALL CURRENT" : "TOTAL STORED";
    label.title = gaps.join("\n");
    $("rp-summary").textContent = gaps.length
      ? `${gaps.length} ${gaps.length===1 ? "type has" : "types have"} stale or missing sizes`
      : measured ? `Storage by type` : "No storage measurements";
    $("rp-legend").innerHTML = gaps.length
      ? `<ul id="rp-gaps">${gaps.map(text => `<li>${esc(text)}</li>`).join("")}</ul>` : "";
    $("rp-types").innerHTML = rv.types.map(t => measurement(t,d.now)).join("");
  }

  function measurement(t, now) {
    const basis = {"script default":["g","script default","the effective value is not recorded"], effective:["t","in effect"], fixed:["g","by design"]};
    const source = m => m?.at != null ? `read ${when(m.at)} by ${m.by}` : m?.why || "not read";
    const size = t.bytes?.value == null ? "size unknown" : tb(t.bytes.value) + (t.shared ? " shared" : "");
    const growth = t.growth_bytes_30d;
    const change = growth == null ? "size change unknown" : (growth < 0 ? "-" : "+") + tb(Math.abs(growth));
    const recent = t.added_points_30d == null ? "unknown" : `${n0(t.added_points_30d)} ${t.added_short}, ${change}`;
    const state = t.state === "ok" ? tag("t","on schedule") : ["warn","bad"].includes(t.state)
      ? tag(t.state === "bad" ? "x" : "a","stale") : t.state === "pending" ? tag("pending","pending") : tag("g","no objective");
    return `<section data-rptype="${esc(t.id)}">
      <h3><span class="swatch" style="background:${rpColor(t.id)}"></span>${esc(t.label)} ${state}</h3>
      <dl>
        <dt>${t.id==="vm" ? "Complete points" : "Points"}</dt><dd>${t.count?.value == null ? "" : n0(t.count.value)} ${mTag(t.count,now)}</dd>
        <dt>Size</dt><dd title="${esc(t.bytes_note)}">${esc(size)} ${t.bytes?.value == null ? "" : mTag(t.bytes,now)}</dd>
        <dt>Oldest</dt><dd>${t.oldest ? esc(when(t.oldest)) : "Unknown"}</dd>
        <dt>Newest</dt><dd>${t.newest ? esc(when(t.newest)) : "Unknown"}</dd>
        <dt>Retention</dt><dd title="${esc(t.retention_note)}">${esc(t.retention)} ${tag(...(basis[t.retention_basis] || ["g","unknown"]))}</dd>
        <dt>30 days</dt><dd title="${esc(t.added_note + ". " + t.growth_note)}">${esc(recent)}</dd>
        <dt>Source</dt><dd title="${esc(t.count?.why)}">${esc(source(t.count))}</dd>
        ${t.stale?.length ? `<dt>Stale</dt><dd>${esc(t.stale.join(", "))}</dd>` : ""}
      </dl>
      <details><summary>How this was measured</summary><p>${esc(t.bytes_note)} (${esc(source(t.bytes))}).</p>
        <p>${esc(t.retention_note)}${t.retention_basis === "script default" ? " The effective value is not recorded." : ""}</p>
        <p>${esc(t.added_note)}. ${esc(t.growth_note)}.</p></details>
    </section>`;
  }

  function pointRow(p) {
    const action = p.pt
      ? `<button type="button" data-pt="${esc(JSON.stringify(p.pt))}" aria-label="${p.open || "Open in Restore"}, ${esc(p.title)} ${esc(p.sub)}">${p.open || "Open in Restore"}</button>`
      : `<span class="rp-reason">${esc(p.reason)}</span>`;
    return `<tr class="rp-point">
      <th scope="row">${esc(p.title)}<small>${esc(p.sub)}</small></th>
      <td data-label="Time (${esc(zoneLong())})">${p.date ? `${esc(p.date)}<time>${esc(p.clock)}</time>` : "Unknown"}</td>
      <td data-label="Size"${p.sizeTip ? ` title="${esc(p.sizeTip)}"` : ""}>${esc(p.size)}</td>
      <td data-label="Location">${esc(p.loc)}</td>
      <td data-label="Status">${p.done}</td>
      <td>${action}</td>
    </tr>`;
  }

  function pointGroup({id,label,rows,badge}) {
    const open = !shut.has(id);
    const limit = selected === "all" && !search.value.trim() && !expanded.has(id) ? 3 : rows.length;
    const shown = open ? rows.slice(0,limit) : [];
    const more = open && rows.length > limit;
    return `<tbody><tr class="grp" data-rpg="${id}"><td colspan="6">
      <button type="button" aria-expanded="${open}">
        <span class="swatch" style="background:${rpColor(id)}"></span>${esc(label)}
        <span>${n0(rows.length)}</span>${badge}
        <span class="rp-group-action">${open ? "Collapse" : "Expand"}</span>
      </button>
    </td></tr>${shown.map(pointRow).join("")}
    ${more ? `<tr><td class="rp-more" colspan="6"><button type="button" data-more="${id}">Show all ${n0(rows.length)} points</button></td></tr>` : ""}</tbody>`;
  }

  function paint() {
    const terms = search.value.toLowerCase().match(/\S+/g) || [];
    const matches = groups.map(g => ({...g, rows:g.rows.filter(p => terms.every(term => p.index.includes(term)))}));
    const visible = matches.filter(g => g.rows.length && (selected === "all" || g.id === selected));
    const n = visible.reduce((a,g) => a + g.rows.length,0);
    const count = n === total ? "Newest first" : n0(n) + " of " + n0(total) + " entries";
    if ($("rp-count").textContent !== count) $("rp-count").textContent = count;
    reset.disabled = !terms.length && selected === "all";
    fold.disabled = !visible.length;
    collapseAll = visible.some(g => !shut.has(g.id));
    fold.textContent = collapseAll ? "Collapse all" : "Expand all";
    const chip = (id,name,n) => `<button type="button" data-rpt="${id}" aria-pressed="${selected===id}">${esc(name)} <span>${n0(n)}</span></button>`;
    $("rp-chips").innerHTML = chip("all","All types",matches.reduce((a,g) => a + g.rows.length,0))
      + matches.map(g => chip(g.id,g.name,g.rows.length)).join("");
    $("rp-table").innerHTML = n
      ? `<thead><tr>${["Point",`Time (${esc(zoneLong())})`,"Size","Location","Status","Action"].map(h => `<th scope="col">${h}</th>`).join("")}</tr></thead>`
        + visible.map(pointGroup).join("")
      : `<tbody><tr><td class="rp-empty">${total ? "No matching points. Try a different search or reset filters." : "No recovery points listed in this inventory."}</td></tr></tbody>`;
  }

  function focusKey(control) {
    if (control.matches("#rp-types summary")) return control.closest("[data-rptype]").dataset.rptype;
    const {pt,rpt,more} = control.dataset;
    if (rpt) return "type-" + rpt;
    if (more) return "more-" + more;
    return pt || control.closest("[data-rpg]")?.dataset.rpg;
  }

  function refresh() {
    irRefreshView($("rp-browser"), focusKey, search, paint);
  }
  search.addEventListener("input", () => {
    shut.clear();
    refresh();
  });
  search.addEventListener("keydown", e => {
    if (e.key === "Escape" && search.value) {
      e.stopPropagation();
      e.preventDefault();
      search.value = "";
      search.dispatchEvent(new Event("input"));
    }
  });
  reset.addEventListener("click", () => {
    selected = "all";
    search.value = "";
    shut.clear();
    expanded.clear();
    search.focus();
    refresh();
  });
  fold.addEventListener("click", () => {
    for (const {id} of groups) {
      if (selected !== "all" && selected !== id) continue;
      if (collapseAll) shut.add(id);
      else {
        shut.delete(id);
        expanded.add(id);
      }
    }
    refresh();
  });
  $("rp-browser").addEventListener("click", e => {
    const group = e.target.closest("[data-rpg]")?.dataset.rpg;
    const chip = e.target.closest("[data-rpt]")?.dataset.rpt;
    const more = e.target.closest("[data-more]")?.dataset.more;
    if (group) {
      if (shut.has(group)) shut.delete(group);
      else shut.add(group);
    } else if (chip) {
      selected = chip;
      shut.delete(chip);
    } else if (more) {
      expanded.add(more);
      e.target.closest("tbody").querySelector(".grp button").focus({preventScroll:true});
    } else return;
    refresh();
  });

  return d => {
    const workstations = workstationRecoveryPoints(d);
    const pts = allPoints(d,workstations);
    total = pts.length;
    const counts = recoveryPointCounts(d,workstations);
    $("rp-older").hidden=!counts.history || !d.inventory.ha.commits.length;
    const summary=[n0(counts.total)+(counts.total===1?" recovery point":" recovery points")];
    if (counts.history || counts.excluded) summary.push(n0(counts.total-counts.history)+" listed here");
    if (counts.history) summary.push(n0(counts.history)+" older Home Assistant "+(counts.history===1?"version":"versions"));
    if (counts.excluded) summary.push(n0(counts.excluded)+(counts.excluded===1?" VM image":" VM images")+" excluded until confirmed complete");
    $("rp-sub").textContent = summary.join(" · ")+". Inventory "+when(d.inventory.generated)+" "+zoneLong()+".";
    const opened = [...$("rp-types").querySelectorAll("details[open]")].map(node => node.closest("[data-rptype]").dataset.rptype);
    irRefreshView($("rp-capacity"), focusKey, $("rp-capacity").querySelector("summary"), () => {
      capacity(d,workstations);
      for (const id of opened) $("rp-types").querySelector(`[data-rptype="${CSS.escape(id)}"] details`)?.setAttribute("open","");
    });
    groups = RP_TYPES.filter(x => !x.quiet || pts.some(p => p.type===x.id)).map(({id,name}) => {
      const measurement = d.recovery?.types.find(t => t.id === id);
      const label = measurement?.label || name;
      const badge = measurement?.count?.value == null && id === "engine"
        ? tag("a","inferred") : measurement ? mTag(measurement.count,d.now) : "";
      const rows = pts.filter(p => p.type === id);
      for (const p of rows) {
        p.date = p.time ? date.format(p.time*1000) : "";
        p.clock = p.time ? fmtHM.format(p.time*1000) : "";
        p.index = [name,label,p.title,p.sub,p.date,p.clock,when(p.time),p.size,p.loc,p.reason,p.done.replace(/<[^>]+>/g," "),...Object.values(p.pt || {})].join(" ").toLowerCase();
      }
      return {id,name,label,badge,rows};
    });
    refresh();
  };
})();
