'use strict';
// pwifi in-cab viewer. Live video: WebRTC (WHEP) from MediaMTX on :8889, with
// fallbacks to an H.264 copy (camN_h264, if the Pi publishes one) and to native
// HLS (Safari). Status/settings/recordings come from pwifi_web.py on this origin.

const HOST = location.hostname;
const whepUrl = (cam) => `http://${HOST}:8889/${cam}/whep`;
const hlsUrl = (cam) => `http://${HOST}:8888/${cam}/index.m3u8`;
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
const save = () => { for (const k of ['layout', 'main', 'inset']) if (ui[k]) localStorage.setItem(k, ui[k]); };

// ---------------------------------------------------------------- player
function waitIce(pc, ms) {
  return new Promise((res) => {
    if (pc.iceGatheringState === 'complete') return res();
    const t = setTimeout(res, ms);
    pc.addEventListener('icegatheringstatechange', () => {
      if (pc.iceGatheringState === 'complete') { clearTimeout(t); res(); }
    });
  });
}

class Player {
  constructor(name) {
    this.name = name;
    this.video = h('video', { muted: true, autoplay: true, playsinline: true });
    this.video.muted = true;
    this.label = h('div', { class: 'label' }, name);
    this.msg = h('div', { class: 'msg' }, 'Connecting...');
    this.guides = guidesSvg();
    this.pipBtn = h('button', { title: 'Pop out (picture in picture)', onclick: (e) => { e.stopPropagation(); this.popOut(); } }, 'Pop out');
    const tools = h('div', { class: 'tools' }, this.pipBtn);
    if (!document.pictureInPictureEnabled && !this.video.webkitSupportsPresentationMode) this.pipBtn.hidden = true;
    this.el = h('div', { class: 'tile', 'data-cam': name, onclick: () => onTileClick(name) },
      this.video, this.guides, this.label, this.msg, tools);
    this.lastFrame = Date.now();
    this.attempt = 0;
    const tick = () => { this.lastFrame = Date.now(); this.gotFrame = true; this.msg.hidden = true; this.video.requestVideoFrameCallback?.(tick); };
    if (this.video.requestVideoFrameCallback) this.video.requestVideoFrameCallback(tick);
    else this.video.addEventListener('timeupdate', () => { this.lastFrame = Date.now(); this.gotFrame = true; this.msg.hidden = true; });
    this.start();
    this.watch = setInterval(() => this.watchdog(), 2000);
  }

  setMsg(t) { this.msg.textContent = t; this.msg.hidden = false; }

  async start() {
    this.stop();
    const sources = [
      ['webrtc', this.name],
      ['webrtc', this.name + '_h264'],
    ];
    // last resort: HLS (1-2 s more delay). Safari plays it natively; other browsers
    // get MediaMTX's own HLS player page (hls.js + MSE) in an iframe.
    sources.push([this.video.canPlayType('application/vnd.apple.mpegurl') ? 'hls' : 'hls-page', this.name]);
    const [kind, path] = sources[this.attempt % sources.length];
    this.kind = kind;
    this.started = Date.now();
    this.lastFrame = Date.now();
    this.gotFrame = false;
    this.showFrame(kind === 'hls-page' ? path : null);
    try {
      if (kind === 'webrtc') await this.webrtc(path);
      else if (kind === 'hls') { this.video.srcObject = null; this.video.src = hlsUrl(path); await this.video.play().catch(() => {}); }
      else this.lastFrame = Date.now() + 3600e3;   // iframe: no frame callbacks, trust it
    } catch (e) {
      this.setMsg(`${this.name}: ${e.message}`);
      this.attempt++;
      this.retry = setTimeout(() => this.start(), 1500);
    }
  }

  async webrtc(path) {
    const pc = new RTCPeerConnection();
    this.pc = pc;
    pc.addTransceiver('video', { direction: 'recvonly' });
    pc.ontrack = (ev) => {
      this.video.srcObject = ev.streams[0] || new MediaStream([ev.track]);
      this.video.play().catch(() => {});
    };
    pc.onconnectionstatechange = () => {
      if (['failed', 'closed'].includes(pc.connectionState) && this.pc === pc) {
        this.setMsg('Reconnecting...');
        this.retry = setTimeout(() => this.start(), 1000);
      }
    };
    await pc.setLocalDescription(await pc.createOffer());
    await waitIce(pc, 1500);
    const url = whepUrl(path);
    const r = await fetch(url, { method: 'POST', headers: { 'Content-Type': 'application/sdp' }, body: pc.localDescription.sdp });
    if (r.status === 404) throw new Error('not streaming yet');
    if (!r.ok) {
      const t = await r.text().catch(() => '');
      throw new Error(/codec/i.test(t) ? 'this browser cannot play H.265 over WebRTC' : `WebRTC error ${r.status}`);
    }
    const loc = r.headers.get('Location');
    this.session = loc ? new URL(loc, url).href : null;
    await pc.setRemoteDescription({ type: 'answer', sdp: await r.text() });
  }

  showFrame(path) {
    if (!path) {
      if (this.frame) { this.frame.remove(); this.frame = null; }
      this.video.hidden = false;
      return;
    }
    this.video.hidden = true;
    this.msg.hidden = true;
    this.frame = h('iframe', { src: `http://${HOST}:8888/${path}/?controls=false&muted=true&autoplay=true`,
      allow: 'autoplay; fullscreen; picture-in-picture', style: 'border:0;width:100%;height:100%;display:block' });
    this.el.prepend(this.frame);
  }

  stop() {
    clearTimeout(this.retry);
    this.showFrame(null);
    if (this.pc) { const pc = this.pc; this.pc = null; pc.close(); }
    if (this.session) { fetch(this.session, { method: 'DELETE' }).catch(() => {}); this.session = null; }
  }

  watchdog() {
    const st = cams.get(this.name)?.status;
    const idle = Date.now() - this.lastFrame;
    if (st && !st.streaming) { this.setMsg('Camera is not sending video'); return; }
    // the camera sends a full picture every ~15 s, so allow time for the first one
    const limit = Date.now() - this.started < 20000 ? 20000 : 6000;
    if (idle > limit) {
      // nothing at all from this source since it started: try the next one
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
    $('#empty-detail').textContent = Object.entries(st.interfaces || {})
      .map(([k, v]) => `${k}: ${v} frames heard`).join(' · ') || 'Receiver not running.';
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
  try { recs = await (await fetch('/api/recordings?cam=' + cam)).json(); } catch (e) { /* empty */ }
  if (!Array.isArray(recs) || !recs.length) { list.replaceChildren(h('li', {}, h('span', {}, 'No recordings yet.'))); return; }
  recs.reverse();
  list.replaceChildren(...recs.map((r) => {
    const start = new Date(r.start);
    const q = `cam=${cam}&start=${encodeURIComponent(r.start)}&duration=${Math.ceil(r.duration)}`;
    return h('li', {},
      h('span', {}, `${start.toLocaleString()} · ${fmtDur(r.duration)}`),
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
    const post = (patch) => fetch('/api/settings', { method: 'POST', headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ cam: n, ...patch }) }).then(poll);
    return h('div', { class: 'set-cam' },
      h('h3', {}, n),
      h('label', {}, 'Name', h('input', { type: 'text', value: st.label || '', placeholder: 'e.g. Rear, Hitch, Trailer left',
        onchange: (e) => post({ label: e.target.value }) })),
      h('label', {}, h('input', { type: 'checkbox', checked: !!st.mirror, onchange: (e) => post({ mirror: e.target.checked }) }), 'Mirror image (like a rear-view mirror)'),
      h('label', {}, h('input', { type: 'checkbox', checked: !!st.guides, onchange: (e) => post({ guides: e.target.checked }) }), 'Show parking guide lines'),
      h('div', { class: 'stats', 'data-stats': n }));
  }));
  renderStats();
  $('#set-dialog').showModal();
});

function renderStats() {
  for (const el of document.querySelectorAll('[data-stats]')) {
    const st = cams.get(el.dataset.stats)?.status;
    if (!st) continue;
    el.textContent = `${st.streaming ? 'streaming' : st.online ? 'online, no video' : 'offline'} · ` +
      `${st.frames} frames sent · ${st.units_lost} units lost · ${st.incomplete} damaged frames · ${st.idr} key frames`;
  }
}

poll();
setInterval(poll, 2000);
render();
