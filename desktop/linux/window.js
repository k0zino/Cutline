function connectWindow({ origin, inset, prefs }) {
  if (location.origin !== origin) return;
  const send = (text) => window.webkit.messageHandlers.cutline.postMessage(text);

  // A fresh loopback port isolates each launch. Only transfer visual preferences.
  const keys = ["cutline-appearance", "cutline-width-nav", "cutline-width-dock", "cutline-sidebar"];
  for (const key of keys) {
    if (prefs[key]) localStorage.setItem(key, prefs[key]);
  }
  let previous;
  function sync() {
    const values = Object.fromEntries(keys.map(key => [key, localStorage.getItem(key)]));
    const json = JSON.stringify(values);
    if (json !== previous) send("prefs:" + json);
    previous = json;
  }
  document.addEventListener("DOMContentLoaded", () => {
    document.documentElement.dataset.desktop = inset > 90 ? "wide-controls" : "gnome";
    document.documentElement.style.setProperty("--window-inset", `${inset}px`);
    new MutationObserver(sync).observe(document.documentElement, { attributeFilter: ["data-theme", "data-sidebar"] });
    document.addEventListener("pointerup", sync);
    document.addEventListener("dblclick", sync);
    document.addEventListener("keyup", sync);
    sync();
  });

  // Empty toolbar space acts like a native title bar; buttons and separators stay interactive.
  let down;
  document.addEventListener("mousedown", (event) => {
    down = null;
    if (!event.isTrusted || event.button !== 0 || event.target.closest("a, button, input, details")) return;
    if (!event.target.closest(".chat-head, .nav-head, .dock-header")) return;
    event.preventDefault();
    if (event.detail === 2) send("maximize");
    else down = { x: event.clientX, y: event.clientY };
  });
  document.addEventListener("mousemove", (event) => {
    if (!down || !(event.buttons & 1) || Math.hypot(down.x - event.clientX, down.y - event.clientY) < 4) return;
    down = null;
    send("move");
  });
  document.addEventListener("mouseup", () => { down = null; });
}
