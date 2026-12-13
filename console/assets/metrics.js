// The Backblaze page (#/backblaze) and the recovery points page (#/points), drawn from the same
// overview as the dashboard: b2meta and backblaze for the first, recovery for the ring and
// per-type figures of the second, with the points themselves from the inventory. Every figure is
// a measurement (measure.rs) whose currency is judged here, against the page's own clock.

// The recovery point types in the colors the timeline key gives them.
const RP_TYPES = [
  { id: "vm", color: "#9a7bff" },
  { id: "engine", color: "#3fd8ff" },
  { id: "vcenter", color: "#2ef0c0" },
  { id: "repo", color: "#5b8cff" },
  { id: "ha", color: "#ff7ad9" },
  { id: "ca", color: "#b6f36b" },
];
const rpColor = (id) => (RP_TYPES.find((x) => x.id === id) || {}).color || "#7f93a8";
const RP = { type: "all", shut: new Set(), seeded: false };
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
  return `${show(m.value)} <span class="calm" style="font-size:10px">via ${esc(m.by)}_*</span> ${mTag(m, now)}`;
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
       <div class="calm" style="font-size:11px">${esc(tb(u.current_bytes))} in current versions, ${esc(tb(Math.max(0, u.bytes - u.current_bytes)))} in older ones; ${esc(n0(u.hidden))} hidden${u.unfinished ? `; large uploads unfinished: ${esc(n0(u.unfinished))} (their parts are not counted)` : ""}. Listed whole by ${esc(m.by)}_* ${esc(when(m.at))} ${mTag(m, now)}${m.why ? ` <span style="color:var(--amber)">${esc(m.why)}</span>` : ""}</div>`
    : `<div class="why" style="font:11px var(--mono);color:var(--amber)">Usage unknown: ${esc(m.why || "no listing yet")}</div>`;
  return `<div class="bkt"><h3>${esc(b.name)} ${field(b.bucket_type, esc, now)}${b.keys.map((k) => tag("g", k + "_*", "the creds.env key family that sees this bucket")).join("")}</h3>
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
  const t0 = Math.min(...all.map((p) => p[0])), t1 = Math.max(...all.map((p) => p[0]), t0 + 86400);
  const max = Math.max(...all.map((p) => p[1]), 1);
  const W = 640, H = 220, L = 58, R = 10, T = 10, B = 26;
  const x = (t) => L + ((t - t0) / (t1 - t0)) * (W - L - R), y = (v) => T + (1 - v / max) * (H - T - B);
  const grid = [0, 0.25, 0.5, 0.75, 1].map((f) => `<line x1="${L}" x2="${W - R}" y1="${y(max * f)}" y2="${y(max * f)}" stroke="rgba(90,200,255,.1)"/><text x="${L - 6}" y="${y(max * f) + 3}" text-anchor="end" fill="#4a5b6d" font-size="10" font-family="monospace">${esc(tb(max * f))}</text>`).join("");
  const ticks = [t0, (t0 + t1) / 2, t1].map((t, i) => `<text x="${x(t)}" y="${H - 8}" text-anchor="${["start", "middle", "end"][i]}" fill="#4a5b6d" font-size="10" font-family="monospace">${esc(fmtDay.format(new Date(t * 1000)))}</text>`).join("");
  const paths = lines.map((l) => {
    const pts = l.pts.map((p) => `${x(p[0]).toFixed(1)},${y(p[1]).toFixed(1)}`).join(" ");
    const dots = l.pts.length < 40 ? l.pts.map((p) => `<circle cx="${x(p[0]).toFixed(1)}" cy="${y(p[1]).toFixed(1)}" r="2.5" fill="${l.color}"><title>${esc(l.name)} ${esc(tb(p[1]))} ${esc(when(p[0]))}</title></circle>`).join("") : "";
    return `<polyline fill="none" stroke="${l.color}" stroke-width="1.6" stroke-dasharray="${l.dash}" points="${pts}" style="filter:drop-shadow(0 0 4px ${l.color})"/>${dots}`;
  }).join("");
  const key = `<div class="ckey">${lines.map((l) => `<span><i style="background:${l.color}${l.dash ? ";background:repeating-linear-gradient(90deg," + l.color + " 0 4px,transparent 4px 8px)" : ""}"></i>${esc(l.name)}</span>`).join("")}</div>`;
  return { svg: `<svg class="chart" viewBox="0 0 ${W} ${H}" role="img" aria-label="Storage over time">${grid}${ticks}${paths}</svg>${key}`, note: `${series.size} bucket${series.size === 1 ? "" : "s"}, one whole-bucket sample a day for 90 days` };
}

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
    ? `read from the B2 API ${esc(when(meta.at))} by airgap-b2-metrics, hourly ${current ? "" : tag("a", "stale", "expected every " + dur(meta.every))}${meta.why ? ` <span style="color:var(--amber)">${esc(meta.why)}</span>` : ""}`
    : esc(notRead);
  // Whole-bucket listings only: a key limited to a prefix never lists a bucket's total.
  const whole = meta.buckets.filter((b) => b.usage && b.usage.value != null);
  const bytes = whole.reduce((n, b) => n + b.usage.value.bytes, 0);
  const gaps = meta.buckets.filter((b) => !fresh(b.usage, now)).map((b) => mGap(b.name, b.usage));
  $("b2-k-bytes").innerHTML = whole.length ? `${esc(tb(bytes).split(" ")[0])}<small>${esc(tb(bytes).split(" ")[1])}</small>` : "-";
  $("b2-k-bytes-l").innerHTML = `${whole.length} of ${meta.buckets.length} bucket${meta.buckets.length === 1 ? "" : "s"} listed whole, ${esc(n0(whole.reduce((n, b) => n + b.usage.value.versions, 0)))} versions of ${esc(n0(whole.reduce((n, b) => n + b.usage.value.files, 0)))} files${gaps.length ? " " + tag("a", gaps.length + " not current", gaps.join("\n")) : ""}`;
  const left = est.left_out || [];
  $("b2-k-cost").innerHTML = est.usd_per_month != null ? `${esc(usd(est.usd_per_month))}<small>/ month</small>` : "-";
  $("b2-k-cost-l").innerHTML =
    est.usd_per_month != null
      ? `An estimate: ${esc(tb(est.bytes))} over ${est.accounts} account${est.accounts === 1 ? "" : "s"}, each past its free ${esc(gb(est.free_bytes))}, at $${est.price_usd_per_tb_month}/TB-month, Backblaze's published pay-as-you-go price since ${esc(est.price_since)} (<a class="dl" href="${esc(est.price_url)}" target="_blank" rel="noopener">pricing</a>, read ${esc(est.price_read)}). Inputs from ${esc(when(est.inputs_at))}${left.length ? `; <span style="color:var(--amber)">leaves out: ${esc(left.join("; "))}</span>` : ""}.`
      : `No estimate: ${esc(left.join("; ") || "nothing was read")}.`;
  const okKeys = meta.keys.filter((k) => k.ok).length;
  $("b2-k-keys").innerHTML = !meta.keys.length ? "-" : `${okKeys}<small>of ${meta.keys.length}</small>`;
  $("b2-k-keys-l").innerHTML = meta.keys.length ? esc(meta.keys.map((k) => `${k.label}_* ${k.ok ? "signed in" : "did not sign in"}${k.discovery ? ", bucket discovery failed" : ""}`).join(", ")) + (current ? "" : " " + tag("a", "stale", "read " + when(meta.at))) : "no key read";
  // The production copy: the newest run the engine recorded as production, from the whole history.
  const offs = E.offsite_runs || [];
  const last = E.offsite_production;
  if (last) {
    const [n, u] = ago(last.started, now);
    $("b2-k-off").innerHTML = `${n}<small>${u}</small>`;
    $("b2-k-off-l").textContent = `${last.ok ? "ok" : "FAILED"}: ${n0(last.uploaded)} objects${last.uploaded_bytes != null ? ", " + gb(last.uploaded_bytes) : ""} uploaded to ${last.bucket}/${last.prefix}, the production copy`;
  } else {
    $("b2-k-off").textContent = "-";
    $("b2-k-off-l").textContent = "no run recorded as the production copy (runs record their destination)";
  }

  $("b2-buckets").innerHTML = meta.buckets.length ? meta.buckets.map((b) => bucketCard(b, now)).join("") : `<div class="calm">${esc(notRead)}</div>`;

  const ch = storageChart(d);
  $("b2-chart").innerHTML = ch.svg;
  $("b2-chart-r").textContent = ch.note;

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
    out += `<circle cx="110" cy="110" r="88" stroke="${col}" stroke-width="16" fill="none" stroke-dasharray="${a.len.toFixed(2)} ${C.toFixed(2)}" stroke-dashoffset="${(-a.start).toFixed(2)}" transform="rotate(-90 110 110)" style="filter:drop-shadow(0 0 5px ${col})" data-arc="${esc(a.id)}"><title>${esc(t.label || a.id)}: ${esc(tb((t.bytes && t.bytes.value) || 0))}, ${(a.frac * 100).toFixed(1)}%</title></circle>`;
  }
  return out + `<circle cx="110" cy="110" r="70" stroke="rgba(63,216,255,.15)" stroke-width="1" fill="none" stroke-dasharray="2 4"/>`;
}

// Every point of every type, newest first: {type, key, time, title, size, shared, loc, done, pt}.
function allPoints(d) {
  const inv = d.inventory, E = d.engine || {};
  const meta = d.b2meta || { keys: [] };
  const bucketOf = (label) => ((meta.keys || []).find((k) => k.label === label) || {}).bucket;
  const vmBucket = bucketOf("B2_VMIMAGES");
  const inB2 = (path) => (vmBucket ? `B2 ${vmBucket}, ` : "B2, ") + "vmcrypt:" + path;
  const rv = d.recovery || { types: [] };
  const inferred = (((rv.types.find((t) => t.id === "engine") || {}).count || {}).value == null);
  const out = [];
  for (const v of inv.b2.vms)
    for (const p of v.points)
      out.push({ type: "vm", time: p.time, title: v.name, sub: p.stamp, size: gb(p.bytes), loc: inB2(`${v.name}/${p.stamp}`), done: p.complete ? tag("t", "complete") : p.complete === false ? tag("a", "incomplete", "a file the .ovf names is missing or has no size") : tag("g", "unknown", "B2 could not be read for it"), pt: { vm: v.name, point: p.stamp } });
  const offBucket = bucketOf("B2_AIRGAP");
  for (const p of enginePoints(d))
    out.push({ type: "engine", time: p.time || 0, title: p.vm, sub: p.run, size: "shared", sizeTip: `Snapshots share deduplicated chunks; this run stored ${p.stored_bytes != null ? gb(p.stored_bytes) : "?"} new of ${p.logical_bytes != null ? gb(p.logical_bytes) : "?"}.`, loc: `store ${(E.store && E.store.path) || "/var/backups/vmimages/airgap-store"}${offBucket ? `; offsite in B2 ${offBucket}` : ""}`, done: tag(p.ok === false ? "x" : inferred ? "a" : "t", p.ok === false ? "failed" : inferred ? "in store, inferred" : "in store", inferred ? "The store was not listed; membership comes from the engine's state files." : "") + (p.bootcheck ? " " + tag(p.bootcheck === "pass" ? "t" : p.bootcheck === "fail" ? "x" : "g", "boot " + p.bootcheck) : ""), pt: { snapshot: p.snapshot } });
  for (const a of inv.b2.vcenter) out.push({ type: "vcenter", time: a.time, title: "vCenter " + (a.version || ""), sub: a.name, size: gb(a.bytes), loc: inB2("vcenter-dr/" + a.name), done: tag("t", "in B2"), pt: { archive: a.name } });
  for (const g of inv.mirrors.groups)
    for (const m of g.repos) out.push({ type: "repo", time: m.fetched || 0, title: m.name, sub: g.key, size: gb(m.stored_bytes), loc: "/srv/git-mirrors/" + m.path, done: tag("t", "mirror", "a bare mirror with every ref; git fsck checks it"), pt: { mirror: m.path } });
  for (const c of inv.ha.commits) out.push({ type: "ha", time: c.time, title: c.rev.slice(0, 8), sub: c.subject, size: "shared", sizeTip: "Versions share one .git.", loc: "/opt/ha-config at " + c.rev.slice(0, 8), done: tag("t", "commit"), pt: { rev: c.rev } });
  for (const c of inv.ca) out.push({ type: "ca", time: c.time || 0, title: c.file, sub: "", size: gb(c.bytes), loc: "/var/backups/ucm/" + c.file, done: tag("t", "file"), pt: { ca: c.file } });
  return out.sort((a, b) => b.time - a.time);
}

function renderPoints(d) {
  const rv = d.recovery || { types: [], arcs: [], total_bytes: 0 };
  const pts = allPoints(d);
  const now = d.now;
  // The total names every size it leaves out or that is not current now.
  const gaps = rv.left_out || [];
  const known = rv.types.filter((t) => t.count && t.count.value != null).length;
  $("rp-sub").innerHTML = `${esc(pts.length)} points across ${known} of ${rv.types.length} types; inventory ${esc(when(d.inventory.generated))}`;
  $("rp-ring").innerHTML = ringSvg(rv);
  $("rp-total").textContent = rv.arcs.length ? tb(rv.total_bytes) : "-";
  const lbl = $("rp-total-l");
  lbl.textContent = !gaps.length ? "TOTAL STORED" : rv.arcs.length ? "KNOWN, NOT ALL CURRENT" : "NOT READ";
  lbl.title = gaps.join("\n");
  const size = (t) => (t.bytes && t.bytes.value != null ? esc(tb(t.bytes.value)) + (t.shared ? " shared" : "") : "size unknown");
  $("rp-legend").innerHTML = rv.types.map((t) => `<div><span class="swatch" style="background:${rpColor(t.id)};box-shadow:0 0 6px ${rpColor(t.id)}"></span><span>${esc(t.label)} ${mTag(t.bytes, now)}</span><span class="calm" style="margin-left:auto;font:11px var(--mono)" title="${esc(t.bytes_note)}">${size(t)}</span></div>`).join("") +
    (gaps.length ? `<div class="calm" style="font-size:11px;color:var(--amber)" id="rp-gaps">The total leaves out or dates: ${esc(gaps.join("; "))}</div>` : "");

  const chip = (t) => {
    if (t.state === "bad" || t.state === "warn") return `<span class="tag ${t.state === "bad" ? "x" : "a"}" title="${esc("outside the objective: " + t.stale.join(", "))}">stale</span>`;
    if (t.state === "ok") return '<span class="tag t">on schedule</span>';
    return '<span class="tag g" title="no objective applies">no objective</span>';
  };
  const growth = (t) => {
    if (t.added_points_30d == null) return "unknown";
    const g = t.growth_bytes_30d;
    const b = g == null ? "size change not known" : (g >= 0 ? "+" : "-") + tb(Math.abs(g));
    return `${t.added_points_30d} ${esc(t.added_short)}, ${esc(b)}`;
  };
  const basis = { "script default": ["g", "script default", "the effective value is not recorded"], effective: ["t", "in effect"], fixed: ["g", "by design"], unknown: ["x", "unknown"] };
  const source = (m) => (m && m.at != null ? `read ${when(m.at)} by ${m.by}` : `unknown: ${(m && m.why) || "not read"}`);
  $("rp-types").innerHTML = rv.types.map((t) => `<div class="vmt" data-rptype="${t.id}" style="border-left:2px solid ${rpColor(t.id)}"><h3><span class="swatch" style="background:${rpColor(t.id)};box-shadow:0 0 6px ${rpColor(t.id)}"></span>${esc(t.label)}${chip(t)}${mTag(t.count, now)}</h3>
      <div class="kv">
        <span>Points</span><b>${t.count.value == null ? "unknown" : t.count.value}</b>
        <span>Size</span><b class="hint" title="${esc(t.bytes_note + "; " + source(t.bytes))}">${t.bytes.value != null ? esc(tb(t.bytes.value)) : "unknown"}${t.shared ? ", shared by every point" : ""} ${mTag(t.bytes, now)}</b>
        <span>Oldest</span><b>${esc(when(t.oldest))}</b>
        <span>Newest</span><b>${esc(when(t.newest))}</b>
        <span>Retention</span><b class="hint" title="${esc(t.retention_note)}">${esc(t.retention)} ${tag(...(basis[t.retention_basis] || ["g", t.retention_basis]))}</b>
        <span>30 days</span><b class="hint" title="${esc(t.added_note + "; " + t.growth_note)}">${growth(t)}</b>
        <span>Source</span><b class="hint" title="${esc(t.count.why)}">${esc(source(t.count))}</b>${t.stale.length ? `
        <span>Stale</span><b class="old">${esc(t.stale.join(", "))}</b>` : ""}
      </div></div>`).join("");

  // Types with many points start folded, so the newest of every type is in reach.
  if (!RP.seeded && pts.length) {
    for (const t of RP_TYPES) if (pts.filter((p) => p.type === t.id).length > 25) RP.shut.add(t.id);
    RP.seeded = true;
  }
  const label = (id) => (rv.types.find((t) => t.id === id) || {}).label || id;
  $("rp-chips").innerHTML = ["all", ...RP_TYPES.map((t) => t.id)].map((id) => {
    const n = id === "all" ? pts.length : pts.filter((p) => p.type === id).length;
    return `<button class="chip${RP.type === id ? " on" : ""}" data-rpt="${id}">${id === "all" ? "All types" : esc(label(id))} ${n}</button>`;
  }).join("");
  const shown = RP.type === "all" ? pts : pts.filter((p) => p.type === RP.type);
  $("rp-count").textContent = `${shown.length} shown, newest first; click a group to fold it`;
  const rows = [];
  for (const t of RP_TYPES) {
    const mine = shown.filter((p) => p.type === t.id);
    if (!mine.length) continue;
    const shut = RP.shut.has(t.id);
    rows.push(`<tr class="grp${shut ? " shut" : ""}" data-rpg="${t.id}"><td colspan="6"><span class="swatch" style="background:${t.color};margin-right:8px;vertical-align:-1px"></span>${esc(label(t.id))} <span style="color:var(--faint);letter-spacing:.04em">${mine.length} ${shut ? "folded" : ""}</span> ${mTag((rv.types.find((x) => x.id === t.id) || {}).count, now)}</td></tr>`);
    if (shut) continue;
    for (const p of mine)
      rows.push(`<tr><td class="m">${esc(when(p.time))}</td><td><b style="font:600 12px var(--mono)">${esc(p.title)}</b><div class="calm" style="font-size:11px;overflow-wrap:anywhere">${esc(p.sub)}</div></td><td class="m${p.sizeTip ? " hint" : ""}"${p.sizeTip ? ` title="${esc(p.sizeTip)}"` : ""}>${esc(p.size)}</td><td class="loc">${esc(p.loc)}</td><td>${p.done}</td><td><button class="g" data-pt="${esc(JSON.stringify(p.pt))}" title="Open this point on the Restore page">Restore</button></td></tr>`);
  }
  $("rp-table").innerHTML = rows.length ? `<tr><th>Time</th><th>Point</th><th>Size</th><th>Location</th><th>Completeness</th><th></th></tr>` + rows.join("") : '<tr><td class="calm">No recovery points of this type.</td></tr>';
}

$("v-points").addEventListener("click", (ev) => {
  const c = ev.target.closest("[data-rpt]");
  if (c) {
    RP.type = c.dataset.rpt;
    if (RP.type !== "all") RP.shut.delete(RP.type);
    renderPoints(D);
    return;
  }
  const g = ev.target.closest("[data-rpg]");
  if (g) {
    const id = g.dataset.rpg;
    if (RP.shut.has(id)) RP.shut.delete(id);
    else RP.shut.add(id);
    renderPoints(D);
  }
});
