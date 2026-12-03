'use strict';
// pwifi full-bleed touch HUD viewer.
// Live video: HEVC MSE over WebSocket (/ws/camN) with automatic fallback to
// on-demand H.264 MSE (/ws/camN_h264) and native HLS (/hls/camN/index.m3u8).

const $ = (s, el = document) => el.querySelector(s);
const h = (tag, attrs = {}, ...kids) => {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
    else if (v !== false && v != null) e.setAttribute(k, v === true ? '' : v);
  }
  for (const k of kids) e.append(k);
  return e;
};

const ui = {
  layout: localStorage.getItem('layout') || 'single',
  fit: localStorage.getItem('fit') || 'cover',
  main: localStorage.getItem('main') || null,
  inset: localStorage.getItem('inset') || null,
};
const cams = new Map(); // name -> {status, player}
let lastRadio = null;
let lastDisk = null;

const save = () => {
  for (const k of ['layout', 'fit', 'main', 'inset']) {
    if (ui[k]) localStorage.setItem(k, ui[k]);
  }
};

function mseClass() {
  return window.ManagedMediaSource || window.MediaSource || null;
}

function wsUrl(path) {
  const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
  return `${proto}//${location.host}${path}`;
}

// ---------------------------------------------------------------- HUD auto-hide
let hudTimer = null;
function wakeHud(keep = false) {
  document.body.classList.add('hud-awake');
  clearTimeout(hudTimer);
  if (!keep && !$('#rec-dialog').open && !$('#set-dialog').open) {
    hudTimer = setTimeout(() => {
      if (!$('#rec-dialog').open && !$('#set-dialog').open) {
        document.body.classList.remove('hud-awake');
      }
    }, 5000);
  }
}

function toggleHud() {
  if (document.body.classList.contains('hud-awake')) {
    clearTimeout(hudTimer);
    document.body.classList.remove('hud-awake');
  } else {
    wakeHud();
  }
}

$('#hud-dock').addEventListener('pointerdown', () => wakeHud());
$('#hud-status').addEventListener('click', (e) => { e.stopPropagation(); toggleHud(); });

// Swipe left/right on the stage to switch cameras when multiple exist
let touchStartX = null;
let touchStartY = null;
$('#stage').addEventListener('touchstart', (e) => {
  if (e.touches.length === 1) {
    touchStartX = e.touches[0].clientX;
    touchStartY = e.touches[0].clientY;
  }
}, { passive: true });

$('#stage').addEventListener('touchend', (e) => {
  if (touchStartX == null || e.changedTouches.length !== 1) return;
  const dx = e.changedTouches[0].clientX - touchStartX;
  const dy = e.changedTouches[0].clientY - touchStartY;
  touchStartX = touchStartY = null;
  if (Math.abs(dx) > 65 && Math.abs(dx) > Math.abs(dy) * 1.5) {
    const names = online();
    if (names.length > 1) {
      const idx = names.indexOf(ui.main);
      const next = names[(idx + (dx < 0 ? 1 : names.length - 1)) % names.length];
      selectMain(next);
      wakeHud();
    }
  }
}, { passive: true });

// ---------------------------------------------------------------- player
class Player {
  constructor(name) {
    this.name = name;
    this.video = h('video', { muted: true, autoplay: true, playsinline: true });
    this.video.muted = true;
    this.video.disableRemotePlayback = true;
    this.tag = h('div', { class: 'tile-tag' }, name);
    this.msgText = h('span', {}, 'Connecting...');
    this.msg = h('div', { class: 'msg' }, this.msgText);
    this.guides = guidesSvg();
    this.el = h('div', { class: 'tile', 'data-cam': name, onclick: () => onTileClick(name) },
      this.video, this.guides, this.tag, this.msg);
    this.lastFrame = Date.now();
    this.attempt = 0;

    const markLive = () => {
      this.lastFrame = Date.now();
      this.gotFrame = true;
      this.msg.hidden = true;
    };
    const tick = () => {
      markLive();
      this.video.requestVideoFrameCallback?.(tick);
    };
    if (this.video.requestVideoFrameCallback) this.video.requestVideoFrameCallback(tick);
    this.video.addEventListener('playing', markLive);
    this.video.addEventListener('timeupdate', markLive);

    this.start();
    this.watch = setInterval(() => this.watchdog(), 2000);
  }

  setMsg(t) {
    this.msgText.textContent = t;
    this.msg.hidden = false;
  }

  sources() {
    const MS = mseClass();
    const out = [];
    if (MS) {
      const codec = cams.get(this.name)?.status?.codec || 'hvc1.1.6.L93.B0';
      if (MS.isTypeSupported(`video/mp4; codecs="${codec}"`) || MS.isTypeSupported('video/mp4; codecs="hvc1.1.6.L93.B0"')) {
        out.push(['ws', `/ws/${this.name}`]);
      }
      if (MS.isTypeSupported('video/mp4; codecs="avc1.42E01F"')) {
        out.push(['ws', `/ws/${this.name}_h264`]);
      }
    }
    if (this.video.canPlayType('application/vnd.apple.mpegurl')) {
      out.push(['hls', `/hls/${this.name}/index.m3u8`]);
    }
    if (!out.length && MS) out.push(['ws', `/ws/${this.name}_h264`]);
    return out;
  }

  async start() {
    this.stop();
    const list = this.sources();
    if (!list.length) {
      this.setMsg('Browser cannot play MSE or HLS video');
      return;
    }
    const [kind, path] = list[this.attempt % list.length];
    this.kind = kind;
    this.started = Date.now();
    this.lastFrame = Date.now();
    this.gotFrame = false;
    this.setMsg('Connecting...');
    try {
      if (kind === 'ws') this.startWsMse(path);
      else this.startHls(path);
    } catch (e) {
      this.setMsg(`${this.name}: ${e.message}`);
      this.attempt++;
      this.retry = setTimeout(() => this.start(), 1500);
    }
  }

  startHls(path) {
    this.video.src = path;
    this.video.play().catch(() => {});
  }

  startWsMse(path) {
    const MS = mseClass();
    const ms = new MS();
    this.ms = ms;
    const objUrl = URL.createObjectURL(ms);
    this.objUrl = objUrl;
    this.video.src = objUrl;

    let sb = null;
    const queue = [];
    let pendingCodec = null;
    let closed = false;

    const pump = () => {
      if (closed || !sb || sb.updating || ms.readyState !== 'open') return;
      if (queue.length > 0) {
        let chunk;
        if (queue.length === 1) {
          chunk = queue.shift();
        } else {
          let total = 0;
          for (const b of queue) total += b.byteLength;
          const merged = new Uint8Array(total);
          let off = 0;
          for (const b of queue) {
            merged.set(new Uint8Array(b), off);
            off += b.byteLength;
          }
          queue.length = 0;
          chunk = merged.buffer;
        }
        try {
          sb.appendBuffer(chunk);
        } catch (e) {
          if (e.name === 'QuotaExceededError' && this.video.buffered.length > 0) {
            queue.unshift(chunk);
            const start = this.video.buffered.start(0);
            const safeCut = Math.max(start, this.video.currentTime - 22);
            if (safeCut > start + 1) {
              try { sb.remove(start, safeCut); } catch (_) { /* ignore */ }
            }
          } else {
            this.failSource('decode error');
          }
        }
        return;
      }
      // Keep >2 full GOPs (~18 s each) before pruning, and only evict well behind
      // currentTime so MSE's coded-frame-removal algorithm never wipes the active GOP.
      if (this.video.buffered.length > 0) {
        const start = this.video.buffered.start(0);
        const end = this.video.buffered.end(this.video.buffered.length - 1);
        const safeCut = this.video.currentTime - 25;
        if (end - start > 50 && safeCut > start + 5) {
          try { sb.remove(start, safeCut); } catch (_) { /* ignore */ }
        }
      }
    };

    const initSourceBuffer = () => {
      if (closed || sb || !pendingCodec || ms.readyState !== 'open') return;
      const candidates = pendingCodec.startsWith('hvc1.')
        ? [pendingCodec, 'hvc1.1.6.L93.B0', 'hev1.1.6.L93.B0']
        : [pendingCodec];
      const mime = candidates.map((c) => `video/mp4; codecs="${c}"`).find((m) => MS.isTypeSupported(m));
      if (!mime) {
        this.failSource(`unsupported codec ${pendingCodec}`);
        return;
      }
      try {
        sb = ms.addSourceBuffer(mime);
        sb.mode = 'segments';
      } catch (e) {
        this.failSource(e.message);
        return;
      }
      sb.addEventListener('updateend', () => {
        if (closed) return;
        if (this.video.buffered.length > 0) {
          const bStart = this.video.buffered.start(0);
          const bEnd = this.video.buffered.end(this.video.buffered.length - 1);
          const lag = bEnd - this.video.currentTime;
          if (!this.gotFrame || this.video.currentTime < bStart || lag > 2.0) {
            this.video.currentTime = Math.max(bStart, bEnd - 0.15);
            this.video.playbackRate = 1.0;
          } else if (lag > 0.45) {
            this.video.playbackRate = 1.06;
          } else if (lag < 0.2 && this.video.playbackRate !== 1.0) {
            this.video.playbackRate = 1.0;
          }
          if (this.video.paused) this.video.play().catch(() => {});
        }
        pump();
      });
      pump();
    };

    ms.addEventListener('sourceopen', initSourceBuffer);

    const ws = new WebSocket(wsUrl(path));
    ws.binaryType = 'arraybuffer';
    this.ws = ws;
    this.cleanupWs = () => { closed = true; };

    ws.onmessage = (ev) => {
      if (closed || this.ws !== ws) return;
      if (typeof ev.data === 'string') {
        try {
          const meta = JSON.parse(ev.data);
          if (meta.codec) {
            pendingCodec = meta.codec;
            initSourceBuffer();
          }
        } catch (_) { /* ignore */ }
        return;
      }
      queue.push(ev.data);
      pump();
    };

    ws.onerror = () => {
      if (this.ws === ws) this.failSource('stream error');
    };

    ws.onclose = () => {
      if (this.ws === ws && !closed) {
        this.setMsg('Reconnecting...');
        this.retry = setTimeout(() => this.start(), 1200);
      }
    };
  }

  failSource(reason) {
    this.setMsg(`${this.name}: ${reason}`);
    if (!this.gotFrame) this.attempt++;
    this.stop();
    this.retry = setTimeout(() => this.start(), 1200);
  }

  stop() {
    clearTimeout(this.retry);
    if (this.cleanupWs) { this.cleanupWs(); this.cleanupWs = null; }
    if (this.ws) { const w = this.ws; this.ws = null; try { w.close(); } catch (_) {} }
    if (this.objUrl) { URL.revokeObjectURL(this.objUrl); this.objUrl = null; }
    this.ms = null;
    this.video.removeAttribute('src');
    this.video.load();
  }

  watchdog() {
    const st = cams.get(this.name)?.status;
    const idle = Date.now() - this.lastFrame;
    if (st && !st.streaming) { this.setMsg('Camera not sending video'); return; }
    const limit = Date.now() - this.started < 12000 ? 12000 : 5000;
    if (idle > limit) {
      if (!this.gotFrame) this.attempt++;
      this.setMsg('Reconnecting...');
      this.start();
    }
  }

  apply(st) {
    this.tag.textContent = st.label || st.name;
    this.el.classList.toggle('mirror', !!st.mirror);
    this.el.classList.toggle('flip', !!st.flip);
    this.guides.style.display = st.guides ? '' : 'none';
    const b = st.brightness ?? 100, c = st.contrast ?? 100;
    this.video.style.filter = b === 100 && c === 100 ? '' : `brightness(${b}%) contrast(${c}%)`;
  }
}

// High-contrast automotive backup trajectory guides
function guidesSvg() {
  const ns = 'http://www.w3.org/2000/svg';
  const svg = document.createElementNS(ns, 'svg');
  svg.setAttribute('class', 'guides');
  svg.setAttribute('viewBox', '0 0 100 100');
  svg.setAttribute('preserveAspectRatio', 'none');

  const addLine = (x1, y1, x2, y2, color, width) => {
    const shadow = document.createElementNS(ns, 'line');
    shadow.setAttribute('x1', x1); shadow.setAttribute('y1', y1);
    shadow.setAttribute('x2', x2); shadow.setAttribute('y2', y2);
    shadow.setAttribute('stroke', 'rgba(0,0,0,0.65)');
    shadow.setAttribute('stroke-width', width + 1.4);
    shadow.setAttribute('stroke-linecap', 'round');
    shadow.setAttribute('vector-effect', 'non-scaling-stroke');
    svg.append(shadow);

    const l = document.createElementNS(ns, 'line');
    l.setAttribute('x1', x1); l.setAttribute('y1', y1);
    l.setAttribute('x2', x2); l.setAttribute('y2', y2);
    l.setAttribute('stroke', color);
    l.setAttribute('stroke-width', width);
    l.setAttribute('stroke-linecap', 'round');
    l.setAttribute('vector-effect', 'non-scaling-stroke');
    svg.append(l);
  };

  const band = (y1, y2, color) => {
    const w1 = 16 + (y1 - 54) * 0.62;
    const w2 = 16 + (y2 - 54) * 0.62;
    addLine(50 - w1, y1, 50 - w2, y2, color, 3.2);
    addLine(50 + w1, y1, 50 + w2, y2, color, 3.2);
    // Horizontal tick marks
    addLine(50 - w1, y1, 50 - w1 + 5, y1, color, 2.4);
    addLine(50 + w1 - 5, y1, 50 + w1, y1, color, 2.4);
  };

  band(54, 70, '#22c55e');
  band(70, 85, '#f59e0b');
  band(85, 99, '#ef4444');
  // Center hitch alignment tick
  addLine(50, 93, 50, 99, 'rgba(255,255,255,0.85)', 2.2);

  svg.style.display = 'none';
  return svg;
}

// ---------------------------------------------------------------- layout & HUD sync
function online() {
  return [...cams.keys()].sort((a, b) => a.localeCompare(b, undefined, { numeric: true }));
}

function activeCam() {
  return ui.main ? cams.get(ui.main) : null;
}

function updateSettings(cam, patch) {
  return fetch('/api/settings', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ cam, ...patch }),
  }).then(poll);
}

function render() {
  const names = online();
  $('#empty').hidden = names.length > 0;
  if (!names.includes(ui.main)) ui.main = names[0] || null;
  if (!names.includes(ui.inset) || ui.inset === ui.main) ui.inset = names.find((n) => n !== ui.main) || null;

  const stage = $('#stage');
  stage.dataset.layout = ui.layout === 'pip' && !ui.inset ? 'single' : ui.layout;
  stage.dataset.fit = ui.fit;

  const cols = names.length <= 1 ? 1 : names.length <= 4 ? 2 : 3;
  stage.style.gridTemplateColumns = ui.layout === 'grid' ? `repeat(${cols}, 1fr)` : '';

  for (const n of names) {
    const el = cams.get(n).player.el;
    el.classList.toggle('main', n === ui.main);
    el.classList.toggle('inset', n === ui.inset);
    el.style.order = n === ui.main ? 0 : 1;
  }

  // Camera switcher pills (only shown when > 1 camera)
  const nav = $('#cams');
  if (names.length > 1) {
    nav.replaceChildren(...names.map((n) => {
      const st = cams.get(n).status;
      const dot = h('span', { class: 'dot ' + (st.streaming ? 'ok' : st.online ? 'warn' : '') });
      return h('button', {
        class: 'cam-btn',
        'aria-pressed': n === ui.main,
        onclick: () => { selectMain(n); wakeHud(); },
      }, dot, st.label || n);
    }));
  } else {
    nav.replaceChildren();
  }

  // Top HUD status pill
  const cur = activeCam()?.status;
  const dot = $('#status-dot');
  dot.className = 'dot ' + (cur?.streaming ? 'ok' : cur?.online ? 'warn' : '');
  $('#status-name').textContent = cur ? (cur.label || cur.name) : 'No camera';
  $('#status-meta').textContent = cur?.streaming ? `${Math.round(cur.fps)} fps` : cur?.online ? 'linked' : '';

  // Camera battery pill (level from the camera's own status frames)
  const bat = $('#hud-battery');
  if (cur?.battery_level != null) {
    $('#battery-cells').dataset.lvl = String(cur.battery_level);
    $('#battery-sun').toggleAttribute('hidden', !cur.solar); // SVG has no .hidden property
    $('#battery-text').textContent = cur.battery_level === 0 ? 'Low' : '';
    bat.title = batteryText(cur);
    bat.hidden = false;
  } else {
    bat.hidden = true;
  }

  // Signal pill
  const sig = $('#hud-signal');
  if (lastRadio && lastRadio.rssi_dbm != null) {
    const dbm = lastRadio.rssi_dbm;
    const lvl = dbm >= -55 ? 4 : dbm >= -67 ? 3 : dbm >= -78 ? 2 : 1;
    $('#signal-bars').dataset.lvl = String(lvl);
    $('#signal-text').textContent = `${dbm} dBm`;
    sig.hidden = false;
  } else {
    sig.hidden = true;
  }

  // Quick-toggle dock states
  $('#btn-guides').setAttribute('aria-pressed', !!cur?.guides);
  $('#btn-mirror').setAttribute('aria-pressed', !!cur?.mirror);
  $('#btn-flip').setAttribute('aria-pressed', !!cur?.flip);
  $('#btn-fit').setAttribute('aria-pressed', ui.fit === 'contain');
  $('#fit-label').textContent = ui.fit === 'cover' ? 'Fill' : 'Fit';

  const layoutBtn = $('#btn-layout');
  layoutBtn.hidden = names.length < 2;
  $('#layout-label').textContent = ui.layout === 'pip' ? 'PiP' : ui.layout === 'grid' ? 'Grid' : 'Single';

  save();
}

function selectMain(n) {
  if (n === ui.inset) ui.inset = ui.main;
  ui.main = n;
  if (ui.layout === 'grid') ui.layout = 'single';
  render();
}

function onTileClick(n) {
  if (ui.layout === 'pip' && n === ui.inset) {
    [ui.main, ui.inset] = [ui.inset, ui.main];
    render();
    wakeHud();
  } else if (ui.layout === 'grid') {
    selectMain(n);
    wakeHud();
  } else {
    toggleHud();
  }
}

// ---------------------------------------------------------------- dock controls
$('#btn-guides').addEventListener('click', () => {
  const cur = activeCam()?.status;
  if (!cur) return;
  cur.guides = !cur.guides;
  activeCam().player.apply(cur);
  render();
  wakeHud();
  updateSettings(cur.name, { guides: cur.guides });
});

$('#btn-mirror').addEventListener('click', () => {
  const cur = activeCam()?.status;
  if (!cur) return;
  cur.mirror = !cur.mirror;
  activeCam().player.apply(cur);
  render();
  wakeHud();
  updateSettings(cur.name, { mirror: cur.mirror });
});

$('#btn-flip').addEventListener('click', () => {
  const cur = activeCam()?.status;
  if (!cur) return;
  cur.flip = !cur.flip;
  activeCam().player.apply(cur);
  render();
  wakeHud();
  updateSettings(cur.name, { flip: cur.flip });
});

$('#btn-fit').addEventListener('click', () => {
  ui.fit = ui.fit === 'cover' ? 'contain' : 'cover';
  render();
  wakeHud();
});

$('#btn-layout').addEventListener('click', () => {
  const order = ['single', 'pip', 'grid'];
  ui.layout = order[(order.indexOf(ui.layout) + 1) % order.length];
  render();
  wakeHud();
});

$('#btn-full').addEventListener('click', async () => {
  const el = document.documentElement;
  if (document.fullscreenElement || document.webkitFullscreenElement) {
    (document.exitFullscreen || document.webkitExitFullscreen).call(document);
  } else if (el.requestFullscreen || el.webkitRequestFullscreen) {
    await (el.requestFullscreen || el.webkitRequestFullscreen).call(el).catch(() => {});
  }
  wakeHud();
});

// ---------------------------------------------------------------- status polling
async function poll() {
  try {
    const st = await (await fetch('/api/status', { cache: 'no-store' })).json();
    lastRadio = st.radio || null;
    lastDisk = st.disk || null;
    if (lastRadio) {
      const parts = [];
      if (lastRadio.name) parts.push(`${lastRadio.name}: ${lastRadio.packets} pkts`);
      if (lastRadio.rssi_dbm != null) parts.push(`${lastRadio.rssi_dbm} dBm`);
      if (lastRadio.emulator) parts.push(`link: ${lastRadio.emulator.phase}`);
      if (lastRadio.error) parts.push(lastRadio.error);
      $('#empty-detail').textContent = parts.join(' · ') || 'Waiting for WiFi adapter...';
    }
    for (const c of st.cameras || []) {
      let e = cams.get(c.name);
      if (!e) {
        e = { player: new Player(c.name) };
        cams.set(c.name, e);
        $('#stage').append(e.player.el);
      }
      e.status = { ...c, ...e.adjust };
      e.player.apply(e.status);
    }
    render();
    if ($('#set-dialog').open) renderStats();
    if ($('#rec-dialog').open) renderRecSummary();
  } catch (e) {
    $('#empty-detail').textContent = 'Cannot reach receiver: ' + e.message;
  }
}

// ---------------------------------------------------------------- recordings sheet
const fmtDur = (s) => { s = Math.round(s); const m = Math.floor(s / 60); return `${m}:${String(s % 60).padStart(2, '0')}`; };
const fmtSize = (b) => b >= 1073741824 ? `${(b / 1073741824).toFixed(2)} GB` : `${(b / 1048576).toFixed(1)} MB`;

let lastRecsCount = 0;
let lastRecsBytes = 0;
let clearArmTimer = null;

function disarmClearBtn() {
  clearTimeout(clearArmTimer);
  clearArmTimer = null;
  const btn = $('#btn-clear-recs');
  btn.classList.remove('armed');
  btn.textContent = 'Clear all';
}

function stopRecPlayer() {
  const v = $('#rec-video');
  v.pause();
  v.removeAttribute('src');
  v.load();
  v.hidden = true;
}

function renderRecSummary() {
  const parts = [];
  if (lastRecsCount > 0) {
    parts.push(`${lastRecsCount} clip${lastRecsCount === 1 ? '' : 's'} (${fmtSize(lastRecsBytes)})`);
  } else {
    parts.push('No clips');
  }
  if (lastDisk) {
    parts.push(`Disk ${lastDisk.used_pct.toFixed(0)}% used (${fmtSize(lastDisk.avail_bytes)} free · auto-cleans at ${lastDisk.limit_pct.toFixed(0)}%)`);
  }
  $('#rec-summary').textContent = parts.join(' · ');
  $('#btn-clear-recs').hidden = lastRecsCount === 0;
}

$('#btn-rec').addEventListener('click', () => {
  const sel = $('#rec-cam');
  sel.replaceChildren(...online().map((n) => h('option', { value: n }, cams.get(n).status.label || n)));
  sel.value = ui.main || '';
  stopRecPlayer();
  disarmClearBtn();
  $('#rec-dialog').showModal();
  wakeHud(true);
  loadRecs();
});
$('#rec-cam').addEventListener('change', () => { disarmClearBtn(); stopRecPlayer(); loadRecs(); });
$('#rec-dialog').addEventListener('close', () => {
  disarmClearBtn();
  stopRecPlayer();
  wakeHud();
});

$('#btn-clear-recs').addEventListener('click', async () => {
  const btn = $('#btn-clear-recs');
  const cam = $('#rec-cam').value;
  if (!cam) return;
  if (!btn.classList.contains('armed')) {
    btn.classList.add('armed');
    btn.textContent = 'Confirm clear?';
    clearTimeout(clearArmTimer);
    clearArmTimer = setTimeout(disarmClearBtn, 4000);
    return;
  }
  disarmClearBtn();
  btn.disabled = true;
  try {
    await fetch('/api/recordings/clear?cam=' + encodeURIComponent(cam), { method: 'POST' });
    stopRecPlayer();
    await poll();
    await loadRecs();
  } finally {
    btn.disabled = false;
  }
});

async function loadRecs() {
  const cam = $('#rec-cam').value;
  const list = $('#rec-list');
  disarmClearBtn();
  lastRecsCount = 0;
  lastRecsBytes = 0;
  renderRecSummary();
  list.replaceChildren(h('li', {}, h('span', {}, 'Loading...')));
  if (!cam) { list.replaceChildren(h('li', {}, h('span', {}, 'No cameras.'))); return; }
  let recs = [];
  try { recs = await (await fetch('/api/recordings?cam=' + encodeURIComponent(cam), { cache: 'no-store' })).json(); } catch (_) { /* empty */ }
  if (!Array.isArray(recs) || !recs.length) {
    renderRecSummary();
    list.replaceChildren(h('li', {}, h('span', {}, 'No recordings yet.')));
    return;
  }
  lastRecsCount = recs.length;
  lastRecsBytes = recs.reduce((acc, r) => acc + (r.size || 0), 0);
  renderRecSummary();
  recs.reverse();
  list.replaceChildren(...recs.map((r) => {
    const start = new Date(r.start);
    const q = `cam=${encodeURIComponent(cam)}&file=${encodeURIComponent(r.file)}`;
    let delTimer = null;
    const delBtn = h('button', {
      type: 'button',
      class: 'del-btn',
      onclick: async () => {
        if (!delBtn.classList.contains('armed')) {
          delBtn.classList.add('armed');
          delBtn.textContent = 'Sure?';
          delTimer = setTimeout(() => { delBtn.classList.remove('armed'); delBtn.textContent = 'Del'; }, 3000);
          return;
        }
        clearTimeout(delTimer);
        delBtn.disabled = true;
        try {
          await fetch('/api/recording?' + q, { method: 'DELETE' });
          const v = $('#rec-video');
          if (v.src && v.src.includes(encodeURIComponent(r.file))) stopRecPlayer();
          await poll();
          await loadRecs();
        } finally {
          delBtn.disabled = false;
        }
      },
    }, 'Del');
    return h('li', {},
      h('span', {}, `${start.toLocaleString()} · ${fmtDur(r.duration)} · ${fmtSize(r.size)}`),
      h('button', { onclick: () => { const v = $('#rec-video'); v.hidden = false; v.src = '/api/recording?' + q; v.play().catch(() => {}); } }, 'Play'),
      h('a', { href: '/api/recording?' + q + '&download=1' }, 'Save'),
      delBtn);
  }));
}

// ---------------------------------------------------------------- settings sheet
function buildSettingsBody() {
  const body = $('#set-body');
  const names = online();
  if (!names.length) {
    body.replaceChildren(h('p', {}, 'No cameras detected yet.'));
    return;
  }
  body.replaceChildren(...names.map((n) => {
    const st = cams.get(n).status;
    const parts = [
      h('h3', {}, st.label || n),
      h('label', { class: 'set-row' }, 'Camera name', h('input', {
        type: 'text',
        value: st.label || '',
        placeholder: 'e.g. Rear, Hitch, Trailer',
        onchange: (e) => updateSettings(n, { label: e.target.value }),
      })),
      h('label', { class: 'set-row' }, 'Mirror left / right', h('input', {
        type: 'checkbox',
        class: 'switch',
        checked: !!st.mirror,
        onchange: (e) => updateSettings(n, { mirror: e.target.checked }),
      })),
      h('label', { class: 'set-row' }, 'Flip up / down', h('input', {
        type: 'checkbox',
        class: 'switch',
        checked: !!st.flip,
        onchange: (e) => updateSettings(n, { flip: e.target.checked }),
      })),
      h('label', { class: 'set-row' }, 'Parking guide lines', h('input', {
        type: 'checkbox',
        class: 'switch',
        checked: !!st.guides,
        onchange: (e) => updateSettings(n, { guides: e.target.checked }),
      })),
    ];

    // Monitor emulation toggle (auto-learned from vendor monitor or configured via CLI)
    if (st.learned) {
      parts.push(
        h('div', { class: 'set-subhead' }, 'Monitor emulation'),
        h('label', { class: 'set-row' }, 'Run without vendor screen', h('input', {
          type: 'checkbox',
          class: 'switch',
          checked: !!st.emulating,
          onchange: (e) => updateSettings(n, { emulate: e.target.checked }).then(() => {
            setTimeout(() => poll().then(buildSettingsBody), 300);
          }),
        }))
      );
    } else {
      parts.push(
        h('div', { class: 'set-note' },
          'Power on the original monitor once for a few seconds to learn this camera for monitorless mode.')
      );
    }

    // Real camera ISP settings (sent over the air in poll +16 when emulating)
    if (st.emulating) {
      parts.push(
        h('div', { class: 'set-subhead' }, 'Camera sensor (ISP)'),
        ispSliderRow(n, st, 'cam_brightness', 'Brightness'),
        ispSliderRow(n, st, 'cam_contrast', 'Contrast'),
        ispSliderRow(n, st, 'cam_saturation', 'Saturation'),
        h('label', { class: 'set-row' }, '50 Hz anti-flicker (25 fps)', h('input', {
          type: 'checkbox',
          class: 'switch',
          checked: !!st.flicker_50hz,
          onchange: (e) => updateSettings(n, { flicker_50hz: e.target.checked }),
        })),
        h('div', { class: 'set-note' },
          'Applied live on the camera sensor (~1 s); affects live view, recordings, and RTSP.')
      );
    }

    // On-screen CSS display adjustments (works in both passive and emulated modes)
    parts.push(
      h('div', { class: 'set-subhead' }, 'Screen display'),
      adjustRow(n, st, 'brightness', 'Screen brightness'),
      adjustRow(n, st, 'contrast', 'Screen contrast'),
      h('div', { class: 'set-note' },
        'Changes only how this screen shows the picture, not recordings or RTSP.'),
      h('div', { class: 'stats', 'data-stats': n })
    );

    return h('div', { class: 'set-cam' }, ...parts);
  }));
  renderStats();
}

$('#btn-settings').addEventListener('click', () => {
  buildSettingsBody();
  $('#set-dialog').showModal();
  wakeHud(true);
});

$('#set-dialog').addEventListener('close', () => wakeHud());

// Camera hardware ISP slider (0..9, default 5).
function ispSliderRow(n, st, key, label) {
  const max = st.monitor_image_max ?? 9;
  const val = st[key] ?? 5;
  const out = h('output', {}, `${val}/${max}`);
  const input = h('input', {
    type: 'range', min: 0, max, step: 1, value: val,
    oninput: (e) => {
      out.textContent = `${e.target.value}/${max}`;
    },
    onchange: (e) => updateSettings(n, { [key]: Number(e.target.value) }),
  });
  const reset = h('button', {
    type: 'button',
    class: 'reset-btn',
    onclick: () => { input.value = 5; input.dispatchEvent(new Event('input')); input.dispatchEvent(new Event('change')); },
  }, 'Reset');
  return h('label', { class: 'set-row' }, label, h('span', { class: 'adjust' }, input, out, reset));
}

// On-screen picture slider: previews while dragging, saves on release.
function adjustRow(n, st, key, label) {
  const out = h('output', {}, `${st[key] ?? 100}%`);
  const input = h('input', {
    type: 'range', min: 50, max: 200, step: 5, value: st[key] ?? 100,
    oninput: (e) => {
      const cur = cams.get(n);
      if (!cur) return;
      // Held until saved, so a status poll mid-drag does not snap it back.
      cur.adjust = { ...cur.adjust, [key]: Number(e.target.value) };
      cur.status = { ...cur.status, ...cur.adjust };
      out.textContent = `${e.target.value}%`;
      cur.player.apply(cur.status);
    },
    onchange: (e) => updateSettings(n, { [key]: Number(e.target.value) })
      .finally(() => { const cur = cams.get(n); if (cur?.adjust) delete cur.adjust[key]; }),
  });
  const reset = h('button', {
    type: 'button',
    class: 'reset-btn',
    onclick: () => { input.value = 100; input.dispatchEvent(new Event('input')); input.dispatchEvent(new Event('change')); },
  }, 'Reset');
  return h('label', { class: 'set-row' }, label, h('span', { class: 'adjust' }, input, out, reset));
}

function fmtUptime(s) {
  if (s == null) return '';
  const m = Math.floor(s / 60);
  const sec = s % 60;
  return `${m}m${String(sec).padStart(2, '0')}s`;
}

function renderStats() {
  for (const el of document.querySelectorAll('[data-stats]')) {
    const st = cams.get(el.dataset.stats)?.status;
    if (!st) continue;
    const rssi = lastRadio?.rssi_dbm != null ? ` · ${lastRadio.rssi_dbm} dBm` : '';
    const phy = st.tx_rate ? ` · ${st.tx_rate}` : '';
    const emuPhase = st.emu_phase || lastRadio?.emulator?.phase;
    const emu = st.emulating && emuPhase ? ` · link ${emuPhase}` : '';
    const rate = st.streaming ? ` · ${st.fps} fps (${st.kbps} kbps)` : '';
    const bat = st.battery_level != null ? ` · ${batteryText(st)}` : '';
    const up = st.uptime_s != null ? ` · up ${fmtUptime(st.uptime_s)}` : '';
    const reb = st.reboots ? ` (${st.reboots} reboot${st.reboots === 1 ? '' : 's'})` : '';
    const fw = st.firmware ? ` · fw ${st.firmware}` : '';
    const mon = st.monitor_brightness != null
      ? ` · vendor monitor: bri ${st.monitor_brightness}/${st.monitor_image_max}, con ${st.monitor_contrast}/${st.monitor_image_max}, sat ${st.monitor_saturation}/${st.monitor_image_max}`
      : '';
    el.textContent = `${st.streaming ? 'streaming' : st.online ? 'online' : 'offline'}${rate}${rssi}${phy}${emu}${bat}${up}${reb} · ` +
      `${st.frames} frames · ${st.units_lost} lost · ${st.incomplete} damaged · ${st.idr} IDR${fw}${mon}`;
  }
}

function batteryText(st) {
  const lvl = st.battery_level === 0 ? 'low' : `${st.battery_level}/${st.battery_max}`;
  return `battery ${lvl}${st.solar ? ', sun on panel' : ''}`;
}

wakeHud();
poll();
setInterval(poll, 2000);
render();
