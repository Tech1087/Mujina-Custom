'use strict';
/* Mujina web UI. One poll of /console/data every 2 s feeds every page; board
   controls go straight to the REST API (/api/v0). No external requests. */

const $ = id => document.getElementById(id);
const esc = s => String(s ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const nz = v => v !== null && v !== undefined && !Number.isNaN(v) && v !== '';
let D = null, PAGE = 'dash', RANGE = 'hour';
// the HUD palette (app.css): Bitcoin orange for what matters, cyan for structure
const C = { amber: '#f7931a', amber2: '#b35f05', teal: '#3fb4f0', teal2: '#1f6f99', hot: '#ff5a2a', ok: '#38d6b4', warn: '#f5c542', faint: '#58718a', line: 'rgba(63,180,240,.16)' };
const CHIP = [C.amber, C.teal, '#ffcf70', '#7fd3ff', '#c98bd8', '#38d6b4', '#ff8a5c', '#9fb3c4'];

/* ---------------- formatting ---------------- */
const num = (v, d = 0) => nz(v) ? Number(v).toLocaleString('en-US', { minimumFractionDigits: d, maximumFractionDigits: d }) : '—';
function hr(hs) {
  if (!nz(hs)) return { v: '—', u: 'H/s' };
  const u = ['H/s', 'kH/s', 'MH/s', 'GH/s', 'TH/s', 'PH/s', 'EH/s', 'ZH/s'];
  let i = 0, v = Number(hs);
  while (Math.abs(v) >= 1000 && i < u.length - 1) { v /= 1000; i++; }
  return { v: Math.abs(v) >= 100 ? v.toFixed(1) : v.toFixed(2), u: u[i] };
}
const hrs = hs => { const h = hr(hs); return h.v === '—' ? '—' : `${h.v} <small>${h.u}</small>`; };
const hrt = hs => { const h = hr(hs); return h.v === '—' ? '—' : `${h.v} ${h.u}`; };
function si(v, d = 2) {
  if (!nz(v)) return '—';
  v = Number(v);
  const u = ['', 'k', 'M', 'G', 'T', 'P', 'E', 'Z'];
  let i = 0; while (Math.abs(v) >= 1000 && i < u.length - 1) { v /= 1000; i++; }
  if (!i) return Math.abs(v) < 1 && v !== 0 ? v.toPrecision(3) : num(v, v % 1 ? 1 : 0);
  return v.toFixed(d) + ' ' + u[i];
}
function bytes(b, d = 1) {
  if (!nz(b)) return '—';
  const u = ['B', 'kB', 'MB', 'GB', 'TB']; let i = 0; b = Number(b);
  while (b >= 1000 && i < u.length - 1) { b /= 1000; i++; }
  return b.toFixed(i ? d : 0) + ' ' + u[i];
}
const rate = bps => nz(bps) ? bytes(bps) + '/s' : '—';
function dur(s) {
  if (!nz(s)) return '—';
  s = Math.max(0, Math.round(s));
  const d = Math.floor(s / 86400), h = Math.floor(s % 86400 / 3600), m = Math.floor(s % 3600 / 60), x = s % 60;
  if (d >= 365) { const y = d / 365; return y >= 1e6 ? y.toExponential(1) + ' years' : `${num(y, y >= 10 ? 0 : 1)} years`; }
  if (d) return `${d}d ${h}h`;
  if (h) return `${h}h ${m}m`;
  if (m) return `${m}m ${x}s`;
  return `${x}s`;
}
const ago = t => nz(t) ? dur(Date.now() / 1000 - t) + ' ago' : '—';
const when = t => nz(t) ? new Date(t * 1000).toLocaleString([], { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' }) : '—';
const hhmm = t => new Date(t * 1000).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
function pct(p, d = 2) {
  if (!nz(p)) return '—';
  p *= 100;
  if (p === 0) return '0%';
  if (p < 0.0001 || p >= 1e6) return p.toExponential(1) + '%';
  return (p < 1 ? p.toPrecision(2) : p.toFixed(d)) + '%';
}
const sats = s => nz(s) ? (s / 1e8).toFixed(s >= 1e8 ? 3 : 8).replace(/0+$/, '').replace(/\.$/, '') : '—';
const usd = v => nz(v) ? '$' + num(v, v < 100 ? 2 : 0) : '—';
const mhz = v => nz(v) ? (Math.abs(v - Math.round(v)) < 0.05 ? num(v) : num(v, 2)) : '—';
const temp = c => nz(c) ? `${num(c, 1)}<small>°C</small>` : '—';
const tile = (k, v, d = '') => `<div><div class="k">${k}</div><div class="v">${v}</div>${d ? `<div class="d">${d}</div>` : ''}</div>`;
const badge = (t, cls = '') => `<span class="badge ${cls}">${esc(t)}</span>`;
const say = (id, t, cls = '') => { const e = $(id); if (e) { e.textContent = t || ''; e.className = 'msg ' + cls; } };

let AUTH = { csrf: '', logged_in: false, setup_needed: false, fresh: false };
async function api(method, path, body, retried) {
  const opt = { method, headers: {}, credentials: 'same-origin' };
  if (body !== undefined) { opt.body = JSON.stringify(body); opt.headers['Content-Type'] = 'application/json'; }
  if (method !== 'GET' && AUTH.csrf) opt.headers['X-Mujina-CSRF'] = AUTH.csrf;
  const r = await fetch(path, opt);
  const text = await r.text();
  let j = null; try { j = JSON.parse(text); } catch (_) { /* not JSON */ }
  // A change that needs a login (or the password again): ask, then retry once.
  if ((r.status === 401 || r.status === 403) && j && j.auth && !retried && !path.startsWith('/console/auth/')) {
    const fresh = /again/.test(j.error || '');
    if (await askLogin(fresh ? 'reauth' : null, j.error)) return api(method, path, body, true);
  }
  if (!r.ok) throw new Error((j && (j.detail || j.error)) || text || `HTTP ${r.status}`);
  return j;
}

/* ---------------- login ---------------- */
async function authStatus() {
  try { AUTH = await api('GET', '/console/auth/status'); } catch (_) { /* offline */ }
  const b = $('authBtn');
  if (b) { b.textContent = AUTH.setup_needed ? 'Set up' : AUTH.logged_in ? 'Log out' : 'Log in'; b.classList.toggle('primary', !!AUTH.setup_needed); }
  return AUTH;
}
// mode: 'setup' | 'login' | 'reauth'; resolves true when logged in
function askLogin(mode, why) {
  mode = mode || (AUTH.setup_needed ? 'setup' : 'login');
  return new Promise(res => {
    const d = $('authDlg'), setup = mode === 'setup';
    $('auTitle').textContent = setup ? 'Set up this miner' : mode === 'reauth' ? 'Confirm with your password' : 'Log in';
    $('auSub').textContent = setup ? 'first run' : '';
    $('auText').textContent = setup
      ? 'Before anything can be changed from this page, set an admin password. Enter the setup code the installer printed (on the machine: sudo mujinactl setup-code), then choose a password of at least 10 characters.'
      : mode === 'reauth' ? 'Changing a node (its bitcoin.conf, its service) needs your password again.' : (why || 'Log in to change settings.');
    $('auCodeRow').classList.toggle('hidden', !setup);
    $('auPass2Row').classList.toggle('hidden', !setup);
    $('auPassLabel').textContent = setup ? 'New password' : 'Password';
    $('auPass').autocomplete = setup ? 'new-password' : 'current-password';
    $('auGo').textContent = setup ? 'Set password' : mode === 'reauth' ? 'Confirm' : 'Log in';
    $('auPass').value = ''; $('auPass2').value = ''; say('auMsg', '');
    let done = false;
    const finish = ok => { if (done) return; done = true; d.close(); res(ok); };
    $('auCancel').onclick = () => finish(false);
    d.onclose = () => finish(false);
    $('authForm').onsubmit = async e => {
      e.preventDefault();
      try {
        let r;
        if (setup) {
          if ($('auPass').value !== $('auPass2').value) { say('auMsg', 'The passwords differ.', 'err'); return; }
          r = await api('POST', '/console/auth/setup', { code: $('auCode').value, password: $('auPass').value });
        } else r = await api('POST', '/console/auth/login', { password: $('auPass').value });
        AUTH.csrf = r.csrf; await authStatus(); finish(true);
      } catch (er) { say('auMsg', er.message, 'err'); }
    };
    d.showModal(); (setup ? $('auCode') : $('auPass')).focus();
  });
}
document.addEventListener('DOMContentLoaded', () => {});
setTimeout(() => {
  const b = $('authBtn');
  if (b) b.onclick = async () => {
    if (AUTH.logged_in && !AUTH.setup_needed) { await api('POST', '/console/auth/logout', {}); AUTH.csrf = ''; await authStatus(); }
    else await askLogin();
  };
}, 0);
const bpath = (name, s) => `/api/v0/boards/${encodeURIComponent(name)}/${s}`;

/* ---------------- charts ---------------- */
// series: [{name, color, pts: [[t, v], ...], dash}]
function lineChart(series, o = {}) {
  // drawn at about its on-screen width so the text is not stretched
  const cols = o.cols || 1, W = o.w || Math.max(280, Math.round((Math.min(window.innerWidth, 1500) - 90) / cols - (cols > 1 ? 24 : 0)));
  const H = o.h || 170, L = o.left || 64, R = 8, T = 10, B = 20;
  const all = series.flatMap(s => s.pts.filter(p => nz(p[1])));
  if (all.length < 2) return `<div class="empty small" style="padding:30px">${o.empty || 'Collecting history…'}</div>`;
  let x0 = Math.min(...all.map(p => p[0])), x1 = Math.max(...all.map(p => p[0]));
  let y0 = o.min ?? Math.min(...all.map(p => p[1])), y1 = o.max ?? Math.max(...all.map(p => p[1]));
  if (o.zero) y0 = Math.min(0, y0);
  if (y1 - y0 < 1e-9) { y1 += Math.abs(y1) * 0.05 + 1; y0 -= Math.abs(y0) * 0.05 + (o.zero ? 0 : 1); }
  const pad = (y1 - y0) * 0.08, nonneg = all.every(p => p[1] >= 0);
  if (!o.zero) y0 -= pad; if (nonneg) y0 = Math.max(0, y0); y1 += pad;
  if (x1 === x0) x1 = x0 + 1;
  const X = t => L + (t - x0) / (x1 - x0) * (W - L - R), Y = v => T + (1 - (v - y0) / (y1 - y0)) * (H - T - B);
  const fy = o.yfmt || (v => si(v)), fx = o.xfmt || hhmm;
  let g = '<g class="grid">';
  for (let i = 0; i <= 3; i++) { const v = y0 + (y1 - y0) * i / 3, y = Y(v); g += `<line x1="${L}" x2="${W - R}" y1="${y}" y2="${y}"/><text x="${L - 6}" y="${y + 3}" text-anchor="end">${esc(fy(v))}</text>`; }
  for (let i = 0; i <= 4; i++) { const t = x0 + (x1 - x0) * i / 4; g += `<text x="${X(t)}" y="${H - 5}" text-anchor="${i === 0 ? 'start' : i === 4 ? 'end' : 'middle'}">${esc(fx(t))}</text>`; }
  g += '</g>';
  let p = '';
  series.forEach((s, si_) => {
    const segs = []; let cur = [];
    for (const pt of s.pts) { if (nz(pt[1])) cur.push(pt); else if (cur.length) { segs.push(cur); cur = []; } }
    if (cur.length) segs.push(cur);
    for (const seg of segs) {
      const d = seg.map((pt, i) => `${i ? 'L' : 'M'}${X(pt[0]).toFixed(1)},${Y(pt[1]).toFixed(1)}`).join('');
      if (o.area && si_ === 0 && seg.length > 1) p += `<path d="${d}L${X(seg[seg.length - 1][0]).toFixed(1)},${H - B}L${X(seg[0][0]).toFixed(1)},${H - B}Z" fill="url(#ga)" />`;
      p += `<path d="${d}" fill="none" stroke="${s.color}" stroke-width="${s.w || 1.6}" ${s.dash ? 'stroke-dasharray="4 4"' : ''} stroke-linejoin="round" stroke-linecap="round"/>`;
    }
  });
  for (const ln of o.hlines || []) { if (ln.v >= y0 && ln.v <= y1) p += `<line x1="${L}" x2="${W - R}" y1="${Y(ln.v)}" y2="${Y(ln.v)}" stroke="${ln.color}" stroke-dasharray="3 4" stroke-width="1"/>`; }
  const defs = `<defs><linearGradient id="ga" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="${series[0].color}" stop-opacity=".22"/><stop offset="1" stop-color="${series[0].color}" stop-opacity="0"/></linearGradient></defs>`;
  const leg = series.length > 1 || o.legend ? `<div class="legend">${series.map(s => `<span><i style="background:${s.color}"></i>${esc(s.name)}</span>`).join('')}${(o.hlines || []).filter(l => l.name).map(l => `<span><i style="background:${l.color}"></i>${esc(l.name)}</span>`).join('')}</div>` : '';
  return `<svg class="chart" viewBox="0 0 ${W} ${H}" preserveAspectRatio="none" style="height:${H}px">${defs}${g}${p}</svg>${leg}`;
}

// The hashrate HUD: the 10-minute hashrate against what the boards should
// do, in a ring of ticks; every ASIC is a light on the inner circle, coloured
// by its temperature against the shutoff; the outer dashes turn slowly.
function reactor({ hs, exp, w, asics, lim }) {
  const W = 420, O = 210, f = exp ? Math.max(0, Math.min(1, hs / exp)) : 0;
  const circ = r => 2 * Math.PI * r;
  const arc = (r, frac) => `stroke-dasharray="${(circ(r) * frac).toFixed(1)} ${circ(r).toFixed(1)}" transform="rotate(-90 ${O} ${O})"`;
  const ticks = (r, n, len, op) => `<circle cx="${O}" cy="${O}" r="${r}" fill="none" stroke="${C.teal}" stroke-opacity="${op}" stroke-width="${len}" stroke-dasharray="1.2 ${(circ(r) / n - 1.2).toFixed(2)}"/>`;
  const segs = [0, 90, 180, 270].map(a => `<circle cx="${O}" cy="${O}" r="186" fill="none" stroke="${C.amber}" stroke-width="2.5" stroke-opacity=".85" ${arc(186, .14)} transform="rotate(${a - 90 + 18} ${O} ${O})"/>`).join('');
  const lights = asics.map((a, i) => {
    const ang = (i / Math.max(1, asics.length)) * 2 * Math.PI - Math.PI / 2, x = O + 118 * Math.cos(ang), y = O + 118 * Math.sin(ang);
    const t = a.temp_c, col = !nz(t) ? C.faint : t >= lim - 3 ? C.hot : t >= lim * 0.85 ? C.amber : C.teal;
    return `<rect x="${(x - 4).toFixed(1)}" y="${(y - 4).toFixed(1)}" width="8" height="8" fill="${col}" transform="rotate(45 ${x.toFixed(1)} ${y.toFixed(1)})" style="filter:drop-shadow(0 0 4px ${col})"><title>ASIC ${a.index}${a.board ? ' · ' + a.board : ''}: ${nz(t) ? num(t, 1) + ' °C' : 'no reading'}</title></rect>`;
  }).join('');
  const hh = hr(hs);
  return `<div class="reactor" role="img" aria-label="Hashrate ${hh.v} ${hh.u}${exp ? ', ' + num(f * 100, 1) + '% of expected' : ''}">
    <svg viewBox="0 0 ${W} ${W}">
      <defs><radialGradient id="rcore"><stop offset="0" stop-color="${C.amber}" stop-opacity=".16"/><stop offset=".7" stop-color="${C.amber}" stop-opacity=".03"/><stop offset="1" stop-color="${C.amber}" stop-opacity="0"/></radialGradient></defs>
      <circle cx="${O}" cy="${O}" r="104" fill="url(#rcore)"/>
      <circle cx="${O}" cy="${O}" r="204" fill="none" stroke="${C.teal}" stroke-opacity=".22" stroke-width="1"/>
      <g class="spin">${ticks(196, 180, 5, .28)}${segs}</g>
      ${ticks(170, 100, 9, .5)}
      <circle cx="${O}" cy="${O}" r="150" fill="none" stroke="${C.teal}" stroke-opacity=".1" stroke-width="14"/>
      ${f > 0.002 ? `<circle cx="${O}" cy="${O}" r="150" fill="none" stroke="${C.amber}" stroke-width="14" ${arc(150, f)} style="filter:drop-shadow(0 0 8px ${C.amber})"/>` : ''}
      <g class="spin2"><circle cx="${O}" cy="${O}" r="134" fill="none" stroke="${C.teal}" stroke-opacity=".35" stroke-width="1" stroke-dasharray="2 5"/></g>
      ${lights}
      <circle cx="${O}" cy="${O}" r="102" fill="none" stroke="${C.teal}" stroke-opacity=".25" stroke-width="1"/>
    </svg>
    <div class="core"><span class="lbl">Hashrate</span><b>${hh.v}</b><span class="u">${hh.u}</span>
      <span class="pct">${exp ? `${num(f * 100, 1)}% of ${hrt(exp)} expected` : '10-minute average'}</span>
      <span class="win"><span>1m<b>${hrt(w['1m']?.hs)}</b></span><span>1h<b>${hrt(w['1h']?.hs)}</b></span></span></div>
  </div>`;
}

// a ring gauge: frac 0..1, big numeral in the middle
function ring({ frac, value, unit, label, sub = '', color = C.amber }) {
  const r = 54, c = 2 * Math.PI * r, f = Math.max(0, Math.min(1, nz(frac) && isFinite(frac) ? frac : 0));
  const arc = f > 0.002 ? `<circle cx="66" cy="66" r="${r}" fill="none" stroke="${color}" stroke-width="6" stroke-linecap="butt" stroke-dasharray="${(c * f).toFixed(1)} ${c.toFixed(1)}" transform="rotate(-90 66 66)" style="filter:drop-shadow(0 0 5px ${color})"/>` : '';
  const sz = String(value).length > 7 ? ' style="font-size:20px"' : String(value).length > 5 ? ' style="font-size:25px"' : '';
  const tick = 2 * Math.PI * 63;
  return `<div class="ring"><svg viewBox="0 0 132 132"><circle cx="66" cy="66" r="63" fill="none" stroke="${C.teal}" stroke-opacity=".35" stroke-width="3" stroke-dasharray="1 ${(tick / 60 - 1).toFixed(2)}"/><circle cx="66" cy="66" r="${r}" fill="none" stroke="${C.line}" stroke-width="6"/>${arc}<circle cx="66" cy="66" r="45" fill="none" stroke="${C.teal}" stroke-opacity=".18" stroke-width="1"/></svg>
    <div class="rv"><b${sz}>${value}</b><span>${unit || ''}</span></div><div class="rl">${label}</div><div class="rs">${sub}</div></div>`;
}

/* ---------------- routing and polling ---------------- */
function show(page) {
  PAGE = page;
  for (const s of document.querySelectorAll('main > section')) s.classList.toggle('hidden', s.id !== 'page-' + page);
  for (const a of document.querySelectorAll('#tabs a')) a.classList.toggle('on', a.dataset.tab === page);
  document.querySelector(`#tabs a[data-tab="${page}"]`)?.scrollIntoView({ block: 'nearest', inline: 'center' });
  if (page === 'logs') pollLogs(true);
  if (page === 'flash') pollFlash();
  if (page === 'peers') pollPeers();
  if (page === 'settings') renderSettings(true);
  render();
}
window.addEventListener('hashchange', () => show((location.hash || '#dash').slice(1)));

// Phone layout: label each cell of a table that has a header row with its
// column name (CSS shows the table one block per row under 720 px). Runs on
// every change to the page, so tables rendered later are labelled too.
function stackTables(root) {
  const ts = root.tagName === 'TABLE' ? [root] : root.querySelectorAll('table:not(.kvt)');
  for (const t of ts) {
    if (t.classList.contains('kvt')) continue;
    const head = t.rows[0];
    if (!head || head.cells.length < 2 || [...head.cells].some(c => c.tagName !== 'TH')) continue;
    const names = [];
    for (const c of head.cells) for (let k = 0; k < (c.colSpan || 1); k++) names.push(c.textContent.trim());
    head.classList.add('hdr');
    for (let r = 1; r < t.rows.length; r++) {
      let i = 0;
      for (const c of t.rows[r].cells) { if ((c.colSpan || 1) === 1 && names[i] != null) c.dataset.label = names[i]; i += c.colSpan || 1; }
    }
    t.classList.add('stack');
  }
}
new MutationObserver(ms => { for (const m of ms) for (const n of m.addedNodes) if (n.nodeType === 1) { stackTables(n.tagName === 'TR' || n.tagName === 'TD' || n.tagName === 'TBODY' ? (n.closest('table') || n) : n); } })
  .observe(document.body, { childList: true, subtree: true });

let FIRST = true;
async function poll() {
  const lv = $('live');
  try {
    D = await api('GET', '/console/data');
    if (FIRST) {
      FIRST = false;
      await authStatus();
      // First run: set the password, then Settings → Mining source with the
      // finder already run.
      if (D.setup?.needs_source && !location.hash) location.hash = '#settings';
      if (D.setup?.needs_password) setTimeout(() => askLogin('setup'), 300);
    }
    render();
    lv.classList.remove('stale', 'blink'); void lv.offsetWidth; lv.classList.add('blink');
  } catch (e) {
    lv.classList.add('stale');
    $('status').innerHTML = `<span class="s"><span class="dot bad"></span>Mujina is not answering (${esc(e.message)})</span>`;
  }
  setTimeout(poll, 2000);
}

// Keys 1-9 open the visible tabs in order (not while typing or with a dialog open).
document.addEventListener('keydown', e => {
  if (e.ctrlKey || e.metaKey || e.altKey || !/^[1-9]$/.test(e.key)) return;
  if (/^(INPUT|SELECT|TEXTAREA)$/.test(e.target?.tagName || '') || e.target?.isContentEditable || document.querySelector('dialog[open]')) return;
  const a = [...document.querySelectorAll('#tabs a')].filter(x => !x.classList.contains('hidden'))[+e.key - 1];
  if (a) location.hash = '#' + a.dataset.tab;
});

// the readouts under the header: nodes, miner, hashrate, chains, heat, power
function strip() {
  const m = D.mujina || {}, c = D.core || {}, e = D.env || {}, boards = m.boards || [];
  const pm = m.mode === 'pool', w10 = m.windows?.['10m']?.hs, now = m.hashrate_hs, exp = m.expected_hs;
  const hs = nz(w10) ? w10 : now, pe = exp && hs ? hs / exp : null;
  const lim = boards.length ? Math.min(...boards.map(b => b.tuner?.limits?.overheat_asic_c || 70)) : 70, hot = m.hottest_c;
  const meter = (f, col) => `<span class="meter"><i style="width:${(Math.max(0, Math.min(1, f || 0)) * 100).toFixed(1)}%;background:${col}"></i></span>`;
  const st = (cls, txt) => `<div class="st"><span class="dot ${cls}"></span>${txt}</div>`;
  const nodeSt = (n, name) => {
    if (!n || !n.up) return st('bad', `${name} ${n?.starting ? 'starting' : 'down'}`);
    const b = n.blockchain || {};
    return b.initialblockdownload ? st('warn', `${name} syncing ${pct(b.verificationprogress, 1)}`) : st('ok', `${name} ${num(b.blocks)}`);
  };
  const t = [];
  const L = lanesOf();
  if (L.includes('pool')) { const p = m.pool || {}; t.push(`<div><div class="k">Pool</div>${st(p.connected && p.status === 'mining' ? 'ok' : p.connected ? 'warn' : 'bad', esc(p.connected ? poolHost(p.url) : p.status || 'down'))}<div class="d">${p.connected ? `diff ${si(p.difficulty)}` : ''}</div></div>`); }
  if (L.includes('btc') || L.includes('bch')) t.push(`<div><div class="k">Nodes</div>${L.includes('btc') ? nodeSt(c, 'Core') : ''}${L.includes('bch') ? nodeSt(D.bch_node, 'BCHN') : ''}</div>`);
  if (!L.length) t.push(`<div><div class="k">Mining source</div>${st('warn', '<a href="#settings">set one up</a>')}</div>`);
  const mst = !m.up ? ['bad', 'starting'] : m.paused ? ['warn', 'paused'] : boards.length ? ['ok', 'mining'] : ['warn', 'no boards'];
  t.push(`<div><div class="k">Miner</div>${st(mst[0], mst[1])}<div class="d">${m.up ? 'up ' + dur(m.uptime_s) : '—'} · ${boards.length} board${boards.length === 1 ? '' : 's'}</div></div>`);
  t.push(`<div><div class="k">Hashrate, 10 min</div><div class="v amber">${hrt(hs)}</div><div class="d">now ${hrt(now)}</div></div>`);
  t.push(`<div><div class="k">Of expected</div><div class="v">${pe ? num(pe * 100, 1) + '<small>%</small>' : '—'}</div><div class="d">${exp ? hrt(exp) : '—'}</div>${meter(pe, pe && pe < .95 ? 'var(--warn)' : 'var(--cyan)')}</div>`);
  if (!pm && m.bch) {
    const ch = m.chain_hashrate_hs || {};
    t.push(`<div><div class="k">Bitcoin</div><div class="v amber">${hrt(ch.btc)}</div><div class="d">best share ${si(m.node?.best_share_difficulty)}</div></div>`);
    t.push(`<div><div class="k">Bitcoin Cash</div><div class="v teal">${hrt(ch.bch)}</div><div class="d">best share ${si(m.bch.best_share_difficulty)}</div></div>`);
  } else if (!pm) {
    const n = m.node || {};
    t.push(`<div><div class="k">Best share</div><div class="v amber">${si(n.best_share_difficulty)}</div><div class="d">all time ${si(n.best_share_all_time)}</div></div>`);
  } else {
    const p = m.pool || {};
    t.push(`<div><div class="k">Pool shares</div><div class="v">${num(p.shares_per_min, 1)}<small>/ min</small></div><div class="d">${num(p.accepted)} accepted${p.reject_pct ? ' · ' + num(p.reject_pct, 2) + '% rejected' : ''}</div></div>`);
  }
  const hc = nz(hot) && hot > lim - 5 ? 'var(--ember)' : nz(hot) && hot > lim - 8 ? 'var(--warn)' : 'var(--btc)';
  t.push(`<div><div class="k">Hottest chip</div><div class="v" style="color:${nz(hot) && hot > lim - 8 ? hc : 'var(--text)'}">${nz(hot) ? num(hot, 1) + '<small>°C</small>' : '—'}</div><div class="d">shutoff above ${num(lim)} °C</div>${meter(nz(hot) ? (hot - 30) / (lim - 30) : 0, hc)}</div>`);
  t.push(`<div><div class="k">Power</div><div class="v">${nz(m.power_w) ? num(m.power_w, 0) + '<small>W</small>' : '—'}</div><div class="d">${nz(m.efficiency_jth) ? num(m.efficiency_jth, 1) + ' J/TH' : '—'}</div></div>`);
  const el = $('strip');
  el.style.setProperty('--k', t.length);
  el.innerHTML = t.join('');
  $('clock').textContent = new Date(D.now * 1000).toLocaleTimeString([], { hour12: false });
  document.title = (m.up && !m.paused && nz(hs) ? hrt(hs) + ' · ' : '') + (m.name || 'Mujina');
}

function render() {
  if (!D) return;
  header();
  const f = { dash: renderDash, boards: renderBoards, pool: renderPool, btc: () => renderChain('btc'), bch: () => renderChain('bch'), system: renderSystem, settings: () => renderSettings(false),
    peers: () => { if (PG && !PG.with_env) renderPeers(); } }[PAGE];
  if (f) f();
}

// The lanes running now: pool, btc, bch.
const lanesOf = () => (D?.lanes?.running || D?.mujina?.lanes || []);

function header() {
  const m = D.mujina || {}, c = D.core || {}, e = D.env || {};
  $('minerName').textContent = (m.name ? m.name + ' · ' : '') + 'v' + D.version;
  // a tab per lane that runs (or node that is linked)
  const L = lanesOf(), pm = m.mode === 'pool', tab = t => document.querySelector(`#tabs [data-tab=${t}]`);
  tab('pool').classList.toggle('hidden', !L.includes('pool'));
  tab('btc').classList.toggle('hidden', !L.includes('btc') && !(D.core && D.core.linked !== false && D.core.up));
  tab('bch').classList.toggle('hidden', !L.includes('bch') && !e.bch_on);
  tab('peers').classList.toggle('hidden', !e.peer_guard_on);
  if (tab(PAGE)?.classList.contains('hidden')) { location.hash = pm ? '#pool' : '#dash'; }
  document.querySelector('#logSrc [data-src=bch]').classList.toggle('hidden', !e.bch_on);
  let s = '';  // nodes, miner and pool are in the strip below
  if (D.price) s += `<span class="s">BTC ${usd(D.price.usd)}</span>`;
  $('status').innerHTML = s;
  strip();
  [...document.querySelectorAll('#tabs a')].filter(x => !x.classList.contains('hidden')).forEach((a, i) => { a.title = `Key ${i + 1}`; });
  $('foot').textContent = `Mujina ${D.version} · ${D.system?.hostname || ''} ${D.system?.ip ? '· ' + D.system.ip : ''} · web UI on this machine, outside calls: the BTC price (Settings) and GitHub when the Flash page looks for stock firmware`;
}

/* ---------------- dashboard ---------------- */
function oddsLine(o) {
  if (!o) return '—';
  return `${pct(o.per_day)} a day · ${pct(o.per_year)} a year · one in ${dur(o.expected_days * 86400)}`;
}

function renderDash() {
  const m = D.mujina || {}, el = $('page-dash');
  if (!m.up) { el.innerHTML = `<div class="panel empty"><h3>Mujina is starting</h3>${esc(m.error || '')}</div>`; return; }
  const w = m.windows || {}, h10 = w['10m']?.hs ?? m.hashrate_hs, exp = m.expected_hs;
  const boards = m.boards || [];
  const hottest = m.hottest_c, lim = boards.length ? Math.min(...boards.map(b => b.tuner?.limits?.overheat_asic_c || 70)) : 70;
  const pool = m.mode === 'pool' ? (m.pool || {}) : null;
  // node mode: shares from every chain the boards mine (BTC, BCH or both)
  const chains = pool ? [] : [['BTC', m.node], ['BCH', m.bch]].filter(([, c]) => c);
  const busy = chains.filter(([, c]) => nz(c.hashrate_hs) || nz(c.shares_per_min));
  const sp = pool ? pool.shares_per_min : chains.length ? chains.reduce((a, [, c]) => a + (c.shares_per_min || 0), 0) : null;
  const spt = pool ? null : busy.length ? busy.reduce((a, [, c]) => a + (c.shares_per_min_target || 0), 0) : m.node?.shares_per_min_target;
  const spOn = busy.length === 1 ? ' · ' + busy[0][0] : busy.length > 1 ? ' · BTC + BCH' : '';
  const asics = boards.flatMap(b => (b.asics || []).map(a => ({ ...a, board: b.name })));
  let html = fallbackNote() + '<div class="hud"><div class="side">';
  html += ring({ frac: m.efficiency_jth ? Math.min(1, 15 / m.efficiency_jth) : 0, value: num(m.efficiency_jth, 1), unit: 'J/TH', label: 'Efficiency', color: C.teal, sub: '' });
  html += ring({ frac: m.power_w ? m.power_w / Math.max(1, boards.reduce((a, b) => a + (b.tuner?.limits?.max_power_w || 240), 0)) : 0, value: num(m.power_w, 0), unit: 'W in', label: 'Power', color: C.teal, sub: nz(m.core_power_w) ? `${num(m.core_power_w, 0)} W core` : '' });
  html += `</div><div class="reactor-wrap">${reactor({ hs: h10, exp, w, asics, lim: lim || 70 })}</div><div class="side">`;
  html += ring({ frac: nz(hottest) ? hottest / (lim || 70) : 0, value: num(hottest, 1), unit: '°C hottest chip', label: 'Temperature', color: hottest > lim - 5 ? C.hot : C.amber, sub: `shutoff above ${num(lim)} °C` });
  html += ring({ frac: sp && spt ? Math.min(1, sp / spt / 1.5) : pool && sp ? Math.min(1, sp / 20) : 0, value: num(sp, 1), unit: 'shares / min', label: pool ? 'Pool shares' : 'Shares', color: C.teal, sub: spt ? `target ${num(spt)}${spOn}` : pool ? `diff ${si(pool.difficulty)}` : '' });
  html += '</div></div>';

  // hashrate chart
  const ser = pickSeries(m, RANGE);
  const series = [{ name: 'Hashrate', color: C.amber, pts: ser }];
  html += `<div class="panel"><div class="ph"><h3>Hashrate</h3><span class="muted small">1 min ${hrt(w['1m']?.hs)} · 10 min ${hrt(w['10m']?.hs)} · 1 h ${hrt(w['1h']?.hs)} · 1 day ${hrt(w['1d']?.hs)}</span>
    <div class="seg right" id="rangeSeg">${['10m', 'hour', 'day'].map(r => `<button data-r="${r}" class="${RANGE === r ? 'on' : ''}">${r === '10m' ? '10 min' : r === 'hour' ? 'Hour' : 'Day'}</button>`).join('')}</div></div>
    ${lineChart(series, { area: true, h: 190, yfmt: v => hrt(v), hlines: exp ? [{ v: exp, color: C.teal2, name: 'expected' }] : [] })}</div>`;

  // a card per lane: the pool, Bitcoin, Bitcoin Cash
  const L = lanesOf();
  if (!L.length) html += `<div class="panel empty"><h3>No mining source yet</h3>The boards wait for work. <a href="#settings">Settings → Mining source</a>: link your own node, or enter a pool.</div>`;
  if (L.includes('pool') && m.pool) html += poolCard(m.pool, m);
  const ch = [L.includes('btc') && chainCard('Bitcoin', m.node, 'btc'), L.includes('bch') && chainCard('Bitcoin Cash', m.bch, 'bch')].filter(Boolean);
  if (ch.length) html += `<div class="grid ${ch.length > 1 ? 'g2' : 'g1'}">${ch.join('')}</div>`;
  if (ch.length) html += sharePathCard(m);  // node-side timings; a pool has its own page

  // boards
  html += `<div class="panel"><div class="ph"><h3>Boards</h3><span class="muted small">${boards.length} connected · chip health: ${healthText(m.chip_health)}</span><a class="right small" href="#boards">Details →</a></div>`;
  if (!boards.length) html += `<div class="empty">No boards yet. Plug a NerdQX or NerdQAxe++ (raw firmware) in over USB, or flash one on the Flash page.</div>`;
  else {
    html += '<div class="scroll"><table><tr><th>Board</th><th class="n">Hashrate</th><th class="n">Expected</th><th class="n">Clock</th><th class="n">Voltage</th><th class="n">Chips</th><th class="n">VR</th><th class="n">Power</th><th>Tuner</th></tr>';
    for (const b of boards) {
      const t = b.tuner;
      html += `<tr><td><b>${esc(b.name)}</b> <span class="faint small">${esc(b.model)}</span> ${b.chain ? badge(b.chain.toUpperCase(), b.chain === 'bch' ? 'teal' : 'amber') : ''}</td>
        <td class="n">${hrs(b.windows?.['10m']?.hs ?? b.hashrate_hs)}</td><td class="n faint">${hrt(b.expected_ghs * 1e9)}</td>
        <td class="n">${mhz(b.freq_mhz)} MHz</td><td class="n">${num(b.core_voltage_set_mv)} mV</td>
        <td class="n">${temp(b.asic_c)}</td><td class="n">${temp(b.vr_c)}</td><td class="n">${num(b.power.input_w ?? b.power.core_w, 1)} W</td>
        <td>${t ? tunerBadge(t) : '<span class="faint">—</span>'}</td></tr>`;
    }
    html += '</table></div>';
  }
  html += '</div>';
  el.innerHTML = html;
  for (const btn of el.querySelectorAll('#rangeSeg button')) btn.onclick = () => { RANGE = btn.dataset.r; renderDash(); };
}

// 10-minute samples until the hour and day charts have points
function pickSeries(o, range) {
  const pick = { '10m': o.series_10m, hour: o.series_hour, day: o.series_day }[range] || [];
  return (pick.length >= 3 ? pick : o.series_10m || []).map(p => [p[0], p[1]]);
}

function healthText(h) {
  if (!h || !h.chips) return 'no chips';
  const bits = [];
  if (h.check) bits.push(`<span class="hot">${h.check} to check</span>`);
  if (h.drift) bits.push(`<span class="warnc">${h.drift} drifting</span>`);
  if (h.errors) bits.push(`<span class="hot">${h.errors} with errors</span>`);
  if (h.measuring) bits.push(`${h.measuring} measuring`);
  return bits.length ? bits.join(' · ') : `<span class="okc">all ${h.chips} ok</span>`;
}

// the NerdQAxe++ tuner's states
const QSTATE = { DISABLED: 'off', SETTLING: 'settling', EVALUATING: 'checking', STEPPING_UP: 'stepping up', STEPPING_DOWN: 'stepping down',
  CONVERGED: 'holding', REVERTED: 'reverted', CAPPED_HIGH: 'at top clock', CAPPED_LOW: 'at lowest clock' };
const isQ = t => t && t.kind === 'nerdqaxe';
// the chip temperature a board's tuner works to (chart line, chip colour)
const tunerTemp = t => isQ(t) ? t.thermal?.target_c : t?.settings?.temp_limit;

function tunerBadge(t) {
  if (!t.enabled) return badge('manual');
  if (isQ(t)) {
    const q = t.thermal || {}, st = String(q.state || '');
    if (q.stopped) return badge('stopped', 'bad') + ' <span class="faint small">guards still on</span>';
    const cls = /SETTL|EVAL/.test(st) ? 'ok' : /REVERT/.test(st) ? 'warn' : '';
    return badge((QSTATE[st] || st.toLowerCase()) + (q.mode === 'efficiency' ? ' · eff' : ''), cls) + ` <span class="faint small">${num(q.target_c)} °C target</span>`;
  }
  if (t.auto_disabled) return badge('auto-disabled', 'bad');
  const cls = t.state === 'measuring' || t.state === 'settling' ? 'ok' : t.state === 'paused' ? 'warn' : '';
  return badge(t.state + (t.mode === 'efficiency' ? ' · eff' : ''), cls) + (t.blocker ? ` <span class="faint small">${esc(t.blocker)}</span>` : '');
}

function chainCard(title, n, chain) {
  // the same card with dashes when Mujina has no source for this chain, so the two cards match
  const off = !n;
  n = n || {};
  const ok = !off && n.connected !== false;
  return `<div class="panel"><div class="ph"><h3>${title}</h3>${off ? badge('no work source', 'bad') : ok ? badge('connected', 'ok') : badge('disconnected', 'bad')}<a class="right small" href="#${chain}">Node →</a></div>${kvRow([
      tile('Mining height', num(n.mining_height), n.template_age_s != null ? 'template ' + dur(n.template_age_s) + ' old' : ''),
      tile('Hashrate', hrs(n.hashrate_hs), `boards on ${chain.toUpperCase()}`),
      tile('Shares / min', num(n.shares_per_min, 1), `target ${num(n.shares_per_min_target)} · last ${n.last_share_at ? ago(n.last_share_at) : '—'}`),
      tile('Shares', num(n.shares_accepted), `${num(n.shares_rejected)} rejected · ${num(n.shares_stale)} stale`),
      tile('Best share', si(n.best_share_difficulty), 'all time ' + si(n.best_share_all_time)),
      tile('Blocks found', num(n.found_count ?? n.blocks_found), n.found_all_time?.length ? 'last ' + when(n.found_all_time[0].found_at) : 'none yet'),
      tile('Odds', pct(n.odds?.per_day), n.odds ? 'a day · ' + pct(n.odds.per_month) + ' a month' : ''),
      tile('Network', si(n.network_difficulty), n.odds ? hrt(n.odds.network_hashrate_hs) : ''),
    ], 4)}</div>`;
}

function poolHost(url) { return (url || '').replace(/^stratum2?\+tcp:\/\//, '').replace(/\/.*$/, ''); }

function poolCard(p, m) {
  const st = p.status === 'mining' ? badge('mining', 'ok') : p.connected || p.status === 'waiting for boards' ? badge(p.status, 'warn') : badge(p.status || 'down', 'bad');
  const credit = p.hashrate_hs > 0 && p.accepted_hashrate > 0 ? p.accepted_hashrate / p.hashrate_hs * 100 : null;
  const coin = (p.coin || 'btc').toUpperCase(), node = p.coin === 'bch' ? D.bch_node : D.core;
  const nodeH = node?.up ? node.blockchain?.blocks : null;
  const hgt = nz(p.block_height) && nodeH ? (p.block_height === nodeH + 1 ? "on your node's tip" : `your node is at ${num(nodeH)}`) : '';
  return `<div class="panel"><div class="ph"><h3>Pool · ${esc(p.protocol)}</h3>${st}<span class="muted small mono">${esc(p.url)}</span><a class="right small" href="#pool">Pool page →</a></div>
    <div class="kv k5">
      ${tile('Connection', p.connected ? dur(p.connected_s) : '—', `${num(p.connects)} connects · ${num(p.disconnects)} drops${p.last_disconnect ? ' · last: ' + esc(p.last_disconnect) : ''}`)}
      ${workerTile(p.worker, coin)}
      ${tile('Pool difficulty', si(p.difficulty), p.extranonce1 != null ? `extranonce ${esc(p.extranonce1)} + ${num(p.extranonce2_size)} bytes` : '')}
      ${tile('Shares', num(p.accepted), `${num(p.rejected)} rejected${p.reject_pct != null ? ' (' + num(p.reject_pct, 2) + '%)' : ''} · ${num(p.submitted)} sent`)}
      ${tile('Shares / min', num(p.shares_per_min, 1), p.last_accepted_at ? 'last accepted ' + ago(p.last_accepted_at) : 'none accepted yet')}
      ${tile('Pool credits', hrs(p.accepted_hashrate), credit != null ? `${num(credit, 0)}% of your ${hrt(p.hashrate_hs)} (10 min, noisy)` : 'needs a few accepted shares')}
      ${tile('Block height', nz(p.block_height) ? num(p.block_height) : '—', hgt || 'from the pool\'s coinbase')}
      ${tile('Jobs', num(p.jobs), `${num(p.clean_jobs)} new blocks · last ${p.job_age_s != null ? dur(p.job_age_s) + ' ago' : '—'}`)}
      ${tile('Submit round trip', p.submit_rtt_avg_ms != null ? msu(p.submit_rtt_avg_ms) + ' <small>avg</small>' : '—', p.submit_rtt_ms != null ? 'last ' + msu(p.submit_rtt_ms) : (p.protocol === 'Stratum V2' ? 'SV2 answers in batches' : ''))}
      ${tile('Version rolling', p.version_mask ? `<span class="mono small">${esc(p.version_mask)}</span>` : 'off', p.version_mask ? 'allowed by the pool' : 'the pool allows none')}
    </div>${p.last_reject ? `<p class="msg warn">Last reject ${ago(p.last_reject_at)}: ${esc(p.last_reject)}</p>` : ''}
    ${lanesOf().length === 1 ? `<p class="note">Every board mines this pool. Boards can be moved to your own node in Settings → Mining source.</p>` : ''}</div>`;
}

/* ---------------- pool ---------------- */
// The pool user, usually <payout address>.<worker>: the address shortened
// (all of it on hover, click to copy), the worker name underneath.
function workerTile(user, coin) {
  const w = user || '', dot = w.lastIndexOf('.');
  const acct = dot > 0 ? w.slice(0, dot) : w, name = dot > 0 ? w.slice(dot + 1) : '';
  const bare = acct.replace(/^bitcoincash:/, '');
  const short = bare.length > 18 ? bare.slice(0, 8) + '…' + bare.slice(-6) : bare;
  const v = w ? `<span class="mono copy" data-copy="${esc(w)}" title="${esc(w)} (click to copy)">${esc(short) || '—'}</span>` : '—';
  return tile('Worker', v, `${name ? 'worker <b>' + esc(name) + '</b> · ' : ''}${coin} pool`);
}
function copyText(t) {
  if (navigator.clipboard && window.isSecureContext) return navigator.clipboard.writeText(t).catch(() => copyOld(t));
  return copyOld(t);  // plain http on the LAN has no clipboard API
}
function copyOld(t) {
  const ta = document.createElement('textarea');
  ta.value = t; ta.style.position = 'fixed'; ta.style.opacity = '0';
  document.body.appendChild(ta); ta.select();
  try { document.execCommand('copy'); } finally { ta.remove(); }
  return Promise.resolve();
}
document.addEventListener('click', e => {
  const el = e.target.closest('[data-copy]'); if (!el) return;
  copyText(el.dataset.copy).then(() => { el.classList.add('copied'); setTimeout(() => el.classList.remove('copied'), 1200); });
});
const shortHash = h => h ? `<span class="mono small" title="${esc(h)}">${esc(h.slice(0, 12))}…${esc(h.slice(-8))}</span>` : '—';
function resultBadge(r) { return badge(r.result, { accepted: 'ok', rejected: 'bad', unanswered: 'warn', pending: '' }[r.result] || ''); }

let POOLSEL = 0;
function renderPool() {
  const el = $('page-pool'), m = D.mujina || {}, top = m.pool;
  if (!top) { el.innerHTML = '<div class="panel empty"><h3>Not mining to a pool</h3>Set one up in <a href="#settings">Settings → Mining source</a>.</div>'; return; }
  // Pool 1 and, when it runs, the backup pool: the one boards mine shown first.
  const pools = [top, top.backup].filter(Boolean);
  const p = pools.find(x => x.slot === POOLSEL) || pools.find(x => x.in_use) || pools[0];
  const pick = pools.length > 1 ? `<div class="seg" id="poolPick">${pools.map(x => `<button data-v="${x.slot}" class="${x === p ? 'on' : ''}">${x.slot === 2 ? 'Pool 2 (backup)' : 'Pool 1'}${x.in_use ? ' · in use' : ''}</button>`).join('')}</div>` : '';
  const refused = p.refused ? `<div class="callout bad" style="margin-bottom:12px"><b>The pool refused Mujina</b> <span class="faint small">${ago(p.refused.at)} · it answered “${esc(p.refused.code)}”</span><br>${esc(cap(p.refused.meaning))}<br><b>What to do:</b> ${esc(p.refused.fix)} <a href="#settings">Settings → Mining source</a>. Mujina tries again every 5 minutes${D.lanes?.fallback?.length ? ', and mines the fallback meanwhile' : ''}.</div>` : '';
  const st = p.status === 'mining' ? badge('mining', 'ok') : p.connected || p.status === 'waiting for boards' ? badge(p.status, 'warn') : badge(p.status || 'down', 'bad');
  const credit = p.hashrate_hs > 0 && p.accepted_hashrate > 0 ? p.accepted_hashrate / p.hashrate_hs * 100 : null;
  const coin = (p.coin || 'btc').toUpperCase(), j = p.current_job || {}, node = p.coin === 'bch' ? D.bch_node : D.core;
  const nodeH = node?.up ? node.blockchain?.blocks : null, total = j.coinbase_value || 0;
  const you = (p.worker || '').split(/[.+]/)[0].replace(/^bitcoincash:/, '').toLowerCase();
  let h = fallbackNote() + refused + (pick ? `<div class="bar" style="margin-bottom:10px">${pick}</div>` : '') + `<div class="panel"><div class="ph"><h2>${p.slot === 2 ? 'Pool 2 (backup)' : pools.length > 1 ? 'Pool 1' : 'Pool'} · ${esc(p.protocol)}</h2>${st}${p.in_use ? '' : badge(lanesOf().includes('pool') && p.slot === 1 ? 'no boards' : 'standing by')}<span class="muted small mono">${esc(p.url)}</span><a class="right small" href="#settings">Change in Settings →</a></div><div class="kv k5">
    ${tile('Connection', p.connected ? dur(p.connected_s) : '—', `${num(p.connects)} connects · ${num(p.disconnects)} drops`)}
    ${workerTile(p.worker, coin)}
    ${tile('Pool difficulty', si(p.difficulty), `${num((p.difficulty_changes || []).length)} changes`)}
    ${tile('Shares', num(p.accepted), `${num(p.rejected)} rejected${p.reject_pct != null ? ' (' + num(p.reject_pct, 2) + '%)' : ''} · ${num(p.unanswered)} unanswered`)}
    ${tile('Shares / min', num(p.shares_per_min, 1), `${num(p.submitted)} sent${p.last_accepted_at ? ' · last accepted ' + ago(p.last_accepted_at) : ''}`)}
    ${tile('Pool credits', hrs(p.accepted_hashrate), credit != null ? `${num(credit, 0)}% of your ${hrt(p.hashrate_hs)} (10 min, noisy)` : 'needs a few accepted shares')}
    ${tile('Submit round trip', p.submit_rtt_avg_ms != null ? msu(p.submit_rtt_avg_ms) + ' <small>avg</small>' : '—', p.submit_rtt_ms != null ? 'last ' + msu(p.submit_rtt_ms) : '')}
    ${tile('Extranonce', p.extranonce1 != null ? `<span class="mono small">${esc(p.extranonce1)}</span>` : '—', p.extranonce2_size != null ? `+ ${num(p.extranonce2_size)} bytes rolled here` : '')}
    ${tile('Version rolling', p.version_mask ? `<span class="mono small">${esc(p.version_mask)}</span>` : 'off', p.version_mask ? 'mask the pool allows' : 'the pool allows none')}
    ${tile('Jobs', num(p.jobs), `${num(p.clean_jobs)} new blocks · last ${p.job_age_s != null ? dur(p.job_age_s) + ' ago' : '—'}`)}
  </div>${p.last_reject ? `<p class="msg warn">Last reject ${ago(p.last_reject_at)}: ${esc(p.last_reject)}</p>` : ''}${p.last_disconnect ? `<p class="faint small">Last drop: ${esc(p.last_disconnect)}</p>` : ''}</div>`;

  const paysYou = p.pays_you == null ? '' : p.pays_you ? badge('pays your address', 'ok') : badge('does not pay your address', 'bad');
  h += `<div class="panel"><div class="ph"><h3>Current work</h3>${paysYou}${j.job_id ? `<span class="muted small">job ${esc(j.job_id)} · ${ago(j.at)}</span>` : ''}</div>`;
  if (!j.job_id) h += '<div class="faint">No work from the pool yet.</div>';
  else {
    h += `<div class="kv even" style="--c:4">
      ${tile('Received', ago(j.at), j.clean ? 'a new block: old work dropped' : 'an update to the same block')}
      ${tile('Block height', j.height ? num(j.height) : '—', j.height && nodeH ? (j.height === nodeH + 1 ? "on your node's tip" : `your node is at ${num(nodeH)}`) : "from the pool's coinbase")}
      ${tile('Network difficulty', si(j.network_difficulty), j.nbits ? 'nbits ' + esc(j.nbits) : '')}
      ${tile('Block reward', total ? sats(total) + ` <small>${coin}</small>` : '—', 'subsidy + fees in the coinbase')}
      ${tile('Transactions', j.merkle_branches ? 'up to ' + num(2 ** j.merkle_branches) : 'coinbase only', `${num(j.merkle_branches)} merkle branches`)}
      ${tile('Previous block', shortHash(j.prev_hash), '')}
      ${tile('Version · time', `<span class="mono small">${esc(j.version)}</span>`, j.ntime ? new Date(j.ntime * 1000).toLocaleTimeString() : '')}
      ${tile('Pool tag', j.tag ? `<span class="small">${esc(j.tag)}</span>` : '—', 'text in the coinbase')}
    </div>`;
    if ((j.outputs || []).length) h += `<h4 style="margin:14px 0 6px">Who this block pays</h4><table><tr><th>Address</th><th>Kind</th><th class="n">${coin}</th><th class="n">Share</th></tr>${j.outputs.map(o => {
      const mine = you && o.address && o.address.replace(/^bitcoincash:/, '').toLowerCase() === you;
      return `<tr><td class="mono small">${o.address ? esc(o.address) : '<span class="faint">no address</span>'}${mine ? ' ' + badge('you', 'ok') : ''}</td><td class="small">${esc(o.kind)}</td><td class="n">${sats(o.sats)}</td><td class="n">${total ? num(o.sats / total * 100, 2) + '%' : '—'}</td></tr>`;
    }).join('')}</table>`;
  }
  h += '</div>';

  const shares = p.recent_shares || [];
  h += `<div class="grid g2"><div class="panel"><h3>Recent shares · ${num(shares.length)}</h3>${shares.length ? `<div class="feed tall" id="feedShares"><table><tr><th>Sent</th><th>Job</th><th>Nonce</th><th>Answer</th><th class="n">Round trip</th><th class="n">Diff</th></tr>${shares.map(r => `<tr><td class="small">${ago(r.at)}</td><td class="mono small">${esc(r.job_id)}</td><td class="mono small">${esc(r.nonce)}</td><td>${resultBadge(r)}${r.reason ? ` <span class="faint small">${esc(r.reason)}</span>` : ''}</td><td class="n small">${r.rtt_ms != null ? msu(r.rtt_ms) : '—'}</td><td class="n small">${si(r.difficulty)}</td></tr>`).join('')}</table></div>` : '<div class="faint">None sent yet.</div>'}</div>
    <div class="panel"><h3>Pool events · ${num((p.events || []).length)}</h3>${(p.events || []).length ? `<div class="feed" id="feedEvents"><table>${p.events.map(e => `<tr><td class="small" style="white-space:nowrap">${ago(e.at)}</td><td class="small">${esc(e.text)}</td></tr>`).join('')}</table></div>` : '<div class="faint">Nothing yet.</div>'}
    <h4 style="margin:14px 0 6px">Difficulty changes</h4>${(p.difficulty_changes || []).length ? `<div class="feed short" id="feedDiffs"><table>${p.difficulty_changes.map(d => `<tr><td class="small">${ago(d.at)}</td><td class="n">${si(d.difficulty)}</td></tr>`).join('')}</table></div>` : '<div class="faint">None.</div>'}</div></div>`;

  const jobs = p.recent_jobs || [];
  h += `<div class="panel"><h3>Recent jobs · ${num(jobs.length)}</h3>${jobs.length ? `<div class="feed" id="feedJobs"><table><tr><th>Received</th><th>Job</th><th class="n">Height</th><th>New block</th><th class="n">Network diff</th><th class="n">Reward</th><th class="n">Branches</th><th>Previous block</th></tr>${jobs.map(x => `<tr><td class="small">${ago(x.at)}</td><td class="mono small">${esc(x.job_id)}</td><td class="n">${x.height ? num(x.height) : '—'}</td><td>${x.clean ? badge('new block', 'ok') : '<span class="faint small">update</span>'}</td><td class="n small">${si(x.network_difficulty)}</td><td class="n small">${x.coinbase_value ? sats(x.coinbase_value) : '—'}</td><td class="n small">${num(x.merkle_branches)}</td><td>${shortHash(x.prev_hash)}</td></tr>`).join('')}</table></div>` : '<div class="faint">None yet.</div>'}</div>`;
  // the page redraws every 2 s: each list keeps where it was scrolled to
  const kept = {}; for (const f of el.querySelectorAll('.feed[id]')) kept[f.id] = f.scrollTop;
  el.innerHTML = h;
  for (const id in kept) if ($(id)) $(id).scrollTop = kept[id];
  if ($('poolPick')) $('poolPick').onclick = e => { if (e.target.dataset.v) { POOLSEL = +e.target.dataset.v; renderPool(); } };
}
const cap = t => { t = String(t || ''); return t.charAt(0).toUpperCase() + t.slice(1); };

// a duration in ms: µs under a millisecond
function msu(ms, d = 1) {
  if (!nz(ms)) return '—';
  if (ms < 1) return `${num(ms * 1000, ms < 0.01 ? 1 : 0)} <small>µs</small>`;
  if (ms >= 1000) return `${num(ms / 1000, 2)} <small>s</small>`;
  return `${num(ms, d)} <small>ms</small>`;
}
const msut = ms => msu(ms).replace(/<\/?small>/g, '');
// a PathStat cell: the average, the last value and the count
const pathCell = (st, unit = '') => st && st.count ? `<td class="n"><b>${msu(st.avg_ms)}</b><div class="small faint">last ${msut(st.last_ms)} · ${num(st.count)}${unit}</div></td>` : '<td class="n faint">—</td>';
// an IPC / GBT source's µs reading
const usCell = (last_us, avg_us, what) => nz(avg_us) || nz(last_us)
  ? `<td class="n"><b>${msu((avg_us ?? last_us) / 1000)}</b><div class="small faint">${nz(last_us) ? 'last ' + msut(last_us / 1000) : ''}${what ? (nz(last_us) ? ' · ' : '') + what : ''}</div></td>`
  : '<td class="n faint">—</td>';

function sharePathCard(m) {
  const p = m.share_path; if (!p) return '';
  const ch = p.chains || {}, n = m.node || {}, b = m.bch;
  const cols = [['btc', 'Bitcoin']];
  if (b) cols.push(['bch', 'Bitcoin Cash']);
  const row = (label, help, cells) => `<tr><td>${label}<div class="small faint">${help}</div></td>${cols.map(([k]) => cells[k] ?? '<td class="n faint">—</td>').join('')}</tr>`;
  const src = { btc: n, bch: b || {} };
  let h = `<div class="panel"><div class="ph"><h3>Share path</h3><span class="muted small">average (EWMA) · last · count, per chain</span></div><div class="scroll"><table>
    <tr><th></th>${cols.map(([, l]) => `<th class="n">${l}</th>`).join('')}</tr>`;
  h += row('New work → chips', 'a template from the node until every board on it has work', {
    btc: pathCell(ch.btc?.job, ' jobs'), bch: pathCell(ch.bch?.job, ' jobs') });
  h += row('Nonce → source', 'a nonce off the chips until the share reaches its chain', {
    btc: pathCell(ch.btc?.nonce, ' shares'), bch: pathCell(ch.bch?.nonce, ' shares') });
  h += row('New tip → work', 'the node\'s new tip until work is built on it', {
    btc: usCell(src.btc.tip_to_work_us, null, 'Core IPC'), bch: usCell(src.bch.tip_to_work_us, null, 'GBT') });
  h += row('Share check', 'a share against the network target', {
    btc: usCell(src.btc.share_check_us, src.btc.share_check_avg_us), bch: usCell(src.bch.share_check_us, src.bch.share_check_avg_us) });
  return h + '</table></div></div>';
}

/* ---------------- boards ---------------- */
function renderBoards() {
  const m = D.mujina || {}, el = $('page-boards');
  if (!m.up) { el.innerHTML = `<div class="panel empty"><h3>Mujina is starting</h3>${esc(m.error || '')}</div>`; return; }
  const boards = m.boards || [];
  if (!boards.length) { el.innerHTML = `<div class="panel empty"><h3>No boards connected</h3>Mujina is running and looking for boards: a NerdQX on nerdqx-raw (USB c0de:caf2) or a NerdQAxe++ on nerdqaxe-raw (c0de:caf1). A board on stock firmware can be switched on the Flash page.</div>`; return; }
  let html = '';
  for (const b of boards) html += boardPanel(b);
  el.innerHTML = html;
  for (const btn of el.querySelectorAll('[data-adjust]')) btn.onclick = () => openBoard(btn.dataset.adjust);
  for (const btn of el.querySelectorAll('[data-chain]')) btn.onclick = () => setChain(btn.dataset.board, btn.dataset.chain);
}

function boardPanel(b) {
  const t = b.tuner, p = b.power || {}, w = b.windows || {}, L = t?.limits || {};
  // Pool / BTC / BCH per board, when more than one lane runs
  const LN = lanesOf(), multi = LN.length > 1, lane = b.home_chain || b.chain || (LN.length === 1 ? LN[0] : '');
  let h = `<div class="panel"><div class="ph"><h2>${esc(b.name)}</h2><span class="muted">${esc(b.model)}${b.chip_count ? ` · ${b.chip_count} × ${esc(b.chip_model)}` : ''}${b.serial ? ' · ' + esc(b.serial) : ''}</span>
    ${(b.chain || lane) ? badge('mining ' + laneName(b.chain || lane), laneCls(b.chain || lane)) : ''}
    ${b.home_chain && b.chain && b.home_chain !== b.chain ? badge(`waiting for ${laneName(b.home_chain)}: mining ${laneName(b.chain)} meanwhile`, 'warn') : ''}
    <span class="right"></span>
    ${multi ? `<div class="seg">${LN.map(l => `<button data-chain="${l}" data-board="${esc(b.name)}" class="${lane === l ? 'on' : ''}">${laneName(l)}</button>`).join('')}</div>` : ''}
    <button class="btn primary" data-adjust="${esc(b.name)}">Tuner &amp; settings</button></div>`;
  const vset = b.core_voltage_set_mv, vmeas = p.core_v, vsm = b.core_voltage_smoothed_v;
  const effJ = nz(p.input_w ?? p.core_w) && nz(w['10m']?.hs ?? b.hashrate_hs) ? (p.input_w ?? p.core_w) / ((w['10m']?.hs ?? b.hashrate_hs) / 1e12) : null;
  h += `<div class="kv even" style="--c:5">
    ${tile('Hashrate · 10 min', hrs(w['10m']?.hs ?? b.hashrate_hs), `1 min ${hrt(w['1m']?.hs)} · 1 h ${hrt(w['1h']?.hs)} · 1 d ${hrt(w['1d']?.hs)}`)}
    ${tile('Expected', hrs(nz(b.expected_ghs) ? b.expected_ghs * 1e9 : null), nz(b.expected_ghs) && nz(w['10m']?.hs) ? num(w['10m'].hs / (b.expected_ghs * 1e9) * 100, 1) + '% reached' : '')}
    ${tile('Efficiency', nz(effJ) ? num(effJ, 1) + ' <small>J/TH</small>' : '—', p.input_w != null ? 'power in ÷ 10-min hashrate' : 'core power ÷ 10-min hashrate')}
    ${tile('Clock', mhz(b.freq_mhz) + ' <small>MHz</small>', t?.enabled && !isQ(t) ? 'base, chips trimmed around it' : 'all chips')}
    ${tile('Core voltage', num(vset) + ' <small>mV set</small>', `measured ${nz(vsm) ? num(vsm * 1000) : num(vmeas * 1000)} mV${nz(vsm) && nz(vmeas) ? ` (raw ${num(vmeas * 1000)})` : ''}`)}
    ${tile('Power in', num(p.input_w, 1) + ' <small>W</small>', `${num(p.input_v, 2)} V · core ${num(p.core_w, 1)} W ${num(p.core_a, 1)} A`)}
    ${tile('Hottest chip', temp(b.asic_c), `VR ${nz(b.vr_c) ? num(b.vr_c, 1) + ' °C' : '—'}${L.overheat_asic_c ? ` · off above ${num(L.overheat_asic_c)}` : ''}`)}
    ${fanTile(b, t)}
    ${tile('HW errors', nz(b.hw_error_pct) ? num(b.hw_error_pct, 3) + '<small>%</small>' : '—', `${si(b.nonces)} nonces`)}
    ${b.regulator ? tile('Regulator', `${num(p.core_a, 1)}<small> A</small>`, `${b.regulator.fault_count ? `<span class="warnc">${num(b.regulator.fault_count)} fault${b.regulator.fault_count > 1 ? 's' : ''} · ${esc(b.regulator.last_fault || '')}${b.regulator.last_fault_unix ? ' · ' + ago(b.regulator.last_fault_unix) : ''}</span>` : 'no faults this session'} · rated ${num(b.regulator.current_rated_a)} A · trips ${num(b.regulator.current_trip_a)} A`) : tile('Regulator', '—', 'not reported by this board')}
  </div>`;
  if (t) h += tunerBlock(t);
  // chips
  h += `<h3 style="margin-top:16px">ASICs</h3><div class="asics">${(b.asics || []).map(a => asicTile(a, t)).join('') || '<div class="faint">No per-chip data.</div>'}</div>`;
  // charts
  const cs = b.chip_series || {}, keys = Object.keys(cs).sort((a, z) => a - z);
  const chipLines = keys.map((k, i) => ({ name: 'ASIC ' + k, color: CHIP[i % CHIP.length], pts: cs[k] }));
  const ts = b.chip_temp_series || {};
  const tempLines = Object.keys(ts).sort((a, z) => a - z).map((k, i) => ({ name: 'ASIC ' + k, color: CHIP[i % CHIP.length], pts: ts[k] }));
  h += `<div class="grid g3" style="margin-top:14px">
    <div><h3>Board hashrate · ${(b.series_hour || []).length >= 3 ? 'hour' : '10 min'}</h3>${lineChart([{ name: 'hashrate', color: C.amber, pts: pickSeries(b, 'hour') }], { cols: 3, area: true, h: 150, yfmt: hrt, hlines: nz(b.expected_ghs) ? [{ v: b.expected_ghs * 1e9, color: C.teal2 }] : [] })}</div>
    <div><h3>Per chip · 10 min</h3>${lineChart(chipLines, { cols: 3, h: 150, yfmt: hrt })}</div>
    <div><h3>Chip temperature · 10 min</h3>${lineChart(tempLines, { cols: 3, h: 150, left: 40, yfmt: v => num(v, 0) + '°', hlines: nz(tunerTemp(t)) ? [{ v: tunerTemp(t), color: C.hot }] : [] })}</div></div>`;
  h += '</div>';
  return h;
}

const STATE_HELP = { off: 'Tuner off: the manual point runs', waiting: 'waiting for the board to hash', warmup: 'warming up before the first measurement', settling: 'letting the last change settle', measuring: 'measuring every chip', paused: 'paused after an emergency step-down' };

function thermalBlock(t) {
  const q = t.thermal || {}, L = q.limits || {}, vr = t.version_rolling || {};
  const st = String(q.state || '');
  const hist = (q.history || []).slice(0, 12);
  let h = `<div class="panel tight" style="background:var(--panel2);margin:14px 0 0">
    <div class="ph"><h3>NerdQAxe++ tuner</h3>${tunerBadge(t)}<span class="muted small">${esc(q.reason || '')}${t.enabled && q.seconds_to_next_eval ? ` · next decision in ${dur(q.seconds_to_next_eval)}` : ''}</span>
    <span class="right muted small">${esc(q.mode)} · ${mhz(q.frequency_mhz)} MHz · ${num(q.core_voltage_mv)} mV${nz(q.delivered_mv) ? ` (${num(q.delivered_mv)} delivered)` : ''}</span></div>
    <div class="kv even" style="--c:6">
      ${tile('Target', `${num(q.target_c)}<small>°C</small>`, `holds ${num(q.target_c - 3)}–${num(q.target_c + 2)} °C · ${num(q.consecutive_holds)} holds in a row`)}
      ${tile('Plateau', nz(q.plateau_mhz) ? `${mhz(q.plateau_mhz)} <small>MHz</small>` : '—', q.rail_limited ? '<span class="warnc">rail limited: climbs frozen</span>' : 'highest clock held 3 times')}
      ${tile('Core current', nz(q.current_a) ? `${num(q.current_a, 1)}<small> A</small>` : '—', `${nz(q.peak_current_a) ? 'peak ' + num(q.peak_current_a, 1) + ' A · ' : ''}limit ${num(L.amps_max)} A · trips at ${num(q.current_trip_a)} A`)}
      ${tile('Samples', `${num(q.samples)}<small> of 15</small>`, q.hashing ? 'hashing work' : '<span class="warnc">waiting for work</span>')}
      ${tile('Version rolling', `${num((vr.hz || 0) / 1000, 1)} <small>kHz</small>`, vr.auto ? `follows clock · at ${mhz(vr.reference_mhz)} MHz` : 'fixed for every chip')}
      ${tile('Limits', `${num(L.freq_min_mhz)}–${num(L.freq_max_mhz)}<small> MHz</small>`, `${num(L.mv_min)}–${num(L.mv_max)} mV · VRM ${num(L.vr_backoff_c)} / ${num(L.vr_panic_c)} °C`)}
    </div>`;
  // chip health, goal, heat per watt and each chip (the NerdQAxe++ thermal tuner)
  const hl = q.health, chips = q.chips || [];
  const healthTxt = hl
    ? `${nz(hl.expected_pct) ? num(hl.expected_pct, 1) + '% of expected' : '—'}${nz(hl.weakest_pct) ? ' · weakest chip ' + num(hl.weakest_pct, 1) + '% of the median' : ''}${nz(hl.errors_pct) ? ' · errors ' + num(hl.errors_pct, 2) + '%' : ''} · <b>${esc(hl.verdict)}</b> <span class="faint">from ${esc(hl.source)}</span>`
    : 'first reading at the next decision';
  h += '<div style="margin-top:10px">' + kvt([
    ['Chip health', healthTxt, hl && /short/.test(hl.verdict) ? 'warnc' : ''],
    ...(q.goal ? [['Goal', esc(q.goal)]] : []),
    ...(nz(q.rth_c_per_w) ? [['Heat per watt', `${num(q.rth_c_per_w, 2)} °C per W <span class="faint">learned from its own steps; sizes the cuts when hot</span>`]] : []),
    ...(chips.length ? [['Each chip', chips.map(c => `<span class="${c.vs_median_pct < 93 ? 'warnc' : ''}">ASIC ${c.index} ${num(c.vs_median_pct, 1)}%${c.trim_mhz ? ` <b class="warnc">−${c.trim_mhz} MHz</b>` : ''}</span>`).join(' · ')
      + ` <span class="faint">of the median chip, per MHz of its own clock${chips.some(c => c.trim_mhz) ? '; − = runs under the board clock' : ''}</span>`]] : []),
    ...(q.trim_note ? [['Chip clock trim', esc(q.trim_note)]] : []),
  ]) + '</div>';
  if (q.stopped) h += `<p class="msg warn">Tuning stopped after two hashrate emergencies within 2 hours. The temperature, current and rail guards still run; switch the tuner off and on again to restart it.</p>`;
  h += `<details style="margin-top:10px"><summary class="small">Recent decisions (${(q.history || []).length})</summary>${hist.length ? `<div class="scroll"><table><tr><th>When</th><th>Decision</th><th class="n">Clock</th><th class="n">Voltage</th><th class="n">Chips</th><th class="n">Current</th><th class="n">Hashrate</th><th class="n">J/TH</th></tr>
    ${hist.map(r => `<tr><td class="small">${dur(r.seconds_ago)} ago</td><td class="small">${esc(r.reason)}</td><td class="n">${mhz(r.frequency_mhz)}</td><td class="n">${num(r.core_voltage_mv)}</td><td class="n">${num(r.chip_temp_c, 1)}°</td><td class="n">${nz(r.current_a) && r.current_a > 0 ? num(r.current_a, 1) + ' A' : '—'}</td><td class="n">${hrt(r.hashrate_ghs * 1e9)}</td><td class="n">${num(r.joules_per_th, 1)}</td></tr>`).join('')}</table></div>` : '<div class="faint small">None yet: the tuner decides every 5 minutes once it has 15 samples.</div>'}</details>`;
    const tb = q.table || [];
  h += `<details style="margin-top:6px"><summary class="small">What each clock and voltage measured (${tb.length})</summary>${tb.length ? `<p class="note small">The tuner's memory of this board: when hot it moves to the healthy point with the most hashrate for the watts, and short chips go straight to the voltage their clock needed before. Warm = chips at ${num(q.target_c - 3)} °C or more.</p>
    <div class="scroll"><table><tr><th class="n">Clock</th><th class="n">Voltage</th><th>Chips</th><th class="n">Of expected</th><th class="n">Weakest</th><th class="n">Hashrate</th><th class="n">Power</th><th class="n">J/TH</th><th class="n">Readings</th><th>Last</th><th></th></tr>
    ${tb.map(p => { const cur = p.frequency_mhz === q.frequency_mhz && p.core_voltage_mv === q.core_voltage_mv, fine = p.ratio >= 0.965 && p.weakest >= 0.93, tag = !fine ? 'short' : p.readings < 2 ? 'new' : 'healthy';
      return `<tr${cur ? ' class="cur" title="where the board runs now"' : ''}><td class="n">${mhz(p.frequency_mhz)}</td><td class="n">${num(p.core_voltage_mv)}</td><td class="small">${p.warm ? 'warm' : 'cool'}</td><td class="n">${num(p.ratio * 100, 1)}%</td><td class="n">${num(p.weakest * 100, 1)}%</td><td class="n">${num(p.ths, 2)} TH/s</td><td class="n">${num(p.watts, 1)} W</td><td class="n">${p.ths > 0 ? num(p.watts / p.ths, 1) : '—'}</td><td class="n">${num(p.readings)}</td><td class="small">${ago(p.seen_unix)}</td><td>${badge(tag, tag === 'short' ? 'warn' : tag === 'healthy' ? 'ok' : '')}</td></tr>`; }).join('')}</table></div>`
    : '<div class="faint small">Nothing measured yet: each 5-minute reading at a steady clock and voltage adds a row.</div>'}</details>`;
  return h + '</div>';
}

function tunerBlock(t) {
  if (isQ(t)) return thermalBlock(t);
  const vr = t.version_rolling || {};
  const lg = t.last_good;
  let h = `<div class="panel tight" style="background:var(--panel2);margin:14px 0 0">
    <div class="ph"><h3>NerdQX tuner</h3>${tunerBadge(t)}<span class="muted small">${esc(STATE_HELP[t.state] || '')}${t.phase_remaining_s ? ` · ${dur(t.phase_remaining_s)} left` : ''}</span>
    <span class="right muted small">${esc(t.mode)} · ${mhz(t.base_mhz)} MHz · ${num(t.voltage_mv)} mV${nz(t.voltage_measured_mv) ? ` (${num(t.voltage_measured_mv)} measured)` : ''}</span></div>
    <div class="kv even" style="--c:6">
      ${tile('Mode', esc(t.mode || '—'), esc(MODE_HELP[t.mode] || ''))}
      ${tile('Holding back', esc(t.blocker || 'nothing'), t.rail_limited ? 'the shared rail is the limit' : '')}
      ${tile('Last window', t.window?.temp_c ? `${num(t.window.temp_c, 1)}<small>°C</small>` : '—', t.window?.temp_c ? `fans ${num(t.window.fan_pct)}% · ${num(t.window.power_w, 1)} W` : 'none measured yet')}
      ${tile('Proven point', lg ? `${mhz(lg.base_mhz)} <small>MHz / ${num(lg.voltage_mv)} mV</small>` : '—', lg && lg.trims_mhz?.some(x => Math.abs(x) > 0.1) ? 'trims ' + lg.trims_mhz.map(x => (x > 0 ? '+' : '') + num(x, 2)).join(' / ') : 'restored on start')}
      ${tile('Version rolling', `${num((vr.hz || 0) / 1000, 1)} <small>kHz</small>`, vr.auto ? `follows clock · at ${mhz(vr.reference_mhz)} MHz` : 'fixed for every chip')}
      ${tile('Limits', `${num(t.settings.temp_limit)}<small>°C · ${num(t.settings.power_cap)} W · fans ≤${num(t.settings.fan_cap)}%</small>`, `${num(t.settings.freq_min)}–${num(t.settings.freq_max)} MHz · ${num(t.settings.volt_min)}–${num(t.settings.volt_max)} mV`)}
    </div>`;
  const ev = (t.events || []).slice(0, 6);
  if (ev.length) h += `<div class="small" style="margin-top:10px">${ev.map(e => `<div><span class="faint">${dur(e.ago_s)} ago</span> · ${esc(e.text)}</div>`).join('')}</div>`;
  return h + '</div>';
}

function asicTile(a, t) {
  const rules = D.health_rules || {};
  const measuring = (a.span_s || 0) < (rules.min_span_s || 300);
  const st = measuring ? badge('measuring') : a.level === 2 ? badge('check: ' + a.reason, 'bad') : a.level === 1 ? badge('drift: ' + a.reason, 'warn') : a.err_level === 2 ? badge('errors', 'bad') : badge('ok', 'ok');
  const tc = a.tuner;
  const tstat = tc && tc.ratio ? ['stable', 'marginal', 'unstable'][tc.status || 0] : null;
  const vsExp = a.vs_expected_pct;
  return `<div class="asic lvl${measuring ? 0 : Math.max(a.level, a.err_level === 2 ? 2 : 0)}"><div class="ah"><b>ASIC ${a.index}</b>${st}<span class="temp" style="color:${a.temp_c > (tunerTemp(t) || 65) ? C.hot : 'inherit'}">${nz(a.temp_c) ? num(a.temp_c, 1) + '°' : '—'}</span></div>
    <dl><dt>Clock</dt><dd>${mhz(a.freq_mhz)} MHz${tc && Math.abs(tc.trim_mhz) > 0.1 ? ` <span class="faint">(${tc.trim_mhz > 0 ? '+' : ''}${num(tc.trim_mhz, 2)})</span>` : ''}</dd>
    <dt>Now</dt><dd>${hrt(a.hs_now)}</dd>
    <dt>10 min</dt><dd>${hrt(a.avg10m_hs)}${nz(vsExp) ? ` <span class="${vsExp < -3 ? 'warnc' : 'faint'}">${vsExp > 0 ? '+' : ''}${num(vsExp, 1)}%</span>` : ''}</dd>
    <dt>vs others</dt><dd>${nz(a.vs_peers_pct) ? (a.vs_peers_pct > 0 ? '+' : '') + num(a.vs_peers_pct, 2) + '%' : '—'}</dd>
    <dt>Nonce share</dt><dd>${pct(a.nonce_share, 1)} <span class="faint">/ ${num(a.share_exp_pct, 1)}%</span></dd>
    <dt>z-score</dt><dd>${nz(a.z) ? (a.z > 0 ? '+' : '') + num(a.z, 1) : '<span class="faint">needs ' + num(rules.min_expected) + ' nonces</span>'}</dd>
    <dt>Errors (0x4C)</dt><dd class="${a.err_level === 2 ? 'hot' : a.err_level === 1 ? 'warnc' : ''}">${nz(a.err_pct) ? num(a.err_pct, 2) + '%' : '—'}</dd>
    ${isQ(t) ? '' : `<dt>Tuner</dt><dd>${tstat ? `${tstat} · ${num(tc.ratio, 3)}` : '—'}</dd>`}
    <dt>VR freq</dt><dd>${nz(a.version_rolling_hz) ? num(a.version_rolling_hz / 1000, 1) + ' kHz' : '—'}</dd>
    <dt>Best</dt><dd>${si(a.best_difficulty)}</dd></dl>
    <div class="bar-mini"><i style="width:${Math.max(0, Math.min(100, (a.avg10m_hs || 0) / (a.expected_hs || 1) * 100))}%"></i></div></div>`;
}

/* chain assignment (BCH on): moves the board now (no restart), and saves
   MUJINA_BOARD_CHAINS in mujina.env for the next start */
const laneName = l => ({ pool: 'Pool', pool2: 'Pool 2', btc: 'BTC', bch: 'BCH' }[l] || String(l || '').toUpperCase());
const laneCls = l => l === 'bch' ? 'teal' : l === 'pool' || l === 'pool2' ? '' : 'amber';
// The fallback chain's lanes in words, and the note when boards are on one.
const laneWords = l => ({ pool: 'Pool', pool2: 'Backup pool', btc: 'Bitcoin Core', bch: 'Bitcoin Cash Node' }[l] || l);
const fallbackNote = () => D.lanes?.fallback_note ? `<div class="callout" style="margin-bottom:12px"><b>Fallback:</b> ${esc(D.lanes.fallback_note)}</div>` : '';
// The board -> lane rules now, as a map.
function boardRules() {
  const out = {};
  for (const s of (D.env?.board_chains || '').split(',').map(x => x.trim()).filter(Boolean)) { const [k, v] = s.split('='); if (k && v) out[k.trim()] = v.trim(); }
  return out;
}
async function setChain(name, chain) {
  const b = (D.mujina.boards || []).find(x => x.name === name); if (!b) return;
  const key = (b.threads?.[0]?.name || b.name), rules = boardRules();
  delete rules[b.name]; rules[key] = chain;
  if (!await confirmBox(`Mine ${laneName(chain)} on ${name}?`, `The board keeps its current work until ${laneName(chain)} has sent some, then moves; no restart.`)) return;
  try {
    await api('POST', '/console/lanes', { lanes: lanesOf(), boards: rules });
    for (const btn of document.querySelectorAll(`[data-chain][data-board="${CSS.escape(name)}"]`)) btn.classList.toggle('on', btn.dataset.chain === chain);
    if (D.env) D.env.board_chains = Object.entries(rules).map(([k, v]) => `${k}=${v}`).join(',');
  } catch (e) { alert(e.message); }
}

/* ---------------- board dialog ---------------- */
let EDIT = null;
const segGet = id => ($(id).querySelector('button.on') || {}).dataset?.v;
const segSet = (id, v) => { for (const b of $(id).querySelectorAll('button')) b.classList.toggle('on', b.dataset.v === v); };
for (const id of ['tMode', 'fMode', 'rfMode', 'qMode']) $(id).addEventListener('click', e => { if (e.target.dataset.v) { segSet(id, e.target.dataset.v); syncDlg(); } });
for (const id of ['tTempLimit', 'fTgt', 'fPct', 'vrKhz', 'vrAuto']) $(id).addEventListener('input', syncDlg);
const QMODE_HELP = { performance: 'Walks the clock up to the heat limit, voltage only where the chips need it', efficiency: 'Walks the clock down for the best J/TH' };
const MODE_HELP = { hashrate: 'Climbs the clock until a temperature, fan, power or range limit stops it', efficiency: 'Holds the clock and walks the voltage down while every chip stays stable' };

// PID gains as stored are f32: 0.1 arrives as 0.10000000149
const g2 = v => Math.round(v * 100) / 100;

// the ASIC fan's duty, with both fans' speeds and how each is driven
function fanTile(b, t) {
  const fs = b.fans || [], fa = fs.find(x => x.role === 'asic') || fs[0], fv = fs.find(x => x.role === 'vr');
  const fc = t?.fan || {}, rf = fc.vr || { mode: 'linked' };
  const how = c => c.mode === 'manual' ? 'manual' : 'PID ' + num(c.target_c) + ' °C';
  const vr = fv ? ` · VR ${esc(fv.name)} ${num(fv.percent)}% ${num(fv.rpm)} rpm, ${rf.mode === 'linked' ? 'linked' : how(rf)}` : '';
  return tile('Fans', num(fa?.percent) + '<small>%</small>', `ASIC ${esc(fa?.name || '')} ${num(fa?.rpm)} rpm, ${how(fc)}${vr}`);
}

function openBoard(name) {
  const b = (D.mujina.boards || []).find(x => x.name === name); if (!b || !b.tuner) return;
  EDIT = JSON.parse(JSON.stringify(b));
  const t = b.tuner, L = t.limits, f = t.fan, vr = t.version_rolling;
  $('bdName').textContent = `${b.name} · ${b.model}${b.serial ? ' · ' + b.serial : ''}`;
  // each board shows its own tuner only
  $('fsTuner').classList.toggle('hidden', isQ(t)); $('fsThermal').classList.toggle('hidden', !isQ(t));
  if (isQ(t)) fillThermal(t); else fillNerdqx(t);
  segSet('fMode', f.mode); $('fTgt').value = f.target_c; $('fP').value = g2(f.p); $('fI').value = g2(f.i); $('fD').value = g2(f.d); $('fPct').value = f.manual_percent;
  const rf = f.vr || { mode: 'linked', target_c: 65, p: 6, i: 0.1, d: 10, manual_percent: 100 };
  segSet('rfMode', rf.mode); $('rfTgt').value = rf.target_c; $('rfP').value = g2(rf.p); $('rfI').value = g2(rf.i); $('rfD').value = g2(rf.d); $('rfPct').value = rf.manual_percent;
  const fn = role => (b.fans || []).find(x => x.role === role)?.name;
  $('fanNote').textContent = `Headers: ASIC fan ${fn('asic') || '—'}, regulator fan ${fn('vr') || '—'}.${b.model === 'NerdQX' ? " The NerdQX's third fan header can't be set on its own: the fan chip has two outputs." : ''}`;
  $('fPidHelp').textContent = `Firmware units, P / I / D`;
  $('vrAuto').checked = !!vr.auto; $('vrKhz').value = (vr.hz / 1000).toFixed(1); $('vrKhz').min = vr.min_hz / 1000; $('vrKhz').max = vr.max_hz / 1000;
  $('vrLim').textContent = `${num(vr.min_hz / 1000, 1)}–${num(vr.max_hz / 1000, 1)} kHz · firmware default ${num(vr.default_hz / 1000, 1)}`;
  $('mFreq').value = t.manual.frequency_mhz; $('mVolt').value = t.manual.core_voltage_mv;
  $('mFreq').min = L.min_frequency_mhz; $('mFreq').max = L.abs_max_frequency_mhz; $('mFreqLim').textContent = `${L.min_frequency_mhz}–${L.abs_max_frequency_mhz} MHz`;
  $('mVolt').min = L.abs_min_core_voltage_mv; $('mVolt').max = L.abs_max_core_voltage_mv; $('mVoltLim').textContent = `${L.abs_min_core_voltage_mv}–${L.abs_max_core_voltage_mv} mV`;
  const P = t.presets || {};
  $('presets').innerHTML = Object.entries(P).map(([k, v]) => `<button type="button" class="btn sm" data-f="${v.frequency_mhz}" data-v="${v.core_voltage_mv}">${k === 'eco' ? 'Eco' : 'Default'} ${mhz(v.frequency_mhz)} / ${v.core_voltage_mv}</button>`).join('');
  for (const btn of $('presets').querySelectorAll('button')) btn.onclick = () => { $('mFreq').value = btn.dataset.f; $('mVolt').value = btn.dataset.v; };
  const peers = sameModel(b);
  $('rAll').classList.toggle('hidden', peers.length < 1); $('tAll').checked = false;
  say('bdMsg', '');
  syncDlg();
  $('boardDlg').showModal();
}

function fillThermal(t) {
  const q = t.thermal || {}, L = q.limits || {};
  $('qOn').checked = !!t.enabled; segSet('qMode', q.mode || 'performance'); $('qTarget').value = q.target_c;
  $('qFmin').value = L.freq_min_mhz; $('qFmax').value = L.freq_max_mhz; $('qVmin').value = L.mv_min; $('qVmax').value = L.mv_max;
  $('qVrB').value = L.vr_backoff_c; $('qVrP').value = L.vr_panic_c; $('qAmps').value = Math.round(L.amps_max ?? 90);
  $('qAmpsHelp').textContent = `Step down when the core current averages above this; climbs need 3 A of room under it. Rated 90 A, trips at ${num(q.current_trip_a)} A (within 2 A of the trip the board steps down at once).${nz(q.current_a) ? ` Now ${num(q.current_a, 1)} A${nz(q.peak_current_a) ? ', peak ' + num(q.peak_current_a, 1) + ' A over the last window' : ''}.` : ''}`;
  $('qLearned').textContent = nz(q.plateau_mhz) ? `Learned ${q.plateau_mhz} MHz; forgetting it starts the climb over from where the board is.` : 'Nothing learned yet this session. The saved point (if any) is restored at start.';
}

function fillNerdqx(t) {
  const st = t.settings, L = t.limits, lg = t.last_good;
  $('tOn').checked = !!t.enabled; segSet('tMode', st.mode);
  $('tFmin').value = st.freq_min; $('tFmax').value = st.freq_max;
  for (const id of ['tFmin', 'tFmax']) { $(id).min = L.min_frequency_mhz; $(id).max = L.abs_max_frequency_mhz; }
  $('tFreqLim').textContent = `Board ${L.min_frequency_mhz}–${L.abs_max_frequency_mhz} MHz; chips trim ${num(t.thresholds.trim_min_mhz)} to +${num(t.thresholds.trim_max_mhz)} around it`;
  $('tVmin').value = st.volt_min; $('tVmax').value = st.volt_max;
  for (const id of ['tVmin', 'tVmax']) { $(id).min = L.abs_min_core_voltage_mv; $(id).max = L.abs_max_core_voltage_mv; }
  $('tVoltLim').textContent = `Board ${L.abs_min_core_voltage_mv}–${L.abs_max_core_voltage_mv} mV`;
  $('tFanCap').value = st.fan_cap; $('tTempLimit').value = st.temp_limit; $('tTempLimit').max = L.max_temp_limit_c;
  $('tPowerCap').value = st.power_cap; $('tPowerCap').max = L.max_power_w;
  $('tPowerLim').textContent = `Input power, 30–${L.max_power_w} W (the regulator trips at ${num(L.vr_trip_a)} A; the tuner stays under 85%)`;
  $('tLearned').textContent = lg ? `${mhz(lg.base_mhz)} MHz · ${lg.voltage_mv} mV: restored on start. Forget it to start the next climb from where the board runs now.` : 'None yet: a point is proven after three stable windows in a row.';
  $('tReset').disabled = !lg;
}
const sameModel = b => (D.mujina.boards || []).filter(x => x.name !== b.name && x.tuner && x.tuner.limits.model === b.tuner.limits.model);

function syncDlg() {
  if (!EDIT) return;
  const t = EDIT.tuner, m = segGet('fMode');
  $('qModeHelp').textContent = QMODE_HELP[segGet('qMode')] || '';
  $('rPidT').classList.toggle('hidden', m !== 'pid'); $('rPidG').classList.toggle('hidden', m !== 'pid'); $('rFixed').classList.toggle('hidden', m !== 'manual');
  const rm = segGet('rfMode'), linked = rm === 'linked';
  $('rfPidT').classList.toggle('hidden', rm !== 'pid'); $('rfPidG').classList.toggle('hidden', rm !== 'pid'); $('rfFixed').classList.toggle('hidden', rm !== 'manual');
  $('fModeHelp').textContent = linked ? 'PID: holds the target on the hotter of the hottest chip and the regulator. Manual: a fixed speed.' : 'PID: holds the target on the hottest chip. Manual: a fixed speed.';
  $('fTgtHelp').textContent = linked ? '40–75 °C, on max(hottest chip, regulator)' : '40–75 °C, on the hottest chip';
  $('rfModeHelp').textContent = linked ? "Linked: the ASIC fan's speed (the firmware's default)." : rm === 'pid' ? 'PID: holds its own target on the regulator.' : 'Manual: a fixed speed.';
  $('tModeHelp').textContent = MODE_HELP[segGet('tMode')] || '';
  const lim = +$('tTempLimit').value, tgt = +$('fTgt').value, shut = t.limits.overheat_asic_c;
  $('tTempHelp').textContent = `Backs off above this on the hottest chip; steps down at once 3 °C past it. 50–${t.limits.max_temp_limit_c} °C (under the ${num(shut)} °C shutoff)`;
  let w = '';
  if (isQ(t)) { const qt = +$('qTarget').value; if (m === 'pid' && qt && tgt && qt <= tgt) w = `Set the fan target under the tuner's target (${qt} °C): fans holding the chips at or above it leave the tuner nothing to climb with.`; }
  else if (m === 'pid' && lim && tgt && lim <= tgt + 2) w = `Set the chip limit a few degrees above the fan target (${tgt} °C): the fans hold the chips there, so a limit at the same temperature stops every climb.`;
  else if (lim > t.limits.max_temp_limit_c) w = `Keep the chip limit at or under ${t.limits.max_temp_limit_c} °C.`;
  if (!w && m === 'manual' && +$('fPct').value < 100) w = 'A fixed speed below 100%: the tuner will settle at lower clocks to stay under the chip limit.';
  const vrOff = t.limits.overheat_vr_c || 70;
  if (!w && rm === 'pid' && +$('rfTgt').value > vrOff - 5) w = `Set the regulator fan target at least 5 °C under the ${num(vrOff)} °C regulator shutoff.`;
  say('fanWarn', w, 'warn');
  const V = t.version_rolling, auto = $('vrAuto').checked, khz = +$('vrKhz').value;
  $('vrHelp').textContent = auto ? 'Each chip gets this value scaled by its own clock, so it moves with every clock change the tuner makes (the firmware\'s default).' : 'One value for every chip, as set (the firmware\'s "VR frequency"; register 0x10).';
  $('vrLabel').firstChild.textContent = auto ? `At ${mhz(V.reference_mhz)} MHz` : 'Frequency';
  const lo = V.min_hz / 1000, hi = V.max_hz / 1000, at = f => Math.min(hi, Math.max(lo, khz * f / V.reference_mhz));
  let pv = '';
  if (auto && khz > 0) {
    const chips = (t.chips || []).filter(c => nz(c.freq_mhz));
    pv = chips.length ? 'At the clocks now: ' + chips.map(c => `ASIC ${c.index} ${mhz(c.freq_mhz)} MHz → ${at(c.freq_mhz).toFixed(1)} kHz`).join(' · ') + '. ' : '';
  }
  pv += `Capped at ${num(hi, 1)} kHz by the ${V.job_interval_ms} ms job interval. A change restarts the tuner's current window.`;
  $('vrPreview').textContent = pv;
}

function dlgPatch(t) {
  const n = id => +$(id).value, f = t.fan, m = t.manual, V = t.version_rolling, out = {};
  if (isQ(t)) {
    const q = t.thermal || {}, L = q.limits || {}, qp = {};
    if ($('qOn').checked !== !!t.enabled) out.enabled = $('qOn').checked;
    if (segGet('qMode') !== q.mode) qp.mode = segGet('qMode');
    if (n('qTarget') !== q.target_c) qp.target_c = n('qTarget');
    for (const [k, id] of [['freq_min_mhz', 'qFmin'], ['freq_max_mhz', 'qFmax'], ['mv_min', 'qVmin'], ['mv_max', 'qVmax'], ['vr_backoff_c', 'qVrB'], ['vr_panic_c', 'qVrP'], ['amps_max', 'qAmps']])
      if ($(id).value !== '' && n(id) !== (k === 'amps_max' ? Math.round(L[k]) : L[k])) qp[k] = n(id);
    if (Object.keys(qp).length) out.thermal = qp;
  } else {
    const st = t.settings;
    const full = { enabled: $('tOn').checked, mode: segGet('tMode'), freq_min: n('tFmin'), freq_max: n('tFmax'), volt_min: n('tVmin'), volt_max: n('tVmax'), fan_cap: n('tFanCap'), temp_limit: n('tTempLimit'), power_cap: n('tPowerCap') };
    if (full.enabled !== !!t.enabled) out.enabled = full.enabled;
    for (const k of ['mode', 'freq_min', 'freq_max', 'volt_min', 'volt_max', 'fan_cap', 'temp_limit', 'power_cap']) if (full[k] !== st[k]) out[k] = full[k];
  }
  const fan = { mode: segGet('fMode'), target_c: n('fTgt'), p: n('fP'), i: n('fI'), d: n('fD'), manual_percent: n('fPct') }, fp = {};
  const diff = (a, b) => typeof a === 'number' && typeof b === 'number' ? Math.abs(a - b) > 1e-4 : a !== b;
  for (const k in fan) if (diff(fan[k], f[k])) fp[k] = fan[k];
  const rf0 = f.vr || {}, rf = { mode: segGet('rfMode'), target_c: n('rfTgt'), p: n('rfP'), i: n('rfI'), d: n('rfD'), manual_percent: n('rfPct') }, rp = {};
  for (const k in rf) if (diff(rf[k], rf0[k])) rp[k] = rf[k];
  if (Object.keys(rp).length) fp.vr = rp;
  if (Object.keys(fp).length) out.fan = fp;
  const man = { frequency_mhz: n('mFreq'), core_voltage_mv: n('mVolt') }, mp = {};
  for (const k in man) if (man[k] !== m[k]) mp[k] = man[k];
  if (Object.keys(mp).length) out.manual = mp;
  const vr = {}, auto = $('vrAuto').checked, hz = Math.round(n('vrKhz') * 1000);
  if (auto !== !!V.auto) vr.auto = auto;
  if (Math.abs(hz - V.hz) > 50) vr.hz = hz;
  if (Object.keys(vr).length) out.version_rolling = vr;
  return out;
}

$('bdClose').onclick = () => $('boardDlg').close();
$('tReset').onclick = async () => {
  try { await api('POST', bpath(EDIT.name, 'tuner/reset')); say('bdMsg', 'Forgotten; the next climb starts from where the board runs now.', 'good'); $('tReset').disabled = true; }
  catch (e) { say('bdMsg', e.message, 'err'); }
};
async function qAction(body, done) {
  try {
    const s = body ? await api('PATCH', bpath(EDIT.name, 'tuner'), { thermal: body }) : await api('POST', bpath(EDIT.name, 'tuner/reset'));
    EDIT.tuner = s; fillThermal(s); say('bdMsg', done, 'good');
  } catch (e) { say('bdMsg', e.message, 'err'); }
}
$('qResetLim').onclick = () => qAction({ reset_limits: true }, 'Limits back to the defaults.');
$('qForget').onclick = async () => { if (await confirmBox('Forget the learned clock?', 'The tuner drops the plateau it learned and the saved operating point for this board, and climbs again from where it is now, one step every 5 minutes.')) qAction(null, 'Forgotten: the tuner starts over from here.'); };
$('vrDefault').onclick = () => { const V = EDIT.tuner.version_rolling; $('vrKhz').value = (V.default_hz / 1000).toFixed(1); $('vrAuto').checked = true; syncDlg(); };
$('bdApply').onclick = async () => {
  const patch = dlgPatch(EDIT.tuner);
  if (!Object.keys(patch).length && !$('tAll').checked) { say('bdMsg', 'Nothing changed.'); return; }
  say('bdMsg', 'Applying… (a clock ramp can take a minute)');
  $('bdApply').disabled = true;
  try {
    const names = [EDIT.name, ...($('tAll').checked ? sameModel(EDIT).map(x => x.name) : [])];
    for (const n of names) {
      const b = (D.mujina.boards || []).find(x => x.name === n);
      const p = n === EDIT.name ? patch : dlgPatch(b.tuner);
      if (Object.keys(p).length) await api('PATCH', bpath(n, 'tuner'), p);
    }
    if ($('tAll').checked && isQ(EDIT.tuner)) {
      const values = { MUJINA_THERMAL_TUNE: $('qOn').checked ? segGet('qMode') : 'off', MUJINA_THERMAL_TARGET_C: String(Math.round(+$('qTarget').value)) };
      if (segGet('fMode') === 'pid') values.MUJINA_FAN_TARGET_C = String(Math.round(+$('fTgt').value));
      await api('POST', '/console/env', { values });
    } else if ($('tAll').checked) {
      const values = { MUJINA_TUNER_MODE: $('tOn').checked ? segGet('tMode') : 'off' };
      if (segGet('fMode') === 'pid') values.MUJINA_FAN_TARGET_C = String(Math.round(+$('fTgt').value));
      await api('POST', '/console/env', { values });
    }
    say('bdMsg', `Applied${names.length > 1 ? ' to ' + names.length + ' boards' : ''}.`, 'good');
    setTimeout(() => $('boardDlg').close(), 900);
  } catch (e) { say('bdMsg', e.message, 'err'); }
  $('bdApply').disabled = false;
};

/* ---------------- confirm ---------------- */
function confirmBox(title, text) {
  return new Promise(res => {
    $('cfTitle').textContent = title; $('cfText').textContent = text;
    const d = $('confirmDlg');
    $('cfYes').onclick = () => { d.close(); res(true); };
    $('cfNo').onclick = () => { d.close(); res(false); };
    d.showModal();
  });
}

function waitRestart() {
  $('status').innerHTML = '<span class="s"><span class="dot warn"></span>Restarting Mujina…</span>';
  let tries = 0;
  const t = setInterval(async () => {
    tries++;
    try { const r = await fetch('/console/health'); if (r.ok && tries > 3) { clearInterval(t); location.reload(); } } catch (_) { /* still down */ }
    if (tries > 90) clearInterval(t);
  }, 1000);
}

/* ---------------- nodes ---------------- */
function syncBlock(n) {
  const b = n.blockchain || {}, s = n.sync || {};
  if (!b.initialblockdownload) return '';
  return `<div class="callout"><b>Syncing</b> · ${pct(b.verificationprogress, 2)} · block ${num(b.blocks)} of ${num(b.headers)}${s.blocks_per_s ? ` · ${num(s.blocks_per_s, 1)} blocks/s` : ''}${s.eta_s ? ` · about ${dur(s.eta_s)} left` : ''}
    <div class="prog" style="margin-top:8px"><i style="width:${(b.verificationprogress || 0) * 100}%"></i></div></div>`;
}

function blocksTable(blocks, kind) {
  if (!blocks || !blocks.length) return '<div class="faint">No blocks read yet.</div>';
  return `<div class="scroll"><table><tr><th>Height</th><th>Mined by</th><th class="n">Txs</th><th class="n">Size</th><th class="n">Fees</th><th class="n">Fee rates</th><th class="n">When</th></tr>
    ${blocks.map(b => `<tr><td class="mono">${num(b.height)}</td><td>${b.pool === 'You' ? badge('You', 'amber') : esc(b.pool)} <span class="faint small">${esc((b.tag || '').slice(0, 40))}</span></td>
      <td class="n">${num(b.txs)}</td><td class="n">${bytes(b.size)}</td><td class="n">${sats(b.fees_sat)}</td><td class="n">${nz(b.fee_lo) ? num(b.fee_lo, 1) + '–' + num(b.fee_hi, 0) : '—'} <span class="faint">${kind === 'bch' ? 'sat/B' : 'sat/vB'}</span></td><td class="n">${ago(b.time)}</td></tr>`).join('')}</table></div>`;
}

function peersTable(peers) {
  if (!peers || !peers.length) return '<div class="faint">No peers.</div>';
  return `<div class="scroll"><table><tr><th>Peer</th><th>Version</th><th>Kind</th><th class="n">Ping</th><th class="n">Height</th><th class="n">In / out</th><th class="n">Up</th></tr>
    ${peers.slice(0, 40).map(p => `<tr><td class="mono">${esc(p.addr)}</td><td class="small">${esc((p.subver || '').replace(/\//g, ''))}</td><td class="small">${esc(p.connection_type || (p.inbound ? 'inbound' : 'outbound'))}${p.transport_protocol_type === 'v2' ? ' · v2' : ''}</td>
      <td class="n">${nz(p.pingtime) ? num(p.pingtime * 1000) + ' ms' : '—'}</td><td class="n">${num(p.synced_blocks)}</td><td class="n small">${bytes(p.bytesrecv)} / ${bytes(p.bytessent)}</td><td class="n">${p.conntime ? dur(D.now - p.conntime) : '—'}</td></tr>`).join('')}</table></div>`;
}

function foundList(list, unit) {
  if (!list || !list.length) return '<div class="faint">None yet. Keep going.</div>';
  return `<table><tr><th>Height</th><th>Hash</th><th class="n">Reward</th><th class="n">Found</th></tr>${list.map(b => `<tr><td>${num(b.height)}</td><td class="mono small">${esc((b.hash || '').slice(0, 20))}…${b.accepted === false ? ' ' + badge('refused', 'bad') : ''}${b.became_tip === false ? ' ' + badge('orphaned?', 'warn') : ''}</td><td class="n">${sats(b.reward_sats)} ${unit}</td><td class="n">${when(b.found_at)}</td></tr>`).join('')}</table>`;
}

// tiles in an even grid: c per row at full width (fewer on narrow screens)
const kvRow = (tiles, c) => `<div class="kv even" style="--c:${c}">${tiles.filter(Boolean).join('')}</div>`;
const signed = (v, d = 2) => nz(v) ? (v > 0 ? '+' : '') + num(v, d) + '<small>%</small>' : '—';

// The Bitcoin and Bitcoin Cash pages: one layout, so the two mirror each
// other panel for panel and tile for tile.
function renderChain(kind) {
  const btc = kind === 'btc', el = $('page-' + kind), m = D.mujina || {};
  const n = btc ? D.core : D.bch_node, s = btc ? m.node : m.bch;
  const name = btc ? 'Bitcoin Core' : 'Bitcoin Cash Node', unit = btc ? 'BTC' : 'BCH', fu = btc ? 'sat/vB' : 'sat/B';
  if (!btc && !n) { el.innerHTML = `<div class="panel empty"><h3>BCH mining is off</h3>MUJINA_BCH_URL is not set in mujina.env.</div>`; return; }
  let h = '';
  if (!lanesOf().includes(kind)) h += `<div class="callout">${btc ? 'Bitcoin' : 'Bitcoin Cash'} is not a mining lane right now: this node isn't mined to. Turn it on in <a href="#settings">Settings → Mining source</a>.</div>`;
  if (!n || !n.up) {
    h += `<div class="panel empty"><h3>${name} ${n?.starting ? 'is starting' : 'is not answering'}</h3>${esc(n?.error || '')}<br><span class="faint small">RPC ${esc(n?.rpc || '')}${btc ? ` · chain ${esc(n?.chain || '')} · cookie ${esc(n?.cookie || '')}` : ' · BTC mining is unaffected'}</span></div>`;
  } else {
    const b = n.blockchain || {}, net = n.network || {}, mp = n.mempool || {}, tr = n.traffic || {}, hv = n.halving || {}, fe = n.fees || {};
    // block time and the next difficulty: Core's 2016-block epoch, BCH's ASERT
    const ep = n.epoch || {}, bt = n.block_time || {};
    const avg = btc ? ep.avg_block_s : bt.avg_s, avgOver = btc ? `avg this epoch (${num(ep.blocks_done)} blocks)` : `avg of the last ${num(bt.blocks)}`;
    const nextD = btc ? tile('Next difficulty', signed(ep.change_pct), `estimate · ${num(ep.blocks_left)} blocks · ${dur(ep.eta_s)}`)
      : tile('Difficulty change', signed(bt.difficulty_change_pct), `over the last ${num(bt.blocks)} blocks · ASERT: every block`);
    const fees = btc ? (n.fees ? `3 blk ${num(fe['3'], 1)} · 6 blk ${num(fe['6'], 1)} · day ${num(fe['144'], 1)}` : '') : "node's estimate";
    const ix = Object.keys(n.indexes || {});
    h += syncBlock(n);
    h += `<div class="panel"><div class="ph"><h2>${name}</h2><span class="muted">${esc((net.subversion || '').replace(/\//g, ''))} · ${esc(b.chain)} · up ${dur(n.uptime_s)}</span><span class="right">${shortHash(b.bestblockhash)}</span></div>${kvRow([
      tile('Height', num(b.blocks), `${num(b.headers)} headers · tip ${ago(b.time)}`),
      tile('Difficulty', si(b.difficulty), n.mining?.networkhashps ? hrt(n.mining.networkhashps) + ' network' : ''),
      tile('Block time', avg ? dur(avg) : '—', `${avgOver} · target 10m${avg ? ' · ' + (avg > 600 ? '+' : '') + num((avg / 600 - 1) * 100, 1) + '%' : ''}`),
      nextD,
      tile('Halving', num(hv.blocks_left) + ' <small>blocks</small>', `about ${dur(hv.eta_s)} · ${sats(hv.subsidy_sat)} → ${sats(hv.next_subsidy_sat)} ${unit}`),
      tile('Peers', num(net.connections), `${num(net.connections_in)} in · ${num(net.connections_out)} out${n.banned ? ' · ' + num(n.banned) + ' banned' : ''}`),
      tile('Mempool', num(mp.size) + ' <small>tx</small>', `${bytes(mp.bytes)}${mp.usage != null ? ` · ${bytes(mp.usage)} of ${bytes(mp.maxmempool)} memory` : ''}`),
      tile('Fees · next', fe['1'] != null ? num(fe['1'], btc ? 1 : 2) + ` <small>${fu}</small>` : '—', fees),
      tile('Fee floor', num((mp.mempoolminfee || 0) * 1e5, 2) + ` <small>${fu}</small>`, `mempool minimum · relay ${num((mp.minrelaytxfee ?? net.relayfee ?? 0) * 1e5, 2)}`),
      tile('Disk', bytes(b.size_on_disk), `${b.pruned ? 'pruned' : 'full chain'}${btc ? ' · ' + (ix.length ? ix.join(', ') : 'no txindex') : ''}`),
      tile('Traffic', rate(tr.recv_bps) + ' <small>in</small>', `${rate(tr.sent_bps)} out · ${bytes(tr.totalbytesrecv)} in · ${bytes(tr.totalbytessent)} out total`),
      tile('Median time', b.mediantime ? ago(b.mediantime) : '—', 'of the last 11 blocks: what timelocks use'),
    ], 6)}</div>`;
  }
  if (s) {
    const tx = btc ? (s.tx_range ? `${num(s.tx_range[0])}–${num(s.tx_range[1])} txs` : '') : `${num(s.template_txs)} txs`;
    h += `<div class="grid g2"><div class="panel"><div class="ph"><h3>Mining ${unit}</h3>${btc ? badge(s.connected ? 'connected' : 'disconnected', s.connected ? 'ok' : 'bad') : badge(s.status, s.connected ? 'ok' : 'bad')}
      <span class="right faint small">${btc ? `Core over IPC · ${esc(s.socket)} · schema v${esc(s.core_version)}` : `node over RPC · ${esc((s.node_version || '').replace(/\//g, ''))}`}</span></div>${kvRow([
      tile('Mining height', num(s.mining_height), `template ${dur(s.template_age_s)} old · ${num(s.templates)} templates · ${num(s.new_tips)} new tips`),
      tile('Hashrate', hrs(s.hashrate_hs), `boards on ${unit} · ${tx}`),
      tile('Shares / min', num(s.shares_per_min, 1), `target ${num(s.shares_per_min_target)} · diff ${si(s.share_difficulty)}`),
      tile('Shares', num(s.shares_accepted), `${num(s.shares_rejected)} rejected · ${num(s.shares_stale)} stale · all time ${si(s.shares_all_time)}`),
      tile('Last share', s.last_share_at ? ago(s.last_share_at) : '—', `${num(s.sessions)} session${s.sessions === 1 ? '' : 's'} with the node`),
      tile('Best share', si(s.best_share_difficulty), 'all time ' + si(s.best_share_all_time)),
      tile('Odds', pct(s.odds?.per_day), oddsLine(s.odds)),
      tile('Odds a month', pct(s.odds?.per_month), s.odds ? pct(s.odds.share, 4) + ' of the network' : ''),
      tile('Network', si(s.network_difficulty), s.odds ? hrt(s.odds.network_hashrate_hs) : ''),
      tile('New block → work', s.tip_to_work_us != null ? msu(s.tip_to_work_us / 1000) : '—', 'node tip to the chips'),
      tile('Share check', s.share_check_avg_us != null ? msu(s.share_check_avg_us / 1000) : '—', s.share_check_us != null ? 'last ' + msut(s.share_check_us / 1000) : ''),
      tile('Payout', `<span class="mono small">${esc((s.payout_address || '').replace(/^bitcoincash:/, '').slice(0, 14))}…</span>`, 'tag ' + esc(s.coinbase_tag || '—')),
    ], 4)}${s.last_reject ? `<p class="msg warn">Last block refused: ${esc(s.last_reject)}</p>` : ''}</div>
      <div class="panel"><h3>${unit} blocks found · ${num(s.found_count)}</h3>${foundList(s.found_all_time, unit)}</div></div>`;
  } else if (m.up && m.mode !== 'pool') {
    h += `<div class="panel empty"><h3>Mujina isn't mining ${unit} to this node</h3>${btc ? 'The IPC source is not up: check MUJINA_IPC_SOCKET and that Core runs with ipcbind=unix.' : 'Check MUJINA_BCH_URL and the node.'}</div>`;
  }
  // the next block: the node's own template (BTC) or the one Mujina mines on (BCH)
  const t = btc ? n?.template : s;
  if (t && !t.error && (btc || s.template_reward_sats)) {
    const height = btc ? t.height : s.mining_height, at = btc ? t.at : s.last_template_at;
    const txs = btc ? t.txs : s.template_txs, fees = btc ? t.fees_sat : s.template_fees_sats, reward = btc ? t.coinbase_sat : s.template_reward_sats;
    h += `<div class="panel"><div class="ph"><h3>Next block</h3><span class="muted small">${btc ? "Core's template" : "the template Mujina mines on"}</span></div>${kvRow([
      tile('Height', num(height), at ? ago(at) : ''),
      tile('Transactions', num(txs), btc ? `${bytes(t.weight / 4)} vsize · ${num(t.sigops)} sigops` : 'from the node'),
      tile('Fees', sats(fees) + ` <small>${unit}</small>`, btc && t.fee_median != null ? `median ${num(t.fee_median, 1)} ${fu} · ${num(t.fee_min, 1)}–${num(t.fee_max, 0)}` : ''),
      tile('Reward', sats(reward) + ` <small>${unit}</small>`, 'subsidy + fees'),
    ], 4)}</div>`;
  }
  if (n && n.up) {
    h += `<div class="panel"><h3>Recent blocks</h3>${blocksTable(n.recent_blocks, kind)}</div>`;
    h += `<div class="panel"><h3>Peers · ${(n.peers || []).length}</h3>${peersTable(n.peers)}</div>`;
    const forks = n.chaintips?.forks || [], dep = Object.entries(n.deployments || {});
    h += `<div class="grid g2"><div class="panel"><h3>Chain tips · ${num(n.chaintips?.total)}</h3>${forks.length ? `<table>${forks.map(f => `<tr><td>${num(f.height)}</td><td>${esc(f.status)}</td><td class="n">${num(f.branchlen)} long</td></tr>`).join('')}</table>` : '<div class="faint">Only the active chain.</div>'}
        ${dep.length ? `<h3 style="margin-top:16px">Soft forks</h3><div class="small">${dep.map(([k, v]) => `${v.active ? '<span class="okc">' + esc(k) + '</span>' : '<span class="faint">' + esc(k) + '</span>'}${v.height ? ' <span class="faint">' + num(v.height) + '</span>' : ''}`).join(' · ')}</div>` : ''}</div>
      <div class="panel"><h3>Config (no passwords)</h3><div class="mono small" style="column-width:260px">${Object.entries(n.conf || {}).map(([k, v]) => `<div>${esc(k)}=${esc(v)}</div>`).join('') || '<span class="faint">No bitcoin.conf in the datadir.</span>'}</div>
        ${n.conf_path || n.datadir ? `<div class="faint small" style="margin-top:8px">${esc(n.conf_path || (n.datadir + '/bitcoin.conf'))}</div>` : ''}</div></div>`;
  }
  el.innerHTML = h;
}

// a path stat ({last_ms, avg_ms, count}): average, with the last
function pathMs(p) {
  if (!p || !p.count) return '—';
  return `${msu(p.avg_ms)} <small>avg</small>`;
}

/* ---------------- system ---------------- */
// one labelled bar: label, fraction, value text, colour class
function segrow(label, frac, text, cls = '') {
  const f = Math.max(0, Math.min(1, frac || 0));
  return `<div class="segrow ${cls}"><span class="sl">${label}</span><span class="sb"><i style="width:${(f * 100).toFixed(1)}%"></i></span><span class="sv">${text}</span></div>`;
}
const kvt = rows => `<table class="kvt">${rows.filter(Boolean).map(([k, v, c]) => `<tr><th>${k}</th><td class="${c || ''}">${v}</td></tr>`).join('')}</table>`;

function renderSystem() {
  const s = D.system || {}, el = $('page-system');
  if (!s.hostname) { el.innerHTML = '<div class="panel empty"><h3>Reading the machine…</h3></div>'; return; }
  const mem = s.memory || {}, fq = s.freq || {}, net = s.net || {}, dk = s.disks || {}, cpu = s.cpu || {};
  const fast = fq.governor === 'performance' || (/pstate/.test(fq.driver || '') && fq.epp === 'performance');
  const pkg = (s.temps || []).find(t => /package/i.test(t.label)) || (s.temps || []).find(t => t.chip === 'coretemp');
  let h = `<div class="panel"><div class="ph"><h2>${esc(s.hostname)}</h2><span class="muted">${esc(s.os)} · ${esc(s.kernel)} · ${esc(s.cpu_model)} · ${s.cores} cores · up ${dur(s.uptime_s)}</span></div><div class="kv">
    ${tile('CPU', num(cpu.total, 0) + '<small>%</small>', 'load ' + (s.load || []).map(x => num(x, 2)).join(' '))}
    ${tile('CPU temp', pkg ? num(pkg.c, 0) + '<small>°C</small>' : '—', pkg ? esc(pkg.label) : 'no sensor')}
    ${tile('Memory', bytes(mem.total - mem.available), `of ${bytes(mem.total)} · ${bytes(mem.available)} free`)}
    ${tile('Governor', esc(fq.governor || '—'), (fq.epp ? 'EPP ' + esc(fq.epp) + ' · ' : '') + (!fq.governor ? 'not exposed' : fast ? '<span class="okc">full speed</span>' : '<span class="warnc">power saving</span>'))}
    ${tile('Network', rate(net.rx_bps) + ' <small>in</small>', `${rate(net.tx_bps)} out · ${esc(net.iface || '')}${net.speed_mbps > 0 ? ' · ' + net.speed_mbps + ' Mb/s' : ''}`)}
    ${tile('Address', esc(s.ip || '—'), 'web UI on port ' + location.port)}
  </div></div>`;
  // machine · CPU and temperatures · memory, storage, network
  const cores = (cpu.per_core || []).map((v, i) => segrow('CPU ' + i, (v || 0) / 100, `${num(v, 0)}% <small>${nz((fq.mhz || [])[i]) ? num(fq.mhz[i]) + ' MHz' : ''}</small>`)).join('');
  const temps = (s.temps || []).map(t => segrow(esc(t.chip).slice(0, 10), t.c / (t.crit || 100), `${num(t.c, 1)} °C <small>${esc(t.label)}</small>`, t.crit && t.c > t.crit - 10 ? 'hot' : 'teal')).join('');
  const mounts = (dk.mounts || []).map(d => `${segrow(esc(d.mount).slice(0, 10), d.total ? d.used / d.total : 0, `${bytes(d.used)} <small>of ${bytes(d.total)}</small>`, d.total && d.free / d.total < 0.1 ? 'hot' : '')}<div class="faint small mono" style="margin:-2px 0 8px">${esc(d.device)} · ${esc(d.fs)} · ${bytes(d.free)} free</div>`).join('');
  const dirs = [['Bitcoin', dk.bitcoin], ['BCH', dk.bch]].filter(([, v]) => v && Object.keys(v).length)
    .map(([k, v]) => [k, Object.entries(v).map(([n, b]) => `${esc(n)} ${bytes(b)}`).join(' · ')]);
  h += `<div class="grid g3">
    <div class="panel"><h3>Machine</h3>${kvt([['Host', esc(s.hostname)], ['OS', esc(s.os)], ['Kernel', `${esc(s.kernel)} · ${esc(s.arch || '')}`], ['CPU', `${esc(s.cpu_model)} · ${s.cores} cores`],
      ['Governor', esc(fq.governor || '—'), fast ? 'okc' : 'warnc'], ['Energy preference', esc(fq.epp || '—')], ['Driver', esc(fq.driver || '—')], ['Max clock', nz(fq.max_mhz) ? num(fq.max_mhz) + ' MHz' : '—'],
      ['Load', (s.load || []).map(x => num(x, 2)).join(' · ') || '—'], ['Uptime', dur(s.uptime_s)], ['Address', esc(s.ip || '—')]])}</div>
    <div class="panel"><h3>CPU · ${num(cpu.total, 0)}%</h3>${cores || '<div class="faint">Measuring…</div>'}
      <h3 style="margin-top:16px">Temperatures</h3>${temps || '<div class="faint">No sensors exposed.</div>'}</div>
    <div class="panel"><h3>Memory · ${bytes(mem.total)}</h3>
      ${segrow('Used', mem.total ? (mem.total - mem.available) / mem.total : 0, bytes(mem.total - mem.available))}
      ${segrow('Cache', mem.total ? mem.cached / mem.total : 0, bytes(mem.cached), 'teal')}
      ${segrow('Swap', mem.swap_total ? (mem.swap_total - mem.swap_free) / mem.swap_total : 0, mem.swap_total ? `${bytes(mem.swap_total - mem.swap_free)} <small>of ${bytes(mem.swap_total)}</small>` : 'none', 'warn')}
      ${nz(mem.dirty) ? `<div class="faint small">${bytes(mem.dirty)} waiting to be written</div>` : ''}
      <h3 style="margin-top:16px">Storage${(dk.nvme || []).length ? ' · ' + (dk.nvme || []).map(n => esc(n.model)).join(', ') : ''}</h3>${mounts || '<div class="faint">No disks.</div>'}
      ${dirs.length ? kvt(dirs) : ''}${(dk.nvme || []).map(n => `<div class="small faint">${esc(n.name)}: ${esc(n.model)} (firmware ${esc(n.firmware)})</div>`).join('')}
      <h3 style="margin-top:16px">Network · ${esc(net.iface || '')}</h3>${kvt([['Down', rate(net.rx_bps), 'tealc'], ['Up', rate(net.tx_bps)], ['Received', bytes(net.rx_bytes)], ['Sent', bytes(net.tx_bytes)], ['Link', net.speed_mbps > 0 ? net.speed_mbps + ' Mb/s' : '—']])}</div>
  </div>`;
  h += `<div class="panel"><div class="ph"><h3>Services</h3><span class="muted small">systemd</span></div><div class="scroll"><table><tr><th>Unit</th><th>State</th><th>At boot</th><th class="n">PID</th><th class="n">Restarts</th><th class="n">Memory</th><th class="n">Nice</th><th class="n">OOM</th><th>I/O</th><th>Since / next</th></tr>${(s.services || []).map(u => `<tr><td>${esc(u.unit)}</td><td>${badge(u.active + (u.sub && u.sub !== u.active ? ' · ' + u.sub : ''), u.active === 'active' ? 'ok' : u.active === 'failed' ? 'bad' : '')}</td><td class="small ${u.enabled === 'enabled' ? '' : 'warnc'}">${esc(u.enabled || '')}</td><td class="n">${u.pid || '—'}</td><td class="n">${esc(u.restarts ?? '')}</td><td class="n">${u.memory ? bytes(u.memory) : '—'}</td><td class="n">${esc(u.nice ?? '')}</td><td class="n">${esc(u.oom ?? '')}</td><td class="small">${esc(u.io)}</td><td class="small faint">${esc(u.since || u.next || '')}</td></tr>`).join('') || '<tr><td colspan="10" class="faint">systemd not available.</td></tr>'}</table></div></div>`;
  h += `<div class="panel"><div class="ph"><h3>Processes</h3><span class="muted small">the priority the kernel actually gives them</span></div><div class="scroll"><table><tr><th>Process</th><th class="n">PID</th><th class="n">CPU</th><th class="n">Memory</th><th class="n">Threads</th><th class="n">Nice</th><th class="n">OOM adj</th></tr>${Object.entries(s.processes || {}).map(([k, p]) => `<tr><td>${esc(k)}</td><td class="n">${p.pid}</td><td class="n">${num(p.cpu_pct, 1)}%</td><td class="n">${bytes(p.rss)}</td><td class="n">${p.threads}</td><td class="n ${p.nice < 0 ? 'okc' : ''}">${p.nice}</td><td class="n">${esc(p.oom_adj ?? '')}</td></tr>`).join('') || '<tr><td colspan="7" class="faint">None of the daemons is running.</td></tr>'}</table></div></div>`;
  el.innerHTML = h;
}

/* ---------------- peers (peer-guard) ---------------- */
// Read only: peer-guard's record, report, units and journal, polled every
// 30 s while the tab is open. Bans are made and lifted with peer-guard.py.
let PG = null, PG_TIMER = null, PG_BUILT = false;
const PG_SEL = { node: 'all', q: '' };
const PG_NODE = { btc: 'Core', bch: 'BCHN' };
const PG_TAG = { btc: 'amber', bch: 'teal' };
const PG_RULE = {
  misbehaving: ['Misbehaving', '7 days', 'the node dropped it for invalid headers or blocks'],
  wrong_chain: ['Another chain', '30 days', "another chain's node or headers (eCash, BSV, ABC…)"],
  watch_subnet: ['Watched range', '1 year', 'in a known surveillance range (LinkingLion)'],
  silent: ['Silent incoming', '1 day', 'incoming 4 h with no header, block or transaction'],
  listener: ['Listener', '1 day', 'incoming 1 h+, sent under 50 KB while taking 10× more'],
  crowding: ['Crowding', '1 day', '3+ connections from one address, or 5+ from one /24'],
  churn: ['Reconnecting', '1 day', '4+ reconnects in an hour'],
  conn_flood: ['Connection flood', '1 day', "cut off by the firewall's connection limit"],
  subnet: ['Whole network', '30 days', '3+ addresses of one /24 (/48) banned within 30 days'],
  subnet_firewall: ['Whole network, firewall', 'with the ban', "a whole-network ban also blocked at the firewall on that node's peer port"],
  stale_out: ['Stale outgoing', 'dropped', 'outgoing peer stuck behind the tip an hour: disconnected, not banned'],
  manual: ['By hand', 'as set', 'peer-guard.py ban'],
};
const pgRule = r => (PG_RULE[r] || [r || '?'])[0];
const pgNodeTag = k => badge(PG_NODE[k] || k, PG_TAG[k] || '');
const pgByRule = o => Object.entries(o || {}).sort((a, b) => b[1] - a[1]).map(([k, v]) => `${esc(pgRule(k))} ${num(v)}`).join(' · ') || 'none';
// whole networks blocked at the firewall, per node: [net, port] matched to each node's peer port
function pgFirewall(r) {
  const of = {}, out = {};
  for (const [k, n] of Object.entries(r.nodes || {})) if (n.port) of[String(n.port)] = k;
  for (const [, port] of r.firewall || []) { const k = of[String(port)] || (String(port) === '8333' ? 'btc' : 'bch'); out[k] = (out[k] || 0) + 1; }
  return out;
}
const pgWhen = s => esc(String(s || '').slice(0, 16).replace('T', ' '));

async function pollPeers() {
  clearTimeout(PG_TIMER);
  if (PAGE !== 'peers') return;
  try { PG = await api('GET', '/console/peer-guard'); renderPeers(); }
  catch (e) { PG_BUILT = false; $('page-peers').innerHTML = `<div class="panel empty"><h3>Can't read peer-guard</h3>${esc(e.message)}</div>`; }
  PG_TIMER = setTimeout(pollPeers, 30000);
}

function buildPeers() {
  $('page-peers').innerHTML = `
    <div class="panel" id="pgHead"></div>
    <div class="grid g2" id="pgNodes"></div>
    <div class="grid g2"><div class="panel"><div class="ph"><h3>Bans per day</h3><span class="muted small" id="pgDaysSub"></span></div><div id="pgDays"></div></div>
      <div class="panel"><div class="ph"><h3>Rules</h3><span class="muted small">last 30 days · switch one off under "rules" in blacklist.json</span></div><div id="pgRules"></div></div></div>
    <div class="panel"><div class="ph"><h3 id="pgActT">Active bans</h3></div>
      <div class="bar"><div class="seg" id="pgNode"><button data-v="all">All</button><button data-v="btc">Core</button><button data-v="bch">BCHN</button></div>
        <input type="search" id="pgQ" placeholder="Find an address, agent or reason"></div>
      <div id="pgActive"></div></div>
    <div class="grid g2"><div class="panel"><div class="ph"><h3>Repeat offenders</h3><span class="muted small">banned more than once</span></div><div id="pgRepeat"></div></div>
      <div class="panel"><div class="ph"><h3>Networks banned most</h3><span class="muted small">/24 · IPv6 /48</span></div><div id="pgNets"></div>
        <h3 style="margin-top:16px">User agents banned most</h3><div id="pgAgents"></div></div></div>
    <div class="grid g2"><div class="panel"><div class="ph"><h3>Activity</h3><span class="muted small">peer-guard's journal, last 7 days, newest first</span></div><div id="pgLog"></div></div>
      <div class="panel"><div class="ph"><h3>Latest decisions</h3><span class="muted small">including bans that ran out or were lifted</span></div><div id="pgRecent"></div>
        <div id="pgDrops"></div></div></div>
    <div class="panel"><h3>Never banned · watched ranges</h3><div id="pgLists"></div></div>`;
  segSet('pgNode', PG_SEL.node);
  $('pgNode').onclick = e => { const v = e.target.dataset.v; if (!v) return; PG_SEL.node = v; segSet('pgNode', v); pgActive(); };
  $('pgQ').value = PG_SEL.q;
  $('pgQ').oninput = () => { PG_SEL.q = $('pgQ').value.trim().toLowerCase(); pgActive(); };
  PG_BUILT = true;
}

function pgStatus(d) {
  const sv = d.units?.['peer-guard'], tm = d.units?.['peer-guard_timer'], last = d.last_run;
  if (tm && tm.loaded && tm.active !== 'active') return ['timer off', 'bad', 'sudo systemctl enable --now peer-guard.timer'];
  if (sv && sv.result && sv.result !== 'success') return ['last run failed', 'bad', 'journalctl -u peer-guard -n 30'];
  if (!last) return ['not run yet', 'warn', 'it runs 3 minutes after boot, then every 5 minutes'];
  if (PG.now - last > 900) return ['stale', 'warn', `no run for ${dur(PG.now - last)}: journalctl -u peer-guard -n 30`];
  return ['on', 'ok', ''];
}

// small table helper: rows or a note
const pgT = (head, rows, empty, maxh = 380) => rows ? `<div class="scroll"${maxh ? ` style="max-height:${maxh}px"` : ''}><table>${head}${rows}</table></div>` : `<div class="faint small">${empty}</div>`;

function renderPeers() {
  const d = PG;
  if (!d) return;
  if (!d.record) {
    PG_BUILT = false;
    $('page-peers').innerHTML = `<div class="panel empty"><h3>${d.installed ? 'peer-guard has no record yet' : "peer-guard isn't installed"}</h3>
      ${d.installed ? `It writes <span class="mono">${esc(d.dir)}/blacklist.json</span> on its first run (3 minutes after boot, then every 5 minutes).`
        : `The clean install sets it up (<span class="mono">bash install-solo.sh</span>): it bans bad peers on Bitcoin Core and Bitcoin Cash Node, and blocks whole bad networks at the firewall.`}</div>`;
    return;
  }
  if (!PG_BUILT || !$('pgHead')) buildPeers();
  const r = d.report || {}, c = d.counts || {}, pn = c.per_node || {}, st = pgStatus(d), tm = d.units?.['peer-guard_timer'];
  // the nodes this box runs (all three until the page's own data is in)
  const e = D?.env, nodes = e ? ['btc', ...(e.bch_on ? ['bch'] : [])] : ['btc', 'bch'];
  PG.with_env = !!e;
  const next = tm?.next ? (tm.next > PG.now ? 'next in ' + dur(tm.next - PG.now) : 'due now') : '';
  const warns = r.warnings || [];
  const warnHtml = warns.length ? warns.map(w => `<p class="msg ${(w.passes || 0) >= 2 ? 'warn' : ''}"><b>${esc(PG_NODE[w.node] || w.node)}:</b> ${esc(w.text)}
      <span class="faint small">· since ${pgWhen(w.since)} UTC · seen in ${num(w.passes)} pass${w.passes === 1 ? '' : 'es'}${w.now === false ? ', not the last one (clears after 15 min unseen)' : ''}</span></p>`).join('')
    : `<p class="faint small" style="margin:10px 0 0">No concentration warnings: each node's outgoing peers are spread over different networks, and no one network holds most of the incoming ones. (An eclipse attack works by owning most of a node's peers; peer-guard warns about this and never bans for it.)</p>`;
  $('pgHead').innerHTML = `<div class="ph"><h2>Peer guard</h2>${badge(st[0], st[1])}<span class="muted">bans bad peers on ${nodes.map(n => PG_NODE[n]).join(', ')} every 5 minutes</span></div>
    ${st[2] ? `<p class="msg ${st[1] === 'bad' ? 'err' : 'warn'}">${esc(st[2])}</p>` : ''}<div class="kv">
    ${tile('Active bans', num(c.active), `${num(c.new_day)} new in 24 h · ${num(c.repeat)} repeat`)}
    ${tile('Last 30 days', num(r.bans_30d ?? 0) + ' <small>bans</small>', `${num(Object.values(r.drops_30d || {}).reduce((a, b) => a + b, 0))} stale outgoing peers dropped`)}
    ${tile('Last run', d.last_run ? ago(d.last_run) : '—', next)}
    ${tile('Warnings', num(warns.length), warns.length ? 'concentration: see below' : 'none')}
    ${tile('On record', num(c.on_record), 'bans ever made, kept as history')}
  </div>${r.firewall_note ? `<p class="msg warn">Firewall blocks are off: ${esc(r.firewall_note)}</p>` : ''}${warnHtml}`;
  // a column per node: bans, where its peers come from, its good peers
  const rn = r.nodes || {};
  $('pgNodes').innerHTML = nodes.map(k => {
    const n = rn[k] || {}, cc = n.concentration, g = d.good?.[k] || {}, top = g.top || [];
    const bars = (lst, total) => (lst || []).slice(0, 4).map(([net, m]) => segrow(`<span class="mono small">${esc(net)}</span>`, total ? m / total : 0, `${num(m)} <small>of ${num(total)}</small>`, m >= 2 && total ? 'warn' : 'teal')).join('');
    return `<div class="panel"><div class="ph"><h3>${pgNodeTag(k)}</h3>${n.up === false ? badge('not answering', 'bad') : ''}</div>
      ${kvt([['Active bans', num(pn[k] || 0)], ['By rule', pgByRule(n.by_rule)],
        ['Outgoing peers', cc ? `${num(cc.out.n)} <span class="faint">in ${num(cc.out.networks)} network${cc.out.networks === 1 ? '' : 's'}</span>` : '—'],
        ['Incoming peers', cc ? `${num(cc.in.n)} <span class="faint">in ${num(cc.in.networks)} network${cc.in.networks === 1 ? '' : 's'}</span>` : '—'],
        ['Good peers kept', `${num(g.count || 0)} <span class="faint">dialled after a restart</span>`]])}
      <div class="pgwhy">${cc && cc.out.n ? `<div class="faint small" style="margin-top:10px">Outgoing, by /16</div>${bars(cc.out.top, cc.out.n)}` : ''}
      ${cc && (cc.out.providers || []).length ? `<div class="faint small" style="margin-top:8px">Outgoing, by provider</div>${bars(cc.out.providers, cc.out.n)}` : ''}
      ${cc && cc.in.n ? `<div class="faint small" style="margin-top:10px">Incoming, by /16</div>${bars(cc.in.top, cc.in.n)}` : ''}</div>
      ${top.length ? `<details style="margin-top:8px"><summary class="small">Good peers (${num(g.count)})</summary><table><tr><th>Peer</th><th class="n">Score</th><th class="n">Ping</th><th class="n">Hours</th></tr>${top.map(p => `<tr title="${esc((p.subver || '').replace(/\//g, ''))} · ${esc(p.kind || '')}${p.imported ? ' · imported' : ''}">
        <td class="mono small">${esc(p.addr)}</td><td class="n">${num(p.score, 1)}</td><td class="n">${nz(p.ping_ms) ? num(p.ping_ms) + ' ms' : '—'}</td><td class="n">${num(p.hours, 1)}</td></tr>`).join('')}</table></details>` : ''}
    </div>`;
  }).join('');
  // bans per day, split by node
  const days = r.days || [], sum = o => Object.values(o || {}).reduce((a, b) => a + b, 0), maxd = Math.max(1, ...days.map(x => x.total || 0));
  $('pgDaysSub').textContent = `${num(r.bans_30d ?? 0)} in 30 days · last ${days.length} days`;
  $('pgDays').innerHTML = pgT('<tr><th>Day (UTC)</th><th></th><th class="n">Bans</th><th>By rule</th></tr>', days.slice().reverse().map(x => `<tr><td class="small" style="white-space:nowrap">${esc(x.date)}</td>
      <td style="width:30%"><div class="pgday">${nodes.map(k => `<i class="${PG_TAG[k]}" style="width:${(sum(x[k]) / maxd * 100).toFixed(1)}%"></i>`).join('')}</div></td>
      <td class="n">${x.total ? num(x.total) : '<span class="faint">0</span>'}</td>
      <td class="small faint">${nodes.flatMap(k => Object.entries(x[k] || {}).map(([rr, v]) => `<span class="${PG_TAG[k]}c">${PG_NODE[k]}</span> ${esc(pgRule(rr))} ${v}`)).join(' · ')}</td></tr>`).join(''), 'No bans yet.');
  // rules, with 30 days of catches per node
  const br = r.by_rule_30d || {}, drops30 = r.drops_30d || {}, fw = pgFirewall(r);
  $('pgRules').innerHTML = pgT(`<tr><th>Rule</th><th>Catches</th><th></th>${nodes.map(k => `<th class="n">${PG_NODE[k]}</th>`).join('')}</tr>`,
    Object.keys(PG_RULE).filter(k => k !== 'manual' || br.manual).map(k => {
      const v = k === 'subnet_firewall' ? fw : k === 'stale_out' ? drops30 : (br[k] || {}), on = k === 'manual' || (d.rules || {})[k] !== false, [nm, len, what] = PG_RULE[k];
      return `<tr><td>${esc(nm)} <span class="faint small">${esc(len)}</span></td><td class="small faint">${esc(what)}</td><td>${on ? '<span class="okc">on</span>' : '<span class="warnc">off</span>'}</td>${nodes.map(n => `<td class="n">${v[n] ? num(v[n]) : '<span class="faint">0</span>'}</td>`).join('')}</tr>`;
    }).join(''), '', 0) + `<p class="note small" style="margin-top:8px">A repeat offender's ban is ${num((r.limits || {}).repeat_factor || 4)}× longer each time, up to a year. At most ${num((r.limits || {}).per_run || 20)} new bans a pass and ${num((r.limits || {}).per_day || 200)} a day.</p>`;
  pgActive();
  const banTxt = x => x.lifted ? '<span class="faint">lifted</span>' : x.active ? `until ${pgWhen(x.banned_until_iso)}` : '<span class="faint">expired</span>';
  $('pgRepeat').innerHTML = pgT('<tr><th>Address</th><th>Node</th><th class="n">Times</th><th>Rule</th><th>Ban</th></tr>', (r.repeat_offenders || []).map(x => `<tr title="${esc(x.subver || '')}">
      <td class="mono small">${esc(x.ip)}</td><td>${pgNodeTag(x.node)}</td><td class="n warnc">${num(x.times)}×</td><td class="small">${esc(pgRule(x.rule))}</td><td class="small">${banTxt(x)}</td></tr>`).join(''), 'Nobody has come back after a ban.');
  $('pgNets').innerHTML = pgT('<tr><th>Network</th><th class="n">Addresses</th><th class="n">Bans</th><th class="n">Active</th><th>Node</th><th>Rules</th></tr>', (r.worst_networks || []).filter(n => n.ips >= 2).map(n => `<tr>
      <td class="mono small">${esc(n.net)}${(n.whole_banned || []).length ? ` <span title="banned whole on ${esc((n.whole_banned || []).map(k => PG_NODE[k] || k).join(', '))}${n.firewall ? ', and blocked at the firewall' : ''}">${badge('whole /' + (n.net.includes(':') ? 48 : 24) + (n.firewall ? ' · firewall' : ''), 'bad')}</span>` : ''}</td><td class="n">${num(n.ips)}</td><td class="n">${num(n.bans)}</td><td class="n">${num(n.active)}</td>
      <td>${(n.nodes || []).map(pgNodeTag).join(' ')}</td><td class="small faint">${pgByRule(n.rules)}</td></tr>`).join(''), 'No network has more than one banned address.');
  $('pgAgents').innerHTML = pgT('<tr><th>Agent</th><th class="n">Addresses</th><th>Rules</th></tr>', (r.worst_agents || []).map(x => `<tr><td class="mono small">${esc((x.subver || '').slice(0, 44))}</td><td class="n">${num(x.ips)}</td><td class="small faint">${pgByRule(x.rules)}</td></tr>`).join(''), 'None recorded.');
  const verb = m => /^(BAN|RE-BAN)/.test(m) ? 'amber' : /^(ERROR|SKIP|WARN|CONCENTRATION)/.test(m) ? 'hot' : /^(UNBAN|LIFT|ALLOW|CLEAR)/.test(m) ? 'okc' : 'tealc';
  const act = (d.activity || []).slice().reverse();
  $('pgLog').innerHTML = act.length ? `<div class="scroll" style="max-height:380px"><table>${act.map(a => `<tr><td class="small faint" style="white-space:nowrap">${when(a.t)}</td><td class="small ${verb(a.msg)}">${esc(a.msg)}</td></tr>`).join('')}</table></div>`
    : '<div class="faint small">Nothing in the journal for the last 7 days (or the journal is not readable here).</div>';
  $('pgRecent').innerHTML = pgT('<tr><th>When</th><th>Node</th><th>Address</th><th>Why</th><th>State</th></tr>', (d.recent || []).map(b => `<tr title="${esc(b.evidence)}">
      <td class="small faint" style="white-space:nowrap">${when(b.banned_at)}</td><td>${pgNodeTag(b.node)}</td><td class="mono small">${esc(b.ip)}</td><td class="small">${esc(pgRule(b.rule))}${b.times > 1 ? ` <span class="warnc">${b.times}×</span>` : ''}</td>
      <td>${badge(b.status, b.status === 'active' ? 'warn' : b.status === 'lifted' ? 'ok' : '')}</td></tr>`).join(''), 'No decisions yet.');
  const drops = r.drops || [];
  $('pgDrops').innerHTML = drops.length ? `<div class="ph" style="margin-top:16px"><h3>Stale outgoing peers dropped</h3><span class="muted small">not banned: the node dials a fresh one</span></div>` +
    pgT('<tr><th>When (UTC)</th><th>Node</th><th>Peer</th><th>Why</th></tr>', drops.map(x => `<tr title="${esc(x.subver || '')}"><td class="small faint" style="white-space:nowrap">${pgWhen(x.at)}</td><td>${pgNodeTag(x.node)}</td><td class="mono small">${esc(x.addr)}</td><td class="small">${esc(x.why)}</td></tr>`).join(''), '') : '';
  const nb = d.never_ban || [], ws = d.watch_subnets || [];
  $('pgLists').innerHTML = `<p class="muted small">Never banned: your network, Tor and I2P peers, peers you added${nb.length ? ', and <span class="mono">' + nb.map(esc).join(', ') + '</span>' : ''}. A whole network is never banned if it holds one of those or a good peer.</p>
    ${ws.length ? `<table><tr><th>Watched range</th><th>Why</th></tr>${ws.map(w => `<tr><td class="mono small">${esc(w.subnet)}</td><td class="small">${esc(w.why || '')}</td></tr>`).join('')}</table>` : ''}
    <p class="note" style="margin-top:10px">Read only here. On this box: <span class="mono">python3 ${esc(d.dir)}/peer-guard.py status | ban IP | unban IP | allow IP</span></p>`;
}

// the active bans table, filtered here (no fetch)
function pgActive() {
  const d = PG; if (!d || !$('pgActive')) return;
  const q = PG_SEL.q, list = (d.active || []).filter(b => (PG_SEL.node === 'all' || b.node === PG_SEL.node)
    && (!q || [b.ip, b.subver, b.reason, b.evidence, pgRule(b.rule)].some(x => (x || '').toLowerCase().includes(q))));
  $('pgActT').textContent = `Active bans · ${num(list.length)}${PG_SEL.node !== 'all' || q ? ' of ' + num(d.counts?.active) : ''}`;
  $('pgActive').innerHTML = list.length ? `<div class="scroll" style="max-height:520px"><table><tr><th>Node</th><th>Address</th><th>Why</th><th>Agent</th><th>Banned</th><th>Ends</th><th class="n">Times</th></tr>${list.map(b => `<tr title="${esc(b.evidence)}">
      <td>${pgNodeTag(b.node)}</td><td class="mono small">${esc(b.ip)}${b.ip.includes('/') ? ' ' + badge('whole network', 'bad') : ''}</td>
      <td class="small">${badge(pgRule(b.rule), b.rule === 'watch_subnet' || b.rule === 'subnet' ? 'bad' : b.rule === 'wrong_chain' || b.rule === 'misbehaving' ? 'warn' : '')} ${esc(b.reason)}${b.imported ? ' <span class="faint">· imported</span>' : ''}</td>
      <td class="small faint">${esc((b.subver || '').replace(/\//g, '')) || '—'}</td>
      <td class="small" style="white-space:nowrap">${when(b.banned_at)}</td><td class="small" style="white-space:nowrap">${b.until ? 'in ' + dur(b.until - PG.now) : '—'}</td>
      <td class="n">${b.times > 1 ? `<span class="warnc">${b.times}×</span>` : '1'}</td></tr>`).join('')}</table>${d.active_more ? `<div class="faint small">and ${num(d.active_more)} more (oldest not shown)</div>` : ''}</div>`
    : `<div class="faint small">${q || PG_SEL.node !== 'all' ? 'No ban matches.' : 'No active bans.'}</div>`;
}

/* ---------------- logs ---------------- */
let LOG = { src: 'mujina', offset: 0, lines: [], timer: null };
$('logSrc').addEventListener('click', e => {
  const s = e.target.dataset.src; if (!s) return;
  for (const b of $('logSrc').querySelectorAll('button')) b.classList.toggle('on', b === e.target);
  LOG = { src: s, offset: 0, lines: [], timer: LOG.timer }; $('log').textContent = 'Loading…'; pollLogs(true);
});
$('logClear').onclick = () => { LOG.lines = []; drawLog(); };
$('logFilter').oninput = drawLog;
async function pollLogs(now) {
  clearTimeout(LOG.timer);
  if (PAGE !== 'logs') return;
  try {
    const r = await api('GET', `/console/logs?src=${LOG.src}&offset=${LOG.offset}`);
    if (r.src === LOG.src) {
      if (r.offset < LOG.offset) LOG.lines = [];
      LOG.offset = r.offset; LOG.lines.push(...r.lines); if (LOG.lines.length > 4000) LOG.lines.splice(0, LOG.lines.length - 4000);
      $('logPath').textContent = r.path || ''; if (r.lines.length || now) drawLog();
    }
  } catch (e) { $('logPath').textContent = e.message; }
  LOG.timer = setTimeout(() => pollLogs(false), 2000);
}
function drawLog() {
  const f = $('logFilter').value.trim();
  let re = null; if (f) { try { re = new RegExp(f, 'i'); } catch (_) { re = null; } }
  const lines = LOG.lines.filter(l => !f || (re ? re.test(l) : l.toLowerCase().includes(f.toLowerCase())));
  $('log').innerHTML = lines.slice(-2500).map(l => {
    const cls = /\b(ERROR|error|failed|panic)\b/.test(l) ? 'e' : /\b(WARN|warn|warning)\b/.test(l) ? 'w' : /\b(DEBUG|TRACE)\b/.test(l) ? 'd' : '';
    return cls ? `<span class="${cls}">${esc(l)}</span>` : esc(l);
  }).join('\n') || '<span class="d">(nothing)</span>';
  if ($('logFollow').checked) $('log').scrollTop = $('log').scrollHeight;
}
$('bundleBtn').onclick = async () => {
  say('bundleMsg', 'Gathering logs… (up to a minute)');
  $('bundleBtn').disabled = true;
  try {
    const r = await fetch('/console/bundle?hours=' + $('bundleHours').value);
    if (!r.ok) throw new Error((await r.json().catch(() => ({}))).detail || 'HTTP ' + r.status);
    const name = (r.headers.get('content-disposition') || '').match(/filename="([^"]+)"/)?.[1] || 'mining-debug.txt';
    const blob = await r.blob(); const a = document.createElement('a');
    a.href = URL.createObjectURL(blob); a.download = name; a.click(); URL.revokeObjectURL(a.href);
    say('bundleMsg', `Saved ${name} (${bytes(blob.size)}).`, 'good');
  } catch (e) { say('bundleMsg', e.message, 'err'); }
  $('bundleBtn').disabled = false;
};

/* ---------------- flash ---------------- */
let FL = null, FL_SEL = { device: null, image: null, board: null }, FL_TIMER = null, FL_BUILT = false;
async function pollFlash() {
  clearTimeout(FL_TIMER);
  if (PAGE !== 'flash') return;
  try { FL = await api('GET', '/console/flash'); renderFlash(); } catch (e) { $('page-flash').innerHTML = `<div class="panel empty">${esc(e.message)}</div>`; }
  FL_TIMER = setTimeout(pollFlash, FL && FL.job && !['done', 'error', 'cancelled', ''].includes(FL.job.phase) ? 700 : 2500);
}

function buildFlash() {
  $('page-flash').innerHTML = `
    <div class="panel"><div class="ph"><h2>Flash a board</h2><span class="muted">Put the raw bridge on a board so Mujina drives it, or put stock ESP-Miner back.</span></div>
      <div class="grid g2"><div><h3>1 · Board</h3><div id="flDevices"></div></div><div><h3>2 · Firmware</h3><div id="flImages"></div></div></div>
      <div id="flGo" style="margin-top:14px"></div></div>
    <div class="panel" id="flJobP"><h3>Progress</h3><div id="flJob"></div></div>
    <div class="panel"><div class="ph"><h3>Official stock firmware from GitHub</h3><span class="muted small">The same release files ESP-Miner's own one-click update installs, from <span class="mono">shufps/ESP-Miner-NerdQAxePlus</span>. Download one into the list above, then flash it.</span></div>
      <div class="bar"><div class="seg" id="ghBoard"><button data-v="nerdqx">NerdQX</button><button data-v="nerdqaxe++">NerdQAxe++</button></div>
        <label class="small muted"><input type="checkbox" id="ghPre"> show pre-releases</label>
        <button class="btn" id="ghCheck">Check GitHub again</button><span class="msg" id="ghMsg"></span></div>
      <div id="ghList" style="margin-top:8px"></div></div>`;
  segSet('ghBoard', GH.board);
  $('ghBoard').onclick = e => { const v = e.target.dataset.v; if (!v || v === GH.board) return; GH.board = v; segSet('ghBoard', v); GH.data = null; ghLoad(false); };
  $('ghPre').onchange = () => { GH.pre = $('ghPre').checked; renderGh(); };
  $('ghCheck').onclick = () => ghLoad(true);
  FL_BUILT = true;
  ghLoad(false);
}

/* official releases on GitHub (fetched on demand; the server caches the list 10 min) */
const GH = { board: 'nerdqx', pre: false, data: null, busy: null };
async function ghLoad(refresh) {
  say('ghMsg', 'Asking GitHub…');
  try {
    const r = await api('GET', `/console/flash/github?board=${encodeURIComponent(GH.board)}&refresh=${refresh ? 'true' : 'false'}`);
    if (r.detail.board !== GH.board) return;
    GH.data = r.detail; say('ghMsg', '');
  } catch (e) { GH.data = null; say('ghMsg', e.message, 'err'); }
  renderGh();
}
function renderGh() {
  const el = $('ghList'); if (!el) return;
  const d = GH.data;
  if (!d) { el.innerHTML = ''; return; }
  const rows = d.releases.filter(r => GH.pre || !r.prerelease);
  if (!rows.length) { el.innerHTML = `<div class="faint">No ${GH.pre ? '' : 'stable '}release on GitHub has a factory image for this board.</div>`; return; }
  el.innerHTML = `<table><tr><th>Release</th><th>Published</th><th>File</th><th></th></tr>${rows.map(r => `<tr>
      <td><b>${esc(r.tag)}</b> ${r.latest ? badge('latest', 'ok') : ''}${r.prerelease ? badge('pre-release', 'amber') : ''}${/LTS/i.test(r.tag) ? badge('LTS', 'teal') : ''}</td>
      <td class="small">${esc((r.published_at || '').slice(0, 10))}</td>
      <td class="small mono">${esc(r.asset)} · ${bytes(r.size)}</td>
      <td>${r.in_library ? `<button class="btn sm" data-gsel="${esc(r.in_library)}">In the list · select</button>`
        : `<button class="btn sm primary" data-gdl="${esc(r.tag)}" ${GH.busy ? 'disabled' : ''}>${GH.busy === r.tag ? 'Downloading…' : 'Download'}</button>`}</td></tr>`).join('')}</table>`;
  for (const b of el.querySelectorAll('[data-gsel]')) b.onclick = () => { FL_SEL.image = b.dataset.gsel; pollFlash(); };
  for (const b of el.querySelectorAll('[data-gdl]')) b.onclick = async () => {
    GH.busy = b.dataset.gdl; renderGh(); say('ghMsg', `Downloading ${GH.busy} and checking it…`);
    try {
      const r = await api('POST', '/console/flash/github', { board: GH.board, tag: GH.busy });
      FL_SEL.image = r.detail; say('ghMsg', `${GH.busy} is in the list and selected. Pick the board, then Flash.`, 'good');
    } catch (e) { say('ghMsg', e.message, 'err'); }
    GH.busy = null; pollFlash();
    try { const r = await api('GET', `/console/flash/github?board=${encodeURIComponent(GH.board)}`); GH.data = r.detail; } catch (_) { /* keep the old list */ }
    renderGh();
  };
}

function renderFlash() {
  if (!FL_BUILT || !$('flDevices')) buildFlash();
  const devs = FL.devices || [], imgs = FL.images || [], job = FL.job || {};
  const running = job.phase && !['done', 'error', 'cancelled'].includes(job.phase);
  if (FL_SEL.device && !devs.some(d => d.id === FL_SEL.device)) FL_SEL.device = null;
  const dev = devs.find(d => d.id === FL_SEL.device);
  // devices
  $('flDevices').innerHTML = devs.length ? devs.map(d => `<label class="field" style="cursor:pointer"><span><input type="radio" name="fldev" value="${esc(d.id)}" ${d.id === FL_SEL.device ? 'checked' : ''} ${running ? 'disabled' : ''}>
      <b>${d.kind === 'raw' ? (d.board === 'nerdqx' ? 'NerdQX' : 'NerdQAxe++') : 'ESP32-S3'}</b> <span class="muted small">${d.kind === 'raw' ? esc(d.firmware) + (d.version ? ' ' + esc(d.version) : '') + ' · serial ' + esc(d.serial || '?') : 'stock firmware or its bootloader · ' + esc(d.serial || '')}</span>${d.kind === 'raw' ? (d.no_button ? ' ' + badge('no BOOT button needed', 'ok') : ' ' + badge('needs BOOT to flash', 'amber')) : ''}
      ${d.mining_as ? badge('mining as ' + d.mining_as, 'ok') : ''}<small>USB ${esc(d.id)} · ${esc(d.tty || 'no serial port')}</small></span></label>`).join('')
    : `<div class="faint">No NerdQX / NerdQAxe++ on USB. A raw board shows as c0de:caf1/caf2, a stock one (or one in its bootloader) as 303a:1001.</div>`;
  for (const r of $('flDevices').querySelectorAll('input')) r.onchange = () => { FL_SEL.device = r.value; FL_SEL.board = null; renderFlash(); };
  // images
  const board = dev ? (dev.board || FL_SEL.board) : null;
  $('flImages').innerHTML = imgs.length ? imgs.map(i => `<label class="field" style="cursor:pointer"><span><input type="radio" name="flimg" value="${esc(i.id)}" ${i.id === FL_SEL.image ? 'checked' : ''} ${i.problem || running ? 'disabled' : ''}>
      <b>${esc(i.label)}</b> ${badge(i.kind || '?', i.kind === 'raw' ? 'amber' : 'teal')} ${badge(i.board === 'nerdqx' ? 'NerdQX' : i.board === 'nerdqaxe++' ? 'NerdQAxe++' : '?')} ${i.checksum_ok ? badge('SHA256 ✓', 'ok') : ''}
      <small>${esc(i.origin)} · ${bytes(i.size)} · sha256 ${esc(i.sha256.slice(0, 16))}…${i.problem ? ` · <span class="hot">${esc(i.problem)}</span>` : ''}${board && i.board !== board ? ' · <span class="warnc">not for this board</span>' : ''}</small></span>
      ${i.origin === 'upload' ? `<button type="button" class="btn sm danger" data-rm="${esc(i.id)}">Remove</button>` : ''}</label>`).join('') : '<div class="faint">No images.</div>';
  for (const r of $('flImages').querySelectorAll('input')) r.onchange = () => { FL_SEL.image = r.value; renderFlash(); };
  for (const b of $('flImages').querySelectorAll('[data-rm]')) b.onclick = async e => {
    e.preventDefault();
    if (!await confirmBox('Remove this image?', 'The file is deleted from the state folder.')) return;
    try { await api('DELETE', '/console/flash/images/' + encodeURIComponent(b.dataset.rm)); pollFlash(); } catch (er) { alert(er.message); }
  };
  // go
  const img = imgs.find(i => i.id === FL_SEL.image);
  let go = '';
  if (dev && dev.kind === 'esp') go += `<div class="field"><label>Which board is this ESP32-S3 on?<small>Stock firmware does not say over USB; the image must match it.</small></label><div class="seg" id="flBoardSel">${FL.boards.map(b => `<button type="button" data-v="${b.id}" class="${FL_SEL.board === b.id ? 'on' : ''}">${b.label}</button>`).join('')}</div></div>`;
  if (dev && img) {
    const steps = dev.kind === 'raw'
      ? ['Mujina stops driving the board (chips parked, core rail off).', dev.no_button ? 'Mujina restarts it into its bootloader (no button; if it does not appear in 20 s you are asked to hold BOOT).' : 'You hold BOOT on the ESP32 board, press and release RESET (or replug the USB cable), then let go of BOOT.', `The bootloader appears and ${esc(img.label)} is written and verified (about a minute).`, img.kind === 'raw' ? 'The board restarts and Mujina takes it back.' : 'The board restarts on stock ESP-Miner and leaves Mujina (set it up on its Wi-Fi access point if it asks).']
      : [`The ESP32-S3 is reset into its bootloader over USB (no button needed).`, `${esc(img.label)} is written and verified (about a minute).`, img.kind === 'raw' ? 'The board restarts as a raw board and Mujina starts it within a few seconds.' : 'The board restarts on the stock firmware.'];
    go += `<div class="callout${img.kind === 'stock' ? ' teal' : ''}"><ol class="steps">${steps.map(s => `<li>${s}</li>`).join('')}</ol></div>`;
  }
  const ready = dev && img && (dev.board || FL_SEL.board) && !running;
  go += `<div class="bar"><button class="btn primary" id="flStart" ${ready ? '' : 'disabled'}>Flash</button><span class="msg" id="flMsg"></span></div>`;
  if (!FL.linux) go += '<p class="msg err">Flashing is only built into the Linux build.</p>';
  $('flGo').innerHTML = go;
  if ($('flBoardSel')) $('flBoardSel').onclick = e => { if (e.target.dataset.v) { FL_SEL.board = e.target.dataset.v; renderFlash(); } };
  if ($('flStart')) $('flStart').onclick = async () => {
    const b = dev.board || FL_SEL.board;
    if (img.board !== b) { say('flMsg', 'That image is for the other board.', 'err'); return; }
    const what = `${img.label} → ${dev.kind === 'raw' ? (dev.board === 'nerdqx' ? 'NerdQX' : 'NerdQAxe++') + ' ' + (dev.serial || '') : 'ESP32-S3 ' + (dev.serial || '')}`;
    if (!await confirmBox('Flash this board?', what + (dev.mining_as ? '. Mujina stops mining with it until it comes back.' : '.') + ' Do not unplug it while it is being written.')) return;
    try { await api('POST', '/console/flash/start', { device: dev.id, image: img.id, board: b }); pollFlash(); }
    catch (e) { say('flMsg', e.message, 'err'); }
  };
  // job
  $('flJobP').classList.toggle('hidden', !job.phase);
  if (job.phase) {
    const frac = job.total ? job.written / job.total : 0;
    const PH = { waiting_bootloader: job.needs_button ? 'Waiting for the bootloader: hold BOOT and press RESET' : 'Restarting the board into its bootloader', connecting: 'Connecting to the bootloader', writing: 'Writing', verifying: 'Verifying', done: 'Done', error: 'Failed', cancelled: 'Cancelled' };
    $('flJob').innerHTML = `<div class="ph"><b>${esc(PH[job.phase] || job.phase)}</b>${badge(job.image_label)}<span class="muted small">${esc(job.target)}</span>
      ${job.phase === 'waiting_bootloader' ? '<button class="btn sm right" id="flCancel">Cancel</button>' : ''}</div>
      ${job.phase === 'waiting_bootloader' && job.needs_button ? `<div class="callout"><b>Hold BOOT</b> on the ESP32 board, <b>press and release RESET</b> (or unplug the USB cable and plug it back in), then let go of BOOT. The board's fans may spin up: that is its safe state.</div>` : ''}
      <div class="prog"><i style="width:${(job.phase === 'done' ? 1 : frac) * 100}%"></i></div>
      <div class="small muted" style="margin:6px 0">${job.total ? `${bytes(job.written)} of ${bytes(job.total)}` : ''}</div>
      <div class="log" style="height:auto;max-height:240px">${esc((job.log || []).join('\n'))}</div>`;
    if ($('flCancel')) $('flCancel').onclick = async () => { try { await api('POST', '/console/flash/cancel'); } catch (e) { alert(e.message); } };
  }
}

/* ---------------- settings ---------------- */
let SET_BUILT = false, SET_ENV = {};
async function renderSettings(rebuild) {
  if (!D) return;
  const el = $('page-settings');
  if (!SET_BUILT || rebuild) {
    let envv = null, logging = null;
    try { envv = await api('GET', '/console/env'); } catch (_) { /* shown below */ }
    try { logging = await api('GET', '/api/v0/logging'); } catch (_) { /* shown below */ }
    const m = D.mujina || {}, st = m.settings || {};
    const E = envv?.editable || {};
    let h = miningSourceHtml(E, st);
    h += `<div class="grid g2"><div class="panel"><h3>Mujina</h3><div id="sStatus"></div>
      <div class="field"><label>Miner name<small>Appended to the pool user as the worker name${st.worker_username ? ': ' + esc(st.worker_username) : ''}${st.pool ? ` · pool ${esc(st.pool.url)}, from mujina.env` : ''}</small></label><span><input type="text" id="sName" value="${esc(st.name || '')}" placeholder="unnamed" style="width:170px"> <button class="btn" id="sNameSave">Save</button></span></div>
      <p class="msg" id="sNameMsg">${st.restart_required ? 'Saved; takes effect after a restart.' : ''}</p></div>
      <div class="panel"><h3>Controls</h3>
      <div class="field"><label>Hashing<small>Pause parks every board's chips; resume brings them back</small></label><button class="btn" id="sPause"></button></div>
      <div class="field"><label>Restart Mujina<small>Re-reads mujina.env; about 15 s without hashing, then the boards re-enumerate</small></label><button class="btn danger" id="sRestart">Restart</button></div>
      <div class="field"><label>Debug logging<small>Live, no restart; kept for the next start (MUJINA_LOG in mujina.env)</small></label><div class="seg" id="sLog"><button data-v="normal">Normal</button><button data-v="debug">Debug</button></div></div>
      <div class="field"><label>BTC price<small>Fetched from mempool.space, from this machine (the only other outside call is GitHub, on the Flash page)</small></label><input type="checkbox" id="sPrice"></div>
      <p class="msg" id="sMsg"></p></div></div>`;
    h += securityHtml();
    h += `<div class="panel"><div class="ph"><h3>mujina.env</h3><span class="faint small mono">${esc(envv?.path || '')}</span></div>`;
    if (!envv || !envv.found) h += `<p class="msg err">mujina.env not found${envv ? ' at ' + esc(envv.path) : ''}.</p>`;
    else {
      // the tuner is set per board (Boards -> Tuner & settings); the mining
      // source has its own panel above
      const HIDE = new Set(['MUJINA_LOG', 'MUJINA_TUNER_MODE', 'MUJINA_FAN_TARGET_C', 'MUJINA_THERMAL_TUNE', 'MUJINA_THERMAL_TARGET_C', 'MUJINA_LANES', 'MUJINA_DEFAULT_LANE', 'MUJINA_BOARD_CHAINS', 'MUJINA_STRATUM_URL', 'MUJINA_STRATUM_USER', 'MUJINA_STRATUM_PASS', 'MUJINA_STRATUM_COIN', 'MUJINA_STRATUM2_URL', 'MUJINA_STRATUM2_USER', 'MUJINA_STRATUM2_PASS', 'MUJINA_STRATUM2_COIN', 'MUJINA_FALLBACK']);
      const HELP = {
        MUJINA_IPC_SHARES_PER_MINUTE: ['Shares per minute', 'Share-difficulty target for the BTC boards. Stats only: blocks are caught at any share difficulty'],
        MUJINA_IPC_FEE_THRESHOLD: ['Fee threshold', 'Ask Core for a fresher template when the fees gain this many sats'],
        MUJINA_IPC_MIN_INTERVAL: ['Template interval', 'At most one fee-driven refresh per this many seconds (a new block is never delayed)'],
        MUJINA_LOG: ['Log level at start', 'info day to day; debug for troubleshooting (the switch above changes it live)'],
        MUJINA_WATCHDOG_BOARDS: ['Watchdog: boards expected', 'Restart Mujina if fewer are present. 0 = don\'t check'],
        MUJINA_WATCHDOG_STALL_MIN: ['Watchdog: stall minutes', 'How long a stalled or missing board lasts before a restart'],
        MUJINA_CHAIN_FAILOVER_SECS: ['Lane failover', 'A board whose lane has had no work this long mines another lane until it is back, seconds. 0 = never'],
        MUJINA_COINBASE_TAG: ['Coinbase tag', 'Written into the blocks your boards find on your own nodes (Sv2/<tag>//). Empty = none'],
        MUJINA_WORKER_NAME: ['Worker name', 'Used in the node lanes\' worker string. Empty = this machine\'s name'],
        MUJINA_BCH_SHARES_PER_MINUTE: ['Shares per minute', 'Share-difficulty target for the BCH boards'],
        MUJINA_BCH_TEMPLATE_REFRESH: ['Template refresh', 'Fetch a fresh template (new transactions and fees) this often, seconds; a new block arrives at once by long-poll'],
      };
      const field = k => {
        const v = envv.editable[k], sp = envv.specs[k], [label, help] = HELP[k] || [k, ''];
        let input;
        if (sp.kind === 'choice') input = `<select data-env="${k}">${sp.choices.map(c => `<option value="${esc(c)}" ${c === v ? 'selected' : ''}>${c === '' ? '(default)' : c === '1' ? 'yes' : c === '0' ? 'no' : esc(c)}</option>`).join('')}</select>`;
        else if (sp.kind === 'int') input = `<input type="number" data-env="${k}" min="${sp.min}" max="${sp.max}" value="${esc(v)}">`;
        else input = `<input type="text" data-env="${k}" value="${esc(v)}" placeholder="${esc(sp.hint || '')}" style="width:260px">`;
        return `<div class="field"><label>${esc(label)}<small>${esc(help)}${help ? ' · ' : ''}<span class="mono">${k}</span></small></label>${input}</div>`;
      };
      const keys = envv.order.filter(k => k in envv.editable && !HIDE.has(k)), shown = Object.entries(envv.shown);
      const isBch = k => /_BCH_/.test(k), isBtc = k => /^MUJINA_IPC_|BITCOIN_|_BTC_/.test(k);
      const ro = rows => rows.length ? `<table>${rows.map(([k, v]) => `<tr><td class="mono small faint">${esc(k)}</td><td class="mono small" style="word-break:break-all">${esc(v) || '<span class="faint">(default)</span>'}</td></tr>`).join('')}</table>` : '';
      // left: Mujina and Bitcoin; right: Bitcoin Cash. Each: what can change here, then what is set at install
      const col = (title, ek, rk) => (ek.length || rk.length) ? `<h3 style="margin:14px 0 4px">${title}</h3>${ek.map(field).join('')}${rk.length ? `<div style="margin-top:8px">${ro(rk)}</div>` : ''}` : '';
      const left = col('Mujina', keys.filter(k => !isBch(k) && !isBtc(k)), shown.filter(([k]) => !isBch(k) && !isBtc(k)))
        + col('Bitcoin · Core', keys.filter(isBtc), shown.filter(([k]) => isBtc(k)));
      const right = col('Bitcoin Cash', keys.filter(isBch), shown.filter(([k]) => isBch(k)));
      h += `<div class="grid g2"><div>${left}</div><div>${right || '<h3 style="margin:14px 0 4px">Bitcoin Cash</h3><p class="faint">Not linked.</p>'}
        <p class="note" style="margin-top:8px">The values without a box come from Mining source above (link a node or pool there): sockets, cookies and payout addresses.</p></div></div>
        <div class="bar" style="margin-top:10px"><button class="btn" id="eSave">Save</button><button class="btn primary" id="eSaveR">Save and restart</button><span class="msg" id="eMsg">Mining-source settings apply at once; the others when Mujina restarts.</span></div>`;
    }
    h += '</div>';
    el.innerHTML = h;
    SET_BUILT = true;
    SET_ENV = envv?.shown || {};
    if (logging) segSet('sLog', logging.mode);
    bindMiningSource(E);
    // live now, and MUJINA_LOG in mujina.env for the next start (the one saved setting)
    $('sLog').onclick = async e => {
      const v = e.target.dataset.v; if (!v) return;
      try {
        const r = await api('PATCH', '/api/v0/logging', { mode: v }); segSet('sLog', r.mode);
        await api('POST', '/console/env', { values: { MUJINA_LOG: r.mode === 'debug' ? 'debug' : 'info' }, restart: false });
        say('sMsg', `Logging ${r.mode}, now and after restarts.`, 'good');
      } catch (er) { say('sMsg', er.message, 'err'); }
    };
    $('sPrice').onchange = async () => { try { await api('POST', '/console/settings', { price: $('sPrice').checked }); say('sMsg', 'Saved.', 'good'); } catch (er) { say('sMsg', er.message, 'err'); } };
    $('sPause').onclick = async () => { const p = !(D.mujina || {}).paused; try { await api('PATCH', '/api/v0/miner', { paused: p }); say('sMsg', p ? 'Paused.' : 'Resumed.', 'good'); } catch (er) { say('sMsg', er.message, 'err'); } };
    $('sRestart').onclick = async () => { if (!await confirmBox('Restart Mujina?', 'About 15 s without hashing; the boards re-enumerate after.')) return; try { await api('POST', '/console/restart'); waitRestart(); } catch (er) { say('sMsg', er.message, 'err'); } };
    $('sNameSave').onclick = async () => { try { const r = await api('POST', '/console/miner-settings', { name: $('sName').value }); say('sNameMsg', r.detail?.restart_required ? 'Saved; takes effect after a restart.' : 'Saved.', 'good'); } catch (er) { say('sNameMsg', er.message, 'err'); } };
    const saveEnv = async restart => {
      const values = {}; for (const i of el.querySelectorAll('[data-env]')) values[i.dataset.env] = i.value;
      const changed = {}; for (const k in values) if (values[k] !== String(envv.editable[k] ?? '')) changed[k] = values[k];
      if (!Object.keys(changed).length) { say('eMsg', 'Nothing changed.'); return; }
      if (restart && !await confirmBox('Save and restart Mujina?', Object.entries(changed).map(([k, v]) => `${k}=${v}`).join('\n'))) return;
      try { const r = await api('POST', '/console/env', { values: changed, restart }); if (restart) waitRestart(); else { say('eMsg', r.detail?.applied ? 'Saved and applied.' : 'Saved; takes effect when Mujina restarts.', 'good'); envv = await api('GET', '/console/env'); } }
      catch (er) { say('eMsg', er.message, 'err'); }
    };
    if ($('eSave')) { $('eSave').onclick = () => saveEnv(false); $('eSaveR').onclick = () => saveEnv(true); }
    bindSecurity();
  }
  liveSettings();
  $('sPause').textContent = (D.mujina || {}).paused ? 'Resume' : 'Pause';
  $('sPrice').checked = !!(D.settings || {}).price;
  $('sRestart').disabled = !D.systemd;
}

// Settings: Mujina's state and what each work source reports, refreshed
// with every poll.
function liveSettings() {
  const m = D.mujina || {}, st = m.settings || {}, p = m.pool;
  if ($('sStatus')) $('sStatus').innerHTML = kvt([
    ['Mujina', m.up ? `<span class="okc">running</span> · ${esc(D.version || '')}` : '<span class="hot">offline</span>'],
    ['Mining', !m.up ? '—' : m.paused ? '<span class="warnc">paused</span>' : m.hashrate_hs > 0 ? `hashing ${hrt(m.hashrate_hs)}` : '<span class="warnc">not hashing</span>'],
    ['Up', m.up ? dur(m.uptime_s) : '—'],
    ['Worker', `<span class="mono small">${esc(st.worker_username || '—')}</span>`],
    ['Lanes', lanesOf().length ? lanesOf().map(laneName).join(' · ') : '<span class="warnc">none set up</span>'],
    ['Runs as a service', D.systemd ? 'yes (systemd)' : '<span class="warnc">no: the restart button is off</span>'],
  ]);
  refreshMiningSource();
}

/* ---------------- Settings → Mining source ---------------- */
// Three lanes (Pool, Bitcoin, Bitcoin Cash), each set up here and applied at
// once: boards keep their work until the new source has some. Nodes come
// from the finder (what runs on this machine) or are typed in; every link is
// tested first, and every failing line says how to fix it.
let SCAN = null, LINKF = null, POOLF = null, TESTR = null;

// The fallback chain's step for a lane, when it is one.
const fbOf = lane => (D.lanes?.fallback || []).find(f => f.lane === lane);
const fbBadge = f => !f ? '' : f.state === 'in use' ? badge(`fallback · in use, ${f.boards} board${f.boards === 1 ? '' : 's'}`, 'warn')
  : f.state.startsWith('could not') ? badge('fallback · could not start', 'bad') : badge('fallback · ' + f.state);

function miningSourceHtml(E, st) {
  const L = lanesOf(), lp = D.lanes?.problems || {};
  const card = (lane, title, sub, extra = '') => {
    const on = L.includes(lane), prob = lp[lane], fb = fbOf(lane);
    const b = on ? badge('in use', 'ok') : fb ? fbBadge(fb) : prob ? badge('not running', 'bad') : badge('off');
    const buttons = on ? `<button class="btn sm" data-setup="${lane}">Change</button><button class="btn sm" data-off="${lane}">Turn off</button>`
      : fb ? `<button class="btn sm" data-setup="${lane}">Change</button><button class="btn sm" data-use="${lane}">Mine to it now</button>`
      : `<button class="btn sm" data-setup="${lane}">Set up</button>`;
    return `<div class="lanecard" data-lane="${lane}"><div class="ph"><h3>${title}</h3>${b}</div><div class="small muted" id="ln-${lane}">${sub}</div>
      ${prob ? `<p class="msg err small">${esc(prob)}</p>` : ''}${extra}
      <div class="bar">${buttons}</div></div>`;
  };
  const has2 = !!(E && E.MUJINA_STRATUM2_URL), fb2 = fbOf('pool2');
  const backup = `<div class="small" style="margin-top:8px"><b>Backup pool</b> ${has2 ? fbBadge(fb2) || badge('set up') : badge('none')}
      <div class="muted" id="ln-pool2">${has2 ? esc(poolHost(E.MUJINA_STRATUM2_URL)) : 'Mined when the pool has no work.'}</div>
      ${lp.pool2 ? `<p class="msg err small">${esc(lp.pool2)}</p>` : ''}
      <div class="bar"><button class="btn sm" id="msPool2">${has2 ? 'Change backup' : 'Add a backup pool'}</button>${has2 ? '<button class="btn sm" id="msPool2Off">Remove backup</button>' : ''}</div></div>`;
  return `<div class="panel" id="msPanel"><div class="ph"><h3>Mining source</h3><span class="muted small">Changes apply at once: boards keep their work until the new source has some.</span></div>
    <div class="grid g3">${card('pool', 'Pool', 'Stratum V1 or V2 pool', E && E.MUJINA_STRATUM_URL ? backup : '')}${card('btc', 'Bitcoin', 'Your Bitcoin Core: IPC, RPC or both')}${card('bch', 'Bitcoin Cash', 'Your Bitcoin Cash Node, here or on another machine')}</div>
    ${fallbackHtml(E)}
    <div id="msBoards"></div>
    <div id="msFinder" style="margin-top:14px"></div>
    <div id="msForm"></div>
  </div>`;
}

// The fallback chain: the lanes in use, then what each falls back to.
function fallbackHtml(E) {
  const L = lanesOf(), chain = D.lanes?.fallback || [], on = D.lanes?.fallback_on !== false;
  if (!L.length) return '';
  const secs = +(E?.MUJINA_CHAIN_FAILOVER_SECS || 120);
  const step = (name, b) => `<span class="chainstep">${esc(name)} ${b}</span>`;
  const steps = L.map(l => step(laneWords(l), badge('in use', 'ok'))).concat(chain.map(f => step(laneWords(f.lane), fbBadge(f))));
  return `<div class="panel inset" id="fbPanel" style="margin-top:14px"><div class="ph"><h3>Fallback</h3>
      <label class="right small"><input type="checkbox" id="fbOn" ${on ? 'checked' : ''}> Fall back to what is set up but not in use</label></div>
    <p class="small muted">When a lane in use has had no work for ${secs >= 60 ? num(secs / 60, secs % 60 ? 1 : 0) + ' min' : secs + ' s'}, its boards mine the next one that has work, in this order, and go back as soon as something higher has work again.${!on ? ' Off: only the backup pool and the other lanes in use are used.' : ''}</p>
    <div class="chain">${steps.join('<span class="faint"> → </span>')}</div>
    ${chain.length ? '' : '<p class="small faint">Nothing to fall back to yet: add a backup pool, or set up a node or a pool and keep it as a fallback (Turn off keeps its settings).</p>'}
  </div>`;
}

function bindMiningSource(E) {
  const el = $('msPanel'); if (!el) return;
  for (const b of el.querySelectorAll('[data-setup]')) b.onclick = () => openSetup(b.dataset.setup, E);
  for (const b of el.querySelectorAll('[data-off]')) b.onclick = async () => {
    const lane = b.dataset.off;
    if (!await confirmBox(`Turn off ${laneName(lane)}?`, `Its boards move to what is still in use (or wait, if nothing is). Its settings are kept: it stays a fallback for when everything in use has no work, and you can turn it back on later.`)) return;
    try { await api('POST', '/console/nodes/unlink', { lane }); renderSettings(true); } catch (e) { alert(e.message); }
  };
  for (const b of el.querySelectorAll('[data-use]')) b.onclick = async () => {
    const lane = b.dataset.use;
    if (!await confirmBox(`Mine to ${laneWords(lane)} now?`, `It becomes a lane in use: boards are shared over the lanes in use (Which board mines what sets each board).`)) return;
    try { await api('POST', '/console/lanes/use', { lane }); renderSettings(true); } catch (e) { alert(e.message); }
  };
  if ($('msPool2')) $('msPool2').onclick = () => openPoolForm(E, 2);
  if ($('msPool2Off')) $('msPool2Off').onclick = async () => {
    if (!await confirmBox('Remove the backup pool?', 'Its settings are deleted. Boards on it go back to the pool, or to the next fallback.')) return;
    try { await api('POST', '/console/pool/remove-backup', {}); renderSettings(true); } catch (e) { alert(e.message); }
  };
  if ($('fbOn')) $('fbOn').onchange = async e => {
    try { await api('POST', '/console/fallback', { on: e.target.checked }); renderSettings(true); } catch (err) { alert(err.message); e.target.checked = !e.target.checked; }
  };
  runFinder(false);
  // First run: nothing set up yet, so lead with what was found.
  if (!lanesOf().length && !LINKF && !POOLF) $('msForm').innerHTML = `<div class="callout">No mining source yet. Pick a node the finder found below and click <b>Mine to it</b>, or set up a pool${D.env?.default_lane === 'pool' ? ' (no node was installed with Mujina, so a pool is the usual start)' : ''}.</div>`;
}

function refreshMiningSource() {
  const L = lanesOf(), m = D.mujina || {};
  const set = (id, h) => { const e = $(id); if (e) e.innerHTML = h; };
  const p = m.pool;
  const pline = q => `${q.refused ? '<span class="hot">refused</span>' : q.connected ? '<span class="okc">connected</span>' : esc(q.status || '')} · <span class="mono">${esc(poolHost(q.url))}</span> · ${esc(q.protocol || '')}`;
  const p1 = p && p.slot === 1 ? p : null, p2 = p ? (p.slot === 2 ? p : p.backup) : null;
  set('ln-pool', p1 ? pline(p1) + (p1.refused ? `<div class="hot">${esc(cap(p1.refused.meaning))} ${esc(p1.refused.fix)}</div>` : '') : 'Stratum V1 or V2 pool');
  if (p2) set('ln-pool2', pline(p2) + (p2.refused ? `<div class="hot">${esc(cap(p2.refused.meaning))} ${esc(p2.refused.fix)}</div>` : ''));
  const n = m.node;
  set('ln-btc', L.includes('btc') && n ? `${n.connected ? '<span class="okc">connected</span>' : esc(n.status || 'connecting')} · ${esc((n.link || '').toUpperCase())}${n.link === 'both' ? ` (now ${esc((n.active_path || '').toUpperCase())}${n.failovers ? `, ${num(n.failovers)} switches` : ''})` : ''} · ${esc(short(n.payout_address))}` : 'Your Bitcoin Core: IPC, RPC or both');
  const c = m.bch;
  set('ln-bch', L.includes('bch') && c ? `${c.connected ? '<span class="okc">connected</span>' : esc(c.status || 'connecting')} · <span class="mono">${esc((c.rpc_url || '').replace(/^https?:\/\//, ''))}</span> · ${esc(short(c.payout_address))}` : 'Your Bitcoin Cash Node, here or on another machine');
  const bx = $('msBoards');
  if (bx && !bx.dataset.busy) bx.innerHTML = boardLanesHtml();
  if (bx) for (const b of bx.querySelectorAll('[data-chain]')) b.onclick = () => setChain(b.dataset.board, b.dataset.chain);
}
const short = a => { a = String(a || '').replace(/^bitcoincash:/, ''); return a.length > 20 ? a.slice(0, 10) + '…' + a.slice(-6) : a; };

function boardLanesHtml() {
  const L = lanesOf(), boards = D.mujina?.boards || [];
  if (L.length < 2 || !boards.length) return '';
  return `<h3 style="margin:14px 0 6px">Which board mines what</h3><table><tr><th>Board</th><th>Mining now</th><th>Lane</th></tr>${boards.map(b => {
    const lane = b.home_chain || b.chain || '';
    return `<tr><td><b>${esc(b.name)}</b> <span class="faint small">${esc(b.model)}</span></td><td>${b.chain ? badge(laneName(b.chain), laneCls(b.chain)) : '—'}</td>
      <td><div class="seg">${L.map(l => `<button data-chain="${l}" data-board="${esc(b.name)}" class="${lane === l ? 'on' : ''}">${laneName(l)}</button>`).join('')}</div></td></tr>`;
  }).join('')}</table>`;
}

/* -- finder -- */
async function runFinder(force) {
  let el = $('msFinder'); if (!el) return;
  if (!SCAN || force) {
    el.innerHTML = '<p class="faint small">Looking for nodes on this machine…</p>';
    try { SCAN = await api('GET', '/console/nodes/scan'); } catch (e) { SCAN = { nodes: [], error: e.message }; }
    // The page may have been redrawn (or left) while the scan ran.
    el = $('msFinder'); if (!el) return;
  }
  const nodes = (SCAN.nodes || []).filter(n => n.type !== 'unknown' || n.running || n.conf_found);
  let h = `<div class="ph"><h3>Nodes on this machine</h3><span class="muted small">running nodes, their systemd units and the usual data folders</span><button class="btn sm right" id="fdAgain">Look again</button><button class="btn sm" id="fdManual">Enter one by hand</button></div>`;
  if (SCAN.limited) h += `<p class="note small">Looked as Mujina's own user (${esc(SCAN.limited)}): nodes of other users may be missing.</p>`;
  if (SCAN.error) h += `<p class="msg err small">${esc(SCAN.error)}</p>`;
  if (!nodes.length) h += `<div class="empty small">No node found here. Enter one by hand (for example a Bitcoin Cash Node on another machine), set up a pool, or install a node: <span class="mono">sudo mujinactl install-nodes</span>.</div>`;
  else h += `<div class="scroll"><table><tr><th>Node</th><th>Chain</th><th>Data folder</th><th>State</th><th>RPC</th><th>IPC</th><th>Mujina can read cookie</th><th></th></tr>${nodes.map(n => {
    const kind = n.type === 'bchn' ? 'Bitcoin Cash Node' : n.type === 'core' ? 'Bitcoin Core' : 'unknown node';
    const ver = (/v?(\d+\.\d+(\.\d+)?)/.exec(n.version || '') || [])[1] || '';
    const state = n.running ? badge('running', 'ok') : n.unit_state === 'active' ? badge('active', 'ok') : badge(n.unit ? n.unit_state || 'stopped' : 'not running');
    const lane = n.type === 'bchn' ? 'bch' : 'btc';
    return `<tr><td><b>${esc(kind)}</b> <span class="faint small">${esc(ver)}</span>${n.unit ? `<div class="faint small mono">${esc(n.unit)}</div>` : ''}</td><td>${esc(n.chain)}</td>
      <td class="mono small" style="word-break:break-all">${esc(n.datadir)}${n.prune && n.prune !== '0' ? ' <span class="faint">pruned</span>' : ''}</td><td>${state}</td><td class="mono small">${esc(n.rpc_port)}</td>
      <td>${n.ipc_socket ? (n.ipc_socket_usable_by_mujina ? badge('usable', 'ok') : badge(n.ipc_socket_exists ? 'no access' : 'not open', 'warn')) : '<span class="faint">off</span>'}</td>
      <td>${n.cookie_readable_by_mujina ? badge('yes', 'ok') : badge('no', 'warn')}</td>
      <td>${n.linked ? badge('linked as ' + laneName(n.linked), 'ok') : `<button class="btn sm primary" data-mine="${esc(n.id)}" data-lane="${lane}">Mine to it?</button>`}</td></tr>`;
  }).join('')}</table></div>`;
  el.innerHTML = h;
  el.querySelector('#fdAgain').onclick = () => runFinder(true);
  el.querySelector('#fdManual').onclick = () => openNodeForm({ lane: 'btc', manual: true });
  for (const b of el.querySelectorAll('[data-mine]')) b.onclick = () => {
    const n = (SCAN.nodes || []).find(x => x.id === b.dataset.mine); if (!n) return;
    openNodeForm({
      lane: b.dataset.lane, node: n.id, found: n, manual: false,
      link: n.type === 'core' ? (n.ipc_socket ? 'both' : 'rpc') : 'rpc',
      rpc_url: `http://127.0.0.1:${n.rpc_port}`, cookie: n.cookie, ipc_socket: n.ipc_socket || (n.netdir ? n.netdir + '/node.sock' : ''),
      datadir: n.datadir, conf: n.conf, allow_test_chain: n.chain !== 'main',
    });
  };
}

function openSetup(lane, E) {
  if (lane === 'pool') return openPoolForm(E, 1);
  const n = lane === 'btc' ? D.mujina?.node : D.mujina?.bch;
  openNodeForm({ lane, manual: true, link: n?.link || (lane === 'btc' ? 'rpc' : 'rpc'), address: n?.payout_address || '', rpc_url: (n?.rpc_url || '').replace(/^bch\+/, '') });
}

/* -- node link form -- */
function openNodeForm(f) {
  LINKF = Object.assign({ lane: 'btc', link: 'rpc', rpc_url: '', cookie: '', rpc_user: '', rpc_password: '', ipc_socket: '', address: '', coinbase_tag: '', datadir: '', conf: '', node: '', allow_test_chain: false }, f);
  POOLF = null; TESTR = null;
  const F = LINKF, el = $('msForm'), found = F.found;
  const title = found ? `Mine to ${found.type === 'bchn' ? 'Bitcoin Cash Node' : 'Bitcoin Core'} in ${found.datadir}?` : 'Link a node';
  el.innerHTML = `<div class="panel inset" id="nf"><div class="ph"><h3>${esc(title)}</h3><button class="btn sm right" id="nfClose">Close</button></div>
    <div class="field"><label>Chain<small>Which lane this node feeds</small></label><div class="seg" id="nfLane"><button data-v="btc">Bitcoin</button><button data-v="bch">Bitcoin Cash</button></div></div>
    <div class="field" id="nfLinkRow"><label>Link to Core<small>IPC: Core's mining socket (Core 30+, this machine), new work the moment a block arrives. RPC: getblocktemplate, any recent Core, here or elsewhere. Both: IPC, with RPC kept ready; RPC takes over if IPC stops or falls behind (10 s), IPC back after 60 s healthy; a block found over IPC is also handed in over RPC.</small></label>
      <div class="seg" id="nfLink"><button data-v="ipc">IPC</button><button data-v="rpc">RPC</button><button data-v="both">Both</button></div></div>
    ${found ? '' : `<div class="field"><label>Where is it?<small>A data folder or bitcoin.conf on this machine fills in the rest</small></label><span><input type="text" id="nfDir" placeholder="/var/lib/bitcoind or …/bitcoin.conf" style="width:280px" value="${esc(F.conf || F.datadir)}"> <button class="btn sm" id="nfRead">Read it</button></span></div>`}
    <div class="field" id="nfRpcRow"><label>RPC address<small>http://host:port. On another machine it needs rpcbind and rpcallowip on that node</small></label><input type="text" id="nfRpc" placeholder="http://127.0.0.1:8332" style="width:260px" value="${esc(F.rpc_url)}"></div>
    <div class="field"><label>RPC login<small>The node's cookie file (same machine), or a user and password (rpcauth)</small></label><div class="seg" id="nfAuth"><button data-v="cookie">Cookie</button><button data-v="user">User and password</button></div></div>
    <div class="field" id="nfCookieRow"><label>Cookie file</label><input type="text" id="nfCookie" style="width:320px" placeholder="/var/lib/bitcoind/.cookie" value="${esc(F.cookie)}"></div>
    <div class="field" id="nfUserRow"><label>User and password</label><span><input type="text" id="nfUser" style="width:140px" value="${esc(F.rpc_user)}" autocomplete="off"> <input type="password" id="nfPass" style="width:180px" value="${esc(F.rpc_password)}" autocomplete="new-password"></span></div>
    <div class="field" id="nfIpcRow"><label>IPC socket<small>ipcbind=unix makes &lt;data folder&gt;/node.sock</small></label><input type="text" id="nfIpc" style="width:320px" placeholder="/var/lib/bitcoind/node.sock" value="${esc(F.ipc_socket)}"></div>
    <div class="field"><label>Payout address<small>Your own. 100% of each block goes here. There is no default: nothing is mined to a node without one</small></label><input type="text" id="nfAddr" style="width:420px" spellcheck="false" value="${esc(F.address)}" placeholder="${F.lane === 'bch' ? 'bitcoincash:q…' : 'bc1q…'}"></div>
    <div class="field"><label>Coinbase tag<small>Optional text in the blocks you find (Sv2/&lt;tag&gt;//)</small></label><input type="text" id="nfTag" style="width:220px" maxlength="60" value="${esc(F.coinbase_tag)}"></div>
    <div class="field"><label>Test network<small>Allow testnet, signet or regtest (to test Mujina itself)</small></label><input type="checkbox" id="nfTest" ${F.allow_test_chain ? 'checked' : ''}></div>
    <div class="bar"><button class="btn" id="nfTestBtn">Test</button><button class="btn primary" id="nfSave">Save and mine to it</button><span class="msg" id="nfMsg"></span></div>
    <div id="nfCheck"></div></div>`;
  let auth = F.rpc_user ? 'user' : 'cookie';
  const sync = () => {
    segSet('nfLane', F.lane); segSet('nfLink', F.link); segSet('nfAuth', auth);
    $('nfLinkRow').classList.toggle('hidden', F.lane !== 'btc');
    if (F.lane !== 'btc') F.link = 'rpc';
    $('nfIpcRow').classList.toggle('hidden', F.lane !== 'btc' || F.link === 'rpc');
    $('nfCookieRow').classList.toggle('hidden', auth !== 'cookie');
    $('nfUserRow').classList.toggle('hidden', auth !== 'user');
    $('nfAddr').placeholder = F.lane === 'bch' ? 'bitcoincash:q…' : 'bc1q…';
  };
  sync();
  $('nfLane').onclick = e => { if (e.target.dataset.v) { F.lane = e.target.dataset.v; sync(); } };
  $('nfLink').onclick = e => { if (e.target.dataset.v) { F.link = e.target.dataset.v; sync(); } };
  $('nfAuth').onclick = e => { if (e.target.dataset.v) { auth = e.target.dataset.v; sync(); } };
  $('nfClose').onclick = () => { LINKF = null; $('msForm').innerHTML = ''; };
  const read = () => Object.assign(F, {
    rpc_url: $('nfRpc').value.trim(), cookie: auth === 'cookie' ? $('nfCookie').value.trim() : '',
    rpc_user: auth === 'user' ? $('nfUser').value.trim() : '', rpc_password: auth === 'user' ? $('nfPass').value : '',
    ipc_socket: $('nfIpc').value.trim(), address: $('nfAddr').value.trim(), coinbase_tag: $('nfTag').value.trim(), allow_test_chain: $('nfTest').checked,
  });
  if ($('nfRead')) $('nfRead').onclick = async () => {
    const dir = $('nfDir').value.trim(); if (!dir) return;
    try {
      const r = await api('POST', '/console/nodes/describe', dir.endsWith('.conf') ? { conf: dir } : { datadir: dir });
      const n = r.node;
      F.datadir = n.datadir; F.conf = n.conf; F.node = n.id || '';
      $('nfRpc').value = `http://127.0.0.1:${n.rpc_port}`; $('nfCookie').value = n.cookie || ''; $('nfIpc').value = n.ipc_socket || '';
      if (n.type === 'bchn') F.lane = 'bch';
      $('nfTest').checked = n.chain !== 'main';
      sync(); say('nfMsg', `Read: ${n.type === 'bchn' ? 'Bitcoin Cash Node' : n.type === 'core' ? 'Bitcoin Core' : 'a node'} on ${n.chain}, RPC port ${n.rpc_port}.`, 'good');
    } catch (e) { say('nfMsg', e.message, 'err'); }
  };
  $('nfTestBtn').onclick = async () => { read(); await testNode(); };
  $('nfSave').onclick = async () => {
    read();
    const t = await testNode(); if (!t || !t.ok) { say('nfMsg', 'Fix the failing lines first (each says how).', 'err'); return; }
    const what = `${F.lane === 'btc' ? 'Bitcoin over ' + F.link.toUpperCase() : 'Bitcoin Cash over RPC'}, paying ${F.address}.`;
    if (!await confirmBox('Mine to this node?', what + '\nBoards on this lane keep their current work until the node has sent some.')) return;
    try {
      const r = await api('POST', '/console/nodes/link', F);
      say('nfMsg', r.detail?.applied?.switching?.length ? 'Saved: switching as soon as the node has work.' : 'Saved: mining to it now.', 'good');
      SCAN = null; setTimeout(() => renderSettings(true), 1500);
    } catch (e) { say('nfMsg', e.message, 'err'); }
  };
}

async function testNode() {
  const el = $('nfCheck'); if (!el) return null;
  el.innerHTML = '<p class="faint small">Testing…</p>';
  try { TESTR = await api('POST', '/console/nodes/test', LINKF); } catch (e) { el.innerHTML = `<p class="msg err">${esc(e.message)}</p>`; return null; }
  el.innerHTML = checklistHtml(TESTR);
  for (const b of el.querySelectorAll('[data-fix]')) b.onclick = () => runFix(b.dataset.fix, b.dataset.node);
  return TESTR;
}

const CHECK_ICON = { ok: '<span class="okc">✔</span>', fail: '<span class="hot">✘</span>', warn: '<span class="warnc">!</span>', skip: '<span class="faint">–</span>' };
function checklistHtml(t) {
  if (t.error) return `<p class="msg err">${esc(t.error)}</p>`;
  return `<table class="checklist">${t.lines.map(l => `<tr class="${l.state}"><td>${CHECK_ICON[l.state] || ''}</td><td><b>${esc(l.label)}</b><div class="small muted">${esc(l.detail)}</div>
    ${l.fix && l.state !== 'ok' ? `<div class="small fix">${esc(l.fix.text)}${l.fix.id ? ` <button class="btn sm" data-fix="${esc(l.fix.id)}" data-node="${esc(l.fix.node)}">Fix it…</button>` : ''}</div>` : ''}</td></tr>`).join('')}</table>
    <p class="${t.ok ? 'msg good' : 'msg err'}">${t.ok ? 'Ready: Save to mine to it.' : 'Not ready: fix the lines marked ✘.'}</p>`;
}

const FIX_TITLE = { ipcbind: 'Turn on the IPC socket', cookie_group: "Share the node's cookie with Mujina", socket_group: "Let Mujina use the node's IPC socket", server: "Turn on the node's RPC server", rpcauth: 'Give Mujina its own RPC login' };
async function runFix(fix, node) {
  let plan;
  try { plan = (await api('POST', '/console/nodes/fix/plan', { node, fix, lane: LINKF?.lane, datadir: LINKF?.datadir || '' })).detail; } catch (e) { alert(e.message); return; }
  const steps = plan.steps || [];
  const body = steps.map(s => s.do === 'write_conf'
    ? `<p class="small"><b>Edit ${esc(s.path)}</b> (a backup is kept)</p><pre class="diff">${esc(s.diff).replace(/^(\+.*)$/gm, '<span class="add">$1</span>').replace(/^(-.*)$/gm, '<span class="del">$1</span>')}</pre>`
    : s.do === 'restart' ? `<p class="small"><b>Restart the node:</b> <span class="mono">${esc(s.text)}</span></p><p class="msg warn small">${esc(s.warning)}</p>`
    : s.do === 'tell_mujina' ? `<p class="small"><b>Mujina logs in as user mujina</b> with a new random password (stored in Mujina's settings, not shown).</p>`
    : `<p class="small"><b>${esc(s.do.replace('_', ' '))}:</b> <span class="mono">${esc(s.text || '')}</span></p>`).join('')
    + '<p class="note small">After the change Mujina checks it; if the node does not come back, everything is put back as it was. Undo later: Settings → Security → Node changes.</p>';
  const d = $('fixDlg');
  $('fxTitle').textContent = FIX_TITLE[fix] || 'Fix'; $('fxSub').textContent = 'exactly this, nothing else'; $('fxBody').innerHTML = body; say('fxMsg', '');
  $('fxNo').onclick = () => d.close();
  $('fxYes').disabled = false;
  $('fxYes').onclick = async () => {
    $('fxYes').disabled = true; say('fxMsg', 'Working… (a node restart can take minutes)');
    try {
      const r = await api('POST', '/console/nodes/fix/apply', { node, fix, token: plan.token, lane: LINKF?.lane, rpc_password: plan.rpc_password || '', datadir: LINKF?.datadir || '' });
      const id = r.detail.job;
      for (;;) {
        await new Promise(x => setTimeout(x, 2000));
        const j = (await api('GET', `/console/nodes/fix/job/${id}`)).detail;
        if (j.state === 'running') continue;
        if (j.state === 'done') {
          say('fxMsg', j.result?.restart_mujina ? 'Done and checked. Mujina restarts now to use its new group (about 15 s).' : 'Done and checked.', 'good');
          if (j.result?.restart_mujina) { setTimeout(waitRestart, 3000); return; }
          if (fix === 'rpcauth' && LINKF) { LINKF.rpc_user = 'mujina'; LINKF.rpc_password = ''; }
          setTimeout(() => { d.close(); SCAN = null; runFinder(true); if (LINKF) { if (fix !== 'rpcauth') testNode(); else say('nfMsg', 'Mujina has its own login now: Save to use it.', 'good'); } }, 1200);
        } else say('fxMsg', `Not done: ${j.result?.error || 'failed'}${j.result?.rolled_back?.length ? ' · put back: ' + j.result.rolled_back.join(', ') : ''}`, 'err');
        break;
      }
    } catch (e) { say('fxMsg', e.message, 'err'); $('fxYes').disabled = false; }
  };
  d.showModal();
}

/* -- pool form -- */
// A pool host is a name or an IP address: only digits is the port typed
// into the wrong box (the server checks the same).
function hostProblem(h) {
  h = h.trim();
  if (!h) return "Enter the pool's host name or IP address.";
  if (/^\d+$/.test(h)) return "Enter the pool's host name or IP address here, not the port.";
  if (/^[\d.]+$/.test(h)) {
    const p = h.split('.');
    return p.length === 4 && p.every(x => /^\d{1,3}$/.test(x) && +x <= 255) ? '' : 'Not a valid IP address: four numbers from 0 to 255, e.g. 192.0.2.10.';
  }
  if (h.includes(':')) return '';
  const labels = h.replace(/\.$/, '').split('.');
  if (h.length > 253 || !labels.every(l => /^[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?$/.test(l))) return 'Not a valid host name: letters, digits, - and dots, e.g. pool.example.com.';
  if (/^\d+$/.test(labels[labels.length - 1])) return 'Not a valid IP address: four numbers from 0 to 255, e.g. 192.0.2.10.';
  return '';
}

function openPoolForm(E, slot) {
  E = E || {}; LINKF = null; TESTR = null; slot = slot === 2 ? 2 : 1;
  const K = slot === 2 ? 'MUJINA_STRATUM2_' : 'MUJINA_STRATUM_';
  const um = /^(stratum2?)\+tcp:\/\/([^:/]+):(\d+)(?:\/(.+))?$/.exec(E[K + 'URL'] || '') || [];
  POOLF = { slot, proto: um[1] === 'stratum2' ? 'v2' : 'v1', host: um[2] || '', port: um[3] || '', key: um[4] || '', user: E[K + 'USER'] || (slot === 2 ? E.MUJINA_STRATUM_USER || '' : ''), password: E[K + 'PASS'] || 'x', coin: E[K + 'COIN'] || E.MUJINA_STRATUM_COIN || 'btc' };
  const P = POOLF, st = D.mujina?.settings || {}, L = lanesOf();
  // Pool 1 while mining to your nodes: mine to it, or keep it as their fallback.
  const askUse = slot === 1 && !L.includes('pool') && L.some(l => l === 'btc' || l === 'bch');
  let useNow = !askUse;
  $('msForm').innerHTML = `<div class="panel inset" id="pf"><div class="ph"><h3>${slot === 2 ? 'Backup pool (pool 2)' : 'Pool'}</h3><button class="btn sm right" id="pfClose">Close</button></div>
    ${slot === 2 ? '<p class="small muted">Mined when the pool has had no work for 2 minutes (it is down, or refuses Mujina), until the pool has work again. It may speak the other Stratum version than the pool.</p>' : ''}
    ${askUse ? `<div class="field"><label>Use<small>You mine to your nodes now. Keep the pool as their fallback (mined only when every node has no work), or mine to it alongside them.</small></label><div class="seg" id="pfUse"><button data-v="fallback">Keep as a fallback</button><button data-v="now">Mine to it now</button></div></div>` : ''}
    <div class="field"><label>Protocol<small>Stratum V1: what most pools speak. Stratum V2: encrypted, and the pool proves who it is with its authority key</small></label><div class="seg" id="pfProto"><button data-v="v1">Stratum V1</button><button data-v="v2">Stratum V2</button></div></div>
    <div class="field"><label>Pool host and port<small>The host name (e.g. public-pool.io, solo.ckpool.org) or IP address (e.g. a pool on another machine of your network); the port in its own box</small></label><span><input type="text" id="pfHost" style="width:230px" value="${esc(P.host)}" placeholder="pool host or IP"> : <input type="number" id="pfPort" style="width:90px" min="1" max="65535" value="${esc(P.port)}" placeholder="port"></span><div class="msg err small" id="pfHostMsg"></div></div>
    <div class="field" id="pfKeyRow"><label>Authority key (V2)<small>The pool's authority public key (base58)</small></label><input type="text" id="pfKey" style="width:360px" value="${esc(P.key)}"></div>
    <div class="field"><label>User / payout address<small>Your pool account, or for solo pools your own address${st.name ? `; the miner name is appended: .${esc(st.name)}` : ''}</small></label><input type="text" id="pfUser" style="width:380px" spellcheck="false" value="${esc(P.user)}"></div>
    <div class="field"><label>Password<small>Most pools take x</small></label><input type="text" id="pfPass" style="width:140px" value="${esc(P.password)}"></div>
    <div class="field"><label>Coin<small>What the pool mines; for the dashboard</small></label><select id="pfCoin"><option value="btc">BTC</option><option value="bch" ${P.coin === 'bch' ? 'selected' : ''}>BCH</option></select></div>
    <div class="bar"><button class="btn" id="pfTest">Test</button><button class="btn primary" id="pfSave">${slot === 2 ? 'Save backup pool' : askUse ? 'Save' : 'Save and mine to it'}</button><span class="msg" id="pfMsg"></span></div><div id="pfCheck"></div></div>`;
  const sync = () => { segSet('pfProto', P.proto); $('pfKeyRow').classList.toggle('hidden', P.proto !== 'v2'); if (askUse) segSet('pfUse', useNow ? 'now' : 'fallback'); };
  sync();
  $('pfProto').onclick = e => { if (e.target.dataset.v) { P.proto = e.target.dataset.v; sync(); } };
  if (askUse) $('pfUse').onclick = e => { if (e.target.dataset.v) { useNow = e.target.dataset.v === 'now'; sync(); } };
  $('pfClose').onclick = () => { POOLF = null; $('msForm').innerHTML = ''; };
  const hostOf = () => $('pfHost').value.trim().replace(/^stratum2?\+tcp:\/\//, '').replace(/:\d+$/, '');
  $('pfHost').oninput = () => { $('pfHostMsg').textContent = hostProblem(hostOf()); };
  const req = () => {
    const host = hostOf(), port = $('pfPort').value.trim();
    return { slot, use_now: useNow, url: P.proto === 'v2' ? `stratum2+tcp://${host}:${port}/${$('pfKey').value.trim()}` : `stratum+tcp://${host}:${port}`, user: $('pfUser').value.trim(), password: $('pfPass').value.trim(), coin: $('pfCoin').value };
  };
  const test = async () => {
    const bad = hostProblem(hostOf());
    $('pfHostMsg').textContent = bad;
    if (bad) { $('pfCheck').innerHTML = ''; return null; }
    $('pfCheck').innerHTML = '<p class="faint small">Testing…</p>';
    try { const t = await api('POST', '/console/pool/test', req()); $('pfCheck').innerHTML = checklistHtml(t); return t; } catch (e) { $('pfCheck').innerHTML = `<p class="msg err">${esc(e.message)}</p>`; return null; }
  };
  $('pfTest').onclick = test;
  $('pfSave').onclick = async () => {
    const t = await test(); if (!t || !t.ok) { say('pfMsg', 'Fix the failing lines first.', 'err'); return; }
    const r = req();
    const what = slot === 2 ? `${r.url} as ${r.user}.\nIt is mined only while the pool has no work.`
      : !useNow ? `${r.url} as ${r.user}.\nKept as the fallback for your nodes: mined only when every node has no work.`
      : `${r.url} as ${r.user}.\nBoards on the pool lane keep their current work until the pool has sent some.`;
    if (!await confirmBox(slot === 2 ? 'Save this backup pool?' : useNow ? 'Mine to this pool?' : 'Keep this pool as a fallback?', what)) return;
    try {
      await api('POST', '/console/pool/save', r);
      say('pfMsg', slot === 2 ? 'Saved: it starts when the pool has had no work for a minute.' : useNow ? 'Saved: switching as soon as the pool has work.' : 'Saved as a fallback.', 'good');
      setTimeout(() => renderSettings(true), 1500);
    } catch (e) { say('pfMsg', e.message, 'err'); }
  };
}

/* -- security -- */
function securityHtml() {
  return `<div class="panel" id="secPanel"><div class="ph"><h3>Security</h3><span class="muted small" id="secState"></span></div>
    <div class="grid g2"><div>
      <div class="field"><label>Admin password<small>Needed to change anything here; asked again before a node is changed</small></label><button class="btn" id="secPw">Change password</button></div>
      <div class="field"><label>API tokens<small>For scripts: Authorization: Bearer &lt;token&gt;. Read-only, or admin (changes, but no node changes)</small></label><span><input type="text" id="secTokName" placeholder="name" style="width:130px"> <select id="secTokScope"><option value="read">read-only</option><option value="admin">admin</option></select> <button class="btn" id="secTokNew">Make token</button></span></div>
      <div id="secTokens"></div><p class="msg" id="secMsg"></p></div>
    <div><h3 style="margin:0 0 6px">Node changes</h3><p class="note small">Each change made by the fix buttons, with its backup. Undo puts the files back and restarts the node.</p><div id="secBackups" class="small faint">…</div></div></div></div>`;
}
async function bindSecurity() {
  const st = await authStatus();
  if (!$('secPanel')) return;
  $('secState').textContent = `${st.logged_in ? 'logged in' : 'not logged in'} · ${st.https ? 'HTTPS' : 'plain HTTP (the password crosses the LAN unencrypted; the installer can turn on HTTPS)'}`;
  $('secTokens').innerHTML = (st.tokens || []).length ? `<table>${st.tokens.map(t => `<tr><td>${esc(t.name)}</td><td>${badge(t.scope)}</td><td class="faint small">${when(t.created)}</td><td><button class="btn sm" data-tokdel="${esc(t.id)}">Delete</button></td></tr>`).join('')}</table>` : '';
  for (const b of document.querySelectorAll('[data-tokdel]')) b.onclick = async () => { try { await api('POST', '/console/auth/tokens/delete', { id: b.dataset.tokdel }); bindSecurity(); } catch (e) { say('secMsg', e.message, 'err'); } };
  $('secTokNew').onclick = async () => {
    try { const r = await api('POST', '/console/auth/tokens', { name: $('secTokName').value, scope: $('secTokScope').value }); say('secMsg', `Token (shown once): ${r.token}`, 'good'); bindSecurity(); } catch (e) { say('secMsg', e.message, 'err'); }
  };
  $('secPw').onclick = async () => {
    const p1 = prompt('New password (at least 10 characters):'); if (!p1) return;
    const p2 = prompt('The new password again:'); if (p1 !== p2) { say('secMsg', 'The passwords differ.', 'err'); return; }
    try { await api('POST', '/console/auth/password', { new_password: p1 }); say('secMsg', 'Password changed.', 'good'); } catch (e) { say('secMsg', e.message, 'err'); }
  };
  try {
    const b = (await api('GET', '/console/nodes/backups')).detail?.backups || [];
    $('secBackups').innerHTML = b.length ? `<table>${b.map(x => `<tr><td>${esc(FIX_TITLE[x.fix] || x.fix)}</td><td class="faint">${when(x.at)}</td><td><button class="btn sm" data-undo="${esc(x.backup)}">Undo</button></td></tr>`).join('')}</table>` : 'None yet.';
    for (const btn of document.querySelectorAll('[data-undo]')) btn.onclick = async () => {
      if (!await confirmBox('Undo this node change?', 'The files are put back from the backup and the node is restarted.')) return;
      try { const r = await api('POST', '/console/nodes/rollback', { backup: btn.dataset.undo }); say('secMsg', (r.detail?.undone || []).join(' · ') || 'Done.', 'good'); } catch (e) { say('secMsg', e.message, 'err'); }
    };
  } catch (_) { $('secBackups').textContent = 'The node helper is not installed here.'; }
}

// Settings → Mining source, one card per chain on the node pages.
function nodeCard(kind) {
  const btc = kind === 'btc', m = D.mujina || {}, e = D.env || {}, env = SET_ENV || {};
  const title = btc ? 'Bitcoin' : 'Bitcoin Cash', name = btc ? 'Bitcoin Core' : 'Bitcoin Cash Node';
  const L = lanesOf(), on = L.includes(kind), n = btc ? D.core : D.bch_node, up = !!n?.up;
  const s = btc ? m.node : m.bch;
  const b = up ? n.blockchain || {} : {}, net = up ? n.network || {} : {};
  const bs = (m.boards || []).filter(x => (x.chain || (L.length === 1 ? L[0] : '')) === kind);
  const ibd = !!b.initialblockdownload, linked = !!s && s.connected !== false;
  let st;
  if (!on) st = fbOf(kind) ? fbBadge(fbOf(kind)) : badge('not set up');
  else if (!up) st = badge(n?.starting ? 'node starting' : 'node not answering', 'bad');
  else if (ibd) st = badge(`syncing ${((b.verificationprogress || 0) * 100).toFixed(1)}%`, 'warn');
  else if (!linked) st = badge('Mujina not linked', 'bad');
  else if (bs.length) st = badge(`mining · ${bs.length} board${bs.length === 1 ? '' : 's'}`, 'ok');
  else st = badge('standby · no boards');
  const [, vn, vx] = /:([^(/]+)(?:\(([^)]*)\))?/.exec(net.subversion || '') || [];
  const where = (btc ? (s?.link === 'rpc' ? s?.rpc_url : s?.socket || s?.rpc_url || '') : (s?.rpc_url || '')).replace(/^(bch\+)?https?:\/\//, '').replace(/\/$/, '');
  const ix = Object.keys(n?.indexes || {});
  const tiles = [
    tile('Node', up ? esc(vn || '?') : '—', up ? `${name}${vx ? ' · ' + esc(vx) : ''} · ${esc(b.chain || '')} · up ${dur(n.uptime_s)}` : on ? esc(n?.error || name) : name),
    tile('Height', up ? num(b.blocks) : '—', up ? `${ibd ? 'syncing' : 'synced'} · tip ${ago(b.time)}` : ''),
    tile('Peers', up ? num(net.connections) : '—', up ? `${num(net.connections_in)} in · ${num(net.connections_out)} out${n.banned ? ' · ' + num(n.banned) + ' banned' : ''}` : ''),
    tile('Disk', up ? bytes(b.size_on_disk) : '—', up ? `${b.pruned ? 'pruned' : 'full chain'}${btc ? ' · ' + (ix.length ? ix.join(', ') : 'no txindex') : ''}` : ''),
    tile('Link', on ? (btc ? esc((s?.link || '?').toUpperCase()) : 'RPC') : '—', on ? `${where ? `<span class="mono small" style="word-break:break-all">${esc(where)}</span>` : 'not set'}${btc && s?.link === 'both' ? ' · now ' + esc((s.active_path || '').toUpperCase()) : ''}` : ''),
    tile('Mining on', s?.mining_height ? num(s.mining_height) : '—', s ? `template ${dur(s.template_age_s)} old · ${num(s.templates)} templates` : ''),
    tile('Boards', on ? num(bs.length) : '—', s ? `${hrs(s.hashrate_hs)} · ${num(s.shares_per_min, 1)} shares/min · diff ${si(s.share_difficulty)}` : ''),
    tile('Payout', s?.payout_address ? `<span class="mono small">${esc(short(s.payout_address))}</span>` : '—', s ? (s.coinbase_tag ? 'tag ' + esc(s.coinbase_tag) : 'no coinbase tag') : ''),
  ];
  return `<div><div class="ph"><h3>${title}</h3>${st}</div>${kvRow(tiles, 4)}</div>`;
}

show((location.hash || '#dash').slice(1));
poll();
