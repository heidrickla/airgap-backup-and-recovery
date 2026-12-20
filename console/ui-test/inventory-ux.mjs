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
      {id:"unreadable",kind:"vm",name:path,state:"inaccessible"},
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
        const invalid=["ordinary name","%2Fvmfs%2Fvolumes%2Fbad%2","/vmfs/volumes/demo/../guest.vmx","/var/demo/guest.vmx","/vmfs/volumes/demo/guest.vmdk"];
        return {
          preferred:selected.src.current && selected.obj.state!=="inaccessible" && selected.history.length>0,
          currentRow:filtered.length===1 && row.dataset.row===originalIdentity,
          normal:normal.displayName===raw && foreign.displayName===raw,
          title,detailTitle,raw,displayed,copied,searched,originalIdentity,
          state:row.querySelector(".ir-state").textContent,
          untouched:IV.tree.get(originalIdentity).obj.name===raw &&
            invalid.every(name=>ivPlaceholderName({name,kind:"vm",state:"inaccessible"})==="")
        };
      });
      expect(result.preferred && result.currentRow && result.normal && result.untouched &&
        result.title==="alpha guest" && result.detailTitle===result.title && result.state==="Inaccessible" &&
        result.displayed===result.raw && result.copied===result.raw &&
        result.searched.every(matches=>matches.length===1 && matches[0]===result.originalIdentity) &&
        posted.length===count,JSON.stringify(result));
    });

    await check("Inventory recognizes only the clipped VMware path with the same folder and VM name",async()=>{
      const result=await js(()=>{
        const volume="00000000-00000000-0000-000000000000";
        const clipped=encodeURIComponent("/vmfs/volumes/"+volume+"/lab-test/lab-test.vm").toLowerCase();
        const alias=(name,state="inaccessible")=>ivPlaceholderName({name,kind:"vm",state});
        const wrong=[
          clipped.replace(/lab-test\.vm$/, "alt-case.vm"),
          clipped.replace(volume,volume.slice(1)),
          clipped.replace(volume,volume+"0"),
          clipped.replace(volume,"%2e%2e"+"0".repeat(volume.length-6)),
          clipped.replace(volume,"0".repeat(volume.length-5)+"%2f.."),
          clipped.replace(volume,"0".repeat(volume.length-9)+"%2f%2e%2e"),
          clipped.replace(/lab-test\.vm$/, "Lab-test.vm"),
          clipped.replace(/\.vm$/, ".v1"),
          clipped.replace("%2fvolumes%2f","%2fvolumes/00")
        ];
        return {
          length:clipped.length,
          alias:alias(clipped),
          healthy:alias(clipped,"poweredOn"),
          rejected:wrong.map(name=>alias(name))
        };
      });
      expect(result.length===80 && result.alias==="lab-test" && !result.healthy && result.rejected.every(name=>!name),
        JSON.stringify(result));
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
