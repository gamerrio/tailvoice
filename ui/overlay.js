/* TailVoice overlay window (Windows): polls the tv_overlay command and
   renders streamer-chat style bubbles + stickers in the configured corner.
   The window itself is transparent + click-through + always-on-top, so it
   floats over borderless/windowed-fullscreen games. */
(function () {
  "use strict";
  const stack = document.getElementById("stack");
  const shown = new Map(); // id -> { el, timer }
  const CORNERS = ["top-right", "top-left", "bottom-right", "bottom-left"];

  function invoke(cmd) {
    const t = window.__TAURI__ && window.__TAURI__.core;
    return t ? t.invoke(cmd) : window.__TAURI_INTERNALS__.invoke(cmd);
  }

  function removeShown(id) {
    const entry = shown.get(id);
    if (!entry) return;
    if (entry.timer) clearInterval(entry.timer);
    entry.el.remove();
    shown.delete(id);
  }

  function fadeStyle(remainingMs) {
    return `animation-duration:${Math.max(remainingMs, 50)}ms`;
  }

  function renderChat(chat) {
    const el = document.createElement("div");
    el.className = "ov-toast ov-chat";
    el.style.cssText = fadeStyle(chat.remaining_ms);
    const sender = document.createElement("div");
    sender.className = "ov-chat-sender";
    sender.textContent = chat.sender;
    const text = document.createElement("div");
    text.className = "ov-chat-text";
    text.textContent = chat.text;
    el.append(sender, text);
    stack.appendChild(el);
    shown.set(chat.id, { el, timer: null });
  }

  function renderSticker(sticker) {
    if (!sticker.frames || !sticker.frames.length) return;
    const el = document.createElement("div");
    el.className = "ov-toast ov-sticker";
    el.style.cssText = fadeStyle(sticker.remaining_ms);
    const img = document.createElement("img");
    img.src = sticker.frames[0];
    img.alt = "";
    const sender = document.createElement("div");
    sender.className = "ov-sticker-sender";
    sender.textContent = sticker.sender;
    el.append(img, sender);
    stack.appendChild(el);
    let timer = null;
    if (sticker.frames.length > 1) {
      let i = 0;
      const delays = sticker.delays_ms && sticker.delays_ms.length === sticker.frames.length ? sticker.delays_ms : sticker.frames.map(() => 120);
      const step = () => {
        i = (i + 1) % sticker.frames.length;
        img.src = sticker.frames[i];
        timer = setTimeout(step, Math.max(delays[i] || 100, 30));
      };
      timer = setTimeout(step, Math.max(delays[0] || 100, 30));
    }
    shown.set(sticker.id, { el, timer });
  }

  async function poll() {
    let view;
    try {
      view = await invoke("tv_overlay");
    } catch (_e) {
      return; // backend not ready yet (preview/no Tauri)
    }
    if (!view || !STACK_OK(view)) return;
    stack.style.setProperty("--ov-margin", `${view.margin || 24}px`);
    stack.style.setProperty("--ov-size", `${view.size || 168}px`);
    const cornerClass = `corner-${view.corner}`;
    if (CORNERS.includes(view.corner) && !stack.classList.contains(cornerClass)) {
      stack.className = cornerClass;
    }
    const live = new Set();
    if (view.enabled) {
      for (const chat of view.chats || []) {
        live.add(chat.id);
        if (!shown.has(chat.id)) renderChat(chat);
      }
      for (const sticker of view.stickers || []) {
        live.add(sticker.id);
        if (!shown.has(sticker.id)) renderSticker(sticker);
      }
    }
    for (const id of [...shown.keys()]) {
      if (!live.has(id)) removeShown(id);
    }
  }

  function STACK_OK(view) {
    return typeof view.enabled === "boolean";
  }

  poll();
  setInterval(poll, 200);
})();
