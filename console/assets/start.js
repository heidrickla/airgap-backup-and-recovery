// "Back up a system" (#/start): what, where, one button. The server ranks the ways to do it
// (console/src/plan.rs) and this page says its answer in words. A login a person types here
// stays in its input until the running request asks for it, and is wiped once it was sent.

const BU = {
  data:null, error:"",
  system:"", place:"",       // chosen keys
  method:"",                 // a way picked under Change how, else the server decides
  schedule:undefined,        // a time picked here, else the plan's
  plan:null, planError:"",
  run:null,                  // the backup being watched, or the one that just ended
  adding:{system:false,place:false},
  asked:0, loaded:-Infinity, timer:0,
  share:null,                // the server, protocol and user the listed folders came from
  watched:new Set(),         // the connecting steps this page follows, by id
};
const buKey=s=>s.source+"|"+s.object;
const buPost=body=>({method:"POST",headers:{"content-type":"application/json","x-airgap-request":"1"},body:JSON.stringify(body)});
const buSystem=()=>BU.data?.systems.find(s=>buKey(s)===BU.system);
const buDays=["Monday","Tuesday","Wednesday","Thursday","Friday","Saturday","Sunday"];

// Leaves an unchanged region alone, so a refresh never moves focus, scroll or a screen reader.
function buPaint(id, html) {
  const view=$(id);
  if (view.buHtml===html) return;
  view.buHtml=html;
  irRefreshView(view,c=>c.id || c.dataset.bu || (c.name ? c.name+"="+c.value : null),$("bu-title"),()=>{view.innerHTML=html;});
}

async function buLoad() {
  BU.loaded=performance.now();
  try {
    BU.data=await api("/api/start");
    BU.error="";
  } catch (e) {
    BU.error=e.message;
  }
  if (!BU.data) return buRender();
  if (BU.system && !buSystem()) { BU.system=""; BU.method=""; BU.plan=null; }
  if (BU.place && !BU.data.destinations.some(d=>d.id===BU.place)) { BU.place=""; BU.plan=null; }
  // With one place there is nothing to decide.
  if (!BU.place && BU.data.destinations.length===1) BU.place=BU.data.destinations[0].id;
  if (!BU.data.systems.length) BU.adding.system=true;
  if (!BU.data.destinations.length) BU.adding.place=true;
  buRender();
  for (const step of BU.data.open) if (!BU.watched.has(step.id)) buResume(step);
  await buPlan();
}

async function buPlan() {
  clearTimeout(BU.timer);
  const system=buSystem();
  if (!system) return buRender();
  const asked=++BU.asked;
  try {
    const plan=await api("/api/plan?"+new URLSearchParams({
      source:system.source,object:system.object,destination:BU.place,method:BU.method}));
    if (asked!==BU.asked) return;
    BU.plan=plan;
    BU.planError="";
    buFollow(plan);
  } catch (e) {
    if (asked!==BU.asked) return;
    // A backup that is being watched goes on, so one lost answer does not clear the page.
    if (!BU.run) BU.plan=null;
    BU.planError=e.message;
  }
  buRender();
  const copying=BU.run?.copies?.some(c=>c.state==="copying");
  if ((BU.run?.state==="running" || copying) && W.view==="start") BU.timer=setTimeout(buPlan,copying ? 15000 : 5000);
}

// The server knows whether the backup runs, also after a reload or when it began in Jobs.
function buFollow(plan) {
  const run=plan.job?.run;
  if (BU.run && BU.run.system!==BU.system) BU.run=null;
  if (run && ["starting","running"].includes(run.state)) {
    BU.run={system:BU.system,state:"running",started:run.started,stored:run.stored_bytes,batch:run.batch,seen:true};
  } else if (BU.run?.state==="running") {
    // Until the new run has written its first result, the last one is still the old run's.
    if (run && (BU.run.seen || run.batch!==BU.run.before)) {
      BU.run={system:BU.system,state:run.state,message:run.message,finished:run.finished};
      load();
    } else if (performance.now()-BU.run.pressed>90000) {
      BU.run={system:BU.system,state:"failed",message:"The backup did not start. Open Jobs to see why."};
    }
  }
  if (BU.run?.state==="done") BU.run.copies=run?.copies || [];
}

// ---------- words ----------

const buNight=time=>time<"06:00" || time>="20:00";
function buWhen(schedule) {
  if (!schedule) return "Only when you press Back up now.";
  const {days,time,every_hours}=schedule;
  if (every_hours) return `Every ${every_hours===1?"hour":every_hours+" hours"}, starting at ${time}.`;
  if (days.length===7) return `Every ${buNight(time)?"night":"day"} at ${time}.`;
  return `Every ${days.map(d=>buDays[d-1]).join(", ")} at ${time}.`;
}
const buOften=s=>!s ? "off" : s.every_hours || ![1,7].includes(s.days.length) ? "keep" : s.days.length===7 ? "daily" : "weekly";
const buSchedule=()=>BU.schedule===undefined ? BU.plan.schedule : BU.schedule;
function buAbout(seconds) {
  if (seconds<90) return "about a minute";
  if (seconds<5400) return `about ${Math.round(seconds/60)} minutes`;
  return `about ${Math.round(seconds/3600)} hours`;
}
function buSize(bytes) {
  const [unit,name]=bytes>=1e12 ? [1e12,"TB"] : bytes>=1e9 ? [1e9,"GB"] : [1e6,"MB"], n=bytes/unit;
  return `${n<10 ? Math.round(n*10)/10 : Math.round(n)} ${name}`;
}
const buList=items=>items.length<2 ? items.join("") : items.slice(0,-1).join(", ")+" and "+items.at(-1);

// ---------- what and where ----------

function buSystemState(s) {
  // A saved job is a plan. Only a backup that was made and checked counts as one.
  if (s.job) {
    const run=s.job.run;
    return !run ? ["","Set up, no backup yet"] : {done:["ok","Backed up "+when(run.finished)],failed:["warn","Last backup failed"],
      sent:["","Making its backup"]}[run.state] || ["","Backing up now"];
  }
  if (s.in_jobs.length) {
    const named=state=>buList(s.in_jobs.filter(j=>!state || j.state===state).map(j=>`“${j.name}”`));
    return named("done") ? ["ok","Backed up by "+named("done")] : named("failed") ? ["warn","Failed in "+named("failed")] : ["","In "+named()];
  }
  if (s.by_itself) return ["ok","Backs itself up"];
  return s.ready ? ["",""] : ["warn","Needs setup"];
}

function buChoice(name, value, on, title, sub, state, off) {
  const [tone,text]=state;
  return `<label class="bu-row${on?" on":""}${off?" off":""}"><input type="radio" name="${name}" value="${esc(value)}"${on?" checked":""}${off?" disabled":""}>
    <span class="bu-main"><b>${esc(title)}</b>${sub?`<small>${esc(sub)}</small>`:""}</span>${text?`<span class="bu-state ${tone}">${esc(text)}</span>`:""}</label>`;
}

function buSystems() {
  const {systems}=BU.data;
  const query=$("bu-search").value.trim().toLowerCase();
  const found=systems.filter(s=>buKey(s)===BU.system || [s.name,s.kind,s.from,s.address].some(v=>v?.toLowerCase().includes(query)));
  $("bu-search").hidden=systems.length<8;
  $("bu-count").textContent=query ? `${found.length} of ${systems.length} systems` : "";
  if (!systems.length) return "";
  return found.map(s=>buChoice("bu-system",buKey(s),buKey(s)===BU.system,s.name,
    [s.kind,s.from===s.name?"":s.from,s.address===s.name?"":s.address,s.running===false?"switched off":"",s.note].filter(Boolean).join(" · "),buSystemState(s))).join("") ||
    '<p class="bu-hint">Nothing matches. Add the system if it is not in the list.</p>';
}

const BU_PLACE={disk:"Disk in this server",share:"Network share",cloud:"Backblaze B2 or other cloud storage"};
// Only the disk in use has a figure, and it leaves out the room that is always kept free.
function buKept(capacity) {
  const kept=capacity?.volumes?.find(v=>v.role==="primary")?.reserve_bytes;
  return kept ? ` · ${buSize(kept)} is kept free` : "";
}
function buPlaces() {
  return BU.data.destinations.map(d=>buChoice("bu-place",d.id,d.id===BU.place,d.name,
    [d.name===BU_PLACE[d.kind]?"":BU_PLACE[d.kind],d.free_bytes==null?"":buSize(d.free_bytes)+" free for backups"+(d.role==="working"?buKept(D?.destinations?.network?.capacity):""),
      d.beside?`On the same machine as ${d.beside}: if that machine is lost, both are lost`:""].filter(Boolean).join(" · "),
    d.issue ? ["warn","Not reachable"] : d.role==="working" ? ["ok","In use"] : ["",""])).join("");
}

// ---------- the plan ----------

function buScheduleControls() {
  const s=buSchedule(), often=buOften(s);
  const time=s && !s.every_hours ? s.time : "";
  return `<div class="bu-when"><label>How often <select id="bu-often">
      ${option("daily","Every day",often==="daily")}${option("weekly","Once a week",often==="weekly")}
      ${often==="keep"?option("keep","As set in Jobs",true):""}${option("off","Only when I press the button",often==="off")}</select></label>
    ${often==="weekly"?`<label>Day <select id="bu-day">${buDays.map((d,i)=>option(i+1,d,s.days[0]===i+1)).join("")}</select></label>`:""}
    ${["daily","weekly"].includes(often)?`<label>Time <input type="time" id="bu-time" value="${esc(time)}" required></label>`:""}</div>`;
}

function buMethodChoice(m, chosen) {
  const key=[m.source,m.object,m.method].join("|");
  const traits=[m.whole_machine?"Whole machine":m.files?"Files":"",m.changes_only?"Reads only changes after the first time":"Reads everything each time",
    m.lands_elsewhere?"Goes to its own place":""].filter(Boolean).join(" · ");
  return `<label class="bu-row${chosen?" on":""}"><input type="radio" name="bu-method" value="${esc(key)}"${chosen?" checked":""}>
    <span class="bu-main"><b>${esc(m.name)}</b><small>${esc(traits)}</small><small>${esc(m.why)}</small>
    ${m.missing?`<small class="warn">${esc(m.missing)} ${esc(m.fix || "")}</small>`:""}
    <small class="bu-term">Technical name: ${esc(m.term)}</small></span></label>`;
}

function buStep(s) {
  const [tone,word]={done:["ok","Ready"],next:["","Airgap does this"],needed:["warn","Needed first"],note:["","Good to know"]}[s.state];
  return `<li class="${tone}"><b>${word}</b><span>${esc(s.text)}${s.fix?" "+esc(s.fix):""}</span>
    ${s.run==="install"?`<button type="button" id="bu-install"${BU.installing?" disabled":""}>Install</button>`:""}
    ${s.run==="use-copy"?'<button type="button" class="g" id="bu-use-copy">Use this copy</button>':""}</li>`;
}

function buPlanView() {
  const p=BU.plan, system=buSystem();
  if (!system || !BU.place && !p?.method?.lands_elsewhere) {
    return `<p class="bu-hint" id="bu-why">${!system&&!BU.place?"Choose a system and a place, and Airgap shows here what it will do.":
      !system?"Choose what to back up, and Airgap shows here what it will do.":"Choose where the backups go, and Airgap shows here what it will do."}</p>
      <button type="button" class="bu-go" disabled aria-describedby="bu-why">Back up now</button>`;
  }
  if (BU.planError) return `<p class="bu-error" role="alert">${esc(BU.planError)}</p><button type="button" class="g" data-bu="replan">Try again</button>`;
  if (!p) return '<p class="bu-hint" role="status">Working out the best way…</p>';
  const m=p.method, own=m?.install || m?.by_itself;
  const facts=[];
  if (m) {
    facts.push(["How",`<b>${esc(m.name)}.</b> ${esc(m.why)}<small>${esc([m.footprint,m.consistency_text].filter(Boolean).join(" "))}</small>`]);
    facts.push(["Not included",`<ul>${p.not_covered.map(t=>`<li>${esc(t)}</li>`).join("")}</ul>`]);
    facts.push(["Where",esc(m.lands_elsewhere || (p.copies.length>1 ? `First ${p.copies[0]}, then a copy in ${buList(p.copies.slice(1))}.` : p.copies[0]+". That is one copy."))]);
    if (!own) facts.push(["When",`Now. After that: ${esc(buWhen(buSchedule()).replace(/^./,c=>c.toLowerCase()))}${buScheduleControls()}`]);
    facts.push(["Kept",esc(p.keeps)]);
    if (p.estimate) facts.push(["Takes",`The first backup reads up to ${esc(buSize(p.estimate.bytes))}, at most ${esc(buAbout(p.estimate.seconds))}.${m.changes_only?" Later ones read only what changed.":""}`]);
  }
  const last=p.job?.run;
  // What is already in order takes one line. What the person has to do comes first.
  const ready=p.steps.filter(s=>s.state==="done").map(s=>s.text).join(" ");
  const steps=[...p.steps.filter(s=>s.state==="needed"),...(ready?[{state:"done",text:ready}]:[]),...p.steps.filter(s=>["next","note"].includes(s.state) && s.text!==m?.lands_elsewhere)];
  const others=m ? [m,...p.alternatives] : p.alternatives;
  return `${last?.state==="done"?`<p class="bu-hint">Last backup ${esc(when(last.finished))}.</p>`:last?.state==="failed"?`<p class="bu-error">The last backup failed: ${esc(last.message)}</p>`:""}
    <dl class="bu-facts split">${facts.map(([k,v])=>`<div><dt>${k}</dt><dd>${v}</dd></div>`).join("")}</dl>
    <ul class="bu-steps">${steps.map(buStep).join("")}</ul>
    ${others.length>1?`<details id="bu-how"${BU.how?" open":""}><summary>Change how</summary><fieldset><legend class="bu-sr">How to back it up</legend>${others.map(o=>buMethodChoice(o,o===m)).join("")}</fieldset></details>`
      :m?`<details id="bu-how"${BU.how?" open":""}><summary>Details</summary><p class="bu-hint">Technical name: ${esc(m.term)}. This is the only way Airgap knows for this system.</p></details>`:""}
    ${own?"":`<button type="button" class="bu-go" id="bu-go"${p.ready && !BU.starting?"":" disabled"}${p.ready?"":' aria-describedby="bu-blocked"'}>${BU.starting?"Starting…":"Back up now"}</button>
    ${p.ready?"":'<p class="bu-hint" id="bu-blocked">Do what is needed first, then press Back up now.</p>'}`}`;
}

// ---------- during and after ----------

function buRunning() {
  const system=buSystem(), estimate=BU.plan?.estimate, started=BU.run.started;
  const elapsed=started ? Math.max(0,Date.now()/1000-started) : 0;
  const left=estimate ? estimate.seconds-elapsed : null;
  const say=!started ? "Getting ready…" : left==null ? "Airgap cannot tell how long this takes." :
    left>0 ? `At most ${buAbout(left)} left.` : "This takes longer than expected. It is still running.";
  const part=estimate && started ? Math.min(95,Math.round(100*elapsed/estimate.seconds)) : null;
  return `<h2 id="bu-state" tabindex="-1">Backing up ${esc(system?.name)}</h2>
    <progress max="100"${part==null?"":` value="${part}"`} aria-label="Backup progress, estimated"></progress>
    <p>${say}${BU.run.stored?` ${esc(buSize(BU.run.stored))} written so far.`:""}</p>
    <p class="bu-hint">You can close this page. The backup goes on, and the Overview shows it too.</p>`;
}

// A copy is only named as a place once it is there.
function buWhere(p) {
  const copies=BU.run.copies || [];
  const words=copies.map(c=>c.state==="copied" ? (c.locked_until ? `Nobody can delete the copy in ${c.name} before ${arDate(c.locked_until)}.` : "") :
    c.state==="copying" ? `The copy to ${c.name} is being made. You can close this page.` :
    c.state==="absent" ? `${c.name} does not have it. ${c.message}` : `The copy to ${c.name} failed. ${c.message}`);
  const whole=copies.every(c=>c.state==="copied");
  return esc([(whole ? buList(p.copies) : p.copies[0])+".",...words.filter(Boolean)].join(" "));
}

function buFinished() {
  const system=buSystem(), {state,message,finished}=BU.run, p=BU.plan, m=p?.method;
  if (state==="failed") return `<h2 id="bu-state" tabindex="-1">The backup of ${esc(system?.name)} did not finish</h2>
    <p class="bu-error">${esc(message || "Airgap gave no reason. Open Jobs to see the log.")}</p>
    <p class="bu-hint">Nothing that was backed up before is lost.</p>
    <div class="bu-actions"><button type="button" class="bu-go" data-bu="again">Try again</button><a class="bu-link" href="#/jobs">Open Jobs</a></div>`;
  const timer=p?.job;
  const next=timer?.enabled && timerSeconds(timer.next);
  const sent=state==="sent";
  return `<h2 id="bu-state" tabindex="-1">${sent?`${esc(system?.name)} is making its backup`:`${esc(system?.name)} is backed up`}</h2>
    <p>${sent?"It accepted the request and reports back by itself when it is done.":`Finished ${esc(when(finished))}.`}</p>
    <dl class="bu-facts">
      ${m?`<div><dt>Protected</dt><dd>${m.whole_machine?"The whole machine.":m.files?"Its files.":esc(m.name)+"."}${m.whole_machine&&m.files?" You can also get single files back.":""}</dd></div>`:""}
      ${p?`<div><dt>Where</dt><dd>${m?.lands_elsewhere ? esc(m.lands_elsewhere) : buWhere(p)}</dd></div>`:""}
      <div><dt>Next backup</dt><dd>${next?esc(when(next))+". "+esc(buWhen(timer.schedule)):timer?.enabled?esc(buWhen(timer.schedule)):"Only when you press Back up now."}</dd></div>
      ${p?`<div><dt>Not included</dt><dd><ul>${p.not_covered.map(t=>`<li>${esc(t)}</li>`).join("")}</ul></dd></div>`:""}
    </dl>
    ${sent?"":'<p class="bu-hint">A backup is only worth something if you can get your files back. It takes a minute to try.</p>'}
    <div class="bu-actions">${sent?"":`<button type="button" class="bu-go" data-bu="restore">${m?.files?"Try getting a file back":"See what you can get back"}</button>`}
      <button type="button" class="g" data-bu="another">Back up another system</button></div>`;
}

async function buRestore() {
  const m=BU.plan?.method, name=buSystem()?.name;
  if (!m) return go("points");
  if (m.method==="engine") {
    await load();
    // Restore falls back to another system when it does not know this one, so name the backup.
    const point=enginePoints(D).filter(p=>!p.media && p.vm===name).sort(newestPointFirst)[0];
    if (!point) return toast(`The new backup of ${name} is not in the list yet. Try again in a minute.`,true);
    pick("files",point.snapshot,name);
    return go("restore");
  }
  if (m.method==="native") {
    await load();
    const point=ivNativePoints(D).filter(p=>p.server && p.source===m.source).sort((a,b)=>b.time-a.time)[0];
    if (point) {
      pick("files",point.key,point.name);
      return go("restore");
    }
  }
  // Every other backup is opened from its system, where its own ways back are listed.
  IV.scope="";
  IV.selected=m.source+"|"+m.object;
  go("inventory");
}

// ---------- drawing ----------

function buRender() {
  if (W.view!=="start") return;
  const errors=$("bu-error");
  errors.hidden=!BU.error;
  errors.textContent=BU.error ? BU.error+" Refresh the page to try again." : "";
  if (!BU.data) return;
  const watching=!!BU.run && BU.run.system===BU.system;
  $("bu-form").hidden=watching;
  $("bu-now").classList.toggle("wide",watching);
  buPaint("bu-systems",buSystems());
  buPaint("bu-places",buPlaces());
  for (const part of ["system","place"]) {
    const own=buOwn(part);
    buPaint(`bu-own-${part}-list`,own.map(c=>buOwnRow(part,c)).join(""));
    // The answer to a removal stays readable after the last one is gone.
    $(`bu-own-${part}`).hidden=!own.length && !buLine($(`bu-manage-${part}`)).textContent;
    const open=BU.adding[part], empty=!(part==="system" ? BU.data.systems : BU.data.destinations).length;
    $(`bu-add-${part}`).setAttribute("aria-expanded",String(open));
    $(`bu-add-${part}`).hidden=empty;
    $(`bu-new-${part}`).hidden=!open;
  }
  $("bu-now-title").hidden=watching;
  buPaint("bu-plan",watching ? BU.run.state==="running" ? buRunning() : buFinished() : buPlanView());
  // Said once per change. The minutes that pass are on the page for whoever looks.
  const say=!watching ? "" : BU.run.state==="running" ? "The backup is running." : BU.run.state==="failed" ? "The backup did not finish." : "The backup is done.";
  if ($("bu-live").textContent!==say) $("bu-live").textContent=say;
}

function renderStart(d) {
  $("bu-vmware").hidden=!vmNames(d).length;
  // The overview refreshes every 30 seconds. A watched backup has its own timer.
  if (performance.now()-BU.loaded>25000 && BU.run?.state!=="running") buLoad();
  else buRender();
}

async function buStart() {
  const system=buSystem(), m=BU.plan.method, before=BU.plan.job?.run?.batch;
  const time=$("bu-time");
  if (time && !time.reportValidity()) return;
  BU.starting=true;
  buRender();
  try {
    const result=await runAndWait({kind:"protect",source:system.source,object:system.object,
      destination:BU.place || BU.data.destinations[0]?.id || "local",method:[m.source,m.object,m.method].join("|"),
      schedule:buSchedule(),revision:BU.plan.revision});
    if (result.state==="pending-approval") {
      toast("A second administrator has to approve this first. Configuration shows the request.");
    } else if (result.state!=="ok") {
      throw new Error(result.message || "The backup did not start.");
    } else {
      BU.run={system:BU.system,state:"running",started:null,before,pressed:performance.now()};
      BU.schedule=undefined;
      BU.method="";
    }
  } catch (e) {
    BU.run={system:BU.system,state:"failed",message:e.message};
  }
  BU.starting=false;
  buRender();
  $("bu-state")?.focus();
  await buPlan();
}

// ---------- adding a system or a place ----------

const buLine=panel=>panel.querySelector(".bu-line");
const buSay=(panel,words,bad)=>{
  const line=buLine(panel);
  line.textContent=words;
  line.classList.toggle("bu-error",!!bad);
};

// One request that may ask questions while it runs. `login` is what the form had for the first
// one. It is read at that moment and never becomes part of the request itself.
async function buConnect(panel, task, login) {
  const {id}=await api("/api/actions",buPost({action:{kind:"connect",task}}));
  return buWatch(panel,id,login);
}

// Follows a running step to its end. The server alone decides how long a question is open: its
// form goes away when the question does.
async function buWatch(panel, id, login) {
  const url=`/api/actions/${encodeURIComponent(id)}`;
  let form=null, answered="";
  const send=async (question,answer)=>{
    try {
      await api(url+"/secret",buPost({question,...answer}));
    } catch (e) {
      // Refused, and still open. Anything else means that nothing waits for it any more.
      if (e.status===400) throw e;
    }
    answered=question;
    form?.remove();
    form=null;
    buSay(panel,answer.cancel ? "Stopping…" : "Going on…");
  };
  BU.watched.add(id);
  try {
    for (let i=0;i<1000;i++) {
      await sleep(i<5 ? 400 : 1200);
      const result=await api(url), asked=result.awaiting_secret;
      if (form && form.dataset.question!==asked?.id) {
        form.remove();
        form=null;
        buSay(panel,"This question is closed.");
      }
      if (result.state==="ok") return {...result.connect,message:result.message};
      if (result.state==="pending-approval") throw new Error("A second administrator has to allow this on the server first.");
      if (result.state==="failed") throw new Error(result.message || "That did not work.");
      if (!asked) {
        // The first share needs programs installed, which takes longer than anything else here.
        const log=await api(url+"/log").catch(()=>""), step=log.indexOf("Installing what this server needs");
        if (step>=0) buSay(panel,log.slice(step).trim().replaceAll("\n"," "));
      }
      if (!asked || form || asked.id===answered) continue;
      const typed=login?.() || {};
      login=null;
      // What was typed before never answers for an identity the person has not seen.
      if (!asked.identity && asked.fields.every(f=>typed[f.name])) {
        try {
          await send(asked.id,{fields:Object.fromEntries(asked.fields.map(f=>[f.name,typed[f.name]]))});
          continue;
        } catch (e) {
          form=buAsk(panel,asked,typed,send);
          buSay(panel,e.message,true);
        }
      } else form=buAsk(panel,asked,typed,send);
    }
  } finally {
    form?.remove();
    BU.watched.delete(id);
  }
  throw new Error("This takes too long. Operations shows whether it still runs.");
}

// Shows a question: a login the form did not have, such as a private key, or an identity that
// only the person can accept.
function buAsk(panel, asked, typed, send) {
  const form=document.createElement("form"), {identity}=asked;
  form.className="bu-ask";
  form.dataset.question=asked.id;
  form.innerHTML=`<h3>${identity ? "Check this first" : "One more thing"}</h3><p class="bu-hint">${esc(asked.prompt)}</p>
    ${identity ? `<p>${esc(identity.what)}: <code>${esc(identity.fingerprint)}</code></p>` : ""}
    ${asked.fields.map((f,i)=>f.lines ? `<label for="bu-ask-${i}">${esc(f.label)}</label><textarea id="bu-ask-${i}" rows="6" autocomplete="off" autocapitalize="none" spellcheck="false" required></textarea>`
      : buField(`bu-ask-${i}`,esc(f.label),["username","key_id"].includes(f.name) ? 'type="text" autocomplete="off" autocapitalize="none" spellcheck="false" required' : BU_PASSWORD)).join("")}
    <div class="bu-actions"><button type="submit">${identity ? "Yes, continue" : "Continue"}</button><button type="button" class="g" data-bu-stop>Stop</button></div>`;
  buLine(panel).before(form);
  const inputs=asked.fields.map((f,i)=>form.querySelector(`#bu-ask-${i}`));
  asked.fields.forEach((f,i)=>{ inputs[i].value=typed[f.name] || ""; });
  buSay(panel,"");
  // An identity is read before it is accepted, so its button does not get the focus.
  const heading=form.querySelector("h3");
  heading.tabIndex=-1;
  (identity ? heading : inputs.find(i=>!i.value) || inputs[0]).focus();
  const answer=async body=>{
    const buttons=form.querySelectorAll("button");
    buttons.forEach(b=>{b.disabled=true;});
    try {
      await send(asked.id,body);
    } catch (e) {
      buSay(panel,e.message,true);
      buttons.forEach(b=>{b.disabled=false;});
    }
  };
  form.addEventListener("submit",ev=>{
    ev.preventDefault();
    ev.stopPropagation();
    answer({fields:Object.fromEntries(asked.fields.map((f,i)=>[f.name,inputs[i].value])),...(identity && {accept:identity.fingerprint})});
  });
  form.querySelector("[data-bu-stop]").addEventListener("click",()=>answer({cancel:true}));
  return form;
}

// Takes up a step that was running when the page was reloaded, or that began in another window.
async function buResume({id,task}) {
  const {op}=task, own=["remove-system","mark-system","install-program","update-program","remove-program"].includes(op);
  const place=["use-disk","use-share","add-b2"].includes(op), part=place ? "place" : "system";
  // The others ask nothing, or only look something up.
  if (!own && !place && op!=="add-system") return;
  const panel=op==="install-program" ? $("bu-setup") : own ? $("bu-manage-system") : $(place ? "bu-new-place" : "bu-new-system");
  // What a person does or typed here is left alone. The page tries again when it is read again.
  if (panel.dataset.busy || panel.contains(document.activeElement) || [...panel.querySelectorAll("input:not([type=checkbox],[type=radio])")].some(i=>i.value)) return;
  let made;
  if (own) {
    buClear(panel);
    if (op!=="install-program") $("bu-own-system").open=true;
  } else {
    BU.adding[part]=true;
    place ? buOpenPlace() : buOpenSystem();
    buRender();
  }
  const ok=await buStepRun(panel,"Going on with what was started…",async()=>{ made=await buWatch(panel,id); });
  if (!ok) return;
  if (own) { buSay(panel,made.message); await buLoad(); }
  else await buAfterAdding(part,made);
}

const buField=(id,label,attrs="",hint="")=>`<label for="${id}">${label}</label><input id="${id}" ${attrs}${hint?` aria-describedby="${id}-h"`:""}>${hint?`<small id="${id}-h">${hint}</small>`:""}`;
const BU_PASSWORD='type="password" autocomplete="off" required';

// Runs one step of a panel: its buttons wait, its line says what happens, its error says why.
async function buStepRun(panel, text, step) {
  const controls=[...panel.querySelectorAll("button,input,select")].filter(c=>!c.disabled);
  // Values are read before the controls are disabled, and disabled inputs keep them.
  controls.forEach(c=>{c.disabled=true;});
  panel.dataset.busy="1";
  buSay(panel,text);
  try {
    await step(panel);
    return true;
  } catch (e) {
    buSay(panel,e.message,true);
    // Another window may have connected something meanwhile, and the next try needs to know.
    buLoad();
    return false;
  } finally {
    controls.forEach(c=>{c.disabled=false;});
    delete panel.dataset.busy;
    for (const input of panel.querySelectorAll("input[type=password]")) if (input.dataset.used) { input.value=""; delete input.dataset.used; }
  }
}
// Marks the password as used so that it is wiped whatever the answer was.
const buSecret=id=>{ const input=$(id); input.dataset.used="1"; return input.value; };

const BU_VMWARE="Airgap uses this login once, to make an account of its own. That account covers everything on this vCenter server or ESXi host. It can copy machines, add new ones from its copies, and change settings of machines and files on their storage. It cannot start or stop a machine. If this login may not make accounts, Airgap asks before it keeps it, and it never keeps an administrator's.";
const BU_KIND={
  linux:{name:"a Linux server",login:"A login that may use sudo, or root.",
    note:"Airgap uses this login once, to make a limited login of its own. It does not keep yours. If the server has only a short version of the program tar, as Alpine has, Airgap installs the full one with the server's own package manager, and removes it again when you remove the server."},
  vcenter:{name:"a VMware vCenter server",login:"An account that may see and back up the VMs.",
    note:BU_VMWARE},
  esxi:{name:"a VMware ESXi host",login:"An account that may see and back up the VMs.",
    note:BU_VMWARE},
  proxmox:{name:"a Proxmox server",login:"Use root@pam. Another login can list the machines, but not back them up.",
    note:"Airgap uses this login once, to make a limited login of its own. It does not keep yours."},
};

function buOpenSystem() {
  const panel=$("bu-new-system");
  panel.innerHTML=`<form id="bu-look"><h3>Add a system</h3>
    ${buField("bu-address","Address",'type="text" autocomplete="off" autocapitalize="none" spellcheck="false" required',"The name or IP address of a server, or of the VMware or Proxmox server your VMs run on. Airgap finds out what it is.")}
    <button type="submit">Find it</button></form><div id="bu-found"></div><p class="bu-line" role="status"></p>`;
}

function buFound(address, found) {
  $("bu-found").innerHTML=found.map((f,i)=>{
    const kind=BU_KIND[f.kind];
    return `<form class="bu-login" data-kind="${esc(f.kind)}" data-print="${esc(f.fingerprint)}" data-address="${esc(address)}">
      <h3>This is ${esc(kind.name)}</h3>
      <p class="bu-hint">Its identity is <code>${esc(f.fingerprint)}</code>. Airgap remembers it and stops if it ever changes. If somebody gave you this value, compare it now.</p>
      ${buField(`bu-user-${i}`,"User name",'type="text" autocomplete="off" autocapitalize="none" spellcheck="false" required',esc(kind.login))}
      <p class="bu-hint">${esc(kind.note)}</p>
      ${buField(`bu-pass-${i}`,"Password",BU_PASSWORD)}
      <button type="submit">Accept and connect</button></form>`;
  }).join("");
  $("bu-found").querySelector("input")?.focus();
}

async function buAfterAdding(part, made) {
  BU.adding[part]=false;
  // A vCenter without machines leaves the list empty, and the form stays for the next address.
  part==="system" ? buOpenSystem() : buOpenPlace();
  // The overview knows how much of a new disk is kept free.
  await Promise.all([buLoad(),part==="place" && load()]);
  const added=part==="system" ? BU.data.systems.filter(s=>s.connections.includes(made.id)).map(buKey) : BU.data.destinations.filter(d=>d.id===made.id).map(d=>d.id);
  // One entry is what the person just connected. A vCenter brings many, and they choose.
  if (added.length===1) BU[part==="system"?"system":"place"]=added[0];
  const notes=[...(made.notes || []),...(made.warnings || [])];
  $(`bu-said-${part}`).innerHTML=`<p>${esc(made.message)}</p>${notes.length?`<ul>${notes.map(n=>`<li>${esc(n)}</li>`).join("")}</ul>`:""}`;
  buRender();
  const name=part==="system" ? "bu-system" : "bu-place";
  (document.querySelector(`input[name=${name}]:checked,input[name=${name}]`) || $(`bu-new-${part}`).querySelector("input,button")).focus();
  await buPlan();
}

function buOpenPlace(kind) {
  BU.share=null;
  const kinds=[["disk","A disk in this server"],["share","A network share","Windows, a NAS or another server"],["b2","Backblaze B2","Cloud storage"]];
  $("bu-new-place").innerHTML=`<h3>Add a destination</h3><div class="bu-kinds" role="group" aria-label="Kind of destination">
    ${kinds.map(([id,name,sub])=>`<button type="button" class="g" data-bu-kind="${id}" aria-pressed="${id===kind}">${name}${sub?`<small>${sub}</small>`:""}</button>`).join("")}</div>
    <div id="bu-place-form"></div><p class="bu-line" role="status"></p>`;
  const form=$("bu-place-form");
  if (kind==="disk") return buListDisks();
  if (kind==="share") form.innerHTML=`<form id="bu-share">
    ${buField("bu-host","Address",'type="text" autocomplete="off" autocapitalize="none" spellcheck="false" required',"The name or IP address of the NAS or server that shares the folder.")}
    <label for="bu-protocol">Kind of share</label><select id="bu-protocol">${option("smb","Windows or NAS (SMB)",true)}${option("nfs","Linux or NAS (NFS)")}</select>
    <div id="bu-share-login">${buField("bu-share-user","User name",'type="text" autocomplete="off" autocapitalize="none" spellcheck="false" required')}
    ${buField("bu-share-pass","Password",BU_PASSWORD,"Airgap keeps this login on this server, because it signs in for every backup. Only the server itself can read it.")}</div>
    <button type="submit">Find shared folders</button></form><div id="bu-shares"></div>`;
  if (kind==="b2") form.innerHTML=`<form id="bu-b2"><p class="bu-hint">In Backblaze, open Application Keys and make a key that may create buckets and keys. Airgap uses it once, to make a locked bucket and a limited key of its own. It does not keep yours.</p>
    <p class="bu-hint">Copies in Backblaze B2 are locked: nobody, not even Airgap, can delete or change them for at least 30 days. Backblaze bills your account for the space they use.${BU.data.destinations.some(d=>d.role==="working") ? "" : " Airgap also keeps a working copy of the backups on this server."}</p>
    ${buField("bu-bucket","Name for the bucket",'type="text" autocomplete="off" autocapitalize="none" spellcheck="false" required minlength="6" maxlength="63" pattern="[A-Za-z0-9\\-]+"',"Airgap made this one up, because nobody else at Backblaze may use the same name. You can change it.")}
    ${buField("bu-key-id","Key ID",'type="text" autocomplete="off" autocapitalize="none" spellcheck="false" required')}
    ${buField("bu-key","Application key",BU_PASSWORD)}
    <button type="submit">Connect Backblaze B2</button></form>`;
  if (kind==="b2") $("bu-bucket").value="airgap-"+[...crypto.getRandomValues(new Uint8Array(8))].map(b=>b.toString(16).padStart(2,"0")).join("");
}

// What a person called the disk. The label that Airgap gives one it formats says nothing to them.
const buDiskLabel=d=>/^(airgap|ag)-[0-9a-f]{8}$/.test(d.label || "") ? "" : d.label;

async function buListDisks() {
  await buStepRun($("bu-new-place"),"Looking at the disks in this server…",async panel=>{
    const {disks=[]}=await buConnect(panel,{op:"list-disks"});
    BU.disks=disks;
    buSay(panel,"");
    const fit=disks.filter(d=>d.can_use || d.can_format);
    const row=(d,i)=>{
      const off=!d.can_use && !d.can_format;
      return buChoice("bu-disk",i,false,[buDiskLabel(d) || d.model || "Disk",buSize(d.size)].join(", "),
        [d.device,d.free==null?"":buSize(d.free)+" free",d.reason].filter(Boolean).join(" · "),
        off ? ["warn","Cannot be used"] : d.can_use ? ["ok","Keeps what is on it"] : ["","Empty"],off);
    };
    $("bu-place-form").innerHTML=disks.length ? `<form id="bu-disks"><fieldset><legend>Disks in this server</legend>${disks.map(row).join("")}</fieldset>
      <div id="bu-format"></div>${fit.length?'<button type="submit" disabled id="bu-use-disk">Use this disk</button>':'<p class="bu-hint">None of them can be used. Connect another disk, or choose a network share.</p>'}</form>`
      : '<p class="bu-hint">Airgap found no other disk. Connect one, or choose a network share.</p>';
  });
}

const buConfirm=d=>"FORMAT "+d.device.replace(/^\/dev\//,"");
const buPlaceName=(text)=>{
  const taken=new Set(BU.data.destinations.map(d=>d.name.toLowerCase()));
  const base=text.slice(0,58).trim();
  let name=base;
  for (let n=2;taken.has(name.toLowerCase());n++) name=`${base} (${n})`;
  return name;
};
const buRevision=()=>BU.data.revision;

// What a server shares. NFS servers may keep their list to themselves, so there the folder can
// always be typed, and choosing one that was found writes it in the same field.
function buFolders(shares) {
  const nfs=$("bu-protocol").value==="nfs";
  const list=shares.length ? `<fieldset><legend>Shared folders</legend>${shares.map((s,i)=>buChoice("bu-folder",s.name,i===0,s.name,s.comment,["",""])).join("")}</fieldset>` : "";
  $("bu-shares").innerHTML=!nfs && !list ? "" : `<form id="bu-use-share">${list}
    ${nfs ? buField("bu-export","Exported folder",'type="text" autocomplete="off" autocapitalize="none" spellcheck="false" required pattern="/.*"',"Its path as the NAS or server shares it, such as /export/backups. Type it here when Airgap does not find it.") : ""}
    <button type="submit">Use this folder</button></form>`;
  if (nfs && list) $("bu-export").value=shares[0].name;
}

// The folders and the password belong to the server they were asked from, never to the next one.
function buOtherShare() {
  if (!BU.share) return;
  BU.share=null;
  buFolders([]);
  $("bu-share-pass").value="";
  buSay($("bu-new-place"),"");
}

async function buSubmit(form) {
  const place=$("bu-new-place");
  let made;
  if (form.id==="bu-look") {
    $("bu-said-system").replaceChildren();
    const address=$("bu-address").value.trim();
    $("bu-found").replaceChildren();
    let found=[];
    const ok=await buStepRun($("bu-new-system"),"Looking…",async panel=>{
      found=(await buConnect(panel,{op:"look",address})).found || [];
      found=found.filter(f=>BU_KIND[f.kind]);
      if (!found.length) throw new Error(`Nothing at ${address} answers in a way Airgap knows. Check the address, and that the server is on and can be reached from this one.`);
      buSay(panel,"");
    });
    if (ok) buFound(address,found);
    return;
  }
  if (form.classList.contains("bu-login")) {
    const {kind,print,address}=form.dataset, [user,pass]=form.querySelectorAll("input");
    const task={op:"add-system",address,kind,username:user.value.trim(),fingerprint:print,name:address.slice(0,64),revision:buRevision()};
    const ok=await buStepRun($("bu-new-system"),"Connecting…",async panel=>{ made=await buConnect(panel,task,()=>({password:buSecret(pass.id)})); });
    if (ok) await buAfterAdding("system",made); else pass.focus();
    return;
  }
  if (form.id==="bu-disks") {
    const d=BU.disks[Number(form.querySelector("[name=bu-disk]:checked").value)];
    const confirm=d.can_use ? "" : $("bu-confirm").value;
    const task={op:"use-disk",disk:d.device.replace(/^\/dev\//,""),identity:d.identity,format:!d.can_use,confirm,
      name:buPlaceName(buDiskLabel(d) || `${d.model || "Disk"}, ${buSize(d.size)}`),revision:buRevision()};
    if (await buStepRun(place,d.can_use?"Setting up the disk…":"Formatting and setting up the disk…",async panel=>{ made=await buConnect(panel,task); })) await buAfterAdding("place",made);
    return;
  }
  if (form.id==="bu-share") {
    const protocol=$("bu-protocol").value, typed=$("bu-export")?.value;
    buFolders([]);
    if (typed) $("bu-export").value=typed;
    BU.share={address:$("bu-host").value.trim(),protocol,username:protocol==="smb" ? $("bu-share-user").value.trim() : ""};
    await buStepRun(place,"Looking for shared folders…",async panel=>{
      // The password stays typed for the next step, which signs in with it again.
      const {shares=[],warnings=[]}=await buConnect(panel,{op:"list-shares",...BU.share},()=>({password:$("bu-share-pass").value}));
      if (!shares.length) throw new Error(protocol==="nfs" ? "This server lists no folder. Type the exported folder below."
        : "This server shares no folder with that login. Share a folder there, or use another login.");
      buSay(panel,warnings.join(" "));
      buFolders(shares);
    });
    $("bu-shares").querySelector("input")?.focus();
    return;
  }
  if (form.id==="bu-use-share") {
    const nfs=$("bu-protocol").value==="nfs", host=$("bu-host");
    // A folder can be typed before any server was asked.
    if (nfs && !host.reportValidity()) return;
    const folder=nfs ? $("bu-export").value.trim() : form.querySelector("[name=bu-folder]:checked").value;
    const target=nfs ? {address:host.value.trim(),protocol:"nfs",username:""} : BU.share;
    const task={op:"use-share",...target,share:folder,name:buPlaceName(`${folder.replace(/^\/+/,"")} on ${target.address}`),revision:buRevision()};
    if (await buStepRun(place,"Setting up the share…",async panel=>{ made=await buConnect(panel,task,()=>({password:buSecret("bu-share-pass")})); })) await buAfterAdding("place",made);
    return;
  }
  if (form.id==="bu-b2") {
    const task={op:"add-b2",name:buPlaceName("Backblaze B2"),bucket:$("bu-bucket").value.trim(),revision:buRevision()};
    const ok=await buStepRun(place,"Connecting to Backblaze…",async panel=>{ made=await buConnect(panel,task,()=>({key_id:$("bu-key-id").value.trim(),application_key:buSecret("bu-key")})); });
    if (ok) await buAfterAdding("place",made);
  }
}

// ---------- changing and removing what was connected ----------

const buOwn=part=>BU.data.connected[part==="system" ? "systems" : "places"];
const BU_PLATFORM={linux:"Linux server",vcenter:"VMware vCenter",esxi:"VMware ESXi host",proxmox:"Proxmox server"};
function buOwnRow(part, c) {
  const word=c.kind==="linux" ? "Change or remove" : c.instead_of ? "Use its copy or remove" : "Remove";
  return `<li><span class="bu-main"><b>${esc(c.name)}</b><small>${esc([BU_PLATFORM[c.kind] || BU_PLACE[c.kind],c.address===c.name?"":c.address].filter(Boolean).join(" · "))}</small></span>
    <button type="button" class="g" data-bu-own="${esc(c.id)}" data-bu-part="${part}" aria-label="${word} ${esc(c.name)}">${word}</button></li>`;
}

const buClear=panel=>{ [...panel.children].forEach(c=>{ if (c!==buLine(panel)) c.remove(); }); buSay(panel,""); };

function buManage(part, id) {
  const c=buOwn(part).find(c=>c.id===id), panel=$(`bu-manage-${part}`);
  buClear(panel);
  if (!c) return;
  // A job that Back up made for this system alone goes with it. Any other one comes first.
  const jobs=c.jobs || [], along=jobs.length===1 && jobs[0].only_this ? jobs[0] : null, blocked=jobs.length>0 && !along;
  const what=part==="system" ? "Airgap takes off the access it made there. If it needs a login for that, it asks for one and does not keep it. The backups are kept." :
    c.kind==="cloud" ? "Airgap stops copying to it and forgets its key. The copies already there stay, and the provider still bills them." : "Airgap stops using it. The backups on it stay there.";
  const body=document.createElement("div");
  // Offered only while the first place cannot be used, and before Remove, which would lose the way back.
  const spare=c.instead_of ? `<form class="bu-remove" data-part="${part}" data-id="${esc(id)}">
      <p class="bu-hint">${esc(c.instead_of)} cannot be used right now. If it only needs to be switched on or connected, do that instead. If it is gone for good, Airgap can go on with the copy on ${esc(c.name)}: you restore from it, and new backups go there.${c.uncopied?` ${c.uncopied===1?"1 backup was":c.uncopied+" backups were"} not copied yet and will be missing.`:""} Nothing on ${esc(c.instead_of)} is changed.</p>
      ${c.open?`<p class="bu-hint">${esc(c.open)}</p>`:""}
      ${buField("bu-use-copy-name",`Type <code>${esc(c.name)}</code> to confirm`,'type="text" autocomplete="off" autocapitalize="none" spellcheck="false" required')}
      <button type="submit" value="use-copy">Use the copy on ${esc(c.name)}</button></form>` : "";
  body.innerHTML=`<h3>${esc(c.name)}</h3>${spare}
    ${c.kind!=="linux"?"":`<label class="bu-check"><input type="checkbox" id="bu-away" data-id="${esc(id)}"${c.often_off?" checked":""}${c.program?" disabled":""}> This computer is often off or away</label>
      <small>${c.program?"Airgap's backup program is on this computer and starts backups by itself. Remove the program before you change this.":"Airgap then offers to put its backup program on it, which starts backups by itself whenever the computer is on."}</small>`}
    ${c.program?`<button type="button" class="g" data-bu-update="${esc(id)}">Update the program</button>`:""}
    ${blocked?`<p class="bu-hint">${esc(c.name)} cannot be removed yet, because ${jobs.length===1?"a job uses":"jobs use"} it. Open ${jobs.length===1?"the job, and remove it or take":"each job, and remove it or take"} the system out of it. Backups already made are kept.</p>
      <div class="bu-actions">${jobs.map(j=>`<button type="button" class="g" data-bu-job="${esc(j.id)}">Open “${esc(j.name)}”</button>`).join("")}</div>`:""}
    ${spare?`<details class="bu-own"><summary>Remove ${esc(c.name)} instead</summary>`:""}
    ${blocked && !c.program?"":`<form class="bu-remove" data-part="${part}" data-id="${esc(id)}" data-job="${esc(along?.id || "")}"><p class="bu-hint">${blocked?"Airgap takes only its program off. The backups are kept.":what}</p>
      ${along?`<p class="bu-hint">The job “${esc(along.name)}” backs up only this system. It is stopped and deleted in the same step. Its backups stay.${esc(jobUncopied(jobTeam()?.jobs?.find(j=>j.id===along.id)))}</p>`:""}
      ${buField(`bu-remove-${part}`,`Type <code>${esc(c.name)}</code> to confirm`,'type="text" autocomplete="off" autocapitalize="none" spellcheck="false" required')}
      ${c.program?'<button type="submit" class="g" value="remove-program">Remove only the program</button>':""}
      ${blocked?"":`<button type="submit" class="d" value="${part==="system" ? "remove-system" : "remove-destination"}">Remove ${esc(c.name)}${along?" and its job":""}</button>`}</form>`}
    ${spare?"</details>":""}`;
  buLine(panel).before(body);
  body.querySelector(":is(input,button):enabled").focus();
}

// Runs one change and leaves the server's own words on the page, since they can say what is left
// to do.
async function buChange(panel, text, task) {
  let made;
  if (!await buStepRun(panel,text,async()=>{ made=await buConnect(panel,{...task,revision:buRevision()}); })) return false;
  buClear(panel);
  buSay(panel,made.message);
  buLine(panel).tabIndex=-1;
  buLine(panel).focus();
  await buLoad();
  return true;
}

async function buRemove(form, op) {
  const {part,id}=form.dataset, panel=$(`bu-manage-${part}`), name=buOwn(part).find(c=>c.id===id)?.name;
  const confirm=form.querySelector("input").value;
  if (confirm!==name) return buSay(panel,`Type ${name} to confirm.`,true);
  const {job}=form.dataset;
  await buChange(panel,op==="use-copy" ? "Checking the copy…" : "Removing…",{op,id,confirm,...(job && op==="remove-system" && {job})});
}

async function buInstall() {
  const panel=$("bu-setup"), system=buSystem();
  const c=buOwn("system").find(c=>system.connections.includes(c.id));
  if (!c) return buSay(panel,"This computer is no longer connected. Add it again.",true);
  BU.installing=true;
  buRender();
  await buChange(panel,"Asking the computer…",{op:"install-program",id:c.id,destination:BU.place});
  BU.installing=false;
  buRender();
}

// ---------- events ----------

function buSetSchedule(change) {
  const now=buSchedule() || {days:[1,2,3,4,5,6,7],time:"02:00",zone:"local",every_hours:0};
  BU.schedule=change({...now});
  buRender();
}

$("v-start").addEventListener("change",ev=>{
  const {name,value,id}=ev.target;
  if (name==="bu-system") { BU.system=value; BU.method=""; BU.schedule=undefined; BU.plan=null; BU.how=false; if (!BU.installing) buSay($("bu-setup"),""); buRender(); buPlan(); }
  else if (name==="bu-place") { BU.place=value; buRender(); buPlan(); }
  else if (name==="bu-method") { BU.method=value; buPlan(); }
  else if (id==="bu-often") buSetSchedule(s=>value==="off" ? null : value==="keep" ? undefined : {...s,every_hours:0,days:value==="daily"?[1,2,3,4,5,6,7]:[7]});
  else if (id==="bu-away") {
    const {checked,dataset}=ev.target, box=ev.target;
    buChange($("bu-manage-system"),"Saving…",{op:"mark-system",id:dataset.id,often_off:checked}).then(ok=>{ if (!ok) box.checked=!checked; });
  }
  else if (id==="bu-day") buSetSchedule(s=>({...s,days:[Number(value)]}));
  else if (id==="bu-time" && value) buSetSchedule(s=>({...s,time:value}));
  else if (id==="bu-protocol") {
    const smb=value==="smb";
    $("bu-share-login").hidden=!smb;
    for (const input of $("bu-share-login").querySelectorAll("input")) input.required=smb;
    buOtherShare();
    buFolders([]);
  } else if (name==="bu-folder") { if ($("bu-export")) $("bu-export").value=value; }
  else if (name==="bu-disk") {
    const d=BU.disks[Number(value)];
    $("bu-format").innerHTML=d.can_use ? "" : buField("bu-confirm",`Type <code>${esc(buConfirm(d))}</code> to confirm`,'type="text" autocomplete="off" spellcheck="false" required',
      "Airgap found nothing on this disk and prepares it for backups. Anything it missed is erased.");
    $("bu-use-disk").disabled=!d.can_use;
  }
});
$("v-start").addEventListener("input",ev=>{
  if (ev.target.id==="bu-search") buPaint("bu-systems",buSystems());
  if (["bu-host","bu-share-user"].includes(ev.target.id)) buOtherShare();
  // A path that was typed is not the folder that is marked above it.
  if (ev.target.id==="bu-export") for (const found of document.querySelectorAll("[name=bu-folder]")) found.checked=found.value===ev.target.value;
  if (ev.target.id==="bu-confirm") $("bu-use-disk").disabled=ev.target.value!==buConfirm(BU.disks[Number(document.querySelector("[name=bu-disk]:checked").value)]);
});
$("v-start").addEventListener("toggle",ev=>{ if (ev.target.id==="bu-how") BU.how=ev.target.open; },true);
$("v-start").addEventListener("submit",ev=>{
  ev.preventDefault();
  if (ev.target.classList.contains("bu-remove")) buRemove(ev.target,ev.submitter.value);
  else buSubmit(ev.target);
});
$("v-start").addEventListener("click",ev=>{
  const t=ev.target.closest("button");
  if (!t || t.disabled) return;
  const {bu,buKind,buOwn:own,buPart,buUpdate,buJob}=t.dataset;
  if (t.id==="bu-go") buStart();
  else if (t.id==="bu-install") buInstall();
  else if (t.id==="bu-use-copy") { $("bu-own-place").open=true; buManage("place",BU.place); }
  else if (own) buManage(buPart,own);
  else if (buJob) { JOBS_UI.selected=buJob; go("jobs"); }
  else if (buUpdate) buChange($("bu-manage-system"),"Updating the program…",{op:"update-program",id:buUpdate});
  else if (t.id==="bu-add-system" || t.id==="bu-add-place") {
    const part=t.id==="bu-add-system" ? "system" : "place";
    BU.adding[part]=!BU.adding[part];
    $(`bu-said-${part}`).replaceChildren();
    if (BU.adding[part]) part==="system" ? buOpenSystem() : buOpenPlace();
    buRender();
    if (BU.adding[part]) $(`bu-new-${part}`).querySelector("input,button")?.focus();
  }
  else if (buKind) { buOpenPlace(buKind); $("bu-new-place").querySelector(`[data-bu-kind=${buKind}]`).focus(); }
  else if (bu==="replan") buPlan();
  else if (bu==="again") { BU.run=null; buRender(); buPlan(); $("bu-title").focus(); }
  else if (bu==="another") { BU.run=null; BU.system=""; BU.plan=null; buRender(); buLoad(); $("bu-title").focus(); }
  else if (bu==="restore") buRestore();
});
buOpenSystem();
buOpenPlace();
