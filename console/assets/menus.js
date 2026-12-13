const rowMenuTemplate = document.createElement("template");
let rowMenuId = 0;
let openRowMenu = null;

function rowActionMenu(label, buttons) {
  rowMenuTemplate.innerHTML = buttons;
  const items = [...rowMenuTemplate.content.querySelectorAll("button:enabled:not([hidden])")].map(button => {
    button.type = "button";
    button.setAttribute("role", "menuitem");
    button.tabIndex = -1;
    return button.outerHTML;
  });
  if (!items.length) return "";
  const id = `row-menu-${++rowMenuId}`;
  const name = esc(label);
  return `<button type="button" class="row-menu-trigger" data-menu-trigger aria-label="${name}" title="${name}" aria-haspopup="menu" aria-expanded="false" aria-controls="${id}">
    <svg width="20" height="20" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true"><circle cx="5" cy="10" r="1.4"/><circle cx="10" cy="10" r="1.4"/><circle cx="15" cy="10" r="1.4"/></svg>
  </button><div id="${id}" class="row-menu" data-row-menu popover="manual" role="menu" aria-label="${name}" hidden></div><template data-row-menu-items>${items.join("")}</template>`;
}

function closeRowMenu(focus) {
  if (!openRowMenu) return;
  const {trigger, panel} = openRowMenu;
  openRowMenu = null;
  trigger.setAttribute("aria-expanded", "false");
  if (focus?.getClientRects().length) focus.focus({preventScroll: true});
  if (panel.isConnected) panel.hidePopover?.();
  panel.hidden = true;
  // Delegated click handlers still need the activated button's row.
  setTimeout(() => {
    if (panel.hidden) panel.replaceChildren();
  }, 0);
}

function dismissRowActionMenu(container = document) {
  if (openRowMenu && container.contains(openRowMenu.trigger)) closeRowMenu(openRowMenu.trigger);
}

function placeRowMenu(panel, trigger, point) {
  const viewport = window.visualViewport;
  const margin = 8;
  const left = (viewport?.offsetLeft || 0) + margin;
  const top = (viewport?.offsetTop || 0) + margin;
  const right = left + (viewport?.width || document.documentElement.clientWidth) - 2 * margin;
  const bottom = top + (viewport?.height || document.documentElement.clientHeight) - 2 * margin;
  panel.style.setProperty("--row-menu-max-width", `${Math.max(1, right - left)}px`);
  panel.style.maxHeight = `${Math.max(1, bottom - top)}px`;
  const {width, height} = panel.getBoundingClientRect();
  const anchor = trigger.getBoundingClientRect();
  const x = point ? (point.x + width <= right ? point.x : point.x - width) : anchor.right - width;
  const below = point?.y ?? anchor.bottom + 4;
  const above = (point?.y ?? anchor.top - 4) - height;
  const y = below + height <= bottom || above < top ? below : above;
  panel.style.left = `${Math.min(Math.max(left, x), right - width)}px`;
  panel.style.top = `${Math.min(Math.max(top, y), bottom - height)}px`;
}

function focusRowMenuItem(item) {
  item.focus({preventScroll: true});
  const panel = item.closest("[data-row-menu]");
  const box = item.getBoundingClientRect(), scrollport = panel.getBoundingClientRect();
  if (box.top < scrollport.top) panel.scrollTop -= scrollport.top - box.top;
  else if (box.bottom > scrollport.bottom) panel.scrollTop += box.bottom - scrollport.bottom;
}

function showRowMenu(trigger, {point, focus, origin = trigger} = {}) {
  if (!trigger.getClientRects().length) return;
  if (openRowMenu?.trigger !== trigger) {
    closeRowMenu();
    const panel = trigger.nextElementSibling;
    panel.replaceChildren(panel.nextElementSibling.content.cloneNode(true));
    panel.hidden = false;
    panel.showPopover?.();
    trigger.setAttribute("aria-expanded", "true");
    openRowMenu = {trigger, panel, origin, query: "", typedAt: 0};
  }
  const {panel} = openRowMenu;
  placeRowMenu(panel, trigger, point);
  if (focus) focusRowMenuItem(focus === "last" ? panel.lastElementChild : panel.firstElementChild);
  else trigger.focus({preventScroll: true});
}

function rowHasTextSelection(row) {
  const selection = window.getSelection();
  return selection?.rangeCount && !selection.isCollapsed && selection.getRangeAt(0).intersectsNode(row);
}

document.addEventListener("contextmenu", event => {
  const row = event.target.closest("[data-menu-row]");
  const trigger = row?.querySelector("[data-menu-trigger]");
  if (event.defaultPrevented || !trigger || event.pointerType === "touch" || rowHasTextSelection(row) ||
      event.target.closest("[data-row-menu],a[href],input,select,textarea,[contenteditable]")) return;
  event.preventDefault();
  const point = event.button === 2 || event.pointerType === "mouse" || event.ctrlKey
    ? {x: event.clientX, y: event.clientY} : undefined;
  showRowMenu(trigger, {point, focus: "first"});
});

document.addEventListener("click", event => {
  const trigger = event.target.closest("[data-menu-trigger]");
  if (trigger) {
    if (openRowMenu?.trigger === trigger) closeRowMenu(trigger);
    else showRowMenu(trigger, {focus: event.detail === 0 ? "first" : undefined});
    return;
  }
  const panel = event.target.closest("[data-row-menu]");
  if (panel) {
    if (openRowMenu?.panel !== panel || panel.hidden || !openRowMenu.trigger.getClientRects().length) {
      event.preventDefault();
      event.stopImmediatePropagation();
    } else if (event.target.closest("button[role=menuitem]:enabled")) {
      // Restore focus before the existing action handler opens its confirmation.
      closeRowMenu(openRowMenu.origin);
    }
    return;
  }
  const row = event.target.closest("[data-row]");
  if (event.detail && row && rowHasTextSelection(row)) {
    event.preventDefault();
    event.stopPropagation();
  }
}, true);

document.addEventListener("keydown", event => {
  const {key, target} = event;
  if (!(target instanceof Element)) return;
  const menu = openRowMenu;
  if (menu && (target === menu.trigger || menu.panel.contains(target))) {
    if (key === "Escape" || key === "Tab") {
      closeRowMenu(key === "Escape" ? menu.origin : menu.trigger);
      if (key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
      }
      return;
    }
    const items = [...menu.panel.children];
    const index = items.indexOf(target);
    let next;
    if (key === "ArrowDown") next = items[(index + 1) % items.length];
    else if (key === "ArrowUp") next = items[index <= 0 ? items.length - 1 : index - 1];
    else if (key === "Home") next = items[0];
    else if (key === "End") next = items.at(-1);
    else if (key.length === 1 && key.trim() && !event.isComposing && !event.ctrlKey && !event.metaKey && !event.altKey) {
      const letter = key.toLocaleLowerCase();
      const query = event.timeStamp - menu.typedAt < 650 ? menu.query + letter : letter;
      menu.query = [...query].every(char => char === letter) ? letter : query;
      menu.typedAt = event.timeStamp;
      const order = [...items.slice(index + 1), ...items.slice(0, index + 1)];
      next = order.find(item => item.textContent.trim().toLocaleLowerCase().startsWith(menu.query));
    }
    if (next) {
      event.preventDefault();
      focusRowMenuItem(next);
      return;
    }
  }
  if (key === "ContextMenu" || (event.shiftKey && key === "F10")) {
    const trigger = target.closest("[data-menu-row]")?.querySelector("[data-menu-trigger]");
    if (!trigger) return;
    event.preventDefault();
    showRowMenu(trigger, {focus: "first", origin: menu?.trigger === trigger ? menu.origin : target});
  } else if ((key === "ArrowDown" || key === "ArrowUp") && target.matches("[data-menu-trigger]")) {
    event.preventDefault();
    showRowMenu(target, {focus: key === "ArrowUp" ? "last" : "first"});
  }
}, true);

document.addEventListener("pointerover", event => {
  const item = event.target.closest("button[role=menuitem]");
  if (event.pointerType === "mouse" && item && openRowMenu?.panel.contains(item)) focusRowMenuItem(item);
});

document.addEventListener("pointerdown", event => {
  if (openRowMenu && !openRowMenu.panel.contains(event.target) && !openRowMenu.trigger.contains(event.target)) closeRowMenu();
}, true);

document.addEventListener("focusin", event => {
  if (openRowMenu && !openRowMenu.panel.contains(event.target) && openRowMenu.trigger !== event.target) closeRowMenu();
});

window.addEventListener("scroll", event => {
  if (openRowMenu && !openRowMenu.panel.contains(event.target)) dismissRowActionMenu();
}, {capture: true, passive: true});

window.addEventListener("resize", () => dismissRowActionMenu(), {passive: true});
