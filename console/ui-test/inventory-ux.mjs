export async function testInventoryUx({evaluate,check,expect,s,posted}) {
  const js=fn=>evaluate(`(${fn.toString()})()`);
  const press=async (key,code)=>{
    await s("Input.dispatchKeyEvent",{type:"keyDown",key,code:key,windowsVirtualKeyCode:code,text:key==="Enter"?"\r":""});
    await s("Input.dispatchKeyEvent",{type:"keyUp",key,code:key,windowsVirtualKeyCode:code});
  };
  const width=async w=>s("Emulation.setDeviceMetricsOverride",{width:w,height:844,deviceScaleFactor:1,mobile:w<600});
  const prepare=()=>js(()=>{
    D=structuredClone(D);
    const source=D.infrastructure.sources.find(source=>source.primary);
    const path=encodeURIComponent("/vmfs/volumes/sample-datastore/alpha guest/alpha guest.vmx");
    source.objects.push(
      {id:"unreadable",kind:"vm",name:path,display_name:"alpha guest",state:"inaccessible",remove_token:"t-1",
        notice:"vCenter still lists this VM, but its files are missing. If you deleted it, remove it from this list."},
      {id:"healthy-path",kind:"vm",name:path,state:"poweredOn"},
      ...Array.from({length:23},(_,i)=>({id:"lab-"+i,kind:"vm",name:"Lab-"+i,state:"poweredOff"}))
    );
    D.infrastructure.sources.find(source=>source.platform==="esxi").objects.push(
      {id:"unreadable",kind:"vm",name:path,state:"inaccessible"}
    );
    go("inventory");
    $("iv-size").value="page";
    ivNavigate(source.id);
  });
  try {
    await width(1440);
    await prepare();
    await check("Inventory opens on a current workload with recovery points and keeps the original placeholder identity",async()=>{
      const count=posted.length;
      const result=await js(async()=>{
        const selected=IV.tree.get(IV.selected);
        const raw=selected.src.objects.find(o=>o.id==="unreadable").name;
        const foreign=IV.rows.find(r=>r.src.platform==="esxi" && r.obj.id==="unreadable");
        const normal=IV.rows.find(r=>r.obj.id==="healthy-path");
        const search=$("iv-search"),filter=$("iv-filter");
        filter.value="inaccessible";
        filter.dispatchEvent(new Event("change"));
        const filtered=[...document.querySelectorAll("#iv-list [data-row]")];
        const row=filtered[0];
        const title=row.querySelector("b").textContent;
        row.click();
        const pane=$("iv-detail");
        pane.querySelector("summary").click();
        const detailTitle=pane.querySelector("h2").textContent;
        const displayed=$("iv-original-name").textContent;
        const originalIdentity=pane.dataset.object;
        let copied;
        const descriptor=Object.getOwnPropertyDescriptor(navigator.clipboard,"writeText");
        Object.defineProperty(navigator.clipboard,"writeText",{configurable:true,value:async name=>{copied=name;}});
        try {
          pane.querySelector('[data-iv="copy-name"]').click();
          await Promise.resolve();
        } finally {
          if (descriptor) Object.defineProperty(navigator.clipboard,"writeText",descriptor);
          else delete navigator.clipboard.writeText;
        }
        const searched=[title,raw].map(query=>{
          search.value=query;
          search.dispatchEvent(new Event("input"));
          return [...document.querySelectorAll("#iv-list [data-row]")].map(row=>row.dataset.row);
        });
        return {
          preferred:selected.src.current && selected.obj.state!=="inaccessible" && selected.history.length>0,
          currentRow:filtered.length===1 && row.dataset.row===originalIdentity,
          normal:normal.displayName===raw && foreign.displayName===raw,
          title,detailTitle,raw,displayed,copied,searched,originalIdentity,
          state:row.querySelector(".ir-state").textContent,
          explained:pane.innerText.includes("its files are missing"),
          untouched:IV.tree.get(originalIdentity).obj.name===raw
        };
      });
      expect(result.preferred && result.currentRow && result.normal && result.untouched && result.explained &&
        result.title==="alpha guest" && result.detailTitle===result.title && result.state==="Inaccessible" &&
        result.displayed===result.raw && result.copied===result.raw &&
        result.searched.every(matches=>matches.length===1 && matches[0]===result.originalIdentity) &&
        posted.length===count,JSON.stringify(result));
    });

    await check("A system can be taken off the list and put back, and a refusal says why",async()=>{
      const result=await js(async()=>{
        const calls=[], realAsk=ask, realRun=runAndWait, realLoad=load, out={};
        const source=D.infrastructure.sources.find(s=>s.primary);
        const lost=source.objects.find(o=>o.id==="unreadable"), protection=D.protection, jobs=[...(protection?.jobs || [])];
        D.protection={...protection,jobs};
        let answer=false, reply;
        ask=async(title,text)=>{out.asked=text;return answer;};
        runAndWait=async action=>{calls.push(action);return reply;};
        load=async()=>renderInventory(D);
        try {
          ivNavigate(source.id);
          IV.selected=source.id+"|unreadable";
          renderInventory(D);
          const button=()=>$("iv-detail").querySelector('[data-iv="hide"]');
          const press=async b=>{b.click();for(let i=0;i<20;i++) await Promise.resolve();await sleep(20);};
          out.nothing=!$("iv-removed").children.length;
          await press(button());
          out.cancelled=calls.length===0;
          answer=true;
          reply={state:"failed",message:"alpha guest is in the job Nightly. Take it out of that job first."};
          await press(button());
          out.refused=$("iv-notice").textContent.includes("Nightly") && document.activeElement===$("iv-notice");
          // The job is linked, unless Back up made it for this system alone: then it goes along.
          const own={id:"airgap-job@0123456789abcdef",name:"Backup of alpha",members:[{source:source.id,object:"unreadable"}],only_this:false};
          jobs.push(own);
          await press(button());
          out.linked=$("iv-notice").querySelector('[data-iv="job-open"]')?.dataset.jobId===own.id && !("job" in calls.at(-1)) && !out.asked.includes(own.name);
          own.only_this=true;
          own.last={copies:[{name:"Offsite",waiting:1}]};
          await press(button());
          out.along=calls.at(-1).job===own.id && out.asked.includes("1 backup is not copied to Offsite yet") && out.asked.includes("“Backup of alpha” backs up only this system") && !$("iv-notice").querySelector("button");
          jobs.pop();
          reply={state:"ok",message:"alpha guest is off the list."};
          IV.selected=source.id+"|unreadable";
          renderInventory(D);
          source.objects=source.objects.filter(o=>o!==lost);
          source.removed=[{id:lost.id,kind:"vm",name:"alpha guest",original:lost.name,at:D.now-60}];
          await press(button());
          out.hide=calls.at(-1);
          out.gone=!IV.tree.has(source.id+"|unreadable");
          const list=$("iv-removed").querySelector("details");
          out.closed=!list.open && list.querySelector("summary").textContent==="Show removed systems (1)";
          list.open=true;
          renderInventory(D);
          out.stays=$("iv-removed").querySelector("details").open && $("iv-removed").innerText.includes("alpha guest");
          await press($("iv-removed").querySelector("button"));
          out.back=calls.at(-1);
          source.removed=undefined; source.objects.push(lost);
          renderInventory(D);
          out.empty=!$("iv-removed").children.length;
          return {out,id:source.id};
        } finally { ask=realAsk; runAndWait=realRun; load=realLoad; D.protection=protection; ivNotice(""); }
      });
      const {out,id}=result;
      expect(out.nothing && out.cancelled && out.refused && out.linked && out.along && out.gone && out.closed && out.stays && out.empty &&
        out.asked.includes("backups are not touched") &&
        JSON.stringify(out.hide)===JSON.stringify({kind:"inventory-hide",source:id,object:"unreadable",selection:"t-1"}) &&
        JSON.stringify(out.back)===JSON.stringify({kind:"inventory-unhide",source:id,object:"unreadable"}),JSON.stringify(result));
    });

    await check("Inventory follows an explicitly selected workload when an overview moves it to another page",async()=>{
      const moved=await js(()=>{
        ivNavigate(D.infrastructure.sources.find(source=>source.primary).id);
        const row=document.querySelector('#iv-list [data-row$="|vm-1"]');
        row.focus();
        row.click();
        const key=row.dataset.row;
        const page=IV.page;
        D=structuredClone(D);
        D.infrastructure.sources.find(source=>source.primary).objects.push(
          ...Array.from({length:9},(_,i)=>({id:"insert-"+i,kind:"vm",name:"00 First-"+i,state:"poweredOn"}))
        );
        renderInventory(D);
        return {
          page,after:IV.page,focus:document.activeElement.dataset.row,
          picked:IV.selected===key && $("iv-detail").dataset.object===key &&
            document.querySelector("#iv-list [data-row].current")?.dataset.row===key,
          key
        };
      });
      expect(moved.after>moved.page && moved.picked && moved.focus===moved.key,JSON.stringify(moved));
    });

    await width(390);
    await s("Emulation.setTouchEmulationEnabled",{enabled:true});
    await check("At phone width the pager stays in place and keyboard users can return from details",async()=>{
      const before=await js(()=>{
        ivNavigate(D.infrastructure.sources.find(source=>source.primary).id);
        $("iv-next").focus();
        const sourceLabel=document.querySelector(".iv-left > .ir-cap");
        return {
          first:IV.page,
          top:$("iv-page").getBoundingClientRect().top,
          count:document.querySelectorAll("#iv-list [data-row]").length,
          nowrap:sourceLabel.getBoundingClientRect().height<=Math.ceil(parseFloat(getComputedStyle(sourceLabel).lineHeight)),
          overflow:document.documentElement.scrollWidth>innerWidth,
          touch:$("iv-scope-select").getBoundingClientRect().height>=44
        };
      });
      await press("Enter",13);
      const page=await js(()=>{
        const focus=document.activeElement.id;
        $("iv-open-detail").focus();
        return {index:IV.page,focus,top:$("iv-page").getBoundingClientRect().top};
      });
      await press("Enter",13);
      const detail=await js(()=>({
        focused:document.activeElement.id==="iv-detail",
        visible:$("iv-detail").getBoundingClientRect().top<innerHeight/2,
        listHidden:!$("iv-list").getClientRects().length
      }));
      await press("Tab",9);
      expect(await evaluate('document.activeElement.dataset.iv==="back"'),"Back to list did not receive focus");
      await press("Enter",13);
      const returned=await js(()=>{
        const button=document.activeElement.id==="iv-open-detail";
        const row=document.querySelector("#iv-list [data-row].current");
        row.focus();
        return {button,index:IV.page,key:row.dataset.row};
      });
      await press("Enter",13);
      await press("Tab",9);
      await press("Enter",13);
      expect(before.nowrap && !before.overflow && before.touch && before.count===8 &&
        page.index===before.first+1 && page.focus==="iv-next" && Math.abs(before.top-page.top)<1 &&
        detail.focused && detail.visible && detail.listHidden && returned.button && returned.index===page.index &&
        await evaluate("document.activeElement.dataset.row")===returned.key,
        JSON.stringify({before,page,detail,returned}));
    });
  } finally {
    await s("Emulation.setTouchEmulationEnabled",{enabled:false});
    await s("Emulation.clearDeviceMetricsOverride");
    await evaluate('load().then(()=>{$("iv-size").value="auto";ivNavigate("");go("home");$("toast").style.display="none";})');
  }
}
