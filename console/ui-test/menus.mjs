export async function testMenus({evaluate, check, expect, s, sleep, posted}) {
  const js = fn => evaluate(`(${fn.toString()})()`);
  const press = async (key, code, modifiers=0, text="") => {
    const args = {key, code:key.length === 1 ? `Key${key.toUpperCase()}` : key, windowsVirtualKeyCode:code, modifiers};
    await s("Input.dispatchKeyEvent", {type:"keyDown", ...args, text});
    await s("Input.dispatchKeyEvent", {type:"keyUp", ...args});
  };
  const menuState = () => js(() => {
    const panel = document.querySelector("[data-row-menu]:not([hidden])");
    const focus = document.activeElement;
    return {
      panel:panel?.getAttribute("aria-label"),
      row:panel?.closest("[data-menu-row]").dataset.menuRow,
      first:panel?.firstElementChild?.textContent.trim(),
      focused:focus.matches("[data-menu-trigger]") ? "trigger" : focus.textContent.trim(),
      item:focus.getAttribute("role") === "menuitem"
    };
  });
  const engine = () => js(() => {
    go("home","engine");
    const point = (vm,snapshot,time,extra={}) => ({vm,snapshot,time,in_store:true,...extra});
    renderEngine({...D, engine:{...D.engine, points:[
      point("Menu VM","menu-new",D.now-10), point("Menu VM","menu-old",D.now-20),
      point("Menu storage","menu-media",D.now-30,{media:true,mounted:true})
    ]}});
    document.querySelector('[data-snap="menu-new"] [data-menu-trigger]').scrollIntoView({block:"center"});
  });
  const inventory = () => js(() => {
    go("inventory");
    const source = D.infrastructure.sources.find(source => source.primary);
    ivNavigate(source.id);
    document.querySelector(`[data-row="${source.id}|vm-1"]`).click();
    const row = document.querySelector(`[data-menu-row="${source.id}|vm-2"]`);
    row.scrollIntoView({block:"center"});
    return {key:row.dataset.menuRow, selected:IV.selected};
  });

  await check("engine menu supports keyboard navigation, Escape and Tab", async () => {
    const count = posted.length;
    await engine();
    await sleep(70);
    await evaluate(`document.querySelector('[data-snap="menu-new"] [data-menu-trigger]').focus()`);
    await press("Enter",13,0,"\r");
    let state = await menuState();
    expect(state.row === "menu-new" && state.item && state.focused === "Verify",JSON.stringify(state));
    await press("ArrowUp",38);
    expect((await menuState()).focused === "Restore","ArrowUp did not wrap to the last item");
    await press("Home",36);
    expect((await menuState()).focused === "Verify","Home did not move to the first item");
    await press("End",35);
    expect((await menuState()).focused === "Restore","End did not move to the last item");
    await press("b",66,0,"b");
    expect((await menuState()).focused === "Browse files","typeahead did not find Browse files");
    await press("Escape",27);
    state = await menuState();
    expect(!state.panel && state.focused === "trigger","Escape did not return focus to the trigger");
    await press("ArrowDown",40);
    expect((await menuState()).item,"ArrowDown did not enter the menu");
    await press("Tab",9);
    state = await menuState();
    expect(!state.panel && !state.item && state.focused !== "trigger",JSON.stringify(state));
    expect(posted.length === count,"opening or navigating an engine menu submitted an action");
  });

  await check("engine history and storage menus show the actions for their own point", async () => {
    const count = posted.length;
    await evaluate(`document.querySelector('[data-point-system="vm:Menu VM"]').click()`);
    await evaluate(`document.querySelector('[data-snap="menu-old"] [data-menu-trigger]').focus()`);
    await press("ContextMenu",93);
    const history = await js(() => [...document.querySelectorAll('[data-snap="menu-old"] [role=menuitem]')].map(item=>item.textContent.trim()));
    expect(history.join() === "Verify,Browse files,Boot check,Restore",JSON.stringify(history));
    await press("Enter",13,0,"\r");
    expect(await evaluate(`$("dlg").open && $("dlg").textContent.includes("menu-old")`),"Verify did not open the existing confirmation for the historical snapshot");
    await press("Escape",27);
    expect(await evaluate(`!$("dlg").open && document.activeElement.closest('[data-menu-row]').dataset.menuRow === 'menu-old'`),"the confirmation did not return focus to the historical point");
    await evaluate(`document.querySelector('[data-snap="menu-media"] [data-menu-trigger]').focus()`);
    await press("F10",121,8);
    const media = await js(() => [...document.querySelectorAll('[data-snap="menu-media"] [role=menuitem]')].map(item=>item.textContent.trim()));
    expect(media.join() === "Verify,Unmount,Stage file",JSON.stringify(media));
    await press("Escape",27);
    expect(posted.length === count,"opening or canceling a point menu submitted an action");
  });

  await check("inventory right-click targets the named unselected workload without selecting it", async () => {
    const count = posted.length;
    const {key, selected} = await inventory();
    await sleep(80);
    const {x,y} = await js(() => {
      const rows = document.querySelectorAll("#iv-list [data-row]");
      const name = [...rows].find(row=>row.dataset.row.endsWith("|vm-2")).querySelector("b");
      const box = name.getBoundingClientRect();
      return {x:box.left+box.width/2,y:box.top+box.height/2};
    });
    await s("Input.dispatchMouseEvent", {type:"mousePressed", button:"right", buttons:2, clickCount:1, x, y});
    await s("Input.dispatchMouseEvent", {type:"mouseReleased", button:"right", buttons:0, clickCount:1, x, y});
    const state = await menuState();
    expect(state.row === key && state.first === "Back up now" && state.item,JSON.stringify(state));
    expect(await evaluate("IV.selected") === selected,"opening the menu changed the selected workload");
    try {
      await press("Enter",13,0,"\r");
      const form = await evaluate(`[$("ir-dialog").open, $("ir-title").textContent]`);
      expect(form[0] && form[1] === "Back up Netbox",JSON.stringify(form));
      await press("Escape",27);
      expect(await evaluate("IV.selected") === selected && posted.length === count,"canceling the review changed selection or submitted a request");
    } finally {
      await evaluate(`$("ir-dialog").close()`);
    }
  });

  await check("an overview refresh dismisses the inventory menu and restores the replacement trigger", async () => {
    const count = posted.length;
    const {key} = await inventory();
    await sleep(60);
    await js(() => document.querySelector('#iv-list [data-menu-row$="|vm-2"] [data-menu-trigger]').focus());
    await press("Enter",13,0,"\r");
    expect((await menuState()).row === key,"the inventory menu did not open");
    const state = await js(async () => {
      const pending = document.querySelector('[data-row-menu]:not([hidden]) button');
      await load();
      pending.click();
      return {
        stale:!pending.isConnected, open:!!document.querySelector('[data-row-menu]:not([hidden])'),
        focus:document.activeElement.closest('[data-menu-row]')?.dataset.menuRow,
        trigger:document.activeElement.matches('[data-menu-trigger]'), modal:!!document.querySelector('dialog[open]')
      };
    });
    expect(state.stale && !state.open && state.focus === key && state.trigger && !state.modal,JSON.stringify(state));
    expect(posted.length === count,"a stale menu button submitted an action");
  });

  await check("inventory preserves the browser menu for selected text and unsupported rows", async () => {
    await inventory();
    const state = await js(() => {
      const name = document.querySelector('#iv-list [data-row$="|vm-2"] b');
      const selection = getSelection();
      selection.selectAllChildren(name);
      const native = target => target.dispatchEvent(new MouseEvent("contextmenu",{button:2,cancelable:true,bubbles:true}));
      const allowed = native(name);
      selection.removeAllRanges();
      const sample = structuredClone(D);
      const source = sample.infrastructure.sources.find(source=>source.platform==="esxi");
      source.objects = [{id:"readonly",kind:"vm",name:"Unprotected example",state:"poweredOn"}];
      IV.scope=source.id;
      IV.selected="";
      renderInventory(sample);
      const unsupported = document.querySelector("#iv-list [data-row]");
      return {allowed, unsupported: native(unsupported), trigger:!!unsupported.parentElement.querySelector('[data-menu-trigger]'),
        open:!!document.querySelector('[data-row-menu]:not([hidden])')};
    });
    expect(state.allowed && state.unsupported && !state.trigger && !state.open,JSON.stringify(state));
  });

  await check("a touch user can open the engine menu and its panel fits at viewport edges", async () => {
    const count = posted.length;
    try {
      await s("Emulation.setDeviceMetricsOverride",{width:390,height:740,deviceScaleFactor:1,mobile:true});
      await s("Emulation.setTouchEmulationEnabled",{enabled:true});
      await engine();
      await sleep(100);
      const point = await js(() => {
        const button = document.querySelector('[data-snap="menu-new"] [data-menu-trigger]');
        const box = button.getBoundingClientRect();
        return {x:box.left+box.width/2,y:box.top+box.height/2};
      });
      await s("Input.dispatchTouchEvent",{type:"touchStart",touchPoints:[point]});
      await s("Input.dispatchTouchEvent",{type:"touchEnd",touchPoints:[]});
      await sleep(80);
      expect((await menuState()).row === "menu-new","tapping the trigger did not open the engine menu");
      const box = await js(() => {
        const row = document.querySelector('[data-snap="menu-new"]');
        row.dispatchEvent(new MouseEvent("contextmenu",{button:2,bubbles:true,cancelable:true,clientX:innerWidth-1,clientY:innerHeight-1}));
        const {left,right,top,bottom} = row.querySelector('[data-row-menu]').getBoundingClientRect();
        return {left,right,top,bottom,w:innerWidth,h:innerHeight};
      });
      expect(box.left>=0 && box.right<=box.w && box.top>=0 && box.bottom<=box.h,JSON.stringify(box));
      expect(posted.length === count,"tapping a point menu submitted an action");
    } finally {
      await js(() => dismissRowActionMenu());
      await s("Emulation.setTouchEmulationEnabled",{enabled:false});
      await s("Emulation.clearDeviceMetricsOverride");
      await evaluate('go("home","engine"); renderEngine(D)');
    }
  });
}
