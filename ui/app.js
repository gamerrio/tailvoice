/* TailVoice frontend. Plain ES2019, no build step, no imports. */
(() => {
  "use strict";

  const tauri = window.__TAURI__ || {};
  const invoke = tauri.core && tauri.core.invoke;
  const listen = tauri.event && tauri.event.listen;
  const convertFileSrc =
    (tauri.core && tauri.core.convertFileSrc) || ((p) => p);

  const $ = (id) => document.getElementById(id);
  const esc = (value) =>
    String(value == null ? "" : value).replace(/[&<>"']/g, (c) => ({
      "&": "&amp;",
      "<": "&lt;",
      ">": "&gt;",
      '"': "&quot;",
      "'": "&#39;",
    })[c]);

  const THEMES = [
    ["Discord", "Discord"],
    ["Midnight", "Midnight"],
    ["CatppuccinMocha", "Catppuccin"],
    ["TokyoNight", "Tokyo Night"],
    ["Nord", "Nord"],
    ["Dracula", "Dracula"],
    ["GruvboxDark", "Gruvbox"],
    ["Oxocarbon", "Oxocarbon"],
    ["Light", "Light"],
  ];
  const CORNERS = [
    ["TopRight", "Top Right"],
    ["TopLeft", "Top Left"],
    ["BottomRight", "Bottom Right"],
    ["BottomLeft", "Bottom Left"],
  ];
  const SCREEN_PRESETS = [
    ["480p30", "480p · 30 fps", 854, 30, 1200],
    ["720p30", "720p · 30 fps (recommended)", 1280, 30, 2500],
    ["720p60", "720p · 60 fps", 1280, 60, 4000],
    ["1080p30", "1080p · 30 fps", 1920, 30, 4500],
    ["1080p60", "1080p · 60 fps", 1920, 60, 7000],
    ["1440p60", "1440p · 60 fps", 2560, 60, 12000],
  ];
  const screenPresetId = (cfg) => {
    const match = SCREEN_PRESETS.find(
      (p) => p[2] === Number(cfg.screen_max_width) && p[3] === Number(cfg.screen_fps)
    );
    return match ? match[0] : "720p30";
  };
  const screenPresetOptions = (current) =>
    SCREEN_PRESETS.map(
      ([id, label]) =>
        `<option value="${id}"${id === current ? " selected" : ""}>${esc(label)}</option>`
    ).join("");

  const S = {
    snap: null,
    chat: [],
    chatRev: -1,
    group: -1,
    tab: "chat",
    unread: 0,
    unreadByGroup: {},
    belowCount: 0,
    chatAtBottom: true,
    jumpBottom: false,
    drawerOpen: false,
    settingsSig: "",
    quickSig: "",
    soundSig: "",
    stickerSig: "",
    drawerSig: "",
    rosterSig: "",
    chatSig: "",
    railSig: "",
    headerTab: "",
    images: new Map(),
    pending: {},
    timer: null,
    modalResolve: null,
    voiceUi: "",
    selfAvatar: "",
    squadAvatar: "",
    muteOverride: null,
    deafenOverride: null,
    screenJpeg: new Map(),
    theaterKey: "",
    screenDigest: "",
    musicSig: "",
    filesSig: "",
    musicQueueSig: "",
    seekDrag: false,
    pickerSig: "",
    localToast: null,
  };

  function flashToast(message, ms = 5000) {
    if (!message) return;
    S.localToast = { message: String(message), until: Date.now() + ms };
    renderToast();
  }

  function cmd(name, args) {
    if (!invoke) return Promise.resolve();
    return invoke("tv_cmd", { name, args: args || {} }).catch((err) => {
      console.warn("command failed", name, err);
      const message = String((err && err.message) || err || "").replace(/^Error:\s*/i, "");
      flashToast(message || `Command failed: ${name}`);
    });
  }

  /* ------------------------------------------------------------------ */
  /* incoming message sound + desktop notification                      */
  /* ------------------------------------------------------------------ */

  let notifyAudio = null;

  function primeNotifyAudio() {
    try {
      const Ctx = window.AudioContext || window.webkitAudioContext;
      if (!Ctx) return null;
      if (!notifyAudio) notifyAudio = new Ctx();
      if (notifyAudio.state === "suspended") {
        notifyAudio.resume().catch(() => {});
      }
      return notifyAudio;
    } catch (err) {
      return null;
    }
  }

  function playNotifySound() {
    const ctx = primeNotifyAudio();
    if (!ctx) return;
    const start = ctx.currentTime + 0.01;
    [880, 1174.66].forEach((freq, index) => {
      const at = start + index * 0.085;
      const osc = ctx.createOscillator();
      const gain = ctx.createGain();
      osc.type = "sine";
      osc.frequency.setValueAtTime(freq, at);
      gain.gain.setValueAtTime(0.0001, at);
      gain.gain.exponentialRampToValueAtTime(0.12, at + 0.012);
      gain.gain.exponentialRampToValueAtTime(0.0001, at + 0.13);
      osc.connect(gain);
      gain.connect(ctx.destination);
      osc.start(at);
      osc.stop(at + 0.15);
    });
  }

  function showNotification(title, body) {
    try {
      if (typeof Notification === "undefined") return;
      new Notification(title || "TailVoice", { body: body || "", silent: true });
    } catch (err) {
      console.warn("notification failed", err);
    }
  }

  function chatPreview(entry) {
    const body = (entry && entry.body) || {};
    if (body.kind === "text") {
      const text = String(body.text || "").replace(/\s+/g, " ").trim();
      return text.length > 160 ? `${text.slice(0, 157)}…` : text || "New message";
    }
    if (body.kind === "sticker") {
      return body.label ? `Sent a sticker: ${body.label}` : "Sent a sticker";
    }
    if (body.kind === "media") {
      if (body.is_image) return `Shared an image: ${body.name || "image"}`;
      return `Shared a file: ${body.name || "file"}`;
    }
    return "New message";
  }

  function notifyIncoming(entry, count) {
    playNotifySound();
    /* If the message is already visible in the focused chat view, the sound
       is enough; otherwise raise a desktop notification. */
    if (document.hasFocus() && S.tab === "chat") return;
    if (count > 1) {
      showNotification(
        `${count} new messages`,
        `Latest from ${entry.sender || "someone"}: ${chatPreview(entry)}`
      );
    } else {
      showNotification(entry.sender || "TailVoice", chatPreview(entry));
    }
  }

  function icon(name, className) {
    return `<svg class="icon${className ? " " + className : ""}"><use href="#i-${name}"></use></svg>`;
  }

  function setHTML(id, html) {
    const el = $(id);
    if (!el) return;
    if (el.__tvHTML === html) return;
    el.__tvHTML = html;
    el.innerHTML = html;
  }

  function setText(id, text) {
    const el = $(id);
    if (el && el.textContent !== text) el.textContent = text;
  }

  function avatar(name) {
    const words = String(name || "?")
      .trim()
      .split(/\s+/)
      .filter(Boolean);
    let initials = words
      .slice(0, 2)
      .map((w) => w[0])
      .join("")
      .toUpperCase();
    if (!initials) initials = "?";
    return initials;
  }

  function hueFor(name) {
    let h = 0;
    const text = String(name || "");
    for (let i = 0; i < text.length; i += 1) h = (h * 31 + text.charCodeAt(i)) % 360;
    return h;
  }

  function avatarStyle(name) {
    const hue = hueFor(name);
    return `background: linear-gradient(145deg, hsl(${hue} 58% 52%), hsl(${(hue + 38) % 360} 55% 42%));`;
  }

  function mediaUrl(path) {
    if (!path) return "";
    if (S.images.has(path)) return S.images.get(path);
    let url = path;
    try {
      url = convertFileSrc(path);
    } catch (err) {
      console.warn("convertFileSrc failed", err);
    }
    S.images.set(path, url);
    return url;
  }

  function formatSize(bytes) {
    const n = Number(bytes) || 0;
    if (n >= 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(1)} MB`;
    if (n >= 1024) return `${Math.round(n / 1024)} KB`;
    return `${n} B`;
  }

  function formatTime(ms) {
    try {
      return new Date(Number(ms) || Date.now()).toLocaleTimeString([], {
        hour: "2-digit",
        minute: "2-digit",
      });
    } catch (err) {
      return "";
    }
  }

  /* Emoji are sent as plain Unicode text (works over the wire and in stored
     history) and rendered here as Twemoji images from the local
     `ui/twemoji/` folder. No CDN requests: if the bundled SVGs are absent
     or fail to load, the native emoji glyph is shown instead. */
  const TWEMOJI_BASE = "twemoji/";
  let twemojiState = "unknown"; // "unknown" | "ok" | "off"
  fetch(`${TWEMOJI_BASE}1f600.svg`, { method: "HEAD" })
    .then((r) => {
      twemojiState = r.ok ? "ok" : "off";
    })
    .catch(() => {
      twemojiState = "off";
    });
  const EMOJI_RE =
    /(?:[\u{1F1E6}-\u{1F1FF}]{2}|[0-9#*]\uFE0F\u20E3|[\u{1F000}-\u{1FAFF}\u{203C}\u{2049}\u{2122}\u{2139}\u{2194}-\u{2199}\u{21A9}\u{21AA}\u{231A}-\u{231B}\u{23E9}-\u{23F3}\u{23F8}-\u{23FA}\u{25AA}-\u{25FE}\u{2600}-\u{27BF}\u{2934}-\u{2935}\u{2B05}-\u{2B07}\u{2B1B}-\u{2B1C}\u{2B50}\u{2B55}\u{3030}\u{303D}\u{3297}\u{3299}]\uFE0F?(?:[\u{1F3FB}-\u{1F3FF}]\uFE0F?)?(?:\u200D[\u{1F000}-\u{1FAFF}\u{2600}-\u{27BF}]\uFE0F?(?:[\u{1F3FB}-\u{1F3FF}]\uFE0F?)?)*)/gu;

  function twemojiImg(emoji) {
    const cps = [...emoji].map((ch) => ch.codePointAt(0).toString(16));
    const primary = cps.join("-");
    const stripped = cps.filter((c) => c !== "fe0f").join("-");
    const fallback =
      stripped !== primary ? ` data-fallback="${TWEMOJI_BASE}${stripped}.svg"` : "";
    return `<img class="emoji" draggable="false" loading="lazy" src="${TWEMOJI_BASE}${primary}.svg"${fallback} alt="${emoji}" title="${emoji}" onerror="if(this.dataset.fallback){this.src=this.dataset.fallback;delete this.dataset.fallback;}else{this.replaceWith(document.createTextNode(this.alt))}">`;
  }

  /* Replace emoji in text nodes only (never inside tag attributes). */
  function emojify(html) {
    if (twemojiState === "off") return html;
    return html
      .split(/(<[^>]*>)/g)
      .map((seg) =>
        seg.startsWith("<") ? seg : seg.replace(EMOJI_RE, (m) => twemojiImg(m))
      )
      .join("");
  }

  function isEmojiOnly(text) {
    const t = String(text || "").trim();
    if (!t) return false;
    EMOJI_RE.lastIndex = 0;
    const stripped = t.replace(EMOJI_RE, "");
    EMOJI_RE.lastIndex = 0;
    return stripped.trim() === "" && /\S/.test(t) && /\p{Extended_Pictographic}|[\u{1F000}-\u{1FAFF}]/u.test(t);
  }

  /* Debounce rapid slider input (live volume). */
  const debounceTimers = {};
  function debounceCmd(key, ms, fn) {
    if (debounceTimers[key]) window.clearTimeout(debounceTimers[key]);
    debounceTimers[key] = window.setTimeout(() => {
      delete debounceTimers[key];
      fn();
    }, ms);
  }

  function linkify(text) {
    return emojify(
      esc(text).replace(
        /(https?:\/\/[^\s<]+)/g,
        (url) =>
          `<a href="#" data-action="open_url" data-url="${url.replace(/"/g, "&quot;")}">${url}</a>`
      )
    );
  }

  function pingClass(rtt) {
    if (rtt == null) return "off";
    if (rtt < 90) return "good";
    if (rtt < 220) return "ok";
    return "bad";
  }

  function pingLabel(rtt) {
    return rtt == null ? "—" : `${Math.round(rtt)} ms`;
  }

  function isSockAddr(addr) {
    if (typeof addr !== "string") return false;
    const m = addr.match(/:(\d+)$/);
    return Boolean(m) && Number(m[1]) > 0 && Number(m[1]) < 65536;
  }

  /* ------------------------------------------------------------------ */
  /* rendering                                                          */
  /* ------------------------------------------------------------------ */

  function apply(snapshot) {
    const prev = S.snap;
    S.snap = snapshot;
    const cfg = snapshot.config || {};

    /* Keep the optimistic mute/deafen state for a moment so a snapshot that
       was already in flight cannot flicker the button back. */
    const nowMs = Date.now();
    if (snapshot.status) {
      if (S.muteOverride && nowMs < S.muteOverride.until) {
        snapshot.status.muted = S.muteOverride.value;
      } else {
        S.muteOverride = null;
      }
      if (S.deafenOverride && nowMs < S.deafenOverride.until) {
        snapshot.status.deafened = S.deafenOverride.value;
      } else {
        S.deafenOverride = null;
      }
    }

    const theme = cfg.theme || "Discord";
    if (document.documentElement.dataset.theme !== theme) {
      document.documentElement.dataset.theme = theme;
    }

    const quickOpen = Boolean(snapshot.status && snapshot.status.quick_bar_open);
    if (quickOpen && !(prev && prev.status && prev.status.quick_bar_open)) {
      window.setTimeout(() => {
        const input = $("quick-input");
        if (input) input.focus();
      }, 40);
    }

    if (snapshot.active_group !== S.group) {
      S.group = snapshot.active_group;
      S.chatRev = -1;
      S.chatSig = "";
      S.belowCount = 0;
      S.chatAtBottom = true;
      if (S.tab === "chat") {
        clearGroupUnread(snapshot.active_group);
        S.jumpBottom = true;
      }
      S.railSig = "";
    }

    if (Array.isArray(snapshot.chats)) {
      const revChanged = snapshot.chat_revision !== S.chatRev;
      if (revChanged) {
        const prevLast = S.chat.length ? S.chat[S.chat.length - 1].id : 0;
        const fresh = snapshot.chats.filter((c) => c.id > prevLast && !c.is_self);
        const messages = fresh.filter((c) => !c.body || c.body.kind !== "system");
        if (S.chatRev !== -1 && messages.length) {
          notifyIncoming(messages[messages.length - 1], messages.length);
        }
        const reading = S.tab === "chat" && S.chatAtBottom;
        if (S.chatRev !== -1 && !reading && messages.length) {
          const gi = snapshot.active_group;
          S.unreadByGroup[gi] = (S.unreadByGroup[gi] || 0) + messages.length;
          if (S.tab === "chat") S.belowCount += messages.length;
        }
        if (reading) S.belowCount = 0;
        S.chatRev = snapshot.chat_revision;
      }
      S.chat = snapshot.chats;
    }

    renderRail();
    renderSidebar();
    renderHeader();
    renderQuick();
    renderChat();
    renderScreens();
    renderSourcePicker();
    renderMusic();
    renderFiles();
    renderSoundboard();
    renderStickers();
    renderSettings();
    renderToast();
    renderDropState();
  }

  function unreadTotal() {
    return Object.values(S.unreadByGroup).reduce((a, b) => a + b, 0);
  }
  function clearGroupUnread(idx) {
    if (idx == null || idx < 0) return;
    if (S.unreadByGroup[idx]) delete S.unreadByGroup[idx];
  }
  function activeGroupIdx() {
    return S.snap && typeof S.snap.active_group === "number" ? S.snap.active_group : S.group;
  }
  function updateChatJump() {
    const btn = $("chat-jump");
    if (!btn) return;
    const show = S.tab === "chat" && !S.chatAtBottom;
    btn.classList.toggle("hidden", !show);
    if (show) {
      const label = $("chat-jump-label");
      if (label) label.textContent = S.belowCount > 0 ? `${S.belowCount > 99 ? "99+" : S.belowCount} new` : "Latest";
    }
  }
  function jumpToLatest() {
    const el = $("chat-scroll");
    S.jumpBottom = true;
    S.chatAtBottom = true;
    S.belowCount = 0;
    clearGroupUnread(activeGroupIdx());
    S.railSig = "";
    if (el) el.scrollTo({ top: el.scrollHeight, behavior: "smooth" });
    updateChatJump();
    renderRail();
  }

  function renderRail() {
    const snap = S.snap;
    if (!snap) return;
    const groups = snap.config.groups || [];
    const sig = JSON.stringify([groups.map((g) => [g.name, g.badge]), snap.active_group, S.unreadByGroup]);
    if (sig !== S.railSig) {
      S.railSig = sig;
      setHTML(
        "group-badges",
        groups
          .map((g, idx) => {
            const count = S.unreadByGroup[idx] || 0;
            return `
        <button class="group-badge${idx === snap.active_group ? " active" : ""}"
          data-action="select_group" data-index="${idx}"
          title="${esc(g.name)}${count ? ` — ${count} unread message${count === 1 ? "" : "s"}` : ""}" aria-label="${esc(g.name)}">${esc(
              g.badge || avatar(g.name)
            )}${count ? `<span class="group-unread">${count > 99 ? "99+" : count}</span>` : ""}</button>`;
          })
          .join("")
      );
    }
    const railQuick = $("rail-quick");
    if (railQuick) {
      const open = Boolean(snap.status.quick_bar_open);
      if (railQuick.classList.contains("active") !== open) {
        railQuick.classList.toggle("active", open);
      }
    }
    const activeChannel = document.querySelector(`.channel[data-tab="${S.tab}"]`);
    document.querySelectorAll(".channel").forEach((el) => {
      const active = el === activeChannel;
      if (el.classList.contains("active") !== active) {
        el.classList.toggle("active", active);
      }
    });
    const badge = $("unread-badge");
    if (badge) {
      const total = unreadTotal();
      const text = total > 99 ? "99+" : String(total);
      if (badge.textContent !== text) badge.textContent = text;
      const hidden = total === 0;
      if (badge.classList.contains("hidden") !== hidden) {
        badge.classList.toggle("hidden", hidden);
      }
    }
  }

  function renderSidebar() {
    const snap = S.snap;
    if (!snap) return;
    const cfg = snap.config;
    const group = (cfg.groups || [])[snap.active_group] || { members: [] };
    const connected = (snap.roster || []).filter((p) => p.connected).length;
    setText("squad-name", group.name || "Squad");
    setText(
      "squad-sub",
      `${group.members ? group.members.length : 0} saved · ${connected} online`
    );
    const groupName = group.name || "Squad";
    const sq = $("squad-avatar");
    if (sq && S.squadAvatar !== groupName) {
      S.squadAvatar = groupName;
      sq.textContent = avatar(groupName);
      sq.setAttribute("style", avatarStyle(groupName));
    }
    setText("self-name", cfg.display_name || "Player");
    const self = $("self-avatar");
    const selfName = cfg.display_name || "Player";
    if (self && S.selfAvatar !== selfName) {
      S.selfAvatar = selfName;
      self.textContent = avatar(selfName);
      self.setAttribute("style", avatarStyle(selfName));
    }
    const st = snap.status;
    let statusText = "Voice active";
    if (st.muted && st.deafened) statusText = "Muted · deafened";
    else if (st.deafened) statusText = "Deafened";
    else if (st.muted) statusText = "Muted";
    else if (st.transmitting) statusText = "Transmitting";
    else if (st.audio.input_error) statusText = "Mic unavailable";
    else if (st.ptt_held) statusText = "Push-to-talk held";
    setText("self-status", statusText);

    /* Only rebuild the button contents when the state really changed. Doing
       this on every 120 ms snapshot detached the icon mid-click, which is why
       mute/deafen sometimes needed several clicks. */
    const voiceKey = `${Boolean(st.muted)}:${Boolean(st.deafened)}`;
    if (S.voiceUi !== voiceKey) {
      S.voiceUi = voiceKey;
      const muteBtn = $("btn-mute");
      if (muteBtn) {
        muteBtn.classList.toggle("on-danger", st.muted);
        muteBtn.title = st.muted ? "Unmute microphone" : "Mute microphone";
        muteBtn.innerHTML = `${icon(st.muted ? "mic-off" : "mic")}<span>${
          st.muted ? "Unmute" : "Mute"
        }</span>`;
      }
      const deafenBtn = $("btn-deafen");
      if (deafenBtn) {
        deafenBtn.classList.toggle("on-danger", st.deafened);
        deafenBtn.title = st.deafened ? "Undeafen" : "Deafen";
        deafenBtn.innerHTML = `${icon(st.deafened ? "headphones-off" : "headphones")}<span>${
          st.deafened ? "Undeafen" : "Deafen"
        }</span>`;
      }
    }
    const micFill = $("mic-fill");
    if (micFill) {
      const level = st.muted ? 0 : Math.min(1, Math.max(0, st.mic_level * 4.5));
      /* Scale on the compositor instead of animating `width`, which forced a
         layout pass every snapshot. */
      const pct = String(Math.round(level * 100));
      if (micFill.dataset.level !== pct) {
        micFill.dataset.level = pct;
        micFill.style.transform = `scaleX(${Number(pct) / 100})`;
      }
      const muted = Boolean(st.muted);
      if (micFill.classList.contains("muted") !== muted) {
        micFill.classList.toggle("muted", muted);
      }
    }

    renderRoster(snap.roster || []);
  }

  function renderRoster(roster) {
    /* Split the roster signature in two: structural changes rebuild the list,
       while speaking/ping updates only touch the affected row classes. The
       120 ms snapshot used to rebuild the whole list on every talk flicker,
       which caused avoidable layout work and cursor stutter. */
    const base = JSON.stringify(
      roster.map((p) => [p.name, p.addr, p.connected, p.muted, p.saved])
    );
    const dyn = JSON.stringify(roster.map((p) => [p.speaking, p.rtt_ms]));
    if (base === S.rosterSig) {
      if (dyn !== S.rosterDynSig) {
        S.rosterDynSig = dyn;
        updateRosterDynamic(roster);
      }
      return;
    }
    S.rosterSig = base;
    S.rosterDynSig = dyn;

    if (!roster.length) {
      setHTML(
        "roster",
        `<div class="roster-empty">No peers yet. Add a Tailscale IP in Settings → Squad, or wait for someone to join.</div>`
      );
      return;
    }

    const html = roster
      .map((p) => {
        const subParts = [];
        if (p.saved) subParts.push(`<span class="tag">saved</span>`);
        if (p.addr) subParts.push(`<span class="faint">${esc(p.addr)}</span>`);
        const actions = [];
        if (p.connected && isSockAddr(p.addr)) {
          actions.push(
            `<button class="icon-btn xs" data-action="ping_peer" data-addr="${esc(
              p.addr
            )}" title="Ping">${icon("bolt")}</button>`
          );
          actions.push(
            `<button class="icon-btn xs" data-action="toggle_peer_mute" data-addr="${esc(
              p.addr
            )}" title="${p.muted ? "Unmute" : "Mute"}">${icon(
              p.muted ? "mic-off" : "mic"
            )}</button>`
          );
        } else if (p.addr && isSockAddr(p.addr)) {
          actions.push(
            `<button class="icon-btn xs" data-action="disconnect_peer" data-addr="${esc(
              p.addr
            )}" title="Disconnect">${icon("close")}</button>`
          );
        }
        return `
        <div class="roster-row${p.speaking ? " speaking" : ""}${
          p.connected ? "" : " offline"
        }">
          <div class="avatar sm" style="${avatarStyle(p.name)}">${esc(avatar(p.name))}</div>
          <div class="roster-meta">
            <div class="roster-name">${esc(p.name)}${
          p.connected
            ? `<span class="ping ${pingClass(p.rtt_ms)}" title="Round-trip time"><span class="ping-dot"></span>${pingLabel(
                p.rtt_ms
              )}</span>`
            : ""
        }</div>
            <div class="roster-sub">${subParts.join(" ")}</div>
          </div>
          <div class="roster-actions">${actions.join("")}</div>
        </div>`;
      })
      .join("");
    setHTML("roster", html);
  }

  function updateRosterDynamic(roster) {
    const rows = document.querySelectorAll("#roster .roster-row");
    roster.forEach((p, idx) => {
      const row = rows[idx];
      if (!row) return;
      const speaking = Boolean(p.speaking);
      if (row.classList.contains("speaking") !== speaking) {
        row.classList.toggle("speaking", speaking);
      }
      const ping = row.querySelector(".ping");
      if (!ping) return;
      const kind = `ping ${pingClass(p.rtt_ms)}`;
      if (ping.className !== kind) ping.className = kind;
      const label = pingLabel(p.rtt_ms);
      const last = ping.lastChild;
      if (last && last.nodeType === 3) {
        if (last.textContent !== label) last.textContent = label;
      } else {
        ping.append(label);
      }
    });
  }

  const TAB_META = {
    chat: ["chat", "Chat", "Peer-to-peer chat · media of any size · stored locally"],
    soundboard: ["soundboard", "Soundboard", "Local playback is instant · everyone hears it live"],
    stickers: ["sticker", "Stickers", "Tap a sticker to send it to every connected peer"],
    music: ["music", "Music", "Search YouTube and listen together — play/pause/seek sync for everyone, volume stays yours"],
    files: ["file", "Files", "Host files or folders for the squad to download on demand"],
    settings: ["settings", "Settings", "Audio, squads, hotkeys, overlay and storage"],
  };

  function renderHeader() {
    const snap = S.snap;
    if (!snap) return;
    const meta = TAB_META[S.tab] || TAB_META.chat;
    setText("header-channel", meta[1]);
    setText("header-sub", meta[2]);
    if (S.headerTab !== S.tab) {
      S.headerTab = S.tab;
      setHTML("header-icon", icon(meta[0]));
      const counts =
        S.tab === "soundboard"
          ? `${snap.sounds.length} sounds`
          : S.tab === "stickers"
          ? `${snap.stickers.length} stickers`
          : "";
      let extra = "";
      if (S.tab === "chat") {
        extra = `<span class="small muted">${snap.roster.filter((p) => p.connected).length} online</span>`;
      } else if (counts) {
        extra = `<span class="small muted">${counts}</span>`;
      }
      setHTML("header-actions", extra);
    }
  }

  function renderQuick() {
    const snap = S.snap;
    if (!snap) return;
    const open = Boolean(snap.status.quick_bar_open);
    const bar = $("quickbar");
    if (bar) bar.classList.toggle("hidden", !open);
    if (!open) return;

    const sig = JSON.stringify([
      snap.sounds.map((s) => s.name),
      snap.stickers.map((s) => s.name),
    ]);
    if (sig !== S.quickSig) {
      S.quickSig = sig;
      const chips = [
        ...snap.sounds.slice(0, 5).map(
          (s) =>
            `<button class="quick-chip" data-action="quick_chip" data-query="${esc(
              s.name
            )}" title="${esc(s.name)}">${icon("play")}<span class="quick-label">${esc(
              s.name
            )}</span></button>`
        ),
        ...snap.stickers.slice(0, 5).map(
          (s) =>
            `<button class="quick-chip" data-action="quick_chip" data-query="${esc(
              s.name
            )}" title="${esc(s.name)}">${icon("sticker")}<span class="quick-label">${esc(
              s.name
            )}</span></button>`
        ),
      ];
      setHTML(
        "quick-chips",
        chips.length ? chips.join("") : `<span class="small faint">Add sounds or stickers to use quick play.</span>`
      );
    }
  }

  function chatEntryHTML(entry, prev) {
    const body = entry.body || {};
    const author = entry.sender || "Unknown";
    /* Discord-style grouping: consecutive messages from the same person
       collapse under one header. Stickers always stand alone (and break
       a group), as do system lines. */
    const prevBody = (prev && prev.body) || {};
    const grouped = Boolean(
      prev &&
        prev.sender === entry.sender &&
        Boolean(prev.is_self) === Boolean(entry.is_self) &&
        body.kind !== "sticker" &&
        body.kind !== "system" &&
        prevBody.kind !== "sticker" &&
        prevBody.kind !== "system" &&
        entry.at_ms - prev.at_ms >= 0 &&
        entry.at_ms - prev.at_ms < 5 * 60 * 1000
    );
    let inner = "";
    if (body.kind === "text") {
      const onlyEmoji = isEmojiOnly(body.text || "");
      inner = `<div class="msg-text${onlyEmoji ? " only-emoji" : ""}">${linkify(body.text || "")}</div>`;
    } else if (body.kind === "system") {
      return `<div class="chat-system">${esc(body.text || "")}</div>`;
    } else if (body.kind === "sticker") {
      inner = `<img class="msg-sticker" src="${mediaUrl(body.path)}" alt="${esc(
        body.label || "sticker"
      )}" loading="lazy" data-action="lightbox" data-src="${esc(
        mediaUrl(body.path)
      )}" data-label="${esc(body.label || "sticker")}">`;
    } else if (body.kind === "media") {
      if (body.is_image) {
        inner = `<img class="msg-image" src="${mediaUrl(body.path)}" alt="${esc(
          body.name || "image"
        )}" loading="lazy" data-action="lightbox" data-src="${esc(
          mediaUrl(body.path)
        )}" data-label="${esc(body.name || "image")}">
          <div class="row gap8" style="margin-top:6px">
            <button class="ghost sm" data-action="save_media_file" data-path="${esc(body.path)}">Save a copy…</button>
            <button class="ghost sm" data-action="open_path" data-path="${esc(body.path)}">Open</button>
          </div>`;
      } else {
        inner = `
          <div class="file-card" data-action="open_path" data-path="${esc(body.path)}">
            <div class="file-icon">${icon("file")}</div>
            <div class="file-meta">
              <div class="file-name">${esc(body.name || "file")}</div>
              <div class="file-size">${formatSize(body.size)} · downloaded to your media folder · click to open</div>
            </div>
            <button class="ghost sm" data-action="save_media_file" data-path="${esc(body.path)}">Save a copy…</button>
          </div>`;
      }
    }
    return `
      <div class="msg${body.kind === "sticker" ? " msg-sticker-row" : ""}${
      grouped ? " msg-grouped" : ""
    }">
        <div class="msg-avatar"><div class="avatar" style="${avatarStyle(
          author
        )}">${esc(avatar(author))}</div></div>
        <div class="msg-main">
          <div class="msg-head">
            <span class="msg-author">${esc(author)}</span>
            <span class="msg-time">${formatTime(entry.at_ms)}</span>
          </div>
          ${inner}
        </div>
      </div>`;
  }

  function renderChat() {
    const snap = S.snap;
    if (!snap || !Array.isArray(snap.chats)) return;
    const sig = `${S.chatRev}:${S.chat.length}`;
    if (sig === S.chatSig) return;
    S.chatSig = sig;

    const scroll = $("chat-scroll");
    const nearBottom =
      S.jumpBottom || !scroll || scroll.scrollTop + scroll.clientHeight >= scroll.scrollHeight - 48;
    if (S.jumpBottom) {
      S.jumpBottom = false;
      S.chatAtBottom = true;
      S.belowCount = 0;
    }

    let html = "";
    if (!S.chat.length) {
      const group = (snap.config.groups || [])[snap.active_group] || {};
      html = `
        <div class="chat-welcome">
          <div class="avatar" style="${avatarStyle(group.name || "Squad")}">${esc(
        avatar(group.name)
      )}</div>
          <h2>${esc(group.name || "Your squad")}</h2>
          <p>Chat, drop files of any size, fire soundboard clips and send stickers. Everything stays on your machines.</p>
          <div class="row">
            <button class="ghost" data-action="pick_media">${icon("file")}Host file</button>
            <button class="ghost" data-action="tab" data-tab="soundboard">${icon(
        "soundboard"
      )}Soundboard</button>
            <button class="ghost" data-action="tab" data-tab="stickers">${icon(
        "sticker"
      )}Stickers</button>
          </div>
        </div>`;
    } else {
      html = S.chat.map((entry, i) => chatEntryHTML(entry, S.chat[i - 1])).join("");
    }
    setHTML("chat-list", html);
    if (nearBottom && scroll) {
      scroll.scrollTop = scroll.scrollHeight;
      S.chatAtBottom = true;
    }
    updateChatJump();
  }


  /* ------------------------------------------------------------------ */
  /* screen sharing + music                                             */
  /* ------------------------------------------------------------------ */


  function openSourcePicker() {
    const root = $("modal-root");
    if (!root) return;
    const cfg = (S.snap && S.snap.config) || {};
    cmd("list_screen_sources", {});
    root.innerHTML = `
      <div class="modal-backdrop" data-action="modal_dismiss">
        <div class="modal" id="screen-picker">
          <h3>Share what?</h3>
          <p class="muted">Pick an entire display or a single window. System audio is included either way.</p>
          <div class="field-row"><span class="field-label">Quality</span>
            <select id="share-quality" class="text-input" style="max-width:240px">
              ${screenPresetOptions(screenPresetId(cfg))}
            </select>
          </div>
          <div id="source-list" class="source-list"></div>
          <p class="hint">Your last source and quality are remembered. On Wayland the system screen-share dialog opens so you can pick a specific window (just like Discord) or a whole display.</p>
          <div class="modal-actions" style="margin-top:12px">
            <button class="ghost" data-action="modal_cancel">Cancel</button>
          </div>
        </div>
      </div>`;
    document.body.classList.add("modal-open");
    S.pickerSig = "";
    renderSourcePicker();
  }

  function renderSourcePicker() {
    const list = $("source-list");
    if (!list || !S.snap) return;
    const sources = (S.snap.screen && S.snap.screen.sources) || [];
    const last = S.snap.config && S.snap.config.screen_source;
    const sig = sources.map((x) => x.id).join("|") + "|" + (last || "");
    if (sig === S.pickerSig) return;
    S.pickerSig = sig;
    if (!sources.length) {
      list.innerHTML = `<div class="music-empty">Looking for displays and windows…</div>`;
      return;
    }
    const row = (x) => `
      <button class="source-row" data-action="pick_source" data-source="${esc(x.id)}"
        data-label="${esc(x.label)}" ${x.minimized ? "disabled" : ""}>
        ${icon(x.kind === "window" ? "window" : "screen")}
        <span class="source-label">${esc(x.label)}</span>
        <span class="source-meta">${esc(x.detail)}</span>
        ${x.id === last ? `<span class="source-badge">last used</span>` : ""}
      </button>`;
    const portals = sources.filter((x) => x.kind === "portal");
    const monitors = sources.filter((x) => x.kind === "monitor");
    const windows = sources.filter((x) => x.kind !== "monitor" && x.kind !== "portal");
    list.innerHTML =
      (portals.length ? `<div class="source-head">System screen picker</div>` + portals.map(row).join("") : "") +
      (monitors.length ? `<div class="source-head">Entire screens</div>` + monitors.map(row).join("") : "") +
      (windows.length ? `<div class="source-head">Windows</div>` + windows.map(row).join("") : "");
  }

  function renderScreens() {
    const snap = S.snap;
    if (!snap) return;
    const shares = (snap.screen && snap.screen.shares) || [];
    shares.forEach((sh) => {
      if (sh.jpeg) S.screenJpeg.set(sh.key, sh.jpeg);
    });
    const stage = $("screen-stage");
    if (!stage) return;
    if (!shares.length) {
      stage.classList.add("hidden");
      stage.innerHTML = "";
      S.screenDigest = "";
      if (S.theaterKey && !snap.screen.sharing) S.theaterKey = "";
    } else {
      const digest =
        shares.map((sh) => [sh.key, sh.jpeg ? "j" : "", sh.width, sh.height, sh.video ? 1 : 0].join(":")).join("|") +
        "|" + S.theaterKey;
      if (digest !== S.screenDigest) {
        S.screenDigest = digest;
        const cards = shares
          .map((sh) => {
            const url = S.screenJpeg.get(sh.key);
            const big = S.theaterKey === sh.key ? " big" : "";
            const media = sh.video
              ? url
                ? `<img class="screen-img" data-action="screen_theater" data-key="${esc(sh.key)}" data-title="Click to ${S.theaterKey === sh.key ? "shrink" : "enlarge"}" src="${url}">`
                : `<div class="screen-wait">${icon("screen")}<span>Waiting for frames…</span></div>`
              : `<div class="screen-wait">${icon("vol")}<span>Audio-only share</span></div>`;
            return `<figure class="screen-card${big}">
              <figcaption>${icon("screen")}<span>${esc(sh.name)} is sharing${sh.video ? ` · ${sh.width}×${sh.height}` : " audio"}</span></figcaption>
              ${media}
            </figure>`;
          })
          .join("");
        stage.innerHTML = cards;
      }
      stage.classList.remove("hidden");
    }
    const sharing = Boolean(snap.screen && snap.screen.sharing);
    const video = Boolean(snap.screen && snap.screen.video);
    const btnScreen = $("btn-share-screen");
    if (btnScreen) {
      const label = btnScreen.querySelector("span");
      if (label) label.textContent = sharing && video ? "Stop screen" : "Share screen";
      btnScreen.classList.toggle("danger", sharing && video);
    }
    const btnAudio = $("btn-share-audio");
    if (btnAudio) {
      const label = btnAudio.querySelector("span");
      if (label) label.textContent = sharing && !video ? "Stop audio" : "Audio only";
      btnAudio.classList.toggle("danger", sharing && !video);
    }
  }

  function fmtClock(ms) {
    const total = Math.max(0, Math.floor((ms || 0) / 1000));
    const m = Math.floor(total / 60);
    const sec = total % 60;
    return `${m}:${String(sec).padStart(2, "0")}`;
  }

  function renderFiles() {
    const snap = S.snap;
    if (!snap || !snap.files) return;
    const sig = JSON.stringify(snap.files);
    if (sig === S.filesSig) return;
    S.filesSig = sig;
    const mine = snap.files.mine || [];
    setHTML(
      "files-mine",
      mine.length
        ? mine.map((f) => `<div class="field-row"><span class="hosted-name" title="${esc(f.path)}">${esc(f.name)}</span><span class="row gap8"><span class="hint">${formatSize(f.size)}</span><button class="icon-btn xs" data-action="host_remove" data-name="${esc(f.name)}" title="Stop hosting">${icon("trash")}</button></span></div>`).join("")
        : `<span class="hint">Not hosting anything yet.</span>`
    );
    const peers = snap.files.peers || [];
    setHTML(
      "files-peers",
      peers.length
        ? peers.map((p) => `<div class="hosted-peer"><div class="hosted-peer-name">${esc(p.name)}</div>${p.files.map((f) => `<div class="field-row"><span class="hosted-name" title="${esc(f.name)}">${esc(f.name)}</span><span class="row gap8"><span class="hint">${formatSize(f.size)}</span><button class="ghost sm" data-action="download_hosted" data-addr="${esc(p.addr)}" data-name="${esc(f.name)}">Download</button></span></div>`).join("")}</div>`).join("")
        : `<span class="hint">No connected peers are hosting files right now.</span>`
    );
  }

  function renderMusic() {
    const snap = S.snap;
    if (!snap || !snap.music) return;
    const music = snap.music;
    const track = music.track;
    const titleEl = $("music-title");
    if (titleEl) {
      titleEl.textContent = track ? track.title || "YouTube track" : "Nothing playing";
    }
    const stateEl = $("music-state");
    if (stateEl) {
      stateEl.textContent = !track
        ? "Search YouTube and press play — the whole squad listens together, queued by whoever picks the track."
        : music.error && !track.playing
        ? music.error
        : track.downloading
        ? `Downloading audio… ${track.download_progress == null ? "" : `${Math.round(track.download_progress * 100)}%`}`
        : !track.loaded
        ? "Waiting for the audio to finish loading…"
        : track.playing
        ? "Playing for everyone — play/pause/seek are synced, volume is yours alone."
        : "Paused for everyone.";
    }
    const dlBar = $("music-download-bar");
    const dlFill = $("music-download-fill");
    const dlLabel = $("music-download-label");
    if (dlBar && dlFill && dlLabel) {
      const pct = track && track.downloading && track.download_progress != null ? Math.round(track.download_progress * 100) : null;
      dlBar.classList.toggle("hidden", pct == null);
      if (pct != null) {
        dlFill.style.width = `${pct}%`;
        dlLabel.textContent = `Downloading ${pct}%`;
      }
    }
    const toggle = $("music-toggle");
    if (toggle && track) {
      const label = toggle.querySelector("span");
      const use = toggle.querySelector("use");
      const want = track.playing ? "Pause" : "Play";
      if (label && label.textContent !== want) label.textContent = want;
      if (use) {
        const href = track.playing ? "#i-pause" : "#i-play";
        if (use.getAttribute("href") !== href) use.setAttribute("href", href);
      }
    }
    const seek = $("music-seek");
    if (seek && track && !S.seekDrag && document.activeElement !== seek) {
      seek.max = Math.max(1, track.duration_ms || 1000);
      seek.value = Math.min(track.position_ms || 0, track.duration_ms || 1000);
    }
    const pos = $("music-pos");
    if (pos && track) pos.textContent = fmtClock(track.position_ms);
    const dur = $("music-dur");
    if (dur && track) dur.textContent = fmtClock(track.duration_ms);
    const vol = $("music-volume");
    const cfgVol = snap.config && snap.config.music_volume;
    if (vol && cfgVol != null && document.activeElement !== vol) {
      vol.value = cfgVol;
    }
    const note = $("music-note");
    if (note) {
      note.textContent = !music.yt_dlp_available
        ? "YouTube needs yt-dlp installed on this machine (pip install yt-dlp, or set TAILVOICE_YTDLP). Sync still works — everyone else can start tracks."
        : "";
    }
    const results = music.results || [];
    const queue = music.queue || [];
    const queueSig = JSON.stringify(queue);
    if (queueSig !== S.musicQueueSig) {
      S.musicQueueSig = queueSig;
      const queueBox = $("music-queue");
      if (queueBox) {
        if (!queue.length) {
          queueBox.innerHTML = "";
          queueBox.classList.add("hidden");
        } else {
          queueBox.classList.remove("hidden");
          queueBox.innerHTML = `
            <div class="music-queue-head">
              <span>Up next · ${queue.length}</span>
              <button class="ghost xs" data-action="music_queue_clear">Clear</button>
            </div>
            ${queue
              .map(
                (item, index) => `
              <div class="music-queue-row">
                <span class="music-queue-index">${index + 1}</span>
                <span class="music-queue-title" title="${esc(item.title)}">${esc(item.title)}</span>
                ${item.available === false ? `<span class="music-queue-missing">downloading</span>` : ""}
                <button class="icon-btn xs" data-action="music_queue_remove" data-index="${index}" title="Remove from queue" aria-label="Remove from queue">
                  ${icon("close")}
                </button>
              </div>`
              )
              .join("")}
            <button class="ghost sm music-queue-next" data-action="music_play_next">Play next now</button>`;
        }
      }
    }
    const sig = JSON.stringify([results, music.searching, music.track && music.track.video_id]);
    if (sig !== S.musicSig) {
      S.musicSig = sig;
      const box = $("music-results");
      if (box) {
        if (!results.length) {
          box.innerHTML = music.searching
            ? `<div class="music-empty">Searching YouTube…</div>`
            : `<div class="music-empty">No results yet — search above, then pick a track.</div>`;
        } else {
          box.innerHTML = results
            .map(
              (r) => `
            <div class="music-result-row">
              <button class="music-result" data-action="music_play" data-id="${esc(r.video_id)}" data-title="${esc(r.title)}" data-duration="${r.duration_ms || 0}">
                ${icon("music")}
                <span class="music-result-title">${esc(r.title)}</span>
                <span class="music-result-meta">${esc(r.author || "")} · ${fmtClock(r.duration_ms)}</span>
              </button>
              <button class="ghost sm music-queue-add" data-action="music_queue" data-id="${esc(r.video_id)}" data-title="${esc(r.title)}" data-duration="${r.duration_ms || 0}" title="Add to up next">Queue</button>
            </div>`
            )
            .join("");
        }
      }
    }
  }

  function renderSoundboard() {
    const snap = S.snap;
    if (!snap) return;
    const sig = JSON.stringify(snap.sounds.map((s) => [s.name, s.path]));
    if (sig === S.soundSig) return;
    S.soundSig = sig;
    const query = (($("sound-search") && $("sound-search").value) || "").toLowerCase();
    const items = snap.sounds.filter((s) => s.name.toLowerCase().includes(query));
    if (!items.length) {
      setHTML(
        "sound-grid",
        `<div class="empty">${
          snap.sounds.length
            ? "No sounds match that search."
            : "Soundboard is empty.<br>Add audio files up to 10 MB, or sync them from a peer."
        }</div>`
      );
      return;
    }
    setHTML(
      "sound-grid",
      items
        .map(
          (s) => `
      <button class="sound-card" data-action="play_sound" data-name="${esc(
        s.name
      )}" title="${esc(s.name)}">
        <div class="sound-top">
          <span class="sound-art">${icon("play")}</span>
          <span class="sound-meta">
            <span class="sound-name" title="${esc(s.name)}">${esc(s.name)}</span>
            <span class="sound-sub">${esc(s.ext.toUpperCase())} · play</span>
          </span>
        </div>
        <span class="sound-sub">Click to play for everyone</span>
        <span class="sound-actions">
          <span class="icon-btn xs" data-action="rename_sound" data-path="${esc(
            s.path
          )}" data-name="${esc(s.name)}" title="Rename">${icon("edit")}</span>
          <span class="icon-btn xs" data-action="delete_media" data-path="${esc(
            s.path
          )}" title="Delete">${icon("trash")}</span>
        </span>
      </button>`
        )
        .join("")
    );
  }

  function renderStickers() {
    const snap = S.snap;
    if (!snap) return;
    const sig = JSON.stringify(snap.stickers.map((s) => [s.name, s.path, s.ext]));
    if (sig !== S.stickerSig) {
      S.stickerSig = sig;
      const query = (($("sticker-search") && $("sticker-search").value) || "").toLowerCase();
      const items = snap.stickers.filter((s) => s.name.toLowerCase().includes(query));
      setHTML(
        "sticker-grid",
        items.length
          ? items
              .map(
                (s) => `
        <button class="sticker-card" data-action="send_sticker" data-name="${esc(s.name)}">
          <img src="${mediaUrl(s.path)}" alt="${esc(s.name)}" loading="lazy">
          <span class="sticker-name">${esc(s.name)}</span>
          <span class="sound-actions">
            <span class="icon-btn xs" data-action="delete_media" data-path="${esc(
              s.path
            )}" title="Delete">${icon("trash")}</span>
          </span>
        </button>`
              )
              .join("")
          : `<div class="empty">${
              snap.stickers.length
                ? "No stickers match that search."
                : "No stickers yet.<br>Add images up to 10 MB, or sync them from a peer."
            }</div>`
      );
    }

    renderStickerDrawer();
  }

  function renderStickerDrawer() {
    const snap = S.snap;
    if (!snap) return;
    const drawer = $("sticker-drawer");
    if (drawer) drawer.classList.toggle("hidden", !S.drawerOpen);
    const btn = $("sticker-toggle");
    if (btn) btn.classList.toggle("active", S.drawerOpen);
    if (!S.drawerOpen) return;
    const sig = JSON.stringify(snap.stickers.map((s) => [s.name, s.path]));
    if (sig === S.drawerSig) return;
    S.drawerSig = sig;
    setHTML(
      "sticker-drawer-grid",
      snap.stickers.length
        ? snap.stickers
            .slice(0, 200)
            .map(
              (s) => `
        <button class="sticker-pick" data-action="send_sticker" data-name="${esc(
          s.name
        )}" title="${esc(s.name)}">
          <img src="${mediaUrl(s.path)}" alt="${esc(s.name)}" loading="lazy">
        </button>`
            )
            .join("")
        : `<div class="empty">No stickers yet — add some in the Stickers tab.</div>`
    );
  }

  function dropdown(labelText, setting, options, value) {
    const items = options
      .map(([val, label]) => {
        const isSel = String(val) === String(value);
        return `<button class="dropdown-item${isSel ? " selected" : ""}" data-action="dropdown_pick" data-setting="${setting}" data-value="${esc(
          val
        )}">${esc(label)}</button>`;
      })
      .join("");
    return `<div class="dropdown" data-dropdown="${setting}">
      <button type="button" class="text-input dropdown-toggle" data-action="dropdown_toggle">
        <span class="dropdown-label">${esc(labelText)}</span>
        <svg class="icon dropdown-caret"><use href="#i-chevron"></use></svg>
      </button>
      <div class="dropdown-menu hidden">${items}</div>
    </div>`;
  }

  function themeLabel(value) {
    const found = THEMES.find(([v]) => v === value);
    return found ? found[1] : value || "Discord";
  }

  function cornerLabel(value) {
    const found = CORNERS.find(([v]) => v === value);
    return found ? found[1] : value || "Top Right";
  }

  function rangeRow(label, setting, field, value, min, max, step, scale, digits, suffix) {
    const shown = `${(Number(value) * scale).toFixed(digits)}${suffix}`;
    return `
      <div class="range-row">
        <span class="field-label">${esc(label)}</span>
        <input type="range" data-setting="${setting}" data-field="${field}"
          min="${min}" max="${max}" step="${step}" value="${value}">
        <span class="range-val" data-val-for="${setting}:${field}">${shown}</span>
      </div>`;
  }

  function switchRow(label, setting, field, checked) {
    return `
      <label class="switch">
        <input type="checkbox" data-setting="${setting}" data-field="${field}" ${
      checked ? "checked" : ""
    }>
        <span class="track"></span><span>${esc(label)}</span>
      </label>`;
  }

  function card(title, body, extra) {
    return `<section class="card">
      <div class="card-head"><h2>${esc(title)}</h2>${extra || ""}</div>
      <div class="card-body">${body}</div>
    </section>`;
  }

  function peerForMember(member, roster) {
    const wantName = (member.name || "").trim().toLowerCase();
    return (
      roster.find((p) => p.addr === member.addr) ||
      roster.find(
        (p) =>
          wantName &&
          p.name.trim().toLowerCase() === wantName &&
          (p.saved || !member.addr)
      ) ||
      null
    );
  }

  function renderSettings() {
    const snap = S.snap;
    if (!snap || S.tab !== "settings") return;
    const cfg = snap.config;
    const go = (cfg.groups || [])[snap.active_group] || { members: [] };
    const roster = snap.roster || [];
    const sig = JSON.stringify({
      groups: cfg.groups,
      active: snap.active_group,
      hotkeys: cfg.hotkeys,
      devices: snap.devices,
      theme: cfg.theme,
      paths: snap.paths,
      errors: [snap.status.audio, snap.status.hotkeys, snap.status.bind_error],
      net: [snap.status.bound_port, snap.status.tailscale_ip],
      peers: roster.map((p) => [p.name, p.addr, p.saved, p.connected, p.muted]),
      counts: [snap.sounds.length, snap.stickers.length],
      ptt: [cfg.push_to_talk, cfg.ptt_key],
      screen: [cfg.screen_max_width, cfg.screen_fps, cfg.screen_bitrate_kbps, cfg.screen_audio_volume, cfg.close_to_tray],
    });
    if (sig === S.settingsSig) return;
    S.settingsSig = sig;

    const sections = [];

    /* Profile + squad */
    sections.push(
      card(
        "Profile",
        `
        <div class="field">
          <span class="field-label">Display name</span>
          <div class="row gap8">
            <input id="set-name" class="text-input" type="text" maxlength="40" value="${esc(
              cfg.display_name
            )}" placeholder="Player">
            <button class="primary sm" data-action="save_name">Save</button>
          </div>
        </div>
        <div class="field">
          <span class="field-label">Theme</span>
          ${dropdown(
            themeLabel(cfg.theme),
            "theme",
            THEMES.map(([value, label]) => [value, label]),
            cfg.theme
          )}
        </div>
        ${switchRow("Join the selected squad automatically on launch", "auto_join", "value", cfg.auto_join_group)}`,
        `<span class="small faint">Name is shared with peers</span>`
      )
    );

    const members = (go.members || [])
      .map((m, idx) => {
        const peer = peerForMember(m, roster);
        const connected = Boolean(peer && peer.connected);
        return `
        <div class="member-row">
          <span class="member-dot${connected ? " on" : ""}"></span>
          <span class="member-meta">
            <span class="member-name">${esc(m.name || m.addr)}</span>
            <span class="member-addr">${esc(m.addr)}</span>
          </span>
          <span class="member-rtt">${
            connected ? pingLabel(peer.rtt_ms) : "offline"
          }</span>
          ${
            connected && peer && isSockAddr(peer.addr)
              ? `<button class="icon-btn xs" data-action="ping_peer" data-addr="${esc(
                  peer.addr
                )}" title="Ping">${icon("bolt")}</button>`
              : `<button class="icon-btn xs" data-action="connect_peer" data-addr="${esc(
                  m.addr
                )}" title="Connect">${icon("bolt")}</button>`
          }
          <button class="icon-btn xs" data-action="remove_member" data-group="${
            snap.active_group
          }" data-member="${idx}" title="Remove">${icon("trash")}</button>
        </div>`;
      })
      .join("");

    sections.push(
      card(
        "Squad members",
        `
        <div class="field-row">
          <span class="field-label">Squad</span>
          <span class="small muted">${esc(go.name || "Squad")} · ${
          (go.members || []).length
        } saved</span>
        </div>
        <div class="field">
          <div class="row gap8">
            <input id="member-name" class="text-input sm" type="text" placeholder="Name (optional)" maxlength="40">
            <input id="member-addr" class="text-input sm" type="text" placeholder="Tailscale IP or hostname" maxlength="120">
            <button class="primary sm" data-action="add_member">Add</button>
          </div>
          <span class="hint">Peers join over Tailscale. Ports are automatic — just the address is enough.</span>
        </div>
        <div class="divider"></div>
        ${members || `<span class="hint">Nobody added to this squad yet.</span>`}`
      )
    );

    /* Audio */
    const deviceList = (list) =>
      ["System default"].concat(list).map((name) => [name, name]);

    const audio = snap.status.audio || {};
    const inputErr = audio.input_error
      ? `<div class="error-panel">Microphone: ${esc(audio.input_error)}</div>`
      : "";
    const outputErr = audio.output_error
      ? `<div class="error-panel">Output: ${esc(audio.output_error)}</div>`
      : "";

    sections.push(
      card(
        "Voice & audio",
        `
        ${inputErr}${outputErr}
        <div class="field">
          <span class="field-label">Input device</span>
          ${dropdown(
            cfg.input_device || "System default",
            "input_device",
            deviceList(snap.devices.inputs || []),
            cfg.input_device || "System default"
          )}
        </div>
        <div class="field">
          <span class="field-label">Output device</span>
          ${dropdown(
            cfg.output_device || "System default",
            "output_device",
            deviceList(snap.devices.outputs || []),
            cfg.output_device || "System default"
          )}
        </div>
        <div class="row gap8">
          <button class="ghost sm" data-action="refresh_devices">${icon(
            "bolt"
          )}Refresh devices</button>
          <span class="hint">Backend: ${esc(audio.backend || "unknown")}</span>
        </div>
        <div class="divider"></div>
        ${rangeRow("Voice threshold", "audio", "vad_threshold", cfg.vad_threshold, 0.001, 0.25, 0.001, 100, 1, "%")}
        ${rangeRow("Mic gain", "audio", "mic_gain", cfg.mic_gain, 0, 3, 0.05, 100, 0, "%")}
        ${rangeRow("Voice volume", "audio", "master_voice_volume", cfg.master_voice_volume, 0, 2, 0.05, 100, 0, "%")}
        ${rangeRow("Soundboard (local)", "audio", "local_soundboard_volume", cfg.local_soundboard_volume, 0, 2, 0.05, 100, 0, "%")}
        ${rangeRow("Soundboard (remote)", "audio", "remote_soundboard_volume", cfg.remote_soundboard_volume, 0, 2, 0.05, 100, 0, "%")}
        <div class="divider"></div>
        ${switchRow("Push-to-talk (hold instead of voice activation)", "ptt", "value", cfg.push_to_talk)}
        <div class="field">
          <span class="field-label">Push-to-talk key</span>
          <div class="row gap8">
            <input id="set-ptt-key" class="text-input sm" type="text" value="${esc(
              cfg.ptt_key
            )}" placeholder="F8">
            <button class="ghost sm" data-action="save_ptt">Save</button>
          </div>
          <span class="hint">Examples: F8, Alt+Space, Ctrl+Shift+V. Global hotkeys need X11 or evdev access on Linux.</span>
        </div>`
      )
    );

    /* Per-peer volume */
    const peerRows = roster
      .filter((p) => p.addr && isSockAddr(p.addr))
      .map(
        (p) => `
      <div class="field">
        <div class="field-row">
          <span class="field-label">${esc(p.name)}</span>
          <span class="small faint">${pingLabel(p.rtt_ms)}</span>
        </div>
        <div class="row gap8">
          <input type="range" data-setting="peer_volume" data-addr="${esc(p.addr)}"
            min="0" max="2" step="0.05" value="${p.volume}"
            data-val-for="peer_volume:${esc(p.addr)}">
          <span class="range-val" data-val-for="peer_volume:${esc(p.addr)}">${Math.round(
          p.volume * 100
        )}%</span>
          <button class="icon-btn xs" data-action="toggle_peer_mute" data-addr="${esc(
            p.addr
          )}" title="${p.muted ? "Unmute" : "Mute"}">${icon(
          p.muted ? "mic-off" : "mic"
        )}</button>
        </div>
      </div>`
      )
      .join("");
    if (peerRows) {
      sections.push(card("Per-peer volume", peerRows));
    }

    /* Overlay */
    sections.push(
      card(
        "Overlay",
        `
        ${switchRow("Show a speaking/sticker overlay", "overlay", "enabled", cfg.overlay_enabled)}
        <div class="field">
          <span class="field-label">Corner</span>
          ${dropdown(
            cornerLabel(cfg.overlay_corner),
            "overlay_corner",
            CORNERS,
            cfg.overlay_corner
          )}
        </div>
        ${rangeRow("Size", "overlay", "size", cfg.overlay_size, 120, 520, 10, 1, 0, " px")}
        ${rangeRow("Duration", "overlay", "duration_ms", cfg.overlay_duration_ms, 400, 6000, 100, 1, 0, " ms")}
        ${rangeRow("Margin", "overlay", "margin", cfg.overlay_margin, 0, 200, 2, 1, 0, " px")}
        ${switchRow("Show my own stickers in the overlay", "overlay", "show_own_stickers", cfg.show_own_stickers_in_overlay)}
        <span class="hint">Always-on-top overlay: native on Linux/Wayland, a transparent click-through window on Windows — stickers and chat messages float over borderless/windowed-fullscreen games (exclusive fullscreen draws over any overlay). On X11 they still appear in chat.</span>`
      )
    );

    /* Auto sync */
    sections.push(
      card(
        "Auto-sync",
        `
        ${switchRow("Sync stickers with peers", "sync", "stickers", cfg.auto_sync_stickers)}
        ${switchRow("Sync soundboard with peers", "sync", "sounds", cfg.auto_sync_sounds)}
        <div class="row gap8">
          <button class="ghost sm" data-action="broadcast_inventory">${icon(
            "send"
          )}Share inventory now</button>
        </div>
        <span class="hint">Peers fetch missing files automatically. Stickers and sounds are capped at 10 MB per file.</span>`
      )
    );

    /* Hotkeys */
    const hotkeyRows = (cfg.hotkeys || [])
      .map(
        (hk, idx) => `
      <div class="hotkey-row">
        <span class="chip">${esc(hk.combo)}</span>
        <span class="member-meta"><span class="member-name">${esc(
          hotkeyActionLabel(hk.action)
        )}</span></span>
        <button class="icon-btn xs" data-action="remove_hotkey" data-index="${idx}" title="Remove">${icon(
          "trash"
        )}</button>
      </div>`
      )
      .join("");
    sections.push(
      card(
        "Hotkeys",
        `${hotkeyRows || `<span class="hint">No bindings yet.</span>`}
        <div class="divider"></div>
        <div class="row gap8" style="flex-wrap:wrap">
          <input id="hotkey-combo" class="text-input sm" style="max-width:150px" type="text" placeholder="Alt+1">
          <select id="hotkey-kind" class="text-input sm" style="max-width:170px">
            <option value="send_sticker">Send sticker</option>
            <option value="play_sound">Play sound</option>
            <option value="stop_sounds">Stop all sounds</option>
            <option value="toggle_mute">Toggle mute</option>
            <option value="toggle_deafen">Toggle deafen</option>
            <option value="toggle_quick_bar">Toggle quick bar</option>
          </select>
          <input id="hotkey-arg" class="text-input sm" style="max-width:190px" type="text" placeholder="Name (sticker/sound)">
          <button class="primary sm" data-action="add_hotkey">Add</button>
        </div>
        <span class="hint">Single keys like F8 and modifier combos like Ctrl+Shift+S both work.</span>`
      )
    );

    /* Storage + diagnostics */
    const pathRows = [
      ["Config", snap.paths.config_dir],
      ["Chat history", snap.paths.chat_dir],
      ["Sounds", snap.paths.sounds_dir],
      ["Stickers", snap.paths.stickers_dir],
      ["Media cache", snap.paths.cache_dir],
    ]
      .map(
        ([label, path]) => `
      <div class="hotkey-row">
        <span class="field-label" style="min-width:110px">${label}</span>
        <span class="member-addr" style="flex:1">${esc(path)}</span>
        <button class="icon-btn xs" data-action="open_path" data-path="${esc(
          path
        )}" title="Open folder">${icon("folder")}</button>
        <button class="icon-btn xs" data-action="copy" data-text="${esc(
          path
        )}" title="Copy path">${icon("file")}</button>
      </div>`
      )
      .join("");

    const netErrors = snap.status.bind_error
      ? `<div class="error-panel">${esc(snap.status.bind_error)}</div>`
      : "";
    const hot = snap.status.hotkeys || {};
    const hotNote = hot.evdev_permission_denied
      ? "evdev: permission denied (add your user to the input group)"
      : hot.global_hotkey_active
      ? "Global hotkeys active"
      : hot.evdev_devices_opened
      ? `${hot.evdev_devices_opened} evdev device(s) open`
      : "Global hotkeys inactive";

    sections.push(
      card(
        "Screen sharing & background",
        `
        <div class="field-row"><span class="field-label">Stream quality</span>
          <select class="text-input" style="max-width:240px" data-setting="screen_preset">${screenPresetOptions(screenPresetId(cfg))}</select>
          <span class="hint">Resolution and frame rate. 720p30 is a good balance; 1080p60 needs a fast Tailscale link.</span></div>
        ${rangeRow("Incoming screen/game audio volume", "audio", "screen_audio_volume", cfg.screen_audio_volume == null ? 1 : cfg.screen_audio_volume, 0, 2, 0.01, 100, 0, "%")}
        <div class="divider"></div>
        ${switchRow("Close window hides to the tray and keeps TailVoice running (voice, sharing, music)", "close_tray", "value", cfg.close_to_tray !== false)}
        <span class="hint">Use the tray icon (or Quit in Settings) to really exit. On Wayland, sharing opens the system dialog so you can pick a specific window or a full display (same as Discord).</span>`,
        `<span class="small faint">Games · movies · audio-only</span>`
      )
    );

    sections.push(
      card(
        "Storage & diagnostics",
        `
        ${netErrors}
        <div class="field-row"><span class="field-label">UDP port</span><span class="small muted">${
          snap.status.bound_port || "—"
        }</span></div>
        <div class="field-row"><span class="field-label">Tailscale IP</span><span class="small muted">${esc(
          snap.status.tailscale_ip || "not detected"
        )}</span></div>
        <div class="field-row"><span class="field-label">Hotkeys</span><span class="small muted">${esc(
          hotNote
        )}</span></div>
        <div class="field-row"><span class="field-label">Library</span><span class="small muted">${
          snap.sounds.length
        } sounds · ${snap.stickers.length} stickers</span></div>
        <div class="divider"></div>
        ${pathRows}
        <div class="row gap8" style="margin-top:6px">
          <button class="danger-ghost sm" data-action="quit">Quit TailVoice</button>
        </div>`,
        `<span class="small faint">TailVoice stays local-first</span>`
      )
    );

    setHTML("settings-content", sections.join(""));
    syncSettingValues(cfg);
    if (!window.__tvOpenOnce && window.__TAURI__) {
      window.__tvOpenOnce = true;
      const wrap = document.querySelector('.dropdown[data-dropdown="theme"]');
      if (wrap) toggleDropdown(wrap);
    }
  }

  function hotkeyActionLabel(action) {
    if (typeof action === "string") {
      return (
        {
          StopSounds: "Stop all sounds",
          ToggleMute: "Toggle mute",
          ToggleDeafen: "Toggle deafen",
          ToggleQuickBar: "Toggle quick bar",
        }[action] || action
      );
    }
    if (action && typeof action === "object") {
      const key = Object.keys(action)[0];
      const value = action[key];
      if (key === "SendSticker") return `Send sticker: ${value}`;
      if (key === "PlaySound") return `Play sound: ${value}`;
      return hotkeyActionLabel(key);
    }
    return String(action);
  }

  function syncSettingValues(cfg) {
    if (!cfg) return;
    const active = document.activeElement;
    const setValue = (el, value) => {
      if (!el || el === active) return;
      if (el.type === "checkbox") {
        el.checked = Boolean(value);
      } else if (String(el.value) !== String(value)) {
        el.value = value;
      }
    };
    setValue($("set-name"), cfg.display_name || "");
    setValue($("set-ptt-key"), cfg.ptt_key || "");

    const dropdownLabels = {
      theme: themeLabel(cfg.theme),
      input_device: cfg.input_device || "System default",
      output_device: cfg.output_device || "System default",
      overlay_corner: cornerLabel(cfg.overlay_corner),
    };
    Object.keys(dropdownLabels).forEach((setting) => {
      const wrap = document.querySelector(`.dropdown[data-dropdown="${setting}"]`);
      if (!wrap) return;
      const label = wrap.querySelector(".dropdown-label");
      if (label && label.textContent !== dropdownLabels[setting]) {
        label.textContent = dropdownLabels[setting];
      }
      wrap.querySelectorAll(".dropdown-item").forEach((item) => {
        item.classList.toggle(
          "selected",
          item.dataset.value === String(dropdownLabels[setting])
        );
      });
    });

    document.querySelectorAll('input[data-setting="audio"]').forEach((el) => {
      const field = el.dataset.field;
      if (field && field in cfg) setValue(el, cfg[field]);
      updateRangeLabel(el);
    });
    document.querySelectorAll('input[data-setting="overlay"]').forEach((el) => {
      const field = el.dataset.field;
      if (el.type === "checkbox") {
        const map = {
          enabled: cfg.overlay_enabled,
          show_own_stickers: cfg.show_own_stickers_in_overlay,
        };
        if (field in map) setValue(el, map[field]);
      } else {
        const map = {
          size: cfg.overlay_size,
          duration_ms: cfg.overlay_duration_ms,
          margin: cfg.overlay_margin,
        };
        if (field in map) setValue(el, map[field]);
        updateRangeLabel(el);
      }
    });
    document
      .querySelectorAll('input[data-setting="auto_join"], input[data-setting="ptt"]')
      .forEach((el) => {
        if (el.dataset.setting === "auto_join") setValue(el, cfg.auto_join_group);
        else setValue(el, cfg.push_to_talk);
      });
    document.querySelectorAll('input[data-setting="sync"]').forEach((el) => {
      setValue(
        el,
        el.dataset.field === "stickers" ? cfg.auto_sync_stickers : cfg.auto_sync_sounds
      );
    });
    const snap = S.snap;
    if (snap) {
      const byAddr = new Map(snap.roster.map((p) => [p.addr, p]));
      document.querySelectorAll('input[data-setting="peer_volume"]').forEach((el) => {
        const peer = byAddr.get(el.dataset.addr);
        if (peer) setValue(el, peer.volume);
        updateRangeLabel(el);
      });
    }
  }

  function updateRangeLabel(input) {
    const key = `${input.dataset.setting}:${input.dataset.field || input.dataset.addr}`;
    const label = document.querySelector(`[data-val-for="${CSS.escape(key)}"]`);
    if (!label) return;
    const value = Number(input.value);
    const setting = input.dataset.setting;
    let text;
    if (setting === "overlay" && input.dataset.field === "size") text = `${Math.round(value)} px`;
    else if (setting === "overlay" && input.dataset.field === "duration_ms")
      text = `${Math.round(value)} ms`;
    else if (setting === "overlay" && input.dataset.field === "margin")
      text = `${Math.round(value)} px`;
    else if (setting === "audio" && input.dataset.field === "vad_threshold")
      text = `${(value * 100).toFixed(1)}%`;
    else text = `${Math.round(value * 100)}%`;
    if (label.textContent !== text) label.textContent = text;
  }

  function renderToast() {
    const snap = S.snap;
    if (!snap) return;
    const toast = $("toast");
    if (!toast) return;
    const local =
      S.localToast && Date.now() < S.localToast.until ? S.localToast.message : null;
    if (!local) S.localToast = null;
    const msg = local || snap.status.toast;
    if (msg) {
      if (toast.textContent !== msg) toast.textContent = msg;
      toast.classList.remove("hidden");
    } else {
      toast.classList.add("hidden");
    }
  }

  function renderDropState() {
    /* CSS-only state; nothing to sync from the snapshot. */
  }

  /* ------------------------------------------------------------------ */
  /* scrolling / tab state                                              */
  /* ------------------------------------------------------------------ */

  function setTab(tab) {
    if (!TAB_META[tab]) return;
    S.tab = tab;
    if (tab === "chat") {
      if (S.chatAtBottom) clearGroupUnread(activeGroupIdx());
      S.chatSig = "";
      renderChat();
      updateChatJump();
      S.railSig = "";
      renderRail();
    }
    document.querySelectorAll(".view").forEach((el) => {
      el.classList.toggle("hidden", el.id !== `view-${tab}`);
    });
    S.headerTab = "";
    if (tab === "settings") S.settingsSig = "";
    renderHeader();
    renderSidebar();
    renderSettings();
    renderSoundboard();
    renderStickers();
    renderRail();
  }

  /* ------------------------------------------------------------------ */
  /* dialogs                                                            */
  /* ------------------------------------------------------------------ */

  function closeModal() {
    const root = $("modal-root");
    if (root) root.innerHTML = "";
    document.body.classList.remove("modal-open");
    const resolve = S.modalResolve;
    S.modalResolve = null;
    if (resolve) resolve(false);
  }

  function confirmDialog(title, body, confirmLabel) {
    const root = $("modal-root");
    if (!root) return Promise.resolve(false);
    return new Promise((resolve) => {
      S.modalResolve = resolve;
      root.innerHTML = `
        <div class="modal-backdrop" data-action="modal_dismiss">
          <div class="modal">
            <h3>${esc(title)}</h3>
            <p class="muted">${body}</p>
            <div class="modal-actions">
              <button class="ghost" data-action="modal_cancel">Cancel</button>
              <button class="primary" data-action="modal_confirm">${esc(
                confirmLabel || "Confirm"
              )}</button>
            </div>
          </div>
        </div>`;
      document.body.classList.add("modal-open");
    });
  }

  function promptDialog(title, label, value, maxLength) {
    const root = $("modal-root");
    if (!root) return Promise.resolve(false);
    return new Promise((resolve) => {
      S.modalResolve = resolve;
      root.innerHTML = `
        <div class="modal-backdrop" data-action="modal_dismiss">
          <div class="modal">
            <h3>${esc(title)}</h3>
            <div class="field">
              <span class="field-label">${esc(label)}</span>
              <input id="modal-input" class="text-input modal-input" type="text"
                maxlength="${Number(maxLength) || 48}" value="${esc(value)}" autocomplete="off">
            </div>
            <div class="modal-actions" style="margin-top:16px">
              <button class="ghost" data-action="modal_cancel">Cancel</button>
              <button class="primary" data-action="modal_prompt_confirm">Save</button>
            </div>
          </div>
        </div>`;
      document.body.classList.add("modal-open");
      window.setTimeout(() => {
        const input = $("modal-input");
        if (input) {
          input.focus();
          input.select();
        }
      }, 20);
    });
  }

  function addMemberDialog() {
    const root = $("modal-root");
    if (!root) return;
    root.innerHTML = `
      <div class="modal-backdrop" data-action="modal_dismiss">
        <div class="modal">
          <h3>Add person</h3>
          <p class="muted">Enter their Tailscale IP or hostname. The port is optional.</p>
          <div class="field">
            <span class="field-label">Name (optional)</span>
            <input id="add-member-name" class="text-input" type="text" maxlength="40"
              placeholder="e.g. Alex" autocomplete="off">
          </div>
          <div class="field">
            <span class="field-label">Address</span>
            <input id="add-member-addr" class="text-input" type="text" maxlength="120"
              placeholder="100.64.0.5 or 100.64.0.5:47777" autocomplete="off">
          </div>
          <div class="modal-actions" style="margin-top:16px">
            <button class="ghost" data-action="modal_cancel">Cancel</button>
            <button class="primary" data-action="member_dialog_add">Add person</button>
          </div>
        </div>
      </div>`;
    document.body.classList.add("modal-open");
    window.setTimeout(() => {
      const input = $("add-member-addr");
      if (input) input.focus();
    }, 20);
  }

  function submitAddMember() {
    const nameInput = $("add-member-name");
    const addrInput = $("add-member-addr");
    const name = ((nameInput && nameInput.value) || "").trim();
    const addr = ((addrInput && addrInput.value) || "").trim();
    if (!addr) {
      if (addrInput) addrInput.focus();
      return;
    }
    cmd("add_member", { name, addr }).then(() => closeModal());
  }

  function showLightbox(src, label) {
    const root = $("modal-root");
    if (!root) return;
    root.innerHTML = `
      <div class="modal-backdrop" data-action="modal_dismiss">
        <figure class="lightbox">
          <img src="${src}" alt="${esc(label || "image")}">
          <figcaption class="muted">${esc(label || "")}</figcaption>
        </figure>
      </div>`;
    document.body.classList.add("modal-open");
  }

  /* ------------------------------------------------------------------ */
  /* command plumbing                                                   */
  /* ------------------------------------------------------------------ */

  function queueAudio(field, value) {
    S.pending[field] = value;
    if (S.timer) return;
    S.timer = window.setTimeout(() => {
      S.timer = null;
      const pending = S.pending;
      S.pending = {};
      Object.keys(pending).forEach((key) => {
        if (key.startsWith("overlay:")) {
          cmd("set_overlay", { field: key.slice(8), value: pending[key] });
        } else {
          cmd("set_audio", { field: key, value: pending[key] });
        }
      });
    }, 60);
  }

  function addMember() {
    const name = ($("member-name") && $("member-name").value) || "";
    const addr = (($("member-addr") && $("member-addr").value) || "").trim();
    if (!addr) {
      cmd("add_member", { addr: "", name });
      return;
    }
    cmd("add_member", { addr, name }).then(() => {
      if ($("member-addr")) $("member-addr").value = "";
      if ($("member-name")) $("member-name").value = "";
    });
  }

  function addHotkey() {
    const combo = (($("hotkey-combo") && $("hotkey-combo").value) || "").trim();
    const kind = ($("hotkey-kind") && $("hotkey-kind").value) || "stop_sounds";
    const arg = (($("hotkey-arg") && $("hotkey-arg").value) || "").trim();
    cmd("add_hotkey", { combo, kind, arg }).then(() => {
      if ($("hotkey-combo")) $("hotkey-combo").value = "";
    });
  }

  /* Curated picker set. Bundle matching Twemoji SVGs into ui/twemoji/ to
     match these glyphs; Unicode is still what is sent over the wire. */
  const EMOJI_PICKER = [
    ["Smileys", "😀 😃 😄 😁 😆 😅 🤣 😂 🙂 🙃 🫠 😉 😊 😇 🥰 😍 🤩 😘 😗 😙 😋 😛 😜 🤪 😝 🤑 🤗 🤭 🫢 🤫 🤔 🫡 🤨 😐 😑 😶 🫥 😶‍🌫️ 😏 😒 🙄 😬 😮‍💨 🤥 🫨 😌 😔 😪 🤤 😴 😷 🤒 🤕 🤢 🤮 🤧 🥵 🥶 🥴 😵 😵‍💫 🤯 🤠 🥳 🥸 😎 🤓 🧐"],
    ["Faces & emotion", "😕 😟 🙁 ☹️ 😮 😯 😲 😳 🥺 🦄 😦 😧 😨 😰 😥 😢 😭 😱 😖 😣 😞 😓 😩 😫 🥱 😤 😡 😠 🤬 😈 👿 💀 ☠️ 💩 🤡 👹 👺 👻 👽 👾 🤖"],
    ["Gestures", "👋 🤚 🖐️ ✋ 🖖 🫳 🫴 👏 🙌 🫶 👐 🤲 🤝 🙏 ✍️ 💅 🤳 💪 🦾 🦿 🦵 🦶 👂 🦻 👃 🧠 🫀 🫁 🦷 🦴 👀 👁️ 👅 👄 🫦"],
    ["Hands & people", "👍 👎 👊 ✊ 🤛 🤜 👌 🤌 🤏 🤞 🫰 🤟 🤘 🤙 👈 👉 👆 👇 ☝️ 🫵 👶 🧒 👦 👧 🧑 👱 👨 🧔 👩 🧓 👴 👵 🙍 🙎 🙅 🙆 💁 🙋 🧏 🙇 🤦 🤷"],
    ["Hearts", "❤️ 🧡 💛 💚 💙 💜 🖤 🤍 🤎 💔 ❣️ 💕 💞 💓 💗 💖 💘 💝 💟 ☮️ ✝️ ☪️ 🕉️ ☸️ ✡️ 🔯 🕎 ☯️ ☦️ 🛐 ⛎ 🔮 📿 🧿"],
    ["Animals", "🐶 🐱 🐭 🐹 🐰 🦊 🐻 🐼 🐻‍❄️ 🐨 🐯 🦁 🐮 🐷 🐸 🐵 🙈 🙉 🙊 🐒 🐔 🐧 🐦 🦆 🦉 🦇 🐺 🐗 🐴 🦄 🐝 🐛 🦋 🐌 🐞 🐜 🦟 🦗 🕷️ 🐢 🐍 🦎 🦖 🦕 🐙 🦑 🦐 🦀 🐡 🐠 🐟 🐬 🐳 🐋 🦈"],
    ["Food & drink", "🍏 🍎 🍐 🍊 🍋 🍌 🍉 🍇 🍓 🫐 🍒 🍑 🥭 🍍 🥥 🥝 🍅 🍆 🥑 🥦 🥬 🥒 🌶️ 🫑 🌽 🥕 🫒 🧄 🧅 🥔 🍠 🥐 🥯 🍞 🧀 🍳 🍔 🍟 🌭 🍕 🌮 🌯 🍿 🍩 🍪 🎂 🍰 🧁 🍫 🍬 🍭 ☕ 🍵 🍺 🍻 🥂 🍷 🥃 🍸"],
    ["Objects & symbols", "⚽ 🏀 🏈 ⚾ 🎾 🏐 🎱 🎳 ⛳ 🚗 🚕 🚙 🚌 🚓 🚑 🚒 ✈️ 🚀 🛸 🚁 ⛵ 🚲 🛴 🏍️ ⌚ 📱 💻 ⌨️ 🖥️ 🖨️ 💾 💿 📷 🔋 🔌 💡 🔦 🕯️ 🧯 🛠️ 🔨 ⚙️ 🧰 🔧 🔩 ⚖️ 🔬 🧪 🧬 📚 📖 ✏️ 📌 ✂️ 🔑 🔒 🔓 🔔 🔕 📣 📢 💬 💭 🗯️ ♨️ 🚫 ⛔ 🔞 ☢️ ☣️ ⬆️ ⬇️ ➡️ ⬅️ ↕️ ↔️ ↩️ ↪️ ⤴️ ⤵️ 🔀 🔁 🔂 ▶️ ⏸️ ⏹️ ⏺️ ⏭️ ⏮️ ⏩ ⏪ ⏫ ⏬ ⏏️ 🔼 🔽"],
    ["Nature & misc", "🔥 ✨ ⭐ 🌟 💫 💥 ☄️ 🌈 ☀️ 🌤️ ⛈️ 🌩️ 🌧️ 🌦️ 🌨️ ❄️ ☃️ ⛄ 🌊 🌋 🏔️ 🏝️ 🏖️ 🌍 🌎 🌏 🪐 🌕 🌙 🌑 🌒 🌓 🌔 🌖 🌗 🌘"],
  ].map(([label, emojis]) => ({ label, emojis: emojis.split(" ").filter(Boolean) }));

  function renderEmojiPicker() {
    const pop = $("emoji-popover");
    if (!pop || pop.dataset.built) return;
    pop.dataset.built = "1";
    pop.innerHTML = EMOJI_PICKER.map(
      ({ label, emojis }) => `
        <div class="emoji-cat-label">${esc(label)}</div>
        <div class="emoji-grid">
          ${emojis.map((e) => `<button type="button" class="emoji-pick" data-action="emoji_pick" data-emoji="${esc(e)}" title="${esc(e)}">${esc(e)}</button>`).join("")}
        </div>`
    ).join("");
  }

  function closeEmojiPicker(refocus = true) {
    const pop = $("emoji-popover");
    if (pop) pop.classList.add("hidden");
    const btn = $("emoji-toggle");
    if (btn) btn.classList.remove("active");
    if (refocus) {
      const input = $("chat-input");
      if (input) input.focus();
    }
  }

  function toggleEmojiPicker() {
    const pop = $("emoji-popover");
    if (!pop) return;
    renderEmojiPicker();
    const willOpen = pop.classList.contains("hidden");
    pop.classList.toggle("hidden", !willOpen);
    const btn = $("emoji-toggle");
    if (btn) btn.classList.toggle("active", willOpen);
    if (willOpen) {
      const input = $("chat-input");
      if (input) input.focus();
    }
  }

  function insertEmoji(emoji) {
    const input = $("chat-input");
    if (!input) return;
    const start = input.selectionStart == null ? input.value.length : input.selectionStart;
    const end = input.selectionEnd == null ? start : input.selectionEnd;
    input.setRangeText(emoji, start, end, "end");
    input.focus();
  }

  function sendChat() {
    const input = $("chat-input");
    if (!input) return;
    const text = input.value;
    if (!text.trim()) return;
    input.value = "";
    cmd("send_chat", { text });
  }

  function sendQuick() {
    const input = $("quick-input");
    if (!input) return;
    const query = input.value.trim();
    if (!query) return;
    input.value = "";
    cmd("quick_play", { query });
  }

  function importDropped(paths) {
    if (!Array.isArray(paths) || !paths.length) return;
    if (S.tab === "soundboard") {
      cmd("import_paths", { kind: "sound", paths });
    } else if (S.tab === "stickers") {
      const images = paths.filter((p) => /\.(png|jpe?g|jfif|gif|webp|bmp)$/i.test(p));
      if (images.length) cmd("import_paths", { kind: "sticker", paths: images });
      else if (S.snap) cmd("share_media", { paths });
    } else {
      cmd("share_media", { paths });
    }
  }

  function closeAllDropdowns() {
    document.querySelectorAll(".dropdown-menu").forEach((menu) => {
      menu.classList.add("hidden");
    });
    document.querySelectorAll(".dropdown.open").forEach((wrap) => {
      wrap.classList.remove("open");
    });
  }

  function toggleDropdown(wrap) {
    if (!wrap) return;
    const menu = wrap.querySelector(".dropdown-menu");
    const wasOpen = menu && !menu.classList.contains("hidden");
    closeAllDropdowns();
    if (!wasOpen && menu) {
      menu.classList.remove("hidden");
      wrap.classList.add("open");
    }
  }

  function pickDropdown(setting, value, label) {
    const wrap = document.querySelector(`.dropdown[data-dropdown="${setting}"]`);
    if (wrap) {
      const text = wrap.querySelector(".dropdown-label");
      if (text) text.textContent = label;
      wrap.querySelectorAll(".dropdown-item").forEach((item) => {
        item.classList.toggle("selected", item.dataset.value === String(value));
      });
    }
    closeAllDropdowns();
    if (setting === "theme") {
      cmd("set_theme", { theme: value });
    } else if (setting === "input_device") {
      cmd("set_input_device", { device: value });
    } else if (setting === "output_device") {
      cmd("set_output_device", { device: value });
    } else if (setting === "overlay_corner") {
      cmd("set_overlay", { field: "corner", value });
    }
  }

  function toggleVoice(kind) {
    const st = S.snap && S.snap.status;
    if (!st) return;
    const field = kind === "mute" ? "muted" : "deafened";
    const next = !st[field];
    st[field] = next;
    if (field === "muted") {
      S.muteOverride = { value: next, until: Date.now() + 800 };
    } else {
      S.deafenOverride = { value: next, until: Date.now() + 800 };
    }
    renderSidebar();
    cmd(field === "muted" ? "toggle_mute" : "toggle_deafen");
  }

  function action(name, data, el) {
    switch (name) {
      case "dropdown_toggle":
        toggleDropdown(el && el.closest(".dropdown"));
        break;
      case "dropdown_pick":
        pickDropdown(data.setting, data.value, (el && el.textContent) || "");
        break;
      case "tab":
        setTab(data.tab);
        break;
      case "select_group":
        cmd("select_group", { index: Number(data.index) });
        break;
      case "toggle_add_group":
        $("add-group-form").classList.toggle("hidden");
        break;
      case "add_group": {
        const input = $("new-group-name");
        const value = ((input && input.value) || "").trim();
        if (!value) {
          if (input) input.focus();
          break;
        }
        cmd("add_group", { name: value }).then(() => {
          if (input) input.value = "";
          $("add-group-form").classList.add("hidden");
        });
        break;
      }
      case "remove_group":
        confirmDialog(
          "Remove this squad?",
          "Chat history stays on disk, but the squad and its member list are deleted.",
          "Remove squad"
        ).then((ok) => ok && cmd("remove_group", { index: S.snap.active_group }));
        break;
      case "toggle_mute":
        toggleVoice("mute");
        break;
      case "share_screen_toggle": {
        const sharing = Boolean(S.snap && S.snap.screen && S.snap.screen.sharing);
        if (sharing) cmd("stop_screen_share", {});
        else openSourcePicker();
        break;
      }
      case "pick_source": {
        const qualityEl = $("share-quality");
        const quality = qualityEl ? qualityEl.value : "720p30";
        closeModal();
        cmd("start_screen_share", {
          video: true,
          audio: true,
          source: data.source || "",
          label: data.label || "",
          quality,
        });
        break;
      }
      case "share_audio_toggle": {
        const sharing = Boolean(S.snap && S.snap.screen && S.snap.screen.sharing);
        if (sharing) cmd("stop_screen_share", {});
        else cmd("start_screen_share", { video: false, audio: true });
        break;
      }
      case "screen_theater": {
        const key = data.key || "";
        S.theaterKey = S.theaterKey === key ? "" : key;
        S.screenDigest = "";
        renderScreens();
        break;
      }
      case "music_search_btn": {
        const input = $("music-search");
        const query = input ? input.value.trim() : "";
        if (query) cmd("music_search", { query });
        break;
      }
      case "music_play":
        cmd("music_play_result", {
          video_id: data.id,
          title: data.title || "",
          duration_ms: Number(data.duration) || 0,
        });
        break;
      case "music_queue":
        cmd("music_queue_result", {
          video_id: data.id,
          title: data.title || "",
          duration_ms: Number(data.duration) || 0,
        });
        break;
      case "music_queue_remove":
        cmd("music_queue_remove", { index: Number(data.index) || 0 });
        break;
      case "music_queue_clear":
        cmd("music_queue_clear", {});
        break;
      case "music_play_next":
        cmd("music_play_next", {});
        break;
      case "pick_host_file":
        cmd("pick_host_file", {});
        break;
      case "music_toggle":
        cmd("music_toggle_play", {});
        break;
      case "music_stop":
        cmd("music_stop", {});
        break;
      case "toggle_deafen":
        toggleVoice("deafen");
        break;
      case "open_add_member":
        addMemberDialog();
        break;
      case "member_dialog_add":
        submitAddMember();
        break;
      case "rename_sound":
        promptDialog("Rename sound", "Sound name", data.name || "", 48).then((value) => {
          if (value) cmd("rename_sound", { path: data.path, name: value });
        });
        break;
      case "toggle_quick": {
        const open = Boolean(S.snap && S.snap.status.quick_bar_open);
        cmd("set_quick_bar", { open: !open }).then(() => {
          if (!open) {
            const input = $("quick-input");
            if (input) window.setTimeout(() => input.focus(), 60);
          }
        });
        break;
      }
      case "quick_chip": {
        const input = $("quick-input");
        if (input) input.value = data.query;
        sendQuick();
        break;
      }
      case "send_quick":
        sendQuick();
        break;
      case "send_chat":
        S.jumpBottom = true;
        S.chatAtBottom = true;
        S.belowCount = 0;
        clearGroupUnread(activeGroupIdx());
        sendChat();
        break;
      case "chat_jump":
        jumpToLatest();
        break;
      case "toggle_sticker_drawer":
        S.drawerOpen = !S.drawerOpen;
        S.drawerSig = "";
        renderStickerDrawer();
        break;
      case "pick_media":
        cmd("pick_files", { kind: "media", multiple: true });
        break;
      case "host_pick_file":
        cmd("host_pick_file");
        break;
      case "host_pick_folder":
        cmd("host_pick_folder");
        break;
      case "host_remove":
        cmd("host_remove", { name: data.name });
        break;
      case "host_clear":
        cmd("host_clear");
        break;
      case "download_hosted":
        cmd("download_hosted", { addr: data.addr, name: data.name });
        break;
      case "save_media_file":
        cmd("save_media_file", { path: data.path });
        break;
      case "toggle_emoji_picker":
        toggleEmojiPicker();
        break;
      case "emoji_pick":
        insertEmoji(data.emoji || "");
        break;
      case "pick_sound":
        cmd("pick_files", { kind: "sound", multiple: true });
        break;
      case "pick_sticker":
        cmd("pick_files", { kind: "sticker", multiple: true });
        break;
      case "play_sound":
        cmd("play_sound", { name: data.name });
        break;
      case "send_sticker":
        S.drawerOpen = false;
        S.drawerSig = "";
        renderStickerDrawer();
        cmd("send_sticker", { name: data.name });
        break;
      case "stop_sounds":
        cmd("stop_sounds");
        break;
      case "delete_media":
        confirmDialog(
          "Delete this file?",
          "It is removed from your local library. Peers keep their own copies.",
          "Delete"
        ).then((ok) => ok && cmd("delete_media", { path: data.path }));
        break;
      case "open_path":
        cmd("open_path", { path: data.path });
        break;
      case "open_url":
        cmd("open_url", { url: data.url });
        break;
      case "copy":
        if (navigator.clipboard) {
          navigator.clipboard.writeText(data.text || "").catch(() => {});
        }
        break;
      case "ping_peer":
        cmd("ping_peer", { addr: data.addr });
        break;
      case "connect_peer":
        cmd("connect_peer", { addr: data.addr });
        break;
      case "disconnect_peer":
        cmd("disconnect_peer", { addr: data.addr });
        break;
      case "toggle_peer_mute":
        cmd("toggle_peer_mute", { addr: data.addr });
        break;
      case "add_member":
        addMember();
        break;
      case "remove_member":
        confirmDialog("Remove member?", "They stay connected until you disconnect them.", "Remove").then(
          (ok) =>
            ok &&
            cmd("remove_member", {
              group: Number(data.group),
              member: Number(data.member),
            })
        );
        break;
      case "save_name": {
        const input = $("set-name");
        cmd("set_display_name", { name: (input && input.value) || "" });
        break;
      }
      case "save_ptt": {
        const input = $("set-ptt-key");
        cmd("set_ptt_key", { value: ((input && input.value) || "").trim() });
        break;
      }
      case "refresh_devices":
        cmd("refresh_devices");
        break;
      case "broadcast_inventory":
        cmd("broadcast_inventory");
        break;
      case "add_hotkey":
        addHotkey();
        break;
      case "remove_hotkey":
        cmd("remove_hotkey", { index: Number(data.index) });
        break;
      case "quit":
        confirmDialog("Quit TailVoice?", "Your squad and settings are saved first.", "Quit").then(
          (ok) => {
            if (ok && invoke) invoke("tv_quit").catch(() => {});
          }
        );
        break;
      case "modal_confirm": {
        const resolve = S.modalResolve;
        S.modalResolve = null;
        $("modal-root").innerHTML = "";
        document.body.classList.remove("modal-open");
        if (resolve) resolve(true);
        break;
      }
      case "modal_prompt_confirm": {
        const input = $("modal-input");
        const value = input ? input.value.trim() : "";
        const resolve = S.modalResolve;
        S.modalResolve = null;
        $("modal-root").innerHTML = "";
        document.body.classList.remove("modal-open");
        if (resolve) resolve(value || false);
        break;
      }
      case "modal_cancel":
      case "modal_dismiss":
        closeModal();
        break;
      case "lightbox":
        showLightbox(mediaUrl(data.src || (data.path || "")), data.label);
        break;
      default:
        break;
    }
  }

  /* ------------------------------------------------------------------ */
  /* events                                                             */
  /* ------------------------------------------------------------------ */

  document.addEventListener("click", (ev) => {
    const target = ev.target.closest("[data-action]");
    if (!target) {
      if (!ev.target.closest(".dropdown")) closeAllDropdowns();
      if (!ev.target.closest("#emoji-popover")) closeEmojiPicker(false);
      return;
    }
    if (target.dataset.action === "lightbox" || target.dataset.action === "open_path") {
      ev.preventDefault();
    }
    if (target.classList.contains("modal-backdrop")) {
      if (ev.target === target) action("modal_dismiss", target.dataset, target);
      return;
    }
    if (!target.dataset.action.startsWith("dropdown_")) closeAllDropdowns();
    action(target.dataset.action, target.dataset, target);
  });

  document.addEventListener("input", (ev) => {
    const el = ev.target;
    if (!el.dataset || !el.dataset.setting) return;
    if (el.dataset.setting === "audio") {
      updateRangeLabel(el);
      queueAudio(el.dataset.field, Number(el.value));
    } else if (el.dataset.setting === "overlay" && el.type === "range") {
      updateRangeLabel(el);
      queueAudio(`overlay:${el.dataset.field}`, Number(el.value));
    } else if (el.dataset.setting === "peer_volume") {
      updateRangeLabel(el);
      const addr = el.dataset.addr;
      const value = Number(el.value);
      debounceCmd(`peer_volume:${addr}`, 120, () =>
        cmd("set_peer_volume", { addr, volume: value })
      );
    } else if (el.dataset.setting === "theme") {
      /* select fires change */
    }
  });

  document.addEventListener("change", (ev) => {
    const el = ev.target;
    if (!el.dataset || !el.dataset.setting) return;
    const setting = el.dataset.setting;
    const field = el.dataset.field;
    if (setting === "theme") {
      cmd("set_theme", { theme: el.value });
    } else if (setting === "input_device") {
      cmd("set_input_device", { device: el.value });
    } else if (setting === "output_device") {
      cmd("set_output_device", { device: el.value });
    } else if (setting === "auto_join") {
      cmd("set_auto_join", { value: el.checked });
    } else if (setting === "ptt") {
      cmd("set_push_to_talk", { value: el.checked });
    } else if (setting === "sync") {
      cmd("set_auto_sync", { kind: field, value: el.checked });
    } else if (setting === "overlay") {
      const value = el.type === "checkbox" ? el.checked : el.value;
      cmd("set_overlay", { field, value });
      if (el.type === "range") updateRangeLabel(el);
    } else if (setting === "audio" && el.type === "range") {
      updateRangeLabel(el);
      queueAudio(field, Number(el.value));
    } else if (setting === "screen_preset") {
      cmd("set_screen_preset", { preset: el.value });
    } else if (setting === "close_tray") {
      cmd("set_close_to_tray", { enabled: el.checked });
    }
  });

  document.addEventListener(
    "wheel",
    (ev) => {
      const el = ev.target;
      if (el && el.type === "range") el.blur();
    },
    { passive: true }
  );

  document.addEventListener("keydown", (ev) => {
    if (ev.key === "Escape") {
      if (document.querySelector(".dropdown.open")) {
        closeAllDropdowns();
        return;
      }
      if (S.modalResolve) {
        closeModal();
        return;
      }
      const emojiPop = $("emoji-popover");
      if (emojiPop && !emojiPop.classList.contains("hidden")) {
        closeEmojiPicker();
        return;
      }
      if (S.drawerOpen) {
        S.drawerOpen = false;
        S.drawerSig = "";
        renderStickerDrawer();
      }
      return;
    }
    if (ev.key === "Enter" && !ev.shiftKey) {
      if (ev.target && ev.target.id === "modal-input") {
        ev.preventDefault();
        action("modal_prompt_confirm", {});
      } else if (ev.target && ev.target.id === "add-member-addr") {
        ev.preventDefault();
        submitAddMember();
      } else if (ev.target && ev.target.id === "chat-input") {
        ev.preventDefault();
        sendChat();
      } else if (ev.target && ev.target.id === "quick-input") {
        ev.preventDefault();
        sendQuick();
      } else if (ev.target && ev.target.id === "member-addr") {
        ev.preventDefault();
        addMember();
      } else if (ev.target && ev.target.id === "hotkey-combo") {
        ev.preventDefault();
        addHotkey();
      } else if (ev.target && ev.target.id === "music-search") {
        ev.preventDefault();
        action("music_search_btn", {});
      } else if (ev.target && ev.target.id === "set-name") {
        ev.preventDefault();
        action("save_name", {});
      } else if (ev.target && ev.target.id === "set-ptt-key") {
        ev.preventDefault();
        action("save_ptt", {});
      }
    }
  });

  const chatScrollEl = $("chat-scroll");
  if (chatScrollEl) {
    chatScrollEl.addEventListener(
      "scroll",
      () => {
        const atBottom =
          chatScrollEl.scrollTop + chatScrollEl.clientHeight >= chatScrollEl.scrollHeight - 48;
        if (atBottom === S.chatAtBottom && !S.belowCount) {
          updateChatJump();
          return;
        }
        S.chatAtBottom = atBottom;
        if (atBottom && S.tab === "chat") {
          S.belowCount = 0;
          clearGroupUnread(activeGroupIdx());
          S.railSig = "";
          renderRail();
        }
        updateChatJump();
      },
      { passive: true }
    );
  }

  const seekEl = $("music-seek");
  if (seekEl) {
    seekEl.addEventListener("pointerdown", () => (S.seekDrag = true));
    seekEl.addEventListener("pointerup", () => (S.seekDrag = false));
    seekEl.addEventListener("change", () => {
      cmd("music_seek", { position_ms: Number(seekEl.value) || 0 });
    });
  }
  const volEl = $("music-volume");
  if (volEl) {
    let volTimer = 0;
    const sendVolume = () => {
      window.clearTimeout(volTimer);
      volTimer = window.setTimeout(() => {
        cmd("set_music_volume", { volume: Number(volEl.value) });
      }, 40);
    };
    volEl.addEventListener("input", sendVolume);
    volEl.addEventListener("change", () => {
      window.clearTimeout(volTimer);
      cmd("set_music_volume", { volume: Number(volEl.value) });
    });
  }

  ["sound-search", "sticker-search"].forEach((id) => {
    const input = $(id);
    if (!input) return;
    input.addEventListener("input", () => {
      if (id === "sound-search") {
        S.soundSig = "";
        renderSoundboard();
      } else {
        S.stickerSig = "";
        renderStickers();
      }
    });
  });

  function setupDragDrop() {
    const overlay = $("drop-overlay");
    const show = (on) => {
      if (overlay) overlay.classList.toggle("hidden", !on);
    };
    const webview = tauri.webview && tauri.webview.getCurrentWebview
      ? tauri.webview.getCurrentWebview()
      : null;
    if (webview && webview.onDragDropEvent) {
      webview.onDragDropEvent((event) => {
        const payload = event.payload || {};
        if (payload.type === "enter" || payload.type === "over") show(true);
        else if (payload.type === "drop") {
          show(false);
          importDropped(payload.paths);
        } else show(false);
      });
      return;
    }
    /* Browser fallback: no paths available, but keep the affordance honest. */
    let depth = 0;
    window.addEventListener("dragenter", (ev) => {
      ev.preventDefault();
      depth += 1;
      show(true);
    });
    window.addEventListener("dragover", (ev) => ev.preventDefault());
    window.addEventListener("dragleave", () => {
      depth = Math.max(0, depth - 1);
      if (!depth) show(false);
    });
    window.addEventListener("drop", (ev) => {
      ev.preventDefault();
      depth = 0;
      show(false);
    });
  }

  function boot() {
    if (!invoke) {
      $("chat-list").innerHTML = `<div class="empty">TailVoice could not reach the Tauri backend. Launch the desktop app instead of opening this file directly.</div>`;
      return;
    }
    setupDragDrop();
    document.addEventListener("pointerdown", primeNotifyAudio, { passive: true });
    document.addEventListener("keydown", primeNotifyAudio);
    try {
      if (typeof Notification !== "undefined" && Notification.requestPermission) {
        Notification.requestPermission().catch(() => {});
      }
    } catch (err) {
      console.warn("notification permission failed", err);
    }
    invoke("tv_snapshot")
      .then(apply)
      .catch((err) => {
        console.error(err);
        $("chat-list").innerHTML = `<div class="empty">Failed to load TailVoice state.</div>`;
      });
    if (listen) {
      listen("tailvoice-state", (event) => apply(event.payload));
    }
    const channel = (location.hash || "").replace("#", "");
    if (TAB_META[channel]) setTab(channel);
    else setTab("settings");
  }

  boot();
})();
