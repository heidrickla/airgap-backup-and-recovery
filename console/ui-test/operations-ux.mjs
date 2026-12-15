export async function testOperationsUx({evaluate,check,expect,s,sleep,posted}) {
  const js=fn=>evaluate(`(${fn.toString()})()`);
  const press=async (key,code)=>{
    await s("Input.dispatchKeyEvent",{type:"keyDown",key,code:key,windowsVirtualKeyCode:code,text:key==="Enter"?"\r":""});
    await s("Input.dispatchKeyEvent",{type:"keyUp",key,code:key,windowsVirtualKeyCode:code});
  };
  const width=w=>s("Emulation.setDeviceMetricsOverride",{width:w,height:844,deviceScaleFactor:1,mobile:w<600});
  const reset=()=>js(()=>{
    for (const id of ["op-search","op-group","op-availability","op-history-search","op-history-state"]) {
      $(id).value="";
      $(id).dispatchEvent(new Event("input",{bubbles:true}));
    }
  });
  const loaded=async()=>{
    for (let count=0;count<30;count++) {
      if (await evaluate('document.querySelector("#op-history details[open] pre")?.textContent.includes("line two")')) return true;
      await sleep(30);
    }
    return false;
  };
  try {
    await width(1440);
    await js(()=>{
      D=structuredClone(D);
      D.maintenance.push(...Array.from({length:12},(_,i)=>({
        task:{op:"run-job",job:"sample-"+i},group:"Jobs",label:"Synthetic job "+i,
        detail:"Start the installed service and follow its job history."
      })));
      D.actions=Array.from({length:33},(_,i)=>({
        id:"20261117T012000-"+i.toString(16).padStart(6,"0"),summary:"Request "+String(i).padStart(2,"0"),
        requested_at:D.now-i*120,requested_by:"example",
        state:i===7?"ok":["ok","queued","failed","running"][i%4],
        message:i%8===0?"Job queued":i%4===2?"Example failure":"Request result",download:i===7
      }));
      go("operations");
    });
    await reset();

    await check("Operations combines task search, groups and availability without bypassing review",async()=>{
      const count=posted.length;
      const state=await js(()=>{
        const set=(id,value)=>{
          $(id).value=value;
          $(id).dispatchEvent(new Event("input",{bubbles:true}));
        };
        const tasks=$("op-tools");
        set("op-group","Jobs");
        set("op-search","frozen disk data");
        const excluded=!tasks.querySelector("button");
        set("op-group","");
        const choose=tasks.querySelector("button");
        const choiceLabel=choose?.textContent.trim();
        choose.click();
        const source=$("op-target").value;
        $("ir-dialog").close();

        set("op-search","GPU adapters");
        set("op-availability","available");
        const hidden=!tasks.querySelector("button");
        set("op-availability","unavailable");
        const unavailable=tasks.textContent.includes("No GPU present") && tasks.querySelector("button").disabled;

        set("op-availability","");
        set("op-search","Apply retention");
        tasks.querySelector("button").click();
        const guarded=$("dlg").open && $("dlg-ok").disabled && $("dlg-w").textContent==="COLLECT GARBAGE";
        $("dlg-no").click();
        return {excluded,choiceLabel,source,hidden,unavailable,guarded};
      });
      expect(state.excluded && state.choiceLabel==="Choose source" && state.source==="data" &&
        state.hidden && state.unavailable && state.guarded && posted.length===count,JSON.stringify(state));
    });

    await check("Cleanup holds and verified retention evidence appear in Operations and engine history",async()=>{
      const result=await js(()=>{
        const blocked="GC blocked by snapshot sample. Required chunk <missing>.";
        const success="GC ran. 2 obsolete recovery points, 8 shared chunks kept, 3 pack indexes authenticated.";
        const previous=D;
        D=structuredClone(D);
        D.actions=[{
          id:"20261117T012000-aabbcc",summary:"Apply retention and collect garbage",
          state:"failed",message:blocked,requested_at:D.now,requested_by:"example"
        }];
        renderOperations(D);
        const action=$("op-history").querySelector("details");
        action.open=true;
        const actionResult=action.textContent.includes(blocked);
        const base={started:D.now,ok:true,vms:[],deleted:[]};
        D.engine.runs=[
          {...base,run:"20261117-000000",gc:blocked},
          {...base,run:"20261116-000000",gc:success},
          {...base,run:"20261115-000000"}
        ];
        D.engine.health.gc={summary:blocked};
        renderEngine(D);
        const history=$("eng-runs");
        const rows=history.querySelectorAll("tr[data-open]");
        const latest=history.caption?.textContent.includes(blocked);
        const held=rows[0].cells[8].textContent===blocked && rows[0].cells[3].textContent==="ok";
        const proof=rows[1].cells[8].textContent===success;
        const legacy=rows[2].cells[8].textContent==="";
        D=previous;
        renderOperations(D);
        renderEngine(D);
        return {actionResult,latest,held,proof,legacy};
      });
      expect(Object.values(result).every(Boolean),JSON.stringify(result));
    });

    await check("Operations keeps a paged log, download and keyboard focus across incoming action history",async()=>{
      const start=await js(()=>{
        $("op-history-next").focus();
        return $("op-history-page").getBoundingClientRect().top;
      });
      await press("Enter",13);
      const paged=await js(()=>{
        const next=document.activeElement.id;
        const top=$("op-history-page").getBoundingClientRect().top;
        const row=$("op-history").querySelectorAll("details")[1];
        row.querySelector("summary").focus();
        return {next,top,id:row.dataset.log};
      });
      await press("Enter",13);
      expect(await loaded(),"the paged action did not load its log");
      const refreshed=await js(()=>{
        const before=OPS.historyPage;
        D=structuredClone(D);
        D.actions.unshift(...Array.from({length:8},(_,i)=>({
          id:"20261117T012100-"+String(i).padStart(6,"0"),summary:"Incoming request "+i,
          state:"queued",message:"Queued",requested_at:D.now+i,requested_by:"example"
        })));
        renderOperations(D);
        const opened=$("op-history").querySelector("details[open]");
        return {
          before,after:OPS.historyPage,id:opened?.dataset.log,
          focused:document.activeElement===opened?.querySelector("summary"),
          output:opened?.querySelector("pre").textContent.includes("line two"),
          url:opened?.querySelector("a[href]")?.getAttribute("href")
        };
      });
      expect(paged.next==="op-history-next" && Math.abs(paged.top-start)<1 && refreshed.after>refreshed.before &&
        refreshed.id===paged.id && refreshed.focused && refreshed.output && refreshed.url===`/api/download/${paged.id}`,
        JSON.stringify({start,paged,refreshed}));
      await press("Enter",13);
      const filtered=await js(()=>{
        $("op-history-state").value="Failed";
        $("op-history-state").dispatchEvent(new Event("input",{bubbles:true}));
        $("op-history-search").value="request 10 example failure";
        $("op-history-search").dispatchEvent(new Event("input",{bubbles:true}));
        const rows=[...$("op-history").querySelectorAll("details")];
        return rows.length===1 && rows[0].textContent.includes("Request 10") && !rows[0].open &&
          $("op-history-count").textContent==="1 of 1 action";
      });
      expect(filtered,"history search and outcome filter did not keep the requested failure");
    });

    await width(390);
    await s("Emulation.setTouchEmulationEnabled",{enabled:true});
    await reset();
    await check("On a phone both Operations lists are compact and the history shortcut moves keyboard focus",async()=>{
      const initial=await js(()=>{
        scrollTo(0,0);
        $("op-task-next").focus();
        return {
          taskTop:$("op-task-page").getBoundingClientRect().top,
          tasks:$("op-tools").querySelectorAll("[data-operation]").length,
          history:$("op-history").querySelectorAll("details").length,
          height:document.documentElement.scrollHeight,
          overflow:document.documentElement.scrollWidth>innerWidth,
          jump:$("op-history-jump").getBoundingClientRect().height
        };
      });
      await press("Enter",13);
      const tasks=await js(()=>{
        const focus=document.activeElement.id;
        const top=$("op-task-page").getBoundingClientRect().top;
        $("op-history-jump").focus();
        return {focus,top,page:OPS.taskPage};
      });
      await press("Enter",13);
      const history=await js(()=>{
        const heading=$("op-history-title");
        const focused=document.activeElement===heading;
        const top=heading.getBoundingClientRect().top;
        $("op-history-next").focus();
        return {focused,top,viewport:innerHeight};
      });
      await press("Enter",13);
      const next=await js(()=>({page:OPS.historyPage,focus:document.activeElement.id}));
      expect(initial.tasks===6 && initial.history===6 && initial.height<1800 && !initial.overflow &&
        initial.jump>=44 && history.focused && history.top>=0 && history.top<history.viewport/2 &&
        tasks.page===1 && tasks.focus==="op-task-next" && Math.abs(initial.taskTop-tasks.top)<1 &&
        next.page===1 && next.focus==="op-history-next",JSON.stringify({initial,tasks,history,next}));
    });
    await reset();
    await check("OpenStack restore submits only a registered volume and an exact point",async()=>{
      const n=posted.length;
      const result=await js(()=>{
        $("op-search").value="restore an openstack volume";
        $("op-search").dispatchEvent(new Event("input",{bubbles:true}));
        document.querySelector('[data-operation="openstack-restore"]').click();
        $("op-openstack-source").value="vhi-native";
        $("op-openstack-source").dispatchEvent(new Event("change",{bubbles:true}));
        const native=$("op-openstack-point").selectedOptions.length===1
          && $("op-openstack-point").value.endsWith("fedcba9876543210fedcba9876543210fedcba98");
        $("op-openstack-source").value="vhi";
        $("op-openstack-source").dispatchEvent(new Event("change",{bubbles:true}));
        $("op-openstack-point").value="wrong id";
        $("ir-ok").click();
        const rejected=$("ir-error").textContent.includes("complete backup UUID");
        $("op-openstack-point").value="bbbbbbbb-1111-2222-3333-bbbbbbbbbbbb";
        $("ir-ok").click();
        const guarded=$("dlg-ok").disabled && $("dlg-w").textContent==="vhi";
        $("dlg-in").value="vhi";
        $("dlg-in").dispatchEvent(new Event("input"));
        $("dlg-ok").click();
        return {native,rejected,guarded};
      });
      await sleep(150);
      expect(Object.values(result).every(Boolean) && posted[n]?.kind==="media" && posted[n].confirm==="vhi" &&
        posted[n].task.source==="vhi" && posted[n].task.op==="openstack-restore" &&
        posted[n].task.point==="bbbbbbbb-1111-2222-3333-bbbbbbbbbbbb" &&
        Object.keys(posted[n].task).length===3,JSON.stringify({result,action:posted[n]}));
      await reset();
    });

  } finally {
    await s("Emulation.setTouchEmulationEnabled",{enabled:false});
    await s("Emulation.clearDeviceMetricsOverride");
    await reset();
    await evaluate('OPS.open.clear();OPS.logs.clear();load().then(()=>go("home"))');
  }
}
