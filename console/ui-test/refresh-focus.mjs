export async function testRefreshFocus({evaluate,check,expect,s,sleep,posted}) {
  const js = fn => evaluate(`(${fn.toString()})()`);
  const press = async key => {
    const code = {Tab:9,Enter:13,Escape:27}[key];
    await s("Input.dispatchKeyEvent",{type:"keyDown",key,code:key,windowsVirtualKeyCode:code,text:key === "Enter" ? "\r" : ""});
    await s("Input.dispatchKeyEvent",{type:"keyUp",key,code:key,windowsVirtualKeyCode:code});
  };
  const settle = async ready => {
    for (let trial=0; trial<30; trial++) {
      if (await ready()) return true;
      await sleep(30);
    }
    return false;
  };
  const focusAccess = async () => {
    await js(() => {
      go("inventory");
      const id=D.infrastructure.sources.find(source=>source.primary).id;
      ivNavigate(id);
      document.querySelector(`[data-row="${id}|vm-2"]`).focus();
    });
    await press("Enter");
    await js(() => $("iv-detail").querySelector('[data-iv="access"]').focus());
  };
  const focusState = () => js(() => {
    const active=document.activeElement;
    return {tag:active.tagName,id:active.id,action:active.dataset.iv,log:active.closest("[data-log]")?.dataset.log};
  });
  await evaluate("load()");
  await s("Emulation.setEmulatedMedia",{features:[{name:"prefers-reduced-motion",value:"reduce"}]});
  try {
    for (const width of [1400,390]) {
      await s("Emulation.setDeviceMetricsOverride",{width,height:844,deviceScaleFactor:1,mobile:width===390});
      await check(`Inventory keeps its focused detail action across polling at ${width}px`,async () => {
        await focusAccess();
        expect((await focusState()).action === "access","could not focus Backup access");
        await evaluate("load()");
        const active=await focusState();
        expect(active.action === "access",JSON.stringify(active));
      });

      await check(`a polled access confirmation returns focus to Inventory on Escape at ${width}px`,async () => {
        const count=posted.length;
        try {
          await focusAccess();
          await press("Enter");
          expect((await focusState()).id === "jb-access-profile","access form did not focus its profile");
          await press("Tab");
          expect((await focusState()).id === "jb-test-access","test button was not reachable by Tab");
          await press("Enter");
          expect((await focusState()).id === "dlg-no","confirmation did not focus its cancel button");
          await evaluate("load()");
          await press("Escape");
          expect(await settle(() => evaluate('!$("dlg").open && !$("ir-dialog").open')),"confirmation did not close");
          const active=await focusState();
          expect(active.action === "access" && posted.length === count,JSON.stringify({active,submitted:posted[count]}));
        } finally {
          await js(() => document.querySelectorAll("dialog[open]").forEach(dialog=>dialog.close()));
        }
      });

      await check(`Operations keeps keyboard focus and the open action log across polling at ${width}px`,async () => {
        await js(() => { go("operations"); $("op-history").querySelector("summary").focus(); });
        const opened = () => evaluate('$("op-history").querySelector("details").open');
        if (await opened()) await press("Enter");
        await press("Enter");
        const output = () => evaluate('$("op-history").querySelector("pre").textContent.includes("line two")');
        expect(await settle(async () => await opened() && await output()),"open log did not load its output");
        const before=await focusState();
        await evaluate("load()");
        const after=await focusState();
        expect(before.tag === "SUMMARY" && after.tag === "SUMMARY" && before.log && after.log === before.log &&
          await opened() && await settle(output),JSON.stringify({before,after}));
        await press("Enter");
        expect(!(await opened()),"keyboard could not close the refreshed log");
      });
    }
  } finally {
    await s("Emulation.setEmulatedMedia",{features:[]});
    await s("Emulation.clearDeviceMetricsOverride");
    await evaluate('go("home")');
  }
}
