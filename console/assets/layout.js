// Card layout: press and hold a card for about half a second, then drag it to a new place.
// The order is kept in this browser only (localStorage); "Reset layout" restores the default.
(() => {
  const KEY = "airgap.cardOrder.v1";
  const HOLD_MS = 450;
  const SLOP = 8; // pixels a press may wander before it counts as a scroll or a selection
  const EDGE = 70; // pixels from the viewport edge where a drag scrolls the page
  const NO_DRAG = "button,select,input,textarea,a,summary,[contenteditable],dialog";
  const grid = document.querySelector(".grid");
  if (!grid) return;
  const reset = document.getElementById("layout-reset");
  const calm = window.matchMedia("(prefers-reduced-motion: reduce)");
  const cards = () => [...grid.children].filter((c) => c.dataset.card);
  const order = () => cards().map((c) => c.dataset.card);
  const defaults = order();
  const same = (a, b) => a.length === b.length && a.every((k, i) => k === b[i]);

  function load() {
    try {
      const v = JSON.parse(localStorage.getItem(KEY) || "null");
      return Array.isArray(v) ? v.filter((k) => typeof k === "string") : null;
    } catch {
      return null;
    }
  }
  function store(o) {
    try {
      if (same(o, defaults)) localStorage.removeItem(KEY);
      else localStorage.setItem(KEY, JSON.stringify(o));
    } catch {
      /* storage blocked: the order lasts until the page is reloaded */
    }
  }
  const showReset = () => {
    if (reset) reset.hidden = same(order(), defaults);
  };

  // Puts the cards in the given order. A card the order does not name (one added to the page
  // since it was saved) goes after the nearest card that precedes it by default.
  function apply(o) {
    const byKey = new Map(cards().map((c) => [c.dataset.card, c]));
    const seq = o.filter((k, i) => byKey.has(k) && o.indexOf(k) === i);
    defaults.forEach((k, i) => {
      if (seq.includes(k)) return;
      const prev = defaults.slice(0, i).reverse().find((p) => seq.includes(p));
      seq.splice(prev ? seq.indexOf(prev) + 1 : 0, 0, k);
    });
    seq.forEach((k) => grid.appendChild(byKey.get(k)));
  }

  // Animates every card from where it was to where a DOM change put it.
  function flip(change) {
    const els = cards();
    const before = new Map(els.map((c) => [c, c.getBoundingClientRect()]));
    change();
    if (calm.matches) return;
    for (const c of els) {
      const a = before.get(c);
      const b = c.getBoundingClientRect();
      const dx = a.left - b.left;
      const dy = a.top - b.top;
      if (!dx && !dy) continue;
      c.dataset.moving = "1";
      c.style.transition = "none";
      c.style.transform = `translate(${dx}px,${dy}px)`;
      c.getBoundingClientRect();
      c.style.transition = "transform .2s cubic-bezier(.2,.8,.2,1)";
      c.style.transform = "";
      const done = () => {
        delete c.dataset.moving;
        c.style.transition = "";
      };
      c.addEventListener("transitionend", done, { once: true });
      setTimeout(done, 260);
    }
  }

  let press = null;
  let drag = null;
  let swallowClickUntil = 0;

  function cancelPress() {
    if (!press) return;
    clearTimeout(press.timer);
    press.card.classList.remove("pressing");
    press = null;
  }

  function begin() {
    const { card, x, y, id, type } = press;
    clearTimeout(press.timer);
    card.classList.remove("pressing");
    press = null;
    const r = card.getBoundingClientRect();
    const ph = document.createElement("div");
    ph.className = card.className + " card-ph";
    ph.style.height = r.height + "px";
    ph.setAttribute("aria-hidden", "true");
    grid.insertBefore(ph, card);
    document.body.appendChild(card);
    card.classList.add("dragging");
    Object.assign(card.style, { position: "fixed", left: r.left + "px", top: r.top + "px", width: r.width + "px", height: r.height + "px", margin: "0" });
    drag = { card, ph, id, dx: x - r.left, dy: y - r.top, x, y, frame: 0 };
    drag.startIndex = [...grid.children].indexOf(ph);
    document.body.classList.add("cards-dragging");
    window.getSelection()?.removeAllRanges();
    // A short buzz on phones; browsers allow it only after the user has touched the page.
    if (type === "touch" && navigator.vibrate && navigator.userActivation?.hasBeenActive) navigator.vibrate(12);
    drag.frame = requestAnimationFrame(edgeScroll);
  }

  // Moves the placeholder to the slot under the pointer.
  function target() {
    const el = document.elementFromPoint(drag.x, drag.y);
    const over = el && el.closest(".grid > [data-card]");
    if (!over || over.dataset.moving) return;
    const r = over.getBoundingClientRect();
    const wide = r.width > grid.clientWidth * 0.6;
    const after = wide ? drag.y > r.top + r.height / 2 : drag.x > r.left + r.width / 2;
    const ref = after ? over.nextElementSibling : over;
    if (ref === drag.ph || ref === drag.ph.nextElementSibling) return;
    flip(() => grid.insertBefore(drag.ph, ref));
  }

  function move(x, y) {
    drag.x = x;
    drag.y = y;
    drag.card.style.left = x - drag.dx + "px";
    drag.card.style.top = y - drag.dy + "px";
    target();
  }

  function edgeScroll() {
    if (!drag) return;
    const h = window.innerHeight;
    const v = drag.y < EDGE ? -(EDGE - drag.y) / 3 : drag.y > h - EDGE ? (drag.y - (h - EDGE)) / 3 : 0;
    if (v) {
      window.scrollBy(0, v);
      target();
    }
    drag.frame = requestAnimationFrame(edgeScroll);
  }

  function drop(cancel) {
    const { card, ph, frame, startIndex } = drag;
    cancelAnimationFrame(frame);
    const from = card.getBoundingClientRect();
    if (cancel) {
      ph.remove();
      grid.insertBefore(ph, grid.children[startIndex] || null);
    }
    card.classList.remove("dragging");
    for (const p of ["position", "left", "top", "width", "height", "margin"]) card.style[p] = "";
    grid.replaceChild(card, ph);
    document.body.classList.remove("cards-dragging");
    drag = null;
    swallowClickUntil = performance.now() + 350;
    if (!calm.matches) {
      const to = card.getBoundingClientRect();
      card.style.transition = "none";
      card.style.transform = `translate(${from.left - to.left}px,${from.top - to.top}px)`;
      card.getBoundingClientRect();
      card.style.transition = "transform .22s cubic-bezier(.2,.8,.2,1)";
      card.style.transform = "";
      setTimeout(() => (card.style.transition = ""), 260);
    }
    store(order());
    showReset();
  }

  // Whether a press landed on a scrollbar of the element under it or of an ancestor up to the
  // card. The browser takes such a press: while its scrollbar is dragged no pointermove reaches
  // the page, so the hold timer would pick the card up in the middle of a scroll.
  function onScrollbar(e, card) {
    for (let el = e.target; el instanceof Element; el = el.parentElement) {
      const r = el.getBoundingClientRect();
      const x = e.clientX - r.left - el.clientLeft;
      const y = e.clientY - r.top - el.clientTop;
      const scrolls = el.scrollWidth > el.clientWidth || el.scrollHeight > el.clientHeight;
      if (scrolls && (x >= el.clientWidth || y >= el.clientHeight) && x < r.width && y < r.height) return true;
      if (el === card) break;
    }
    return false;
  }

  grid.addEventListener("pointerdown", (e) => {
    if (drag || press || (e.pointerType === "mouse" && e.button !== 0)) return;
    if (document.querySelector("dialog[open]")) return;
    const card = e.target.closest(".grid > [data-card]");
    if (!card || e.target.closest(NO_DRAG) || onScrollbar(e, card)) return;
    press = { card, id: e.pointerId, type: e.pointerType, x: e.clientX, y: e.clientY, x0: e.clientX, y0: e.clientY };
    press.timer = setTimeout(begin, HOLD_MS);
    card.classList.add("pressing");
  });

  window.addEventListener("pointermove", (e) => {
    if (press && e.pointerId === press.id) {
      press.x = e.clientX;
      press.y = e.clientY;
      if (Math.hypot(e.clientX - press.x0, e.clientY - press.y0) > SLOP) cancelPress();
    } else if (drag && e.pointerId === drag.id) {
      e.preventDefault();
      move(e.clientX, e.clientY);
    }
  });

  const end = (e) => {
    if (press && e.pointerId === press.id) cancelPress();
    else if (drag && e.pointerId === drag.id) drop(false);
  };
  window.addEventListener("pointerup", end);
  // Any scroll while a press waits (a scrollbar, a wheel, a flick) makes it a scroll, never a hold.
  document.addEventListener("scroll", cancelPress, { capture: true, passive: true });
  window.addEventListener("pointercancel", end);
  window.addEventListener("blur", () => {
    cancelPress();
    if (drag) drop(true);
  });
  window.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && drag) drop(true);
  });
  // A held touch must not scroll the page or open the long-press menu once the drag has begun.
  document.addEventListener("touchmove", (e) => drag && e.cancelable && e.preventDefault(), { passive: false });
  document.addEventListener("contextmenu", (e) => {
    if (press || drag) e.preventDefault();
  });
  // The click that ends a drag is not a click on the card.
  window.addEventListener(
    "click",
    (e) => {
      if (performance.now() < swallowClickUntil) {
        e.preventDefault();
        e.stopPropagation();
      }
    },
    true,
  );

  if (reset) {
    reset.addEventListener("click", () => {
      flip(() => apply(defaults));
      store(defaults);
      showReset();
    });
  }

  const saved = load();
  if (saved) apply(saved);
  showReset();
})();
