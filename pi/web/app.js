'use strict';
// pwifi single-origin viewer. Live video: HEVC MSE over WebSocket (/ws/camN) with
// automatic fallback to on-demand H.264 MSE (/ws/camN_h264) and native HLS (/hls/camN/index.m3u8).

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
  main: localStorage.getItem('main') || null,
  inset: localStorage.getItem('inset') || null,
};
const cams = new Map();          // name -> {status, player}
let lastRadio = null;
const save = () => { for (const k of ['layout', 'main', 'inset']) if (ui[k]) localStorage.setItem(k, ui[k]); };

function mseClass() {
  return window.ManagedMediaSource || window.MediaSource || null;
}

function wsUrl(path) {
  const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
  return `${proto}//${location.host}${path}`;
}

// ---------------------------------------------------------------- player
class Player {
  constructor(name) {
    this.name = name;
    this.video = h('video', { muted: true, autoplay: true, playsinline: true });
    this.video.muted = true;
    this.video.disableRemotePlayback = true;
    this.label = h('div', { class: 'label' }, name);
    this.msg = h('div', { class: 'msg' }, 'Connecting...');
    this.guides = guidesSvg();
    this.pipBtn = h('button', {
      title: 'Pop out (picture in picture)',
      onclick: (e) => { e.stopPropagation(); this.popOut(); }
    }, 'Pop out');
    const tools = h('div', { class: 'tools' }, this.pipBtn);
    if (!document.pictureInPictureEnabled && !this.video.webkitSupportsPresentationMode) this.pipBtn.hidden = true;
    this.el = h('div', { class: 'tile', 'data-cam': name, onclick: () => onTileClick(name) },
      this.video, this.guides, this.label, this.msg, tools);
    this.lastFrame = Date.now();
    this.attempt = 0;
    const tick = () => {
      this.lastFrame = Date.now();
      this.gotFrame = true;
      this.msg.hidden = true;
      this.video.requestVideoFrameCallback?.(tick);
    };
    if (this.video.requestVideoFrameCallback) this.video.requestVideoFrameCallback(tick);
    else this.video.addEventListener('timeupdate', () => {
      this.lastFrame = Date.now();
      this.gotFrame = true;
      this.msg.hidden = true;
    });
    this.start();
    this.watch = setInterval(() => this.watchdog(), 2000);
  }

  setMsg(t) { this.msg.textContent = t; this.msg.hidden = false; }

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
      this.setMsg('Browser does not support MSE or HLS playback');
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
            const end = this.video.buffered.end(this.video.buffered.length - 1);
            if (end - start > 2) {
              try { sb.remove(start, end - 1); } catch (_) { /* ignore */ }
            }
          } else {
            this.failSource('decode error');
          }
        }
        return;
      }
      // Trim old buffer when idle to keep RAM flat on long drives
      if (this.video.buffered.length > 0) {
        const start = this.video.buffered.start(0);
        const end = this.video.buffered.end(this.video.buffered.length - 1);
        if (end - start > 16) {
          try { sb.remove(start, end - 5); } catch (_) { /* ignore */ }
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
          if (!this.gotFrame || this.video.currentTime < bStart || lag > 0.9) {
            this.video.currentTime = Math.max(bStart, bEnd - 0.1);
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
    if (st && !st.streaming) { this.setMsg('Camera is not sending video'); return; }
    const limit = Date.now() - this.started < 12000 ? 12000 : 5000;
    if (idle > limit) {
      if (!this.gotFrame) this.attempt++;
      this.setMsg('No picture, reconnecting...');
      this.start();
    }
  }

  async popOut() {
    try {
      if (document.pictureInPictureElement === this.video) await document.exitPictureInPicture();
      else if (this.video.requestPictureInPicture) await this.video.requestPictureInPicture();
      else if (this.video.webkitSetPresentationMode) this.video.webkitSetPresentationMode('picture-in-picture');
    } catch (e) { this.setMsg('Pop out not available: ' + e.message); }
  }

  apply(st) {
    this.label.textContent = st.label || st.name;
    this.el.classList.toggle('mirror', !!st.mirror);
    this.guides.style.display = st.guides ? '' : 'none';
  }
}

function guidesSvg() {
  const ns = 'http://www.w3.org/2000/svg';
  const svg = document.createElementNS(ns, 'svg');
  svg.setAttribute('class', 'guides');
  svg.setAttribute('viewBox', '0 0 100 100');
  svg.setAttribute('preserveAspectRatio', 'none');
  const band = (y1, y2, color) => {
    const w1 = 18 + (y1 - 55) * 0.55, w2 = 18 + (y2 - 55) * 0.55;
    for (const side of [-1, 1]) {
      const l = document.createElementNS(ns, 'line');
      l.setAttribute('x1', 50 + side * w1); l.setAttribute('y1', y1);
      l.setAttribute('x2', 50 + side * w2); l.setAttribute('y2', y2);
      l.setAttribute('stroke', color); l.setAttribute('stroke-width', '0.8');
      l.setAttribute('vector-effect', 'non-scaling-stroke');
      svg.append(l);
    }
    const t = document.createElementNS(ns, 'line');
    t.setAttribute('x1', 50 - w1); t.setAttribute('x2', 50 + w1); t.setAttribute('y1', y1); t.setAttribute('y2', y1);
    t.setAttribute('stroke', color); t.setAttribute('stroke-width', '0.6');
    svg.append(t);
  };
  band(55, 70, '#3ccf7a'); band(70, 85, '#f2b13d'); band(85, 100, '#ff5a5a');
  svg.style.display = 'none';
  return svg;
}

// ---------------------------------------------------------------- layout
function online() { return [...cams.keys()].sort((a, b) => a.localeCompare(b, undefined, { numeric: true })); }

function render() {
  const names = online();
  $('#empty').hidden = names.length > 0;
  if (!names.includes(ui.main)) ui.main = names[0] || null;
  if (!names.includes(ui.inset) || ui.inset === ui.main) ui.inset = names.find((n) => n !== ui.main) || null;
  const stage = $('#stage');
  stage.dataset.layout = ui.layout === 'pip' && !ui.inset ? 'single' : ui.layout;
  const cols = names.length <= 1 ? 1 : names.length <= 4 ? 2 : 3;
  stage.style.gridTemplateColumns = ui.layout === 'grid' ? `repeat(${cols}, 1fr)` : '';
  for (const n of names) {
    const el = cams.get(n).player.el;
    el.classList.toggle('main', n === ui.main);
    el.classList.toggle('inset', n === ui.inset);
    el.style.order = n === ui.main ? 0 : 1;
  }
  for (const b of document.querySelectorAll('[data-layout]')) b.setAttribute('aria-pressed', b.dataset.layout === ui.layout);
  const nav = $('#cams');
  nav.replaceChildren(...names.map((n) => {
    const st = cams.get(n).status;
    const dot = h('span', { class: 'dot ' + (st.streaming ? 'ok' : st.online ? 'warn' : '') });
    return h('button', { class: 'cam-btn', 'aria-pressed': n === ui.main, onclick: () => { selectMain(n); } }, dot, st.label || n);
  }));
  save();
}

function selectMain(n) {
  if (n === ui.inset) ui.inset = ui.main;
  ui.main = n;
  if (ui.layout === 'grid') ui.layout = 'single';
  render();
}

function onTileClick(n) {
  if (ui.layout === 'pip' && n === ui.inset) { [ui.main, ui.inset] = [ui.inset, ui.main]; render(); }
  else if (ui.layout === 'grid') selectMain(n);
  else showBar();
}

for (const b of document.querySelectorAll('[data-layout]')) {
  b.addEventListener('click', () => { ui.layout = b.dataset.layout; render(); });
}

// ---------------------------------------------------------------- status polling
async function poll() {
  try {
    const st = await (await fetch('/api/status', { cache: 'no-store' })).json();
    lastRadio = st.radio || null;
    if (lastRadio) {
      const parts = [];
      if (lastRadio.name) parts.push(`${lastRadio.name}: ${lastRadio.packets} frames heard`);
      if (lastRadio.rssi_dbm != null) parts.push(`${lastRadio.rssi_dbm} dBm`);
      if (lastRadio.emulator) parts.push(`emulator: ${lastRadio.emulator.phase}`);
      if (lastRadio.error) parts.push(lastRadio.error);
      $('#empty-detail').textContent = parts.join(' · ') || 'Waiting for MT7601U adapter...';
    } else {
      $('#empty-detail').textContent = Object.entries(st.interfaces || {})
        .map(([k, v]) => `${k}: ${v} frames heard`).join(' · ') || 'Receiver not running.';
    }
    for (const c of st.cameras || []) {
      let e = cams.get(c.name);
      if (!e) {
        e = { player: new Player(c.name) };
        cams.set(c.name, e);
        $('#stage').append(e.player.el);
      }
      e.status = c;
      e.player.apply(c);
    }
    render();
    if ($('#set-dialog').open) renderStats();
  } catch (e) {
    $('#empty-detail').textContent = 'Cannot reach the Pi: ' + e.message;
  }
}

// ---------------------------------------------------------------- fullscreen / bar
let barTimer;
function showBar() {
  if (!document.body.classList.contains('fs')) return;
  $('#bar').classList.add('show');
  clearTimeout(barTimer);
  barTimer = setTimeout(() => $('#bar').classList.remove('show'), 4000);
}
$('#btn-full').addEventListener('click', async () => {
  const el = document.documentElement;
  if (document.fullscreenElement || document.webkitFullscreenElement) {
    (document.exitFullscreen || document.webkitExitFullscreen).call(document);
  } else if (el.requestFullscreen || el.webkitRequestFullscreen) {
    await (el.requestFullscreen || el.webkitRequestFullscreen).call(el).catch(() => {});
  }
  document.body.classList.toggle('fs');
  showBar();
});
document.addEventListener('fullscreenchange', () => {
  document.body.classList.toggle('fs', !!document.fullscreenElement);
});

// ---------------------------------------------------------------- recordings
const fmtDur = (s) => { s = Math.round(s); const m = Math.floor(s / 60); return `${m}:${String(s % 60).padStart(2, '0')}`; };
const fmtMB = (b) => `${(b / 1048576).toFixed(1)} MB`;
$('#btn-rec').addEventListener('click', () => {
  const sel = $('#rec-cam');
  sel.replaceChildren(...online().map((n) => h('option', { value: n }, cams.get(n).status.label || n)));
  sel.value = ui.main || '';
  $('#rec-video').hidden = true;
  $('#rec-dialog').showModal();
  loadRecs();
});
$('#rec-cam').addEventListener('change', loadRecs);
$('#rec-dialog').addEventListener('close', () => { const v = $('#rec-video'); v.pause(); v.removeAttribute('src'); v.load(); });

async function loadRecs() {
  const cam = $('#rec-cam').value;
  const list = $('#rec-list');
  list.replaceChildren(h('li', {}, h('span', {}, 'Loading...')));
  if (!cam) { list.replaceChildren(h('li', {}, h('span', {}, 'No cameras.'))); return; }
  let recs = [];
  try { recs = await (await fetch('/api/recordings?cam=' + encodeURIComponent(cam))).json(); } catch (e) { /* empty */ }
  if (!Array.isArray(recs) || !recs.length) { list.replaceChildren(h('li', {}, h('span', {}, 'No recordings yet.'))); return; }
  recs.reverse();
  list.replaceChildren(...recs.map((r) => {
    const start = new Date(r.start);
    const q = `cam=${encodeURIComponent(cam)}&file=${encodeURIComponent(r.file)}`;
    return h('li', {},
      h('span', {}, `${start.toLocaleString()} · ${fmtDur(r.duration)} · ${fmtMB(r.size)}`),
      h('button', { onclick: () => { const v = $('#rec-video'); v.hidden = false; v.src = '/api/recording?' + q; v.play().catch(() => {}); } }, 'Play'),
      h('a', { href: '/api/recording?' + q + '&download=1' }, 'Download'));
  }));
}

// ---------------------------------------------------------------- settings
$('#btn-settings').addEventListener('click', () => {
  const body = $('#set-body');
  const names = online();
  if (!names.length) body.replaceChildren(h('p', {}, 'No cameras yet.'));
  else body.replaceChildren(...names.map((n) => {
    const st = cams.get(n).status;
    const post = (patch) => fetch('/api/settings', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ cam: n, ...patch })
    }).then(poll);
    return h('div', { class: 'set-cam' },
      h('h3', {}, n),
      h('label', {}, 'Name', h('input', {
        type: 'text',
        value: st.label || '',
        placeholder: 'e.g. Rear, Hitch, Trailer left',
        onchange: (e) => post({ label: e.target.value })
      })),
      h('label', {}, h('input', {
        type: 'checkbox',
        checked: !!st.mirror,
        onchange: (e) => post({ mirror: e.target.checked })
      }), 'Mirror image (like a rear-view mirror)'),
      h('label', {}, h('input', {
        type: 'checkbox',
        checked: !!st.guides,
        onchange: (e) => post({ guides: e.target.checked })
      }), 'Show parking guide lines'),
      h('div', { class: 'stats', 'data-stats': n }));
  }));
  renderStats();
  $('#set-dialog').showModal();
});

function renderStats() {
  for (const el of document.querySelectorAll('[data-stats]')) {
    const st = cams.get(el.dataset.stats)?.status;
    if (!st) continue;
    const rssi = lastRadio?.rssi_dbm != null ? ` · ${lastRadio.rssi_dbm} dBm` : '';
    const rate = st.streaming ? ` · ${st.fps} fps (${st.kbps} kbps)` : '';
    el.textContent = `${st.streaming ? 'streaming' : st.online ? 'online, no video' : 'offline'}${rate}${rssi} · ` +
      `${st.frames} frames · ${st.units_lost} units lost · ${st.incomplete} damaged · ${st.idr} key frames`;
  }
}

poll();
setInterval(poll, 2000);
render();
