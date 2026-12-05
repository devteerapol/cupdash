// CupCare Owner Dashboard — Vanilla JS ไม่มี dependency
// ลื่น: วาดกราฟด้วย SVG เอง, เปลี่ยนค่าแบบ tween ด้วย requestAnimationFrame, อัปเดตเฉพาะส่วนที่เปลี่ยน
'use strict';

const $ = (sel, root = document) => root.querySelector(sel);
const SVG_NS = 'http://www.w3.org/2000/svg';
const reduceMotion = window.matchMedia('(prefers-reduced-motion: reduce)').matches;

const MACHINES = { 'CC-M01': 'เครื่องต้นแบบ 01', 'CC-M02': 'เครื่องต้นแบบ 02' };
const TIERS = [
  { id: 'bronze', name: 'Bronze', cls: 'c-ord-1' },
  { id: 'silver', name: 'Silver', cls: 'c-ord-2' },
  { id: 'gold', name: 'Gold', cls: 'c-ord-3' },
];
const DOW = ['จ.', 'อ.', 'พ.', 'พฤ.', 'ศ.', 'ส.', 'อา.'];

const nf = new Intl.NumberFormat('th-TH');
const fmtDay = new Intl.DateTimeFormat('th-TH', { day: 'numeric', month: 'short' });
const fmtDayLong = new Intl.DateTimeFormat('th-TH', { weekday: 'short', day: 'numeric', month: 'short', year: 'numeric' });
const fmtTime = new Intl.DateTimeFormat('th-TH', { hour: '2-digit', minute: '2-digit' });
const fmtClock = new Intl.DateTimeFormat('th-TH', { hour: '2-digit', minute: '2-digit', second: '2-digit' });

const state = {
  days: [7, 30, 90].includes(Number(localStorage.getItem('cupdash-days'))) ? Number(localStorage.getItem('cupdash-days')) : 30,
  overview: null,
  activity: [],
  members: [],
  search: '',
  sort: { key: 'earned', dir: 'desc' },
  seen: null, // id ของรายการในฟีดที่เคยแสดงแล้ว (null = ยังไม่เคยโหลด)
  events: null,
  refreshTimer: 0,
  refreshing: false,
  refreshAgain: false,
};

// ---------- ยูทิลิตี ----------
class AuthError extends Error {}

async function api(path, options = {}) {
  const res = await fetch(path, {
    ...options,
    headers: options.body ? { 'Content-Type': 'application/json' } : undefined,
    credentials: 'same-origin',
    cache: 'no-store',
  });
  if (res.status === 401) throw new AuthError('unauthorized');
  const data = await res.json().catch(() => null);
  if (!res.ok) throw new Error(data?.error || `HTTP ${res.status}`);
  return data;
}

const esc = (s) =>
  String(s ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[c]);

const parseDay = (iso) => {
  const [y, m, d] = iso.split('-').map(Number);
  return new Date(y, m - 1, d);
};

function relTime(ms) {
  if (!ms) return '—';
  const diff = Date.now() - ms;
  if (diff < 45_000) return 'เมื่อสักครู่';
  if (diff < 3_600_000) return `${Math.round(diff / 60_000)} นาทีที่แล้ว`;
  if (diff < 86_400_000) return `${Math.round(diff / 3_600_000)} ชม.ที่แล้ว`;
  const d = new Date(ms);
  return `${fmtDay.format(d)} ${fmtTime.format(d)}`;
}

const easeOut = (t) => 1 - Math.pow(1 - t, 3);

/** tween ตัวเลขใน element จากค่าเดิมไปค่าใหม่ */
function animateNumber(el, to) {
  const from = el._value ?? 0;
  el._value = to;
  cancelAnimationFrame(el._raf);
  if (reduceMotion || from === to) {
    el.textContent = nf.format(to);
    return;
  }
  const start = performance.now();
  const dur = 650;
  const step = (now) => {
    const t = Math.min(1, (now - start) / dur);
    el.textContent = nf.format(Math.round(from + (to - from) * easeOut(t)));
    if (t < 1) el._raf = requestAnimationFrame(step);
  };
  el._raf = requestAnimationFrame(step);
}

// ---------- Tooltip ----------
const tooltip = $('#tooltip');
function showTip(html, x, y) {
  tooltip.innerHTML = html;
  tooltip.hidden = false;
  const w = tooltip.offsetWidth;
  const clampedX = Math.min(window.innerWidth - w / 2 - 8, Math.max(w / 2 + 8, x));
  tooltip.style.left = `${clampedX}px`;
  tooltip.style.top = `${Math.max(tooltip.offsetHeight + 16, y)}px`;
}
const hideTip = () => (tooltip.hidden = true);

// ---------- ธีม ----------
const MOON = '<path d="M12 3a9 9 0 1 0 9 9 7 7 0 0 1-9-9Z" />';
const SUN = '<circle cx="12" cy="12" r="4" /><path d="M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4" />';

function applyTheme(theme) {
  document.documentElement.dataset.theme = theme;
  $('#theme svg').innerHTML = theme === 'dark' ? SUN : MOON;
}
applyTheme(localStorage.getItem('cupdash-theme') || (matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light'));
$('#theme').addEventListener('click', () => {
  const next = document.documentElement.dataset.theme === 'dark' ? 'light' : 'dark';
  localStorage.setItem('cupdash-theme', next);
  applyTheme(next);
});

// ---------- KPI ----------
const ARROW_UP = '<svg viewBox="0 0 12 12" aria-hidden="true"><path d="M6 2.5 10 8H2Z" fill="currentColor"/></svg>';
const ARROW_DOWN = '<svg viewBox="0 0 12 12" aria-hidden="true"><path d="M6 9.5 2 4h8Z" fill="currentColor"/></svg>';

function deltaHtml(cur, prev) {
  if (!prev && !cur) return '';
  if (!prev) return `<span class="delta">ใหม่</span> <span>จากช่วงก่อน</span>`;
  const pct = Math.round(((cur - prev) / prev) * 100);
  if (pct === 0) return `<span class="delta">0%</span> <span>เท่าช่วงก่อน</span>`;
  const label = pct > 0 ? 'เพิ่มขึ้น' : 'ลดลง';
  return `<span class="delta" aria-label="${label} ${Math.abs(pct)}%">${pct > 0 ? ARROW_UP : ARROW_DOWN}${Math.abs(pct)}%</span> <span>จากช่วงก่อน</span>`;
}

function setKpi(id, value, { delta = '', sub = '', of = null } = {}) {
  const card = document.getElementById(id);
  animateNumber($('[data-num]', card), value);
  const d = $('[data-delta]', card);
  if (d) d.innerHTML = delta;
  $('[data-sub]', card).textContent = sub;
  if (of !== null) $('[data-of]', card).textContent = of;
}

function renderKpis(o) {
  const t = o.totals;
  setKpi('kpi-cups', t.cups, {
    delta: deltaHtml(t.cups, t.cups_prev),
    sub: `วันนี้ ${nf.format(t.cups_today)} ใบ · ${nf.format(t.sessions_today)} ครั้ง`,
  });
  setKpi('kpi-members', t.active_members, {
    of: `/ ${nf.format(t.members)} คน`,
    delta: deltaHtml(t.active_members, t.active_members_prev),
  });
  setKpi('kpi-redeemed', t.points_redeemed, {
    delta: deltaHtml(t.points_redeemed, t.points_redeemed_prev),
    sub: `${nf.format(t.redemptions)} ครั้ง`,
  });
  setKpi('kpi-outstanding', t.points_outstanding, {
    sub: `แก้วทั้งหมด ${nf.format(t.cups_all_time)} ใบ ตั้งแต่เริ่มระบบ`,
  });
}

// ---------- กราฟพื้นที่: แก้วต่อวัน ----------
const chartEl = $('#series-chart');
const chart = { values: [], shown: [], raf: 0, geom: null };

function niceMax(v) {
  if (v <= 4) return 4;
  const pow = Math.pow(10, Math.floor(Math.log10(v)));
  for (const m of [1, 1.5, 2, 2.5, 3, 4, 5, 6, 8, 10]) if (m * pow >= v) return m * pow;
  return 10 * pow;
}

/** เส้นโค้งแบบ monotone (ไม่พุ่งเกินจุดข้อมูล / ไม่ลงต่ำกว่าศูนย์) */
function monotonePath(pts) {
  const n = pts.length;
  if (n === 0) return '';
  if (n === 1) return `M${pts[0][0]},${pts[0][1]}`;
  const dx = [], dy = [], m = [], t = new Array(n);
  for (let i = 0; i < n - 1; i++) {
    dx.push(pts[i + 1][0] - pts[i][0]);
    dy.push(pts[i + 1][1] - pts[i][1]);
    m.push(dy[i] / dx[i]);
  }
  t[0] = m[0];
  t[n - 1] = m[n - 2];
  for (let i = 1; i < n - 1; i++) t[i] = m[i - 1] * m[i] <= 0 ? 0 : (m[i - 1] + m[i]) / 2;
  for (let i = 0; i < n - 1; i++) {
    if (m[i] === 0) {
      t[i] = t[i + 1] = 0;
      continue;
    }
    const a = t[i] / m[i], b = t[i + 1] / m[i], h = a * a + b * b;
    if (h > 9) {
      const k = 3 / Math.sqrt(h);
      t[i] = k * a * m[i];
      t[i + 1] = k * b * m[i];
    }
  }
  let d = `M${pts[0][0].toFixed(1)},${pts[0][1].toFixed(1)}`;
  for (let i = 0; i < n - 1; i++) {
    const h = dx[i] / 3;
    d += `C${(pts[i][0] + h).toFixed(1)},${(pts[i][1] + t[i] * h).toFixed(1)} ${(pts[i + 1][0] - h).toFixed(1)},${(pts[i + 1][1] - t[i + 1] * h).toFixed(1)} ${pts[i + 1][0].toFixed(1)},${pts[i + 1][1].toFixed(1)}`;
  }
  return d;
}

function buildChart() {
  chartEl.innerHTML = `
    <svg aria-hidden="true">
      <defs>
        <linearGradient id="area-fill" x1="0" x2="0" y1="0" y2="1">
          <stop offset="0%" stop-color="var(--series-1)" stop-opacity="0.22" />
          <stop offset="100%" stop-color="var(--series-1)" stop-opacity="0" />
        </linearGradient>
      </defs>
      <g class="grid"></g>
      <g class="axis axis-y"></g>
      <g class="axis axis-x"></g>
      <path class="series-area" fill="url(#area-fill)" />
      <path class="series-line" />
      <line class="crosshair" />
      <circle class="focus-dot" r="5" />
    </svg>`;
  const svg = $('svg', chartEl);
  svg.addEventListener('pointermove', onChartMove);
  svg.addEventListener('pointerleave', () => {
    chartEl.classList.remove('hovering');
    hideTip();
  });
}

function chartGeometry() {
  const w = chartEl.clientWidth;
  const h = chartEl.clientHeight;
  const pad = { l: 36, r: 10, t: 12, b: 26 };
  const max = niceMax(Math.max(1, ...chart.values));
  const n = chart.values.length;
  const x = (i) => pad.l + (n <= 1 ? 0 : (i / (n - 1)) * (w - pad.l - pad.r));
  const y = (v) => pad.t + (1 - v / max) * (h - pad.t - pad.b);
  return { w, h, pad, max, n, x, y };
}

function drawAxes(g) {
  const svg = $('svg', chartEl);
  const grid = $('.grid', svg), ay = $('.axis-y', svg), ax = $('.axis-x', svg);
  const ticks = 4;
  let gridHtml = '', yHtml = '';
  for (let i = 0; i <= ticks; i++) {
    const v = (g.max / ticks) * i;
    const yy = g.y(v).toFixed(1);
    gridHtml += `<line class="${i === 0 ? 'base' : ''}" x1="${g.pad.l}" x2="${g.w - g.pad.r}" y1="${yy}" y2="${yy}" />`;
    yHtml += `<text x="${g.pad.l - 8}" y="${yy}" dy="0.32em" text-anchor="end">${nf.format(Math.round(v))}</text>`;
  }
  grid.innerHTML = gridHtml;
  ay.innerHTML = yHtml;
  // ป้ายวันที่ใต้แกน: เว้นระยะไม่ให้ชนกัน (ประมาณ 1 ป้ายต่อ 70px)
  const series = state.overview.series;
  const every = Math.max(1, Math.ceil(g.n / Math.max(2, Math.floor((g.w - g.pad.l) / 70))));
  let xHtml = '';
  for (let i = 0; i < g.n; i += every) {
    const anchor = i === 0 ? 'start' : 'middle';
    xHtml += `<text x="${g.x(i).toFixed(1)}" y="${g.h - 6}" text-anchor="${anchor}">${fmtDay.format(parseDay(series[i].day))}</text>`;
  }
  ax.innerHTML = xHtml;
}

function drawSeries(values) {
  const g = chart.geom;
  const svg = $('svg', chartEl);
  const pts = values.map((v, i) => [g.x(i), g.y(v)]);
  const line = monotonePath(pts);
  $('.series-line', svg).setAttribute('d', line);
  const base = g.y(0).toFixed(1);
  $('.series-area', svg).setAttribute('d', pts.length ? `${line}L${pts.at(-1)[0].toFixed(1)},${base}L${pts[0][0].toFixed(1)},${base}Z` : '');
}

function renderSeries(o) {
  const next = o.series.map((p) => p.cups);
  const prev = chart.shown.length === next.length ? chart.shown : next.map(() => 0);
  chart.values = next;
  chart.geom = chartGeometry();
  drawAxes(chart.geom);

  const total = next.reduce((a, b) => a + b, 0);
  const peak = Math.max(0, ...next);
  $('#series-caption').textContent = `${o.days} วันล่าสุด · รวม ${nf.format(total)} ใบ · สูงสุด ${nf.format(peak)} ใบ/วัน`;
  chartEl.setAttribute('aria-label', `กราฟจำนวนแก้วที่รับต่อวัน ${o.days} วันล่าสุด รวม ${total} ใบ`);

  // tween จากรูปเดิมไปรูปใหม่ (ครั้งแรกโตขึ้นจากแกน)
  cancelAnimationFrame(chart.raf);
  if (reduceMotion) {
    chart.shown = next;
    drawSeries(next);
  } else {
    const start = performance.now();
    const dur = 700;
    const step = (now) => {
      const t = easeOut(Math.min(1, (now - start) / dur));
      chart.shown = next.map((v, i) => prev[i] + (v - prev[i]) * t);
      drawSeries(chart.shown);
      if (t < 1) chart.raf = requestAnimationFrame(step);
    };
    chart.raf = requestAnimationFrame(step);
  }
  if (!$('#series-table').hidden) renderSeriesTable();
}

function onChartMove(e) {
  const g = chart.geom;
  if (!g || !g.n) return;
  const rect = chartEl.getBoundingClientRect();
  const px = e.clientX - rect.left;
  const i = Math.max(0, Math.min(g.n - 1, Math.round(((px - g.pad.l) / (g.w - g.pad.l - g.pad.r)) * (g.n - 1))));
  const p = state.overview.series[i];
  const svg = $('svg', chartEl);
  const cx = g.x(i), cy = g.y(p.cups);
  const cross = $('.crosshair', svg);
  cross.setAttribute('x1', cx);
  cross.setAttribute('x2', cx);
  cross.setAttribute('y1', g.pad.t);
  cross.setAttribute('y2', g.h - g.pad.b);
  const dot = $('.focus-dot', svg);
  dot.setAttribute('cx', cx);
  dot.setAttribute('cy', cy);
  chartEl.classList.add('hovering');
  showTip(
    `<b>${fmtDayLong.format(parseDay(p.day))}</b><br>แก้ว ${nf.format(p.cups)} ใบ · ${nf.format(p.sessions)} ครั้ง` +
      (p.redeemed ? `<br>ใช้คะแนน ${nf.format(p.redeemed)}` : ''),
    rect.left + cx,
    rect.top + cy,
  );
}

function renderSeriesTable() {
  const rows = [...state.overview.series]
    .reverse()
    .map((p) => `<tr><td>${fmtDayLong.format(parseDay(p.day))}</td><td class="num">${nf.format(p.cups)}</td><td class="num">${nf.format(p.sessions)}</td><td class="num">${nf.format(p.redeemed)}</td></tr>`)
    .join('');
  $('#series-table').innerHTML = `<table class="table"><thead><tr><th>วันที่</th><th class="num">แก้ว (ใบ)</th><th class="num">ครั้ง</th><th class="num">ใช้คะแนน</th></tr></thead><tbody>${rows}</tbody></table>`;
}

$('#series-table-toggle').addEventListener('click', (e) => {
  const table = $('#series-table');
  table.hidden = !table.hidden;
  e.currentTarget.setAttribute('aria-expanded', String(!table.hidden));
  e.currentTarget.textContent = table.hidden ? 'ดูเป็นตาราง' : 'ซ่อนตาราง';
  if (!table.hidden) renderSeriesTable();
});

new ResizeObserver(() => {
  if (!state.overview) return;
  chart.geom = chartGeometry();
  drawAxes(chart.geom);
  drawSeries(chart.shown);
}).observe(chartEl);

// ---------- Heatmap ----------
const heatEl = $('#heatmap');
function buildHeatmap() {
  let html = '<span></span>';
  for (let h = 0; h < 24; h++) html += `<span class="col-label">${h % 3 === 0 ? h : ''}</span>`;
  for (let d = 1; d <= 7; d++) {
    html += `<span class="row-label">${DOW[d - 1]}</span>`;
    for (let h = 0; h < 24; h++) html += `<span class="cell" data-d="${d}" data-h="${h}"></span>`;
  }
  heatEl.innerHTML = html;
  let scale = '<span>น้อย</span>';
  for (let i = 0; i <= 7; i++) scale += `<i class="c-seq-${i}"></i>`;
  $('#heatmap-scale').innerHTML = `${scale}<span>มาก</span>`;

  heatEl.addEventListener('pointerover', (e) => {
    const cell = e.target.closest('.cell');
    if (!cell) return;
    const r = cell.getBoundingClientRect();
    const v = Number(cell.dataset.v || 0);
    const h = Number(cell.dataset.h);
    showTip(
      `<b>${DOW[cell.dataset.d - 1]} ${String(h).padStart(2, '0')}:00–${String(h + 1).padStart(2, '0')}:00</b><br>${v ? `${nf.format(v)} ใบ` : 'ไม่มีการใช้งาน'}`,
      r.left + r.width / 2,
      r.top,
    );
  });
  heatEl.addEventListener('pointerleave', hideTip);
}

function renderHeatmap(o) {
  const map = new Map(o.heatmap.map((c) => [`${c.dow}-${c.hour}`, c.cups]));
  const max = Math.max(1, ...o.heatmap.map((c) => c.cups));
  for (const cell of heatEl.querySelectorAll('.cell')) {
    const v = map.get(`${cell.dataset.d}-${cell.dataset.h}`) || 0;
    cell.dataset.v = v;
    const step = v === 0 ? 0 : Math.max(1, Math.ceil((v / max) * 7));
    cell.className = `cell c-seq-${step}`;
  }
}

// ---------- ฟีดความเคลื่อนไหว ----------
function renderFeed(items) {
  const feed = $('#feed');
  if (!items.length) {
    feed.innerHTML = '<li class="empty">ยังไม่มีความเคลื่อนไหว</li>';
    state.seen = new Set();
    return;
  }
  const firstLoad = state.seen === null;
  const seen = state.seen ?? new Set();
  feed.innerHTML = items
    .map((it) => {
      const isNew = !firstLoad && !seen.has(it.id);
      const cup = it.kind === 'cup';
      const title = cup ? `${esc(it.user_name)} แลกแก้ว ${nf.format(it.quantity)} ใบ` : `${esc(it.user_name)} ใช้คะแนน`;
      const sub = cup ? esc(MACHINES[it.detail] ?? it.detail) : esc(it.detail);
      return `<li class="${isNew ? 'new' : ''}">
        <span class="dot ${cup ? '' : 'redeem'}" aria-hidden="true"></span>
        <div class="body"><div class="title">${title}</div><div class="sub">${sub} · <time data-at="${it.at}">${relTime(it.at)}</time></div></div>
        <div class="pts">${cup ? '+' : '−'}${nf.format(it.points)}<small>คะแนน</small></div>
      </li>`;
    })
    .join('');
  state.seen = new Set(items.map((it) => it.id));
}

// ---------- แถบแนวนอน ----------
function growBars(root) {
  requestAnimationFrame(() =>
    requestAnimationFrame(() => root.querySelectorAll('.bar-fill').forEach((el) => (el.style.transform = `scaleX(${el.dataset.ratio})`))),
  );
}

function renderMachines(o) {
  const el = $('#machines');
  if (!o.machines.length) {
    el.innerHTML = '<li class="empty">ยังไม่มีข้อมูลจากเครื่อง</li>';
    return;
  }
  const max = Math.max(1, ...o.machines.map((m) => m.cups));
  el.innerHTML = o.machines
    .map((m) => {
      const recent = m.last_at && Date.now() - m.last_at < 15 * 60_000;
      return `<li>
        <div class="bar-head"><span class="name">${esc(MACHINES[m.machine_id] ?? m.machine_id)}</span><span class="val">${nf.format(m.cups)} ใบ</span></div>
        <div class="bar-track"><div class="bar-fill" data-ratio="${(m.cups / max).toFixed(3)}"></div></div>
        <div class="bar-sub"><span class="status-dot ${recent ? 'good' : ''}" aria-hidden="true"></span>${recent ? 'มีการใช้งานล่าสุด' : 'ใช้งานล่าสุด'} <time data-at="${m.last_at ?? ''}">${relTime(m.last_at)}</time> · ${nf.format(m.sessions)} ครั้ง</div>
      </li>`;
    })
    .join('');
  growBars(el);
}

function renderRewards(o) {
  const el = $('#rewards');
  if (!o.rewards.length) {
    el.innerHTML = `<li class="empty">ยังไม่มีการใช้คะแนนใน ${o.days} วันนี้</li>`;
    return;
  }
  const max = Math.max(1, ...o.rewards.map((r) => r.times));
  el.innerHTML = o.rewards
    .map(
      (r) => `<li>
        <div class="bar-head"><span class="name">${esc(r.reward_name)}</span><span class="val">${nf.format(r.times)} ครั้ง</span></div>
        <div class="bar-track"><div class="bar-fill alt" data-ratio="${(r.times / max).toFixed(3)}"></div></div>
        <div class="bar-sub">รวม ${nf.format(r.points)} คะแนน</div>
      </li>`,
    )
    .join('');
  growBars(el);
}

function renderTiers(o) {
  const counts = Object.fromEntries(o.tiers.map((t) => [t.tier, t.members]));
  const total = TIERS.reduce((s, t) => s + (counts[t.id] || 0), 0);
  const el = $('#tiers');
  if (!el.firstChild) {
    el.innerHTML = `<div class="stack" role="img">${TIERS.map((t) => `<span class="${t.cls}"></span>`).join('')}</div><ul class="legend"></ul>`;
    el.querySelectorAll('.stack span').forEach((s) => (s.style.flex = '0 0 0'));
  }
  const segs = el.querySelectorAll('.stack span');
  requestAnimationFrame(() =>
    TIERS.forEach((t, i) => {
      const v = counts[t.id] || 0;
      segs[i].style.flex = `${v} 1 0`;
      segs[i].style.display = v ? '' : 'none';
    }),
  );
  $('.stack', el).setAttribute('aria-label', TIERS.map((t) => `${t.name} ${counts[t.id] || 0} คน`).join(', '));
  $('.legend', el).innerHTML = TIERS.map((t) => {
    const v = counts[t.id] || 0;
    const pct = total ? Math.round((v / total) * 100) : 0;
    return `<li><i class="${t.cls}"></i>${t.name}<span class="val">${nf.format(v)} คน</span><span class="pct">${pct}%</span></li>`;
  }).join('');
}

// ---------- สมาชิก ----------
function renderMembers() {
  const { key, dir } = state.sort;
  const rows = state.members.map((m) => ({ ...m, balance: m.earned - m.redeemed }));
  rows.sort((a, b) => {
    const av = a[key] ?? -1, bv = b[key] ?? -1;
    const c = typeof av === 'string' ? av.localeCompare(bv, 'th') : av - bv;
    return dir === 'asc' ? c : -c;
  });
  $('#members tbody').innerHTML = rows.length
    ? rows
        .map(
          (m) => `<tr>
        <td>${esc(m.name)}<span class="member-id">${esc(m.id)}${m.phone ? ` · ${esc(m.phone)}` : ''}</span></td>
        <td class="num">${nf.format(m.cups)}</td>
        <td class="num">${nf.format(m.earned)}</td>
        <td class="num">${nf.format(m.redeemed)}</td>
        <td class="num"><b>${nf.format(m.balance)}</b></td>
        <td class="num"><time data-at="${m.last_at ?? ''}">${relTime(m.last_at)}</time></td>
      </tr>`,
        )
        .join('')
    : `<tr><td colspan="6" class="empty">${state.search ? 'ไม่พบสมาชิกที่ค้นหา' : 'ยังไม่มีสมาชิก'}</td></tr>`;
  $('#members-caption').textContent = state.search ? `พบ ${nf.format(rows.length)} คน` : `ทั้งหมด ${nf.format(rows.length)} คน`;
  document.querySelectorAll('#members th[data-sort]').forEach((th) => {
    if (th.dataset.sort === key) th.setAttribute('aria-sort', dir === 'asc' ? 'ascending' : 'descending');
    else th.removeAttribute('aria-sort');
  });
}

document.querySelectorAll('#members th[data-sort]').forEach((th) =>
  th.addEventListener('click', () => {
    const key = th.dataset.sort;
    state.sort = { key, dir: state.sort.key === key && state.sort.dir === 'desc' ? 'asc' : 'desc' };
    renderMembers();
  }),
);

let searchTimer = 0;
$('#member-search').addEventListener('input', (e) => {
  clearTimeout(searchTimer);
  searchTimer = setTimeout(async () => {
    state.search = e.target.value.trim();
    try {
      state.members = await api(`/api/members?q=${encodeURIComponent(state.search)}`);
      renderMembers();
    } catch (err) {
      handleError(err);
    }
  }, 250);
});

// ---------- โหลดข้อมูล ----------
async function refresh() {
  if (state.refreshing) {
    state.refreshAgain = true;
    return;
  }
  state.refreshing = true;
  try {
    do {
      state.refreshAgain = false;
      const [overview, activity, members] = await Promise.all([
        api(`/api/overview?days=${state.days}`),
        api('/api/activity?limit=40'),
        api(`/api/members?q=${encodeURIComponent(state.search)}`),
      ]);
      state.overview = overview;
      state.activity = activity;
      state.members = members;
      document.body.classList.remove('loading');
      renderKpis(overview);
      renderSeries(overview);
      renderHeatmap(overview);
      renderMachines(overview);
      renderRewards(overview);
      renderTiers(overview);
      renderFeed(activity);
      renderMembers();
      $('#foot').textContent = `อัปเดตล่าสุด ${fmtClock.format(new Date())}`;
    } while (state.refreshAgain);
  } catch (err) {
    handleError(err);
  } finally {
    state.refreshing = false;
  }
}

/** รวบหลายการแจ้งเตือนที่มาติด ๆ กัน (เช่น sync หลายรายการ) ให้เหลือการโหลดครั้งเดียว */
function scheduleRefresh(delay = 250) {
  clearTimeout(state.refreshTimer);
  state.refreshTimer = setTimeout(refresh, delay);
}

function handleError(err) {
  if (err instanceof AuthError) {
    showLogin();
    return;
  }
  console.warn('[cupdash]', err);
  setLive('offline', 'เชื่อมต่อฐานข้อมูลไม่ได้');
}

// ---------- Real-time (SSE) ----------
function setLive(s, text) {
  const el = $('#live');
  el.dataset.state = s;
  $('#live-text').textContent = text;
}

function connectEvents() {
  state.events?.close();
  const es = new EventSource('/api/events');
  state.events = es;
  es.addEventListener('hello', (e) => {
    const { realtime } = JSON.parse(e.data);
    setLive(realtime ? 'live' : 'poll', realtime ? 'Live' : 'Live · ตรวจทุก 5 วิ');
    scheduleRefresh(0); // ต่อใหม่ได้ -> โหลดข้อมูลที่อาจพลาดไป
  });
  es.addEventListener('change', () => scheduleRefresh());
  es.onerror = () => {
    setLive('offline', 'กำลังเชื่อมต่อใหม่');
    // EventSource ต่อใหม่ให้อัตโนมัติ — ตรวจว่าหมดสิทธิ์หรือเปล่า
    api('/api/overview?days=1').catch((err) => err instanceof AuthError && showLogin());
  };
}

// อัปเดตข้อความ "x นาทีที่แล้ว" ทุก 30 วินาที โดยไม่ต้องโหลดข้อมูลใหม่
setInterval(() => {
  document.querySelectorAll('time[data-at]').forEach((t) => (t.textContent = relTime(Number(t.dataset.at) || 0)));
}, 30_000);

document.addEventListener('visibilitychange', () => {
  if (document.visibilityState === 'visible' && !$('#app').hidden) scheduleRefresh(0);
});

// ---------- ช่วงเวลา ----------
function selectRange(days) {
  state.days = days;
  localStorage.setItem('cupdash-days', String(days));
  document.querySelectorAll('.segmented button').forEach((b) => b.setAttribute('aria-selected', String(Number(b.dataset.days) === days)));
}
document.querySelectorAll('.segmented button').forEach((b) =>
  b.addEventListener('click', () => {
    if (Number(b.dataset.days) === state.days) return;
    selectRange(Number(b.dataset.days));
    refresh();
  }),
);

// ---------- เข้าสู่ระบบ / ออก ----------
function showLogin() {
  state.events?.close();
  state.events = null;
  $('#app').hidden = true;
  $('#login').hidden = false;
  $('#password').focus();
}

let built = false;
function showApp() {
  $('#login').hidden = true;
  $('#app').hidden = false;
  if (!built) {
    buildChart();
    buildHeatmap();
    built = true;
  }
  selectRange(state.days);
  document.body.classList.add('loading');
  connectEvents();
  refresh();
}

$('#login-form').addEventListener('submit', async (e) => {
  e.preventDefault();
  const btn = $('#login-btn');
  const error = $('#login-error');
  btn.disabled = true;
  error.hidden = true;
  try {
    await api('/api/login', { method: 'POST', body: JSON.stringify({ password: $('#password').value }) });
    $('#password').value = '';
    showApp();
  } catch (err) {
    error.textContent = err instanceof AuthError ? 'รหัสผ่านไม่ถูกต้อง' : 'เชื่อมต่อเซิร์ฟเวอร์ไม่ได้';
    error.hidden = false;
  } finally {
    btn.disabled = false;
  }
});

$('#logout').addEventListener('click', async () => {
  await api('/api/logout', { method: 'POST' }).catch(() => {});
  state.seen = null;
  showLogin();
});

// เริ่มต้น: ลองโหลดก่อน ถ้ายังไม่ได้ login จะได้ 401 แล้วแสดงหน้าเข้าสู่ระบบ
api('/api/overview?days=1')
  .then(showApp)
  .catch((err) => (err instanceof AuthError ? showLogin() : showApp()));
