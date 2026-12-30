'use strict';
/* The calendar page. No framework or build step; the calendar binary embeds this file. Dates stay as naive 'YYYY-MM-DD HH:MM' strings throughout,
   the same as the database, so nothing can drift across time zones or DST. */

const $ = (s, r = document) => r.querySelector(s);
const $$ = (s, r = document) => [...r.querySelectorAll(s)];
const esc = s => String(s ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const icon = n => `<svg class="i" aria-hidden="true"><use href="#i-${n}"/></svg>`;

/* ---------- dates ---------- */
const pad = n => String(n).padStart(2, '0');
const toDate = iso => { const [y, m, d] = iso.split('-').map(Number); return new Date(Date.UTC(y, m - 1, d)); };
const toIso = d => `${d.getUTCFullYear()}-${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())}`;
const addDays = (iso, n) => { const d = toDate(iso); d.setUTCDate(d.getUTCDate() + n); return toIso(d); };
const dow = iso => toDate(iso).getUTCDay();
const startOfWeek = iso => addDays(iso, -dow(iso));
const monthStart = iso => iso.slice(0, 8) + '01';
const daysInMonth = iso => { const [y, m] = iso.split('-').map(Number); return new Date(Date.UTC(y, m, 0)).getUTCDate(); };
const addMonths = (iso, n) => {
  const [y, m, d] = iso.split('-').map(Number);
  const first = new Date(Date.UTC(y, m - 1 + n, 1));
  const s = toIso(first);
  return s.slice(0, 8) + pad(Math.min(d, daysInMonth(s)));
};
const fmt = (iso, o) => new Intl.DateTimeFormat('en-US', { timeZone: 'UTC', ...o }).format(toDate(iso));
const time12 = hm => {
  const [h, m] = hm.split(':').map(Number);
  return `${h % 12 || 12}${m ? ':' + pad(m) : ''}${h < 12 ? 'am' : 'pm'}`;
};
const dateOf = s => s.slice(0, 10);
const timeOf = s => s.slice(11, 16);
const minutes = hm => { const [h, m] = hm.split(':').map(Number); return h * 60 + m; };
const niceDate = iso => fmt(iso, { weekday: 'short', month: 'short', day: 'numeric' });
const niceDateY = iso => fmt(iso, { weekday: 'short', month: 'short', day: 'numeric', year: 'numeric' });
const whenText = s => s ? `${niceDateY(dateOf(s))} at ${time12(timeOf(s))}` : 'No date';

/* ---------- recurrence rule text ---------- */
const WD = ['SU', 'MO', 'TU', 'WE', 'TH', 'FR', 'SA'];
const WD_LONG = { SU: 'Sun', MO: 'Mon', TU: 'Tue', WE: 'Wed', TH: 'Thu', FR: 'Fri', SA: 'Sat' };
function parseRule(s) {
  if (!s) return null;
  const o = Object.fromEntries(s.split(';').filter(Boolean).map(p => p.split('=')));
  if (!o.FREQ || o.BYHOUR === undefined || !o.DTSTART) return null;
  return { freq: o.FREQ, interval: +(o.INTERVAL || 1), byday: o.BYDAY ? o.BYDAY.split(',') : [], bymonth: o.BYMONTH ? +o.BYMONTH : null, bymonthday: o.BYMONTHDAY ? +o.BYMONTHDAY : null, hour: +o.BYHOUR, minute: +(o.BYMINUTE || 0), dtstart: o.DTSTART };
}
function describeRule(s) {
  const r = parseRule(s);
  if (!r) return s ? 'Custom repeat' : '';
  const n = r.interval, at = ' at ' + time12(`${pad(r.hour)}:${pad(r.minute)}`);
  const dayWord = d => d === -1 ? 'the last day' : d >= 29 ? `day ${d} (or the last day)` : `day ${d}`;
  switch (r.freq) {
    case 'DAILY': return (n === 1 ? 'Every day' : `Every ${n} days`) + at;
    case 'WEEKLY': {
      const days = r.byday.join(',') === 'MO,TU,WE,TH,FR' ? 'weekdays' : r.byday.map(d => WD_LONG[d]).join(', ');
      return (n === 1 ? 'Every week' : `Every ${n} weeks`) + (days ? ' on ' + days : '') + at;
    }
    case 'MONTHLY': return (n === 1 ? 'Every month' : `Every ${n} months`) + ' on ' + dayWord(r.bymonthday) + at;
    case 'YEARLY': {
      const mon = new Intl.DateTimeFormat('en-US', { month: 'long', timeZone: 'UTC' }).format(new Date(Date.UTC(2000, (r.bymonth || 1) - 1, 1)));
      const day = r.bymonthday === -1 ? `the last day of ${mon}` : `${mon} ${r.bymonthday}`;
      return (n === 1 ? 'Every year' : `Every ${n} years`) + ' on ' + day + at;
    }
  }
  return 'Custom repeat';
}

/* ---------- state ---------- */
const CATS = [
  { id: 'open', label: 'Upcoming', color: '--c-open', ico: 'dot' },
  { id: 'repeat', label: 'Recurring', color: '--c-repeat', ico: 'repeat' },
  { id: 'overdue', label: 'Overdue', color: '--c-overdue', ico: 'alert' },
  { id: 'done', label: 'Done', color: '--c-done', ico: 'check' },
  { id: 'missed', label: 'Missed', color: '--c-missed', ico: 'miss' },
  { id: 'skipped', label: 'Skipped', color: '--c-skipped', ico: 'skip' },
];
const catOf = e => e.overdue ? 'overdue' : e.state === 'open' ? (e.repeat ? 'repeat' : 'open') : e.state;
const catInfo = id => CATS.find(c => c.id === id);
const stored = (k, d) => { try { return JSON.parse(localStorage.getItem('thunderhead.' + k)) ?? d; } catch { return d; } };
const store = (k, v) => { try { localStorage.setItem('thunderhead.' + k, JSON.stringify(v)); } catch { /* private mode */ } };

const isPhone = () => matchMedia('(max-width:719px)').matches;
const S = {
  view: stored('view', 'month'),
  anchor: null,
  selected: null,
  today: null,
  now: null,
  events: [],
  byDay: new Map(),
  dash: null,
  agendaDays: 42,
  index: new Map(),   // data-ev key -> event, for everything on screen
  lastSig: '',
};
if (!['month', 'week', 'day', 'agenda'].includes(S.view)) S.view = 'month';

/* ---------- api ---------- */
async function api(path, { method = 'GET', body } = {}) {
  const res = await fetch('/api' + path, {
    method,
    headers: body ? { 'Content-Type': 'application/json' } : undefined,
    body: body ? JSON.stringify(body) : undefined,
  });
  if (res.status === 204) return null;
  const data = await res.json().catch(() => ({}));
  if (!res.ok) {
    const err = new Error(data.error || `The server returned ${res.status}.`);
    err.status = res.status;
    throw err;
  }
  return data;
}
/* Runs a write; on failure reports it and reloads so the screen shows what's really stored. */
async function write(fn) {
  try { return await fn(); }
  catch (e) {
    toast(e.message || 'That change could not be saved.', { bad: true });
    await load(true);
    return null;
  }
}

/* ---------- range & loading ---------- */
const viewDayCount = () => S.view === 'day' ? 1 : isPhone() ? 3 : 7;
function range() {
  switch (S.view) {
    case 'month': { const g = monthGridStart(S.anchor); return [g, addDays(g, monthWeeks(S.anchor) * 7 - 1)]; }
    case 'week': { const f = isPhone() ? S.anchor : startOfWeek(S.anchor); return [f, addDays(f, viewDayCount() - 1)]; }
    case 'day': return [S.anchor, S.anchor];
    case 'agenda': return [S.anchor, addDays(S.anchor, S.agendaDays)];
  }
}
const monthGridStart = iso => startOfWeek(monthStart(iso));
const monthWeeks = iso => Math.ceil((dow(monthStart(iso)) + daysInMonth(iso)) / 7);

let loadToken = 0;
async function load(force = false) {
  const token = ++loadToken;
  const [from, to] = range();
  try {
    const [events, dash] = await Promise.all([api(`/events?from=${from}&to=${to}`), api('/dashboard')]);
    if (token !== loadToken) return;
    const sig = JSON.stringify([from, to, events, dash.stats, dash.upcoming_today, dash.today]);
    const changed = sig !== S.lastSig;
    S.lastSig = sig;
    S.events = events;
    S.dash = dash;
    // Off on a server that is open to the network (see [calendar] allow_edits).
    document.body.classList.toggle('read-only', !dash.can_edit);
    S.now = dash.now;
    S.today = dash.today;
    pruneAlerts();
    S.byDay = new Map();
    for (const e of events) {
      if (!e.start) continue;
      const d = dateOf(e.start);
      if (!S.byDay.has(d)) S.byDay.set(d, []);
      S.byDay.get(d).push(e);
    }
    if (changed || force) renderAll();
    else { updateNowLine(); renderAlerts(); }
  } catch (e) {
    if (token === loadToken) toast(`Couldn't load the calendar. ${e.message}`, { bad: true });
  }
}
const dayEvents = iso => S.byDay.get(iso) || [];

/* ---------- shared event markup ---------- */
function reg(e) { S.index.set(e.key, e); return esc(e.key); }
function evClasses(e) {
  const c = catOf(e);
  return `ev ${c === 'open' ? '' : c} ${e.kind}`;
}
function evLabel(e) {
  const c = catInfo(catOf(e)).label;
  const proj = e.kind === 'projected' ? ', projected' : '';
  return `${e.title}, ${e.start ? whenText(e.start) : 'no date'}, ${c}${proj}`;
}
const evIcon = e => {
  const n = catInfo(catOf(e)).ico;
  return n === 'dot' ? '' : `<svg class="i ico" aria-hidden="true"><use href="#i-${n}"/></svg>`;
};
function chip(e) {
  return `<button type="button" class="${evClasses(e)} chip" data-ev="${reg(e)}" aria-label="${esc(evLabel(e))}" title="${esc(e.title)}">${evIcon(e)}<span class="tm">${time12(timeOf(e.start))}</span><span class="t" dir="auto">${esc(e.title)}</span></button>`;
}
/* A row is a div because it contains a second button (the tick). */
function row(e, { sub, showTime = true, trail = '' } = {}) {
  const canTick = S.dash.can_edit && e.state === 'open' && e.kind !== 'projected';
  const cat = catInfo(catOf(e));
  const lead = canTick
    ? `<button type="button" class="tick" data-tick="${reg(e)}" aria-label="Mark ${esc(e.title)} done">${icon('check')}</button>`
    : `<span class="glyph">${icon(cat.ico)}</span>`;
  const subline = sub ?? (e.repeat ? describeRule(e.repeat) : firstLine(e.notes));
  return `<div class="${evClasses(e)} row" data-ev="${reg(e)}" role="button" tabindex="0" aria-label="${esc(evLabel(e))}">
    ${lead}
    ${showTime && e.start ? `<span class="tm num">${time12(timeOf(e.start))}</span>` : ''}
    <span class="mid"><span class="t" dir="auto">${esc(e.title)}</span>${subline ? `<span class="sub">${esc(subline)}</span>` : ''}</span>
    ${trail}
  </div>`;
}
const firstLine = n => (n || '').split('\n').map(s => s.trim()).find(Boolean) || '';

/* ---------- header, stats, sidebar ---------- */
function titleHtml() {
  const a = S.anchor;
  const y = t => `<small> ${t}</small>`;
  if (S.view === 'month') return fmt(a, { month: 'long' }) + y(a.slice(0, 4));
  if (S.view === 'day') return fmt(a, { weekday: 'long', month: 'short', day: 'numeric' });
  if (S.view === 'agenda') return 'Agenda' + y('from ' + fmt(a, { month: 'short', day: 'numeric' }));
  const [f, t] = range();
  const sameM = f.slice(0, 7) === t.slice(0, 7);
  return fmt(f, { month: 'short', day: 'numeric' }) + ' – ' + (sameM ? fmt(t, { day: 'numeric' }) : fmt(t, { month: 'short', day: 'numeric' })) + y(t.slice(0, 4));
}
function renderHeader() {
  $('#title').innerHTML = titleHtml();
  updateTabTitle();
  const views = [['month', 'Month'], ['week', 'Week'], ['day', 'Day'], ['agenda', 'Agenda']];
  $('#viewseg').innerHTML = views.map(([v, l]) => `<button data-view="${v}" aria-pressed="${S.view === v}">${l}</button>`).join('');
  $$('.tabs [data-view]').forEach(b => {
    const on = b.dataset.view === S.view || (b.dataset.view === 'week' && S.view === 'day');
    if (on) b.setAttribute('aria-current', 'true'); else b.removeAttribute('aria-current');
  });
}
function renderKpis() {
  const s = S.dash.stats;
  const delta = s.rate30 != null && s.rate_prev30 != null ? s.rate30 - s.rate_prev30 : null;
  const deltaHtml = delta === null ? 'last 30 days'
    : `<span class="${delta >= 0 ? 'up' : 'down'}">${delta >= 0 ? '+' : '−'}${Math.abs(delta)} pts</span> vs prior`;
  const max = Math.max(1, ...s.trend);
  const bars = s.trend.map((v, i) => {
    const wk = s.trend.length - 1 - i;
    const label = `${v} completed ${wk === 0 ? 'in the last 7 days' : `${wk} week${wk > 1 ? 's' : ''} earlier`}`;
    return `<span title="${label}"><i style="height:${Math.max(2, v / max * 38)}px"></i></span>`;
  }).join('');
  $('#kpis').innerHTML = `
    <button class="kpi kpi-overdue" data-act="alerts"><span class="kpi-body">
      <span class="kpi-label">${s.overdue ? `<svg class="i" style="color:var(--c-overdue)" aria-hidden="true"><use href="#i-alert"/></svg>` : ''}Overdue</span>
      <div class="kpi-value">${s.overdue}</div><div class="kpi-sub">${s.overdue ? 'need a new date or a tick' : 'all clear'}</div></span></button>
    <button class="kpi" data-act="go-today"><span class="kpi-body">
      <span class="kpi-label">Today</span>
      <div class="kpi-value">${s.today_open}</div><div class="kpi-sub">open of ${s.today_total} today</div></span></button>
    <div class="kpi"><span class="kpi-body">
      <span class="kpi-label">Next 7 days</span>
      <div class="kpi-value">${s.next7}</div><div class="kpi-sub">including recurring</div></span></div>
    <div class="kpi" title="Share of everything due in the last 30 days that got done, compared with the 30 days before that."><span class="kpi-body">
      <span class="kpi-label">Completion</span>
      <div class="kpi-value">${s.rate30 ?? '–'}${s.rate30 != null ? '%' : ''}</div><div class="kpi-sub">${deltaHtml}</div></span>
      <div class="spark" role="img" aria-label="Completions per week over the last 12 weeks: ${s.trend.join(', ')}">${bars}</div></div>`;
  const left = S.dash.upcoming_today.length || '';
  $('#upcoming-badge').textContent = left;
  $('#upcoming-badge-m').textContent = left;
}
let miniMonth = null;
function renderMini() {
  const base = miniMonth || S.anchor;
  const first = startOfWeek(monthStart(base));
  const [rf, rt] = S.view === 'month' ? ['', ''] : range();
  let cells = ['S', 'M', 'T', 'W', 'T', 'F', 'S'].map(d => `<small aria-hidden="true">${d}</small>`).join('');
  for (let i = 0; i < 42; i++) {
    const d = addDays(first, i);
    const cls = [d.slice(0, 7) !== base.slice(0, 7) && 'out', d === S.today && 'today', d >= rf && d <= rt && 'inrange'].filter(Boolean).join(' ');
    cells += `<button class="${cls}" data-goto="${d}" aria-label="${niceDateY(d)}">${+d.slice(8)}</button>`;
  }
  $('#mini').innerHTML = `<div class="mini-head"><span>${fmt(base, { month: 'long', year: 'numeric' })}</span><div>
    <button class="icon-btn" data-act="mini-prev" aria-label="Previous month">${icon('left')}</button>
    <button class="icon-btn" data-act="mini-next" aria-label="Next month">${icon('right')}</button></div></div>
    <div class="mini-grid">${cells}</div>`;
}
function renderUpcoming() {
  const list = S.dash.upcoming_today;
  $('#upcoming').innerHTML = `
    <div class="panel-head"><h2>Upcoming today <span class="n">${list.length}</span></h2>
      <button class="icon-btn panel-close" data-act="close-upcoming" aria-label="Close">${icon('x')}</button></div>
    ${list.length ? `<div>${list.map(e => row(e)).join('')}</div>` : '<p class="empty">Nothing else due today.</p>'}`;
}
function renderAll() {
  S.index.clear();
  renderHeader();
  renderKpis();
  renderMini();
  const keep = $('#upcoming').scrollTop;
  renderUpcoming();
  $('#upcoming').scrollTop = keep;
  renderCal();
  renderAlerts();
}

/* ---------- calendar views ---------- */
function renderCal(animate = false) {
  const cal = $('#cal');
  const scroller = $('.tg-wrap, .agenda, .daylist', cal);
  const keep = scroller ? { cls: scroller.className, top: scroller.scrollTop } : null;
  const html = S.view === 'month' ? (isPhone() ? monthCompact() : monthFull())
    : S.view === 'agenda' ? agenda() : timeGrid();
  cal.innerHTML = `<div class="month-root ${animate ? 'fade' : ''}" style="display:flex;flex-direction:column;flex:1;min-height:0">${html}</div>`;
  const next = $('.tg-wrap, .agenda, .daylist', cal);
  if (next && keep && keep.cls === next.className && !animate) next.scrollTop = keep.top;
  else if (next?.classList.contains('tg-wrap')) scrollGridToMorning(next);
  if (S.view === 'agenda') observeAgenda();
}

/* A busy cell can't show everything. Without this, the daily habits at the top of the
   morning would hide the one-off tasks. Picks by importance, then displays by time. */
function mostImportant(evs, n) {
  const rank = e => e.overdue ? 0 : e.state === 'open' ? (e.repeat ? 2 : 1) : e.repeat ? 4 : 3;
  return evs.map((e, i) => ({ e, i })).sort((a, b) => rank(a.e) - rank(b.e) || a.i - b.i)
    .slice(0, n).sort((a, b) => a.i - b.i).map(x => x.e);
}

function monthFull() {
  const cal = $('#cal');
  const weeks = monthWeeks(S.anchor);
  const start = monthGridStart(S.anchor);
  const avail = (cal.clientHeight - 33) / weeks - 34;
  const fitsAll = Math.floor(avail / 24);
  const withMore = Math.max(1, Math.floor((avail - 22) / 24));
  const tiny = avail < 46;   // A phone on its side: too short for a chip plus the "+N" line.
  let cells = '';
  for (let i = 0; i < weeks * 7; i++) {
    const d = addDays(start, i);
    const evs = dayEvents(d);
    const show = tiny ? [] : evs.length > fitsAll ? mostImportant(evs, withMore) : evs;
    const rest = evs.length - show.length;
    const cls = ['cell', d.slice(0, 7) !== S.anchor.slice(0, 7) && 'out', d === S.today && 'today', i >= (weeks - 1) * 7 && 'lastrow', tiny && 'tiny'].filter(Boolean).join(' ');
    cells += `<div class="${cls}" data-drop="${d}" data-new="${d}">
      <button class="dnum" data-goto-day="${d}" aria-label="Open ${niceDateY(d)}">${+d.slice(8)}</button>
      ${show.map(chip).join('')}
      ${rest ? `<button class="more" data-more="${d}" aria-label="${rest} more on ${niceDate(d)}">${tiny ? rest : `+${rest} more`}</button>` : ''}
    </div>`;
  }
  const head = ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'].map(d => `<span>${d}</span>`).join('');
  return `<div class="month" role="grid" aria-label="Month"><div class="dow">${head}</div><div class="mgrid" style="grid-template-rows:repeat(${weeks},minmax(0,1fr))">${cells}</div></div>`;
}

function monthCompact() {
  const weeks = monthWeeks(S.anchor);
  const start = monthGridStart(S.anchor);
  if (!S.selected || S.selected.slice(0, 7) !== S.anchor.slice(0, 7)) {
    S.selected = S.today.slice(0, 7) === S.anchor.slice(0, 7) ? S.today : monthStart(S.anchor);
  }
  let cells = '';
  for (let i = 0; i < weeks * 7; i++) {
    const d = addDays(start, i);
    const evs = dayEvents(d);
    const cats = [...new Set(evs.map(catOf))].slice(0, 4);
    const cls = ['cell', d.slice(0, 7) !== S.anchor.slice(0, 7) && 'out', d === S.today && 'today', d === S.selected && 'sel'].filter(Boolean).join(' ');
    cells += `<button class="${cls}" data-drop="${d}" data-select="${d}" aria-label="${niceDateY(d)}, ${evs.length} tasks" aria-pressed="${d === S.selected}">
      <span class="dnum">${+d.slice(8)}</span>
      <span class="dots">${cats.map(c => `<i style="--c:var(${catInfo(c).color})"></i>`).join('')}</span>
    </button>`;
  }
  const list = dayEvents(S.selected);
  const head = ['S', 'M', 'T', 'W', 'T', 'F', 'S'].map(d => `<span>${d}</span>`).join('');
  return `<div class="month compact"><div class="dow">${head}</div><div class="mgrid">${cells}</div>
    <div class="daylist"><h3>${fmt(S.selected, { weekday: 'long', month: 'long', day: 'numeric' })} <span>${list.length} ${list.length === 1 ? 'task' : 'tasks'}</span></h3>
    ${list.length ? list.map(e => row(e)).join('') : `<p class="empty">Nothing here. Tap + to add a task.</p>`}</div></div>`;
}

function layoutDay(evs, day, colWidth) {
  const H = hourPx();
  const dur = Math.max(30, 27 / H * 60);   // Tasks have no end time, so all get the same short block.
  const maxCols = Math.max(2, Math.floor(colWidth / 36));
  const items = evs.map(e => ({ e, s: minutes(timeOf(e.start)) })).sort((a, b) => a.s - b.s);
  const topOf = s => Math.min(s / 60 * H + 1, 24 * H - dur / 60 * H); // A 23:59 task must stay inside the grid.
  const pos = (s, c, n) => `top:${topOf(s)}px;height:${dur / 60 * H - 2}px;left:calc(${c / n * 100}% + 2px);width:calc(${100 / n}% - 4px)`;
  let html = '';
  let cluster = [], clusterEnd = -1;
  const flush = () => {
    const ends = [];
    for (const it of cluster) {
      let c = ends.findIndex(x => x <= it.s);
      if (c < 0) { c = ends.length; ends.push(0); }
      ends[c] = it.s + dur;
      it.c = c;
    }
    // Past a few side-by-side columns the titles are unreadable slivers, so the rest fold
    // into a "+N" block that opens the day's full list (which can be dragged from too).
    const fold = ends.length > maxCols;
    const n = fold ? maxCols : ends.length;
    const hidden = fold ? cluster.filter(it => it.c >= maxCols - 1) : [];
    for (const it of cluster) {
      if (hidden.includes(it)) continue;
      const { e, s, c } = it;
      html += `<button type="button" class="${evClasses(e)} block" style="${pos(s, c, n)}" data-ev="${reg(e)}" aria-label="${esc(evLabel(e))}" title="${esc(e.title)} · ${time12(timeOf(e.start))}"><span class="t" dir="auto">${esc(e.title)}</span></button>`;
    }
    if (hidden.length) html += `<button type="button" class="block more-block" style="${pos(hidden[0].s, maxCols - 1, n)}" data-more="${day}" aria-label="${hidden.length} more on ${niceDate(day)}">+${hidden.length}</button>`;
    cluster = [];
  };
  for (const it of items) {
    if (it.s >= clusterEnd && cluster.length) flush();
    cluster.push(it);
    clusterEnd = Math.max(clusterEnd, it.s + dur);
  }
  if (cluster.length) flush();
  return html;
}
const hourPx = () => parseInt(getComputedStyle(document.documentElement).getPropertyValue('--hour')) || 54;
function timeGrid() {
  const [from] = range();
  const n = viewDayCount();
  const days = Array.from({ length: n }, (_, i) => addDays(from, i));
  const cols = `grid-template-columns:46px repeat(${n},minmax(${n === 7 ? 104 : 0}px,1fr))`;
  const head = days.map(d => `<div class="tg-head ${d === S.today ? 'today' : ''}" data-drop="${d}" data-goto-day="${d}"><small>${fmt(d, { weekday: 'short' })}</small><b>${+d.slice(8)}</b></div>`).join('');
  const gutter = Array.from({ length: 24 }, (_, h) => `<span>${time12(pad(h) + ':00')}</span>`).join('');
  const colWidth = Math.max(n === 7 ? 104 : 0, ($('#cal').clientWidth - 46) / n);
  const body = days.map(d => {
    const now = d === S.today ? `<div class="nowline" style="top:${minutes(timeOf(S.now)) / 60 * hourPx()}px"></div>` : '';
    return `<div class="tg-col ${d === S.today ? 'today' : ''}" data-drop="${d}" data-grid="1">${layoutDay(dayEvents(d), d, colWidth)}${now}</div>`;
  }).join('');
  return `<div class="tg-wrap"><div class="tg" style="${cols}"><div class="tg-corner"></div>${head}<div class="tg-gutter">${gutter}</div>${body}</div></div>`;
}
function scrollGridToMorning(w) {
  const nowVisible = range()[0] <= S.today && S.today <= range()[1];
  const hour = nowVisible ? Math.max(0, minutes(timeOf(S.now)) / 60 - 1.5) : 7;
  w.scrollTop = hour * hourPx();
}
function updateNowLine() {
  $$('.nowline').forEach(l => { l.style.top = `${minutes(timeOf(S.now)) / 60 * hourPx()}px`; });
}
function agenda() {
  let html = '';
  for (let i = 0; i <= S.agendaDays; i++) {
    const d = addDays(S.anchor, i);
    const evs = dayEvents(d);
    if (!evs.length) continue;
    html += `<section class="ag-day ${d === S.today ? 'today' : ''}" data-drop="${d}">
      <div class="ag-date"><b>${fmt(d, { day: 'numeric' })}</b><small>${fmt(d, { weekday: 'short' })} · ${fmt(d, { month: 'short' })}${d.slice(0, 4) !== S.today.slice(0, 4) ? ' ' + d.slice(0, 4) : ''}</small></div>
      <div>${evs.map(e => row(e)).join('')}</div></section>`;
  }
  return `<div class="agenda">${html || '<p class="empty">Nothing in this range.</p>'}
    <div class="ag-more" id="ag-more"><button class="btn ghost" data-act="ag-more">Show more</button></div></div>`;
}
let agObs;
function observeAgenda() {
  agObs?.disconnect();
  const el = $('#ag-more');
  if (!el) return;
  agObs = new IntersectionObserver(es => { if (es.some(x => x.isIntersecting)) moreAgenda(); }, { root: $('.agenda') });
  agObs.observe(el);
}
function moreAgenda() {
  if (S.agendaDays >= 700) { $('#ag-more')?.remove(); return; }
  agObs?.disconnect();
  S.agendaDays += 42;
  load();
}

/* ---------- navigation ---------- */
function step(dir) {
  gust(30, dir);
  const n = { month: 0, week: isPhone() ? 3 : 7, day: 1, agenda: 14 }[S.view];
  S.anchor = S.view === 'month' ? addMonths(monthStart(S.anchor), dir) : addDays(S.anchor, dir * n);
  miniMonth = null;
  navRender();
}
function goto(iso, view) {
  S.anchor = iso;
  if (view) setViewState(view);
  S.selected = iso;
  miniMonth = null;
  navRender();
}
function setViewState(v) { S.view = v; store('view', v); S.agendaDays = 42; }
/* Draws the new frame from whatever is already loaded, so there's no gap, then refreshes it. */
async function navRender() {
  renderHeader();
  renderMini();
  await load(true);
  const root = $('#cal .month-root');
  if (root) { root.classList.remove('fade'); void root.offsetWidth; root.classList.add('fade'); }
  const w = $('#cal .tg-wrap');
  if (w && !drag) scrollGridToMorning(w);
}

/* ---------- reminders ----------
   The rule: a task still open 5 minutes after it was due gets a reminder. This all lives
   in the browser. Dismissing or snoozing is remembered in localStorage and never touches
   the database, so it can't disturb the todo app or its notifications. Only the explicit
   Done button writes anything, the same as ticking a task anywhere else. */
const ALERT_GRACE_MIN = 5, SNOOZE_MIN = 30;
let alertState = stored('alerts', {});   // event key -> 'ack', or the time a snooze ends
const seenAlerts = new Set();
const saveAlerts = () => store('alerts', alertState);
function addMinutes(s, n) {
  const d = new Date(Date.UTC(+s.slice(0, 4), +s.slice(5, 7) - 1, +s.slice(8, 10), +s.slice(11, 13), +s.slice(14, 16) + n));
  return `${toIso(d)} ${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())}`;
}
function agoText(s) {
  const asUtc = t => Date.UTC(+t.slice(0, 4), +t.slice(5, 7) - 1, +t.slice(8, 10), +t.slice(11, 13), +t.slice(14, 16));
  const m = Math.max(0, Math.round((asUtc(S.now) - asUtc(s)) / 6e4));
  if (m < 60) return `${m} min ago`;
  if (m < 60 * 24) return `${Math.floor(m / 60)} hr ago`;
  const d = Math.floor(m / 1440);
  return `${d} day${d === 1 ? '' : 's'} ago`;
}
const dueText = s => `${dateOf(s) === S.today ? time12(timeOf(s)) : niceDate(dateOf(s))} · ${agoText(s)}`;
function alertBuckets() {
  const active = [], later = [];
  for (const e of S.dash.outstanding) {
    const st = alertState[e.key];
    const snoozed = st && st !== 'ack' && st > S.now;
    if (addMinutes(e.start, ALERT_GRACE_MIN) > S.now) later.push({ e, why: 'Just passed' });
    else if (st === 'ack') later.push({ e, why: 'Dismissed' });
    else if (snoozed) later.push({ e, why: `Snoozed until ${time12(timeOf(st))}` });
    else active.push(e);
  }
  return { active, later };
}
/* Forgets tasks that are no longer outstanding. Moving a task changes its key, so it can
   remind again. Other tabs share this storage, so this only runs on data fresh from the
   server, and re-reads storage first: a tab with an old list could otherwise wipe out a
   dismissal made a moment ago in another tab. */
function pruneAlerts() {
  alertState = stored('alerts', {});
  const live = new Set(S.dash.outstanding.map(e => e.key));
  let dirty = false;
  for (const k of Object.keys(alertState)) {
    if (!live.has(k)) { delete alertState[k]; dirty = true; }
  }
  if (dirty) saveAlerts();
}
function updateTabTitle() {
  const n = S.dash ? alertBuckets().active.length : 0;
  document.title = `${n ? `(${n}) ` : ''}${$('#title').textContent} · thunderhead`;
}
function alertCard(e) {
  const fresh = !seenAlerts.has(e.key);
  seenAlerts.add(e.key);
  return `<article class="alert-card ${fresh ? 'enter' : ''}">
    <span class="alert-ico">${icon('bell')}</span>
    <div class="alert-text">
      <button type="button" class="alert-title" data-ev="${reg(e)}" dir="auto">${esc(e.title)}</button>
      <span class="alert-sub">Was due ${esc(dueText(e.start))}</span>
      <div class="alert-acts">
        <button type="button" class="btn primary small" data-tick="${esc(e.key)}">Done</button>
        <button type="button" class="btn ghost small" data-snooze="${esc(e.key)}">Snooze ${SNOOZE_MIN} min</button>
        <button type="button" class="btn quiet small" data-ack="${esc(e.key)}">Dismiss</button>
      </div>
    </div></article>`;
}
function renderAlerts() {
  if (!S.dash) return;
  setWeather();
  const { active, later } = alertBuckets();
  const n = active.length;
  $('#bell-badge').textContent = n || '';
  $('.bell').setAttribute('aria-label', n ? `Reminders, ${n} new` : 'Reminders');
  updateTabTitle();
  const say = n ? `${n} task${n === 1 ? '' : 's'} need${n === 1 ? 's' : ''} attention` : '';
  if ($('#alerts-say').textContent !== say) $('#alerts-say').textContent = say;

  const limit = isPhone() ? 1 : 3;
  let html = '';
  if (n > limit) {
    const fresh = active.some(e => !seenAlerts.has(e.key));
    active.forEach(e => seenAlerts.add(e.key));
    html = `<article class="alert-card ${fresh ? 'enter' : ''}">
      <span class="alert-ico">${icon('bell')}</span>
      <div class="alert-text"><b class="alert-title">${n} tasks need attention</b>
        <span class="alert-sub">Most recent was due ${esc(dueText(active[0].start))}</span>
        <div class="alert-acts"><button type="button" class="btn primary small" data-act="alerts">Review</button>
        <button type="button" class="btn quiet small" data-ack-all>Dismiss all</button></div></div></article>`;
  } else html = active.map(alertCard).join('');
  // Cards would sit under a modal's backdrop, so they wait until it's closed.
  $('#alerts').innerHTML = $('dialog[open]') ? '' : html;

  const dlg = $('#alertdlg');
  if (!dlg.open) return;
  const actions = e => `<button type="button" class="btn quiet small" data-snooze="${esc(e.key)}">Snooze</button><button type="button" class="btn quiet small" data-ack="${esc(e.key)}">Dismiss</button>`;
  const keep = $('.daypop-list', dlg)?.scrollTop || 0;
  const toasts = $(':scope > .toasts', dlg);
  dlg.innerHTML = `<div class="daypop-head"><h3>Reminders</h3><div>
      ${n > 1 ? '<button class="btn quiet small" data-ack-all>Dismiss all</button>' : ''}
      <button class="icon-btn" data-close aria-label="Close">${icon('x')}</button></div></div>
    <div class="daypop-list">
      ${n ? `<p class="alert-group">Needs attention</p>${active.map(e => row(e, { showTime: false, sub: `Was due ${dueText(e.start)}`, trail: actions(e) })).join('')}` : '<p class="empty">All caught up.</p>'}
      ${later.length ? `<p class="alert-group">Also outstanding</p>${later.map(({ e, why }) => row(e, { showTime: false, sub: `${why} · was due ${dueText(e.start)}` })).join('')}` : ''}
    </div>`;
  if (toasts) dlg.append(toasts);
  $('.daypop-list', dlg).scrollTop = keep;
}
function setAlerts(keys, value, message) {
  const prev = { ...alertState };
  for (const k of keys) alertState[k] = value;
  saveAlerts();
  renderAlerts();
  toast(message, { undo: () => { alertState = prev; saveAlerts(); renderAlerts(); } });
}
const titleOfKey = k => shorten(S.dash.outstanding.find(e => e.key === k)?.title || 'Reminder');
// A change in another tab applies here too.
addEventListener('storage', ev => { if (ev.key === 'thunderhead.alerts') { alertState = stored('alerts', {}); renderAlerts(); } });
// Show any cards that were waiting for a dialog to close.
document.addEventListener('close', ev => {
  // Any toast still showing in the closed dialog carries on outside it.
  for (const t of $$('.toast', ev.target)) $('#toasts').append(t);
  if (S.dash) renderAlerts();
}, true);

/* ---------- weather ----------
   The sky reflects overdue tasks only: the same count as the Overdue tile, with no grace
   period. Work that isn't due yet never affects the mood. Dismissed reminders still count,
   so dismissing quiets the nagging but only dealing with the task clears the sky.
   Everything here is decoration: it reads the same data as the tiles and writes nothing.
   Try a state without editing tasks: ?weather=clear, breezy, rain or storm. */
const WEATHER = [
  { id: 'clear', label: 'Clear skies', min: 0, wind: 1, say: () => 'Clear skies. Nothing outstanding.' },
  { id: 'breezy', label: 'Breezy', min: 1, wind: 1.6, say: n => `A few clouds. ${n} waiting on you.` },
  { id: 'rain', label: 'Raining', min: 4, wind: 2.4, say: n => `${n} overdue. It's starting to get to me.` },
  { id: 'storm', label: 'Storm', min: 10, wind: 4, say: n => `${n} overdue. I'm not angry. I'm just raining.` },
];
/* ?static (also &static, or /&static) turns all of this off: nothing moves, and the sky stays
   clear whatever the backlog, unless a state is asked for with ?weather=. */
const urlParams = new URLSearchParams(location.search);
const forcedWeather = urlParams.get('weather');
const staticMode = urlParams.has('static') || location.pathname === '/&static';
if (staticMode) document.documentElement.dataset.static = '';
const calmMotion = () => staticMode || matchMedia('(prefers-reduced-motion: reduce)').matches;
let weather = WEATHER[0], weatherCount = 0, windExtra = 0, windFrame = 0, lightningTimer = 0;

const MASCOT = `<svg viewBox="0 0 32 32" class="mascot" aria-hidden="true">
  <path class="puff" d="M9.5 25a6 6 0 0 1-1-11.900A7.700 7.700 0 0 1 23.300 14 5.600 5.600 0 0 1 23 25z"/>
  <g class="face clear"><path d="M11 17q1.500-1.800 3 0M18 17q1.500-1.800 3 0M13.500 20.500q2.500 2.200 5 0"/></g>
  <g class="face breezy"><circle cx="12.500" cy="17" r="1.100"/><circle cx="19.500" cy="17" r="1.100"/><path d="M14 21h4"/></g>
  <g class="face rain"><circle cx="12.500" cy="17.500" r="1.100"/><circle cx="19.500" cy="17.500" r="1.100"/><path d="M10.800 15q1.500-1.200 3-.6M21.200 15q-1.500-1.200-3-.6M13.800 22q2.200-2 4.400 0"/><path class="tear" d="M11 20q-.9 1.300 0 1.800.9-.5 0-1.800"/></g>
  <g class="face storm"><circle cx="12.500" cy="18" r="1.100"/><circle cx="19.500" cy="18" r="1.100"/><path d="M10.300 14.800l4 1.700M21.700 14.800l-4 1.700M13 22.300q3-1.700 6 0"/></g>
</svg>`.replace(/(\d)\.(\d)00/g, '$1.$2');
$$('.mark').forEach(m => { m.innerHTML = MASCOT; });

function paintBrowserChrome() {
  const night = document.documentElement.dataset.theme === 'dark';
  const sky = { clear: ['#3E6A88', '#15273E'], breezy: ['#3A5D76', '#132235'], rain: ['#2E4658', '#0F1A28'], storm: ['#1B2833', '#090F17'] }[weather.id][night ? 1 : 0];
  $('meta[name=theme-color]').content = sky;
  const puff = { clear: '#F4F8FA', breezy: '#D5DEE5', rain: '#A4B2BE', storm: '#6F7D8A' }[weather.id];
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><rect width="32" height="32" rx="9" fill="${sky}"/><path d="M9.5 25a6 6 0 0 1-1-11.9A7.7 7.7 0 0 1 23.3 14 5.6 5.6 0 0 1 23 25z" fill="${puff}"/></svg>`;
  $('#favicon').href = 'data:image/svg+xml,' + encodeURIComponent(svg);
}
function setWeather() {
  if (!S.dash) return;
  weatherCount = S.dash.outstanding.length;
  const next = WEATHER.find(w => w.id === forcedWeather) || (staticMode ? WEATHER[0] : [...WEATHER].reverse().find(w => weatherCount >= w.min));
  const changed = next !== weather || !document.documentElement.dataset.weather;
  weather = next;
  $('#forecast').textContent = weatherCount ? `${weather.label} · ${weatherCount} overdue` : weather.label;
  if (!changed) return;
  document.documentElement.dataset.weather = weather.id;
  paintBrowserChrome();
  applyWind();
  scheduleLightning();
}
/* Loops are sped up or reversed through the Web Animations API, which keeps them seamless:
   no offset builds up that could ever show the edge of a cloud tile. */
function applyWind() {
  for (const a of $('#sky').getAnimations({ subtree: true })) {
    const el = a.effect?.target;
    if (!el) continue;
    if (el.classList.contains('band')) a.playbackRate = weather.wind + windExtra;
    else if (el.classList.contains('tree')) a.playbackRate = weather.wind * .8 + Math.abs(windExtra) * .5;
    else if (el.classList.contains('rain')) a.playbackRate = 1 + Math.abs(windExtra) * .04;
  }
}
function gust(power = 14, dir = 1) {
  if (calmMotion()) return;
  windExtra += power * dir;
  windExtra = Math.max(-70, Math.min(70, windExtra));
  if (windFrame) return;
  let last = performance.now();
  windFrame = requestAnimationFrame(function decay(t) {
    windExtra *= Math.pow(.04, (t - last) / 1000);   // Dies away over about a second and a half.
    last = t;
    if (Math.abs(windExtra) < .05) windExtra = 0;
    applyWind();
    windFrame = windExtra ? requestAnimationFrame(decay) : 0;
  });
}
function particle(cls, x, y, vars, life) {
  const fx = $('#fx');
  if (fx.childElementCount > 36) return;
  const el = document.createElement('i');
  el.className = cls;
  el.style.cssText = `left:${x}px;top:${y}px;animation-duration:${life}ms;${Object.entries(vars).map(([k, v]) => `--${k}:${v}`).join(';')}`;
  el.addEventListener('animationend', () => el.remove());
  fx.append(el);
}
/* A leaf or two caught by the wind. */
function blowLeaves(n, dir, x, y) {
  if (calmMotion()) return;
  const r = (a, b) => a + Math.random() * (b - a);
  for (let i = 0; i < n; i++) {
    particle('leaf', x + r(-20, 20), y + r(-14, 14), {
      dx: `${dir * r(180, 420)}px`, dy: `${r(-130, 90)}px`, spin: `${dir * r(240, 720)}deg`,
      tone: ['var(--c-done)', 'var(--accent)', 'var(--sun)'][i % 3],
    }, r(1100, 1900));
  }
}
/* Finishing anything sends up a few embers. Clearing something overdue also gets a moment
   of relief: the rain eases and a shaft of light comes through. That part is reserved for
   overdue work because it changes the mood, and doing tomorrow's chores doesn't fix the sky. */
let lastPointer = { x: innerWidth / 2, y: innerHeight / 2 };
function celebrate(wasOverdue) {
  if (calmMotion()) return;
  const r = (a, b) => a + Math.random() * (b - a);
  for (let i = 0; i < 12; i++) {
    particle('ember', lastPointer.x + r(-8, 8), lastPointer.y + r(-8, 8), { dx: `${r(-90, 90)}px`, dy: `${r(-190, -70)}px` }, r(900, 1700));
  }
  gust(10, 1);
  if (!wasOverdue) return;
  const sky = $('#sky'), front = $('#rain-front');
  for (const el of [sky, front]) el.classList.add('relief');
  clearTimeout(celebrate.t);
  celebrate.t = setTimeout(() => { sky.classList.remove('relief'); front.classList.remove('relief'); }, 3800);
  bounceMascot();
}
function bounceMascot() {
  if (staticMode) return;
  for (const m of $$('.mark')) { m.classList.remove('bounce'); void m.offsetWidth; m.classList.add('bounce'); }
}
/* One soft flash now and then, never a flicker. Rare and dim so it can't trigger anyone. */
function scheduleLightning() {
  clearTimeout(lightningTimer);
  if (weather.id !== 'storm' || calmMotion()) return;
  lightningTimer = setTimeout(() => {
    if (!document.hidden) strike();
    scheduleLightning();
  }, 9000 + Math.random() * 14000);
}
function strike() {
  const sky = $('#sky');
  // Only the side columns show the sky, so strike where it can be seen.
  const side = innerWidth > 1240 ? (Math.random() < .5 ? 'left' : 'right') : 'left';
  $('.bolt', sky).style.setProperty('--bolt-x', side === 'left' ? `${40 + Math.random() * 120}px` : `${innerWidth - 240 + Math.random() * 140}px`);
  sky.classList.remove('strike'); void sky.offsetWidth; sky.classList.add('strike');
  for (const m of $$('.mark')) { m.classList.remove('flinch'); void m.offsetWidth; m.classList.add('flinch'); }
}
function mascotSpeaks(btn) {
  if (staticMode) return;
  const b = $('#bubble');
  b.textContent = weather.say(weatherCount);
  const r = btn.getBoundingClientRect();
  b.style.left = `${Math.max(8, r.left)}px`;
  b.style.top = `${r.bottom + 8}px`;
  b.hidden = false;
  b.classList.remove('show'); void b.offsetWidth; b.classList.add('show');
  clearTimeout(mascotSpeaks.t);
  mascotSpeaks.t = setTimeout(() => { b.hidden = true; }, 3600);
  bounceMascot();
}
/* Every button stirs the air a little. */
document.addEventListener('pointerdown', ev => { lastPointer = { x: ev.clientX, y: ev.clientY }; }, true);
document.addEventListener('click', ev => {
  const b = ev.target.closest?.('button,[role=button]');
  if (!b || drag) return;
  if (b.closest('[data-mascot]')) { mascotSpeaks(b.closest('[data-mascot]')); gust(8, 1); return; }
  const act = b.dataset.act;
  if (act === 'prev' || act === 'next') return;   // step() blows in the direction of travel.
  gust(9, 1);
  blowLeaves(b.matches('.primary') ? 3 : 1, 1, lastPointer.x, lastPointer.y);
});

/* ---------- toasts ---------- */
/* A modal dialog makes everything outside it inert, so a toast (and its Undo) has to
   live inside whichever dialog is open. */
function toastBox() {
  const dlg = $$('dialog[open]').pop();
  if (!dlg) return $('#toasts');
  let box = $(':scope > .toasts', dlg);
  if (!box) {
    box = document.createElement('div');
    box.className = 'toasts';
    box.setAttribute('role', 'status');
    dlg.append(box);
  }
  return box;
}
function toast(msg, { undo, bad } = {}) {
  const t = document.createElement('div');
  t.className = 'toast' + (bad ? ' bad' : '');
  t.innerHTML = `<span>${esc(msg)}</span>`;
  if (undo) {
    const b = document.createElement('button');
    b.textContent = 'Undo';
    b.onclick = async () => { t.remove(); await undo(); };
    t.append(b);
  }
  const box = toastBox();
  box.append(t);
  // Working through a list shouldn't build a tower of toasts over the next task.
  const limit = box.closest('dialog') ? 1 : 3;
  while (box.children.length > limit) box.firstElementChild.remove();
  setTimeout(() => t.remove(), undo ? 7000 : 5000);
}

/* ---------- writes ---------- */
async function undoChange(before, { historyDue } = {}) {
  await write(async () => {
    if (historyDue) await api(`/tasks/${before.id}/history?due_at=${encodeURIComponent(historyDue)}`, { method: 'DELETE' });
    await api(`/tasks/${before.id}`, { method: 'PATCH', body: { due_at: before.due_at, repeat: before.repeat, status: before.status } });
    toast('Change undone.');
    await load(true);
  });
}
async function moveTask(e, to, scope, quiet) {
  // Show it in the new place straight away; a failed write reloads the truth.
  if (scope === 'this' && e.start) {
    const list = S.byDay.get(dateOf(e.start));
    if (list) S.byDay.set(dateOf(e.start), list.filter(x => x !== e));
    const copy = { ...e, start: to, key: `${e.task_id}@${to}`, overdue: to < S.now };
    if (!S.byDay.has(dateOf(to))) S.byDay.set(dateOf(to), []);
    S.byDay.get(dateOf(to)).push(copy);
    S.byDay.get(dateOf(to)).sort((a, b) => a.start.localeCompare(b.start));
    renderCal();
  }
  const res = await write(() => api(`/tasks/${e.task_id}/move`, { method: 'POST', body: { from: scope === 'series' ? e.start : (e.kind === 'next' || e.kind === 'single') ? e.start : null, to, scope } }));
  if (!res) return false;
  await load(true);
  if (!quiet) {
    const msg = scope === 'series' ? `Moved the "${shorten(e.title)}" series. ${describeRule(res.after.repeat)}.` : `Moved "${shorten(e.title)}" to ${niceDate(dateOf(to))}, ${time12(timeOf(to))}.`;
    toast(msg, { undo: () => undoChange(res.before) });
  }
  return res;
}
const shorten = s => s.length > 34 ? s.slice(0, 33) + '…' : s;
async function completeEvent(e) {
  const res = await write(() => api(`/tasks/${e.task_id}/complete`, { method: 'POST', body: { due_at: e.start, outcome: 'done' } }));
  if (!res) return;
  celebrate(res.before.due_at < S.now);
  await load(true);
  const next = res.after.repeat && res.after.due_at ? ` Next: ${niceDate(dateOf(res.after.due_at))}.` : '';
  toast(`Done: ${shorten(e.title)}.${next}`, { undo: () => undoChange(res.before, { historyDue: res.before.repeat ? res.before.due_at : null }) });
}

/* ---------- recurring-move chooser ---------- */
function chooseScope(e, to) {
  return new Promise(resolve => {
    const dlg = $('#choose');
    const toText = `${niceDate(dateOf(to))} at ${time12(timeOf(to))}`;
    const projected = e.kind === 'projected';
    dlg.innerHTML = `<div class="modal-pad">
      <h3>Move a recurring task</h3>
      <p><b>${esc(e.title)}</b> repeats: ${esc(describeRule(e.repeat).toLowerCase())}.</p>
      ${projected ? '' : `<button class="choice" data-scope="this"><b>Only this one</b><span>Due ${esc(toText)}, then back on its usual schedule.</span></button>`}
      <button class="choice" data-scope="series"><b>The whole series</b><span>This and every later occurrence shift to match ${esc(toText)}.</span></button>
      ${projected ? '<p class="meta">Only the next occurrence can be moved by itself. Later ones are calculated from the repeat rule, so the database has nowhere to store a change to just one of them.</p>' : ''}
      <button class="btn quiet" data-scope="">Cancel</button></div>`;
    let done = false;
    const finish = v => { if (done) return; done = true; if (dlg.open) dlg.close(); resolve(v); };
    dlg.onclick = ev => {
      const b = ev.target.closest('[data-scope]');
      if (b) finish(b.dataset.scope || null);
      else if (ev.target === dlg) finish(null);
    };
    dlg.onclose = () => finish(null);
    dlg.showModal();
  });
}

/* ---------- drag and drop ----------
   Pointer events rather than HTML5 drag-and-drop, because HTML5 DnD doesn't fire on
   touch screens. Mouse drags start after a few pixels of movement. Touch drags start on
   a long press, so a normal swipe still scrolls. */
let drag = null, suppressClick = false;

function isDraggable(e) { return S.dash.can_edit && e.kind !== 'history'; }

document.addEventListener('pointerdown', ev => {
  if (ev.button !== 0 || drag) return;
  const el = ev.target.closest('[data-ev]');
  if (!el || ev.target.closest('.tick,[data-ack],[data-snooze]')) return;
  const e = S.index.get(el.dataset.ev);
  if (!e || !isDraggable(e)) return;
  const rect = el.getBoundingClientRect();
  const d = { el, e, x: ev.clientX, y: ev.clientY, touch: ev.pointerType !== 'mouse', active: false, grabY: el.classList.contains('block') ? ev.clientY - rect.top : 0, px: ev.clientX, py: ev.clientY, target: null };
  drag = d;
  if (d.touch) d.timer = setTimeout(() => { if (drag === d) beginDrag(d); }, 300);
});
document.addEventListener('pointermove', ev => {
  if (!drag) return;
  drag.px = ev.clientX; drag.py = ev.clientY;
  if (!drag.active) {
    const dist = Math.hypot(ev.clientX - drag.x, ev.clientY - drag.y);
    if (drag.touch) { if (dist > 9) cancelDrag(); }
    else if (dist > 5) beginDrag(drag);
    return;
  }
  updateDrag();
});
document.addEventListener('pointerup', () => {
  if (!drag) return;
  if (drag.active) finishDrag(); else cancelDrag();
});
document.addEventListener('pointercancel', () => { if (drag) cancelDrag(); });
// Once a touch drag is under way the page must not scroll beneath it.
document.addEventListener('touchmove', ev => { if (drag?.active) ev.preventDefault(); }, { passive: false });
document.addEventListener('contextmenu', ev => { if (drag?.touch || ev.target.closest?.('[data-ev]') && matchMedia('(pointer:coarse)').matches) ev.preventDefault(); });
document.addEventListener('keydown', ev => { if (ev.key === 'Escape' && drag?.active) { ev.stopPropagation(); cancelDrag(); } }, true);

function beginDrag(d) {
  d.active = true;
  navigator.vibrate?.(12);
  suppressClick = true;
  document.body.classList.add('is-dragging');
  d.el.classList.add('dragging-src');
  const g = document.createElement('div');
  g.className = 'ghost-ev';
  g.innerHTML = `<span>${esc(d.e.title)}</span><small></small>`;
  document.body.append(g);
  d.ghost = g;
  // Get overlays out of the way so the calendar can be reached. These close without
  // removing the source element, which would end a touch gesture.
  $('#upcoming').classList.remove('open');
  for (const dlg of [$('#daypop'), $('#palette'), $('#alertdlg')]) if (dlg.open) { $('#holder').append(d.el); dlg.close(); }
  d.raf = requestAnimationFrame(function tick() {
    if (drag !== d || !d.active) return;
    autoScroll(d);
    d.raf = requestAnimationFrame(tick);
  });
  updateDrag();
}
function autoScroll(d) {
  const w = $('#cal .tg-wrap, #cal .agenda, #cal .daylist');
  if (w) {
    const r = w.getBoundingClientRect();
    if (d.px >= r.left && d.px <= r.right) {
      const zone = 46;
      if (d.py < r.top + zone && d.py > r.top - 30) w.scrollTop -= 9;
      else if (d.py > r.bottom - zone && d.py < r.bottom + 30) w.scrollTop += 9;
    }
  }
  // Holding at the side of the calendar turns the page.
  const c = $('#cal').getBoundingClientRect();
  const edge = 26;
  const side = d.py > c.top && d.py < c.bottom ? (d.px < c.left + edge ? -1 : d.px > c.right - edge ? 1 : 0) : 0;
  if (side && S.view !== 'agenda') {
    if (d.edge !== side) { d.edge = side; d.edgeAt = performance.now(); }
    else if (performance.now() - d.edgeAt > 750) {
      d.edgeAt = performance.now();
      // The re-render would discard the source element and end the gesture; park it first.
      $('#holder').append(d.el);
      step(side);
    }
  } else d.edge = 0;
  updateDrag();
}
function dropInfo(d) {
  const hit = document.elementFromPoint(d.px, d.py)?.closest('[data-drop]');
  if (!hit) return null;
  const date = hit.dataset.drop;
  let time = d.e.start ? timeOf(d.e.start) : '09:00';
  if (hit.dataset.grid) {
    const r = hit.getBoundingClientRect();
    const mins = Math.round(((d.py - d.grabY - r.top) / hourPx() * 60) / 15) * 15;
    const m = Math.min(23 * 60 + 45, Math.max(0, mins));
    time = `${pad(Math.floor(m / 60))}:${pad(m % 60)}`;
  }
  return { hit, date, time };
}
function updateDrag() {
  const d = drag;
  if (!d?.active) return;
  // Above the finger on touch, and always fully on screen.
  const gx = Math.max(6, Math.min(d.px + 12, innerWidth - d.ghost.offsetWidth - 6));
  const gy = Math.max(6, Math.min(d.py + (d.touch ? -64 : 10), innerHeight - d.ghost.offsetHeight - 6));
  d.ghost.style.transform = `translate(${gx}px,${gy}px)`;
  const info = dropInfo(d);
  if (d.hot && d.hot !== info?.hit) d.hot.classList.remove('drop-hot');
  $('.drop-line')?.remove();
  d.target = info;
  const label = $('small', d.ghost);
  if (!info) { d.hot = null; label.textContent = 'Drop on a day'; return; }
  if (info.hit.dataset.grid) {
    const line = document.createElement('div');
    line.className = 'drop-line';
    line.style.top = `${minutes(info.time) / 60 * hourPx()}px`;
    info.hit.append(line);
  } else {
    info.hit.classList.add('drop-hot');
    d.hot = info.hit;
  }
  label.textContent = `${niceDate(info.date)} · ${time12(info.time)}`;
}
function endDragVisuals(d) {
  clearTimeout(d.timer);
  cancelAnimationFrame(d.raf);
  d.ghost?.remove();
  d.hot?.classList.remove('drop-hot');
  $('.drop-line')?.remove();
  d.el.classList.remove('dragging-src');
  document.body.classList.remove('is-dragging');
  $('#holder').replaceChildren();
  if (d.active) setTimeout(() => { suppressClick = false; }, 60);
  drag = null;
}
function cancelDrag() {
  const d = drag;
  endDragVisuals(d);
}
async function finishDrag() {
  const d = drag;
  const info = d.target;
  endDragVisuals(d);
  if (!info) return;
  const to = `${info.date} ${info.time}`;
  if (to === d.e.start) return;
  gust(16, d.px >= d.x ? 1 : -1);
  blowLeaves(3, d.px >= d.x ? 1 : -1, d.px, d.py);
  if (d.e.repeat) {
    const scope = await chooseScope(d.e, to);
    if (scope) await moveTask(d.e, to, scope);
    else await load(true);
  } else {
    await moveTask(d.e, to, 'this');
  }
}

/* ---------- editor ---------- */
let ed = null;
const TYPES = [['health', '❤️ Health'], ['house', '🏠 House'], ['work', '💼 Work'], ['events', '🎉 Events'], ['other', '🔔 Other']];
async function openEditor(ref) {
  try {
    let t;
    if (ref.isNew && !S.dash.can_edit) return;
    if (ref.isNew) t = { id: null, title: ref.title || '', notes: '', due_at: ref.due_at ?? null, status: 'open', repeat: null, category: 'other', history: [], counts: {}, upcoming: [] };
    else t = await api(`/tasks/${ref.task_id}`);
    ed = { task: t, occ: ref.isNew ? null : ref, repDirty: false, rep: repeatState(t) };
    renderEditor();
    $('#editor').showModal();
    if (ref.isNew) $('#ed-title').focus();
    else $('#editor').focus();
  } catch (e) { toast(e.message, { bad: true }); }
}
function repeatState(t) {
  const r = parseRule(t.repeat);
  const due = t.due_at ? dateOf(t.due_at) : null;
  if (t.repeat && !r) return { freq: 'CUSTOM', interval: 1, days: [], last: false };
  if (!r) return { freq: 'NONE', interval: 1, days: due ? [WD[dow(due)]] : [], last: false };
  return { freq: r.freq, interval: r.interval, days: r.byday.length ? r.byday : due ? [WD[dow(due)]] : [], last: r.bymonthday === -1 };
}
function outcomeIcon(o) { return { done: ['check', '--c-done'], skipped: ['skip', '--c-skipped'], missed: ['miss', '--c-missed'] }[o]; }
function renderEditor() {
  const { task: t, occ } = ed;
  const due = t.due_at;
  const recurring = !!t.repeat;
  const occState = occ?.kind === 'history' ? occ : null;
  const isProjected = occ?.kind === 'projected';
  let callout = '';
  if (occState) {
    const label = catInfo(occ.state).label;
    callout = `<div class="callout" style="--c:var(${catInfo(occ.state).color})">
      <svg class="i" style="color:var(--c)" aria-hidden="true"><use href="#i-${catInfo(occ.state).ico}"/></svg>
      <div><b>${esc(whenText(occ.start))}: ${label}</b><br>This is a past occurrence.${S.dash.can_edit ? ' Correct the record here, or use the fields below to edit the task.' : ''}
      <div class="acts" style="margin-top:9px">
        ${['done', 'skipped', 'missed'].map(o => `<button type="button" class="btn ${o === occ.state ? 'primary' : 'ghost'}" data-hist-set="${o}">${catInfo(o).label}</button>`).join('')}
      </div><button type="button" class="btn quiet" style="margin-top:4px" data-hist-del>Remove this record</button></div></div>`;
  } else if (isProjected) {
    callout = `<div class="callout">${icon('repeat')}<div><b>${esc(whenText(occ.start))}</b> is a future occurrence. The next one due is ${esc(whenText(due))}.</div></div>`;
  } else if (t.id && t.status === 'open' && due && due < S.now) {
    callout = `<div class="callout">${icon('alert')}<div><b>Overdue</b> since ${esc(whenText(due))}.</div></div>`;
  }
  // Completing always acts on the current occurrence, so it would be misleading beside a different one.
  const canComplete = t.id && t.status === 'open' && (!recurring || parseRule(t.repeat)) && !occState && !isProjected;
  const hist = t.history?.length ? `<div class="field"><span class="lbl">History</span>
      <div class="stat3">${['done', 'skipped', 'missed'].map(o => `<span><b>${t.counts[o] || 0}</b>${o}</span>`).join('')}</div>
      ${t.history.map(h => { const [ic, c] = outcomeIcon(h.outcome); return `<div class="histrow"><span class="glyph" style="--c:var(${c})">${icon(ic)}</span><span class="when">${esc(whenText(h.due_at))}</span><span>${h.outcome}</span></div>`; }).join('')}
    </div>` : '';
  $('#editor').innerHTML = `<form id="ed-form" method="dialog" style="display:contents" novalidate>
    <div class="ed-head">
      <textarea id="ed-title" dir="auto" class="ed-title" rows="1" placeholder="Task name" aria-label="Task name" maxlength="500">${esc(t.title)}</textarea>
      <button type="button" class="icon-btn" data-ed="close" aria-label="Close">${icon('x')}</button>
    </div>
    <div class="ed-body">
      ${callout}
      ${canComplete ? `<div class="acts">
        <button type="button" class="btn ghost" data-ed="done">${icon('check')}${recurring ? 'Done, go to next' : 'Mark done'}</button>
        ${recurring ? `<button type="button" class="btn ghost" data-ed="skip">${icon('skip')}Skip this one</button>` : ''}
      </div>` : ''}
      ${t.id && t.status === 'done' ? `<div class="callout" style="--c:var(--c-done)"><svg class="i" style="color:var(--c)" aria-hidden="true"><use href="#i-check"/></svg><div><b>Completed.</b> <button type="button" class="btn quiet" data-ed="reopen" style="height:26px">Reopen</button></div></div>` : ''}
      <div class="two-t">
        <div class="field"><label for="ed-date">${recurring ? 'Next due' : 'Date'}</label><input type="date" id="ed-date" value="${due ? dateOf(due) : ''}"></div>
        <div class="field"><label for="ed-time">Time</label><input type="time" id="ed-time" value="${due ? timeOf(due) : '09:00'}"></div>
        ${recurring ? '<span></span>' : `<button type="button" class="icon-btn" data-ed="clear-date" aria-label="Remove the date" title="Remove the date">${icon('x')}</button>`}
      </div>
      <div class="field" id="rep-field"></div>
      <div class="field"><label for="ed-type">Type</label><select id="ed-type">${TYPES.map(([v, l]) => `<option value="${v}" ${v === t.category ? 'selected' : ''}>${l}</option>`).join('')}</select></div>
      <div class="field"><label for="ed-notes">Notes</label><textarea id="ed-notes" dir="auto" rows="5" placeholder="Add notes">${esc(t.notes || '')}</textarea></div>
      ${hist}
      ${t.id ? `<p class="meta">Created ${esc(whenText(t.created_at))}<br>Updated ${esc(whenText(t.updated_at))}</p>` : ''}
      <p class="err" id="ed-err" role="alert" hidden></p>
    </div>
    <div class="ed-foot">
      ${t.id ? `<button type="button" class="btn danger" data-ed="delete">${icon('trash')}Delete</button>` : ''}
      <span class="spacer"></span>
      <button type="button" class="btn quiet" data-ed="close">Cancel</button>
      <button type="submit" class="btn primary">${t.id ? 'Save' : 'Add task'}</button>
    </div></form>`;
  renderRepeat();
  if (!S.dash.can_edit) $$('input,select,textarea,.wd button', $('#editor')).forEach(x => { x.disabled = true; });
}
function renderRepeat() {
  const r = ed.rep;
  const f = r.freq;
  const opts = [['NONE', 'Does not repeat'], ['DAILY', 'Daily'], ['WEEKLY', 'Weekly'], ['MONTHLY', 'Monthly'], ['YEARLY', 'Yearly']];
  if (f === 'CUSTOM') opts.push(['CUSTOM', 'Custom rule (kept as is)']);
  const unit = { DAILY: 'day', WEEKLY: 'week', MONTHLY: 'month', YEARLY: 'year' }[f];
  const showLast = f === 'MONTHLY' || f === 'YEARLY';
  const dayWords = [['SU', 'S'], ['MO', 'M'], ['TU', 'T'], ['WE', 'W'], ['TH', 'T'], ['FR', 'F'], ['SA', 'S']];
  $('#rep-field').innerHTML = `<label for="ed-freq">Repeat</label><div class="rep-box">
    <select id="ed-freq">${opts.map(([v, l]) => `<option value="${v}" ${v === f ? 'selected' : ''}>${l}</option>`).join('')}</select>
    ${unit ? `<div class="every"><span>Every</span><input type="number" id="ed-int" min="1" max="999" value="${r.interval}" aria-label="Repeat interval"><span>${unit}${r.interval > 1 ? 's' : ''}</span></div>` : ''}
    ${f === 'WEEKLY' ? `<div class="wd" role="group" aria-label="Days of the week">${dayWords.map(([c, l]) => `<button type="button" data-wd="${c}" aria-pressed="${r.days.includes(c)}" aria-label="${WD_LONG[c]}">${l}</button>`).join('')}</div>` : ''}
    ${showLast ? `<label class="check"><input type="checkbox" id="ed-last" ${r.last ? 'checked' : ''}> On the last day of the month</label>` : ''}
    ${ed.repDirty || !ed.task.repeat ? '' : `<p class="meta">${esc(describeRule(ed.task.repeat))}</p>`}
  </div>`;
}
function buildRule(dateIso, hm) {
  const r = ed.rep;
  const [h, m] = hm.split(':').map(Number);
  const parts = [`FREQ=${r.freq}`, `INTERVAL=${Math.max(1, r.interval | 0)}`];
  const [, mon, day] = dateIso.split('-').map(Number);
  const md = r.last ? -1 : day;
  if (r.freq === 'YEARLY') parts.push(`BYMONTH=${mon}`, `BYMONTHDAY=${md}`);
  if (r.freq === 'MONTHLY') parts.push(`BYMONTHDAY=${md}`);
  if (r.freq === 'WEEKLY') {
    const order = ['MO', 'TU', 'WE', 'TH', 'FR', 'SA', 'SU'];
    const days = r.days.length ? r.days : [WD[dow(dateIso)]];
    parts.push(`BYDAY=${order.filter(d => days.includes(d)).join(',')}`);
  }
  parts.push(`BYHOUR=${h}`, `BYMINUTE=${m}`, `DTSTART=${dateIso}`);
  return parts.join(';');
}
function edErr(msg) { const e = $('#ed-err'); e.textContent = msg; e.hidden = !msg; if (msg) e.scrollIntoView({ block: 'nearest' }); }
/* The first occurrence on or after the date must be the date itself, or the rule and
   due_at would disagree; e.g. a Mon/Wed rule with a Tuesday date. */
function ruleIncludes(dateIso) {
  const r = ed.rep;
  return r.freq !== 'WEEKLY' || !r.days.length || r.days.includes(WD[dow(dateIso)]);
}
async function saveEditor() {
  const t = ed.task;
  const title = $('#ed-title').value.trim();
  if (!title) { edErr('Give the task a name.'); $('#ed-title').focus(); return; }
  const date = $('#ed-date').value, time = $('#ed-time').value || '09:00';
  const due = date ? `${date} ${time}` : null;
  const notes = $('#ed-notes').value;
  const category = $('#ed-type').value;
  const wantsRepeat = ed.rep.freq !== 'NONE' && ed.rep.freq !== 'CUSTOM';
  if (wantsRepeat && !date) { edErr('A repeating task needs a date to start from.'); return; }
  if (ed.repDirty && wantsRepeat && !ruleIncludes(date)) { edErr(`${niceDate(date)} isn't one of the selected days. Change the date or the days.`); return; }
  const repeat = !ed.repDirty ? undefined : ed.rep.freq === 'NONE' ? null : wantsRepeat ? buildRule(date, time) : undefined;

  if (!t.id) {
    const created = await write(() => api('/tasks', { method: 'POST', body: { title, notes: notes || null, due_at: due, repeat: repeat ?? null, category } }));
    if (!created) return;
    $('#editor').close();
    await load(true);
    toast(`Added "${shorten(title)}".`, { undo: async () => { await write(() => api(`/tasks/${created.id}`, { method: 'DELETE' })); await load(true); } });
    if (due) revealDate(dateOf(due));
    return;
  }
  const patch = {};
  if (title !== t.title) patch.title = title;
  if ((notes || null) !== (t.notes || null)) patch.notes = notes || null;
  if (category !== t.category) patch.category = category;
  const dueChanged = due !== t.due_at;
  if (repeat !== undefined) { patch.repeat = repeat; patch.due_at = due; }
  else if (dueChanged && !t.repeat) patch.due_at = due;

  // Changing the time of a recurring task is ambiguous, so ask, same as when dragging.
  let scope = null;
  if (dueChanged && t.repeat && repeat === undefined) {
    if (!due) { edErr('A repeating task needs a date. Set Repeat to "Does not repeat" first.'); return; }
    if (parseRule(t.repeat)) {
      scope = await chooseScope({ kind: 'next', title, repeat: t.repeat, start: t.due_at }, due);
      if (!scope) return;
    } else scope = 'this';
  }
  const ok = await write(async () => {
    if (Object.keys(patch).length) await api(`/tasks/${t.id}`, { method: 'PATCH', body: patch });
    if (scope) await api(`/tasks/${t.id}/move`, { method: 'POST', body: { from: t.due_at, to: due, scope } });
    return true;
  });
  if (!ok) return;
  $('#editor').close();
  await load(true);
  if (Object.keys(patch).length || scope) toast('Saved.', {
    undo: async () => {
      await write(async () => {
        await api(`/tasks/${t.id}`, { method: 'PATCH', body: { title: t.title, notes: t.notes, due_at: t.due_at, repeat: t.repeat, status: t.status, category: t.category } });
        toast('Change undone.');
      });
      await load(true);
    },
  });
}
const revealDate = d => { const [f, to] = range(); if (d < f || d > to) goto(d); else if (isPhone()) { S.selected = d; renderCal(); } };

async function deleteFromEditor() {
  const t = ed.task;
  const dlg = $('#choose');
  const go = await new Promise(res => {
    const h = t.history?.length ? ` Its history of ${Object.values(t.counts).reduce((a, b) => a + b, 0)} past occurrences goes with it.` : '';
    dlg.innerHTML = `<div class="modal-pad"><h3>Delete this task?</h3><p><b>${esc(t.title)}</b> will be permanently removed from the database.${h} This can't be undone.</p>
      <div class="acts"><button class="btn ghost" data-yes="">Keep it</button><button class="btn primary" data-yes="1" style="background:var(--c-overdue);color:#fff">Delete</button></div></div>`;
    dlg.onclick = e => { const b = e.target.closest('[data-yes]'); if (b) { dlg.close(); res(!!b.dataset.yes); } };
    dlg.onclose = () => res(false);
    dlg.showModal();
  });
  if (!go) return;
  const ok = await write(() => api(`/tasks/${t.id}`, { method: 'DELETE' }).then(() => true));
  if (!ok) return;
  $('#editor').close();
  await load(true);
  toast(`Deleted "${shorten(t.title)}".`);
}

document.addEventListener('input', ev => {
  if (!ed || !ev.target.closest('#editor')) return;
  if (ev.target.id === 'ed-int') { ed.rep.interval = Math.max(1, +ev.target.value || 1); ed.repDirty = true; const u = ev.target.nextElementSibling; if (u) u.textContent = u.textContent.replace(/s$/, '') + (ed.rep.interval > 1 ? 's' : ''); }
  if (ev.target.id === 'ed-title') edErr('');
});
document.addEventListener('change', ev => {
  if (!ed || !ev.target.closest('#editor')) return;
  if (ev.target.id === 'ed-freq') {
    ed.rep.freq = ev.target.value; ed.repDirty = true;
    const d = $('#ed-date').value;
    if (ed.rep.freq !== 'NONE' && !d) $('#ed-date').value = S.today;
    // A rule that's already weekly keeps its days; otherwise start from the date in the form.
    if (ed.rep.freq === 'WEEKLY' && parseRule(ed.task.repeat)?.freq !== 'WEEKLY') ed.rep.days = [WD[dow($('#ed-date').value)]];
    renderRepeat();
  }
  // While building a new weekly rule with a single day, that day follows the date.
  if (ev.target.id === 'ed-date' && ev.target.value && ed.repDirty && ed.rep.freq === 'WEEKLY' && ed.rep.days.length === 1) {
    ed.rep.days = [WD[dow(ev.target.value)]];
    renderRepeat();
  }
  if (ev.target.id === 'ed-last') { ed.rep.last = ev.target.checked; ed.repDirty = true; }
});
document.addEventListener('submit', ev => {
  if (ev.target.id === 'ed-form') { ev.preventDefault(); saveEditor(); }
});
async function editorAction(a, btn) {
  const t = ed.task;
  if (a === 'close') { $('#editor').close(); return; }
  if (a === 'clear-date') { $('#ed-date').value = ''; return; }
  if (a === 'delete') return deleteFromEditor();
  if (a === 'done' || a === 'skip') {
    const res = await write(() => api(`/tasks/${t.id}/complete`, { method: 'POST', body: { due_at: t.due_at, outcome: a === 'done' ? 'done' : 'skipped' } }));
    if (!res) return;
    if (a === 'done') celebrate(res.before.due_at < S.now);
    $('#editor').close();
    await load(true);
    const next = res.after.repeat ? ` Next: ${niceDate(dateOf(res.after.due_at))}.` : '';
    toast(`${a === 'done' ? 'Done' : 'Skipped'}: ${shorten(t.title)}.${next}`, { undo: () => undoChange(res.before, { historyDue: res.before.repeat ? res.before.due_at : null }) });
  }
  if (a === 'reopen') {
    const ok = await write(() => api(`/tasks/${t.id}`, { method: 'PATCH', body: { status: 'open' } }));
    if (!ok) return;
    $('#editor').close();
    await load(true);
    toast(`Reopened "${shorten(t.title)}".`);
  }
}
/* Esc and tapping outside are easy to do by accident, so they won't throw away typing.
   The Cancel and X buttons still close straight away, since those are deliberate. */
function editorDirty() {
  const t = ed.task;
  return $('#ed-title').value.trim() !== t.title.trim()
    || $('#ed-notes').value !== (t.notes || '')
    || $('#ed-type').value !== t.category
    || $('#ed-date').value !== (t.due_at ? dateOf(t.due_at) : '')
    || (t.due_at && $('#ed-time').value !== timeOf(t.due_at))
    || ed.repDirty;
}
function softCloseEditor() {
  const isBlankNew = !ed.task.id && !$('#ed-title').value.trim() && !$('#ed-notes').value;
  if (isBlankNew || !editorDirty()) $('#editor').close();
  else edErr('You have unsaved changes. Save them, or choose Cancel to discard them.');
}
$('#editor').addEventListener('cancel', ev => { ev.preventDefault(); softCloseEditor(); });
$('#editor').addEventListener('click', async ev => {
  if (ev.target === ev.currentTarget) { softCloseEditor(); return; }
  const a = ev.target.closest('[data-ed]');
  if (a) return editorAction(a.dataset.ed, a);
  const wd = ev.target.closest('[data-wd]');
  if (wd) {
    const c = wd.dataset.wd, days = ed.rep.days;
    ed.rep.days = days.includes(c) ? days.filter(d => d !== c) : [...days, c];
    ed.repDirty = true;
    wd.setAttribute('aria-pressed', ed.rep.days.includes(c));
    return;
  }
  const hs = ev.target.closest('[data-hist-set]');
  if (hs) {
    const o = hs.dataset.histSet, occ = ed.occ;
    if (o === occ.state) return;
    const ok = await write(() => api(`/tasks/${occ.task_id}/history`, { method: 'PUT', body: { due_at: occ.start, outcome: o } }).then(() => true));
    if (!ok) return;
    const prev = occ.state;
    await load(true);
    ed.occ = { ...occ, state: o };
    ed.task = await api(`/tasks/${occ.task_id}`);
    // Keep unsaved typing; re-rendering would otherwise lose it.
    const [ti, no, ty] = [$('#ed-title').value, $('#ed-notes').value, $('#ed-type').value];
    renderEditor();
    $('#ed-title').value = ti; $('#ed-notes').value = no; $('#ed-type').value = ty;
    toast(`Marked as ${o}.`, { undo: async () => { await write(() => api(`/tasks/${occ.task_id}/history`, { method: 'PUT', body: { due_at: occ.start, outcome: prev } })); await load(true); } });
    return;
  }
  if (ev.target.closest('[data-hist-del]')) {
    const occ = ed.occ;
    const ok = await write(() => api(`/tasks/${occ.task_id}/history?due_at=${encodeURIComponent(occ.start)}`, { method: 'DELETE' }).then(() => true));
    if (!ok) return;
    $('#editor').close();
    await load(true);
    toast('Record removed.');
  }
});
$('#editor').addEventListener('keydown', ev => {
  if ((ev.metaKey || ev.ctrlKey) && ev.key === 'Enter') { ev.preventDefault(); saveEditor(); }
  if (ev.target.id === 'ed-title' && ev.key === 'Enter') { ev.preventDefault(); saveEditor(); }
});

/* ---------- day list dialog ---------- */
function openDay(d) {
  const dlg = $('#daypop');
  const evs = dayEvents(d);
  dlg.innerHTML = `<div class="daypop-head"><h3>${fmt(d, { weekday: 'long', month: 'long', day: 'numeric' })}</h3>
    <div><button class="icon-btn" data-new="${d}" aria-label="Add a task on this day">${icon('plus')}</button><button class="icon-btn" data-close aria-label="Close">${icon('x')}</button></div></div>
    <div class="daypop-list">${evs.map(e => row(e)).join('') || '<p class="empty">Nothing here.</p>'}</div>`;
  dlg.dataset.day = d;
  dlg.showModal();
}

/* ---------- search ---------- */
function openSearch() {
  const dlg = $('#palette');
  dlg.innerHTML = `<input id="pal-q" placeholder="Search titles and notes" aria-label="Search tasks" autocomplete="off"><div class="results" id="pal-r"><p class="empty">Type to search all tasks.</p></div>`;
  dlg.showModal();
  let timer, token = 0;
  $('#pal-q').addEventListener('input', ev => {
    clearTimeout(timer);
    const q = ev.target.value;
    timer = setTimeout(async () => {
      const t = ++token;
      try {
        const rows = await api(`/search?q=${encodeURIComponent(q)}`);
        if (t !== token || !dlg.open) return;
        $('#pal-r').innerHTML = rows.length
          ? rows.map(e => row(e, { showTime: false, sub: e.start ? whenText(e.start) : 'No date' })).join('')
          : `<p class="empty">${q.trim() ? 'No tasks match.' : 'Type to search all tasks.'}</p>`;
      } catch (e) { $('#pal-r').innerHTML = `<p class="empty">${esc(e.message)}</p>`; }
    }, 120);
  });
}

/* ---------- click routing ---------- */
function setTheme(t) {
  document.documentElement.dataset.theme = t;
  paintBrowserChrome();
  store('sky', t);
}
const closeUpcoming = () => $('#upcoming').classList.remove('open');
document.addEventListener('click', ev => {
  if (suppressClick) { ev.preventDefault(); ev.stopPropagation(); return; }
  const t = ev.target;

  const tick = t.closest('[data-tick]');
  if (tick) { const e = S.index.get(tick.dataset.tick); if (e) {
    // Fast clicks can land here again before the list updates, so take it out of play now.
    tick.closest('.row,.alert-card')?.classList.add('pending');
    if ($('#daypop').open) $('#daypop').close();
    completeEvent(e);
  } return; }

  const ack = t.closest('[data-ack]')?.dataset.ack;
  if (ack) return setAlerts([ack], 'ack', `Dismissed "${titleOfKey(ack)}".`);
  const snooze = t.closest('[data-snooze]')?.dataset.snooze;
  if (snooze) return setAlerts([snooze], addMinutes(S.now, SNOOZE_MIN), `Snoozed "${titleOfKey(snooze)}" for ${SNOOZE_MIN} minutes.`);
  if (t.closest('[data-ack-all]')) {
    const keys = alertBuckets().active.map(e => e.key);
    return setAlerts(keys, 'ack', `Dismissed ${keys.length} reminders.`);
  }

  const evEl = t.closest('[data-ev]');
  if (evEl) {
    const e = S.index.get(evEl.dataset.ev);
    if (!e) return;
    for (const id of ['#palette', '#daypop', '#alertdlg']) if ($(id).open) $(id).close();
    closeUpcoming();
    openEditor(e);
    return;
  }
  const act = t.closest('[data-act]')?.dataset.act;
  if (act) return handleAct(act);

  const view = t.closest('[data-view]')?.dataset.view;
  if (view) {
    closeUpcoming();
    setViewState(view);
    if (view === 'agenda' || view === 'week') S.anchor = S.today && S.anchor.slice(0, 7) === S.today.slice(0, 7) ? S.today : S.anchor;
    navRender();
    return;
  }
  const g = t.closest('[data-goto]')?.dataset.goto;
  if (g) return goto(g, undefined);
  const gd = t.closest('[data-goto-day]')?.dataset.gotoDay;
  if (gd) return goto(gd, 'day');
  const more = t.closest('[data-more]')?.dataset.more;
  if (more) return openDay(more);
  const sel = t.closest('[data-select]')?.dataset.select;
  if (sel) {
    if (sel.slice(0, 7) !== S.anchor.slice(0, 7)) return goto(sel);
    S.selected = sel;
    renderCal();
    return;
  }
  if (t.closest('[data-close]')) { t.closest('dialog').close(); return; }
  if (t.matches('dialog.modal')) { t.close(); return; }

  const newEl = t.closest('[data-new]');
  if (newEl) {
    if ($('#daypop').open) $('#daypop').close();
    openEditor({ isNew: true, due_at: `${newEl.dataset.new} 09:00` });
    return;
  }
  const col = t.closest('.tg-col');
  if (col) {
    const r = col.getBoundingClientRect();
    const m = Math.min(1425, Math.max(0, Math.floor((ev.clientY - r.top) / hourPx() * 4) * 15));
    openEditor({ isNew: true, due_at: `${col.dataset.drop} ${pad(Math.floor(m / 60))}:${pad(m % 60)}` });
  }
}, true);
document.addEventListener('keydown', ev => {
  const row = ev.target.closest?.('div[data-ev]');
  if (row && ev.target === row && (ev.key === 'Enter' || ev.key === ' ')) { ev.preventDefault(); row.click(); return; }
  if ($('dialog[open]') || ev.target.closest?.('input,textarea,select') || ev.metaKey || ev.ctrlKey || ev.altKey) return;
  const views = { m: 'month', w: 'week', d: 'day', a: 'agenda' };
  if (views[ev.key]) { setViewState(views[ev.key]); navRender(); }
  else if (ev.key === 'ArrowLeft') step(-1);
  else if (ev.key === 'ArrowRight') step(1);
  else if (ev.key === 't') goto(S.today);
  else if (ev.key === 'n') { ev.preventDefault(); handleAct('new'); }
  else if (ev.key === '/') { ev.preventDefault(); openSearch(); }
});
function handleAct(a) {
  switch (a) {
    case 'prev': return step(-1);
    case 'next': return step(1);
    case 'today': return goto(S.today);
    case 'go-today': return goto(S.today);
    case 'theme': {
      // The sun or moon sets behind the hills while the other one rises.
      const sky = $('#sky');
      sky.classList.remove('orb-swap'); void sky.offsetWidth; sky.classList.add('orb-swap');
      return setTheme(document.documentElement.dataset.theme === 'dark' ? 'light' : 'dark');
    }
    case 'search': return openSearch();
    case 'alerts': $('#alertdlg').showModal(); renderAlerts(); return;
    case 'upcoming': $('#upcoming').classList.add('open'); return;
    case 'close-upcoming': return closeUpcoming();
    case 'new': {
      const base = S.view === 'month' && isPhone() ? S.selected : (S.anchor >= (S.today || '') ? (S.view === 'month' ? (S.anchor.slice(0, 7) === S.today.slice(0, 7) ? S.today : monthStart(S.anchor)) : S.anchor) : S.today);
      return openEditor({ isNew: true, due_at: `${base || S.today} 09:00` });
    }
    case 'mini-prev': miniMonth = addMonths(monthStart(miniMonth || S.anchor), -1); return renderMini();
    case 'mini-next': miniMonth = addMonths(monthStart(miniMonth || S.anchor), 1); return renderMini();
    case 'ag-more': return moreAgenda();
  }
}

/* ---------- swipe to change period on phones ---------- */
let swipe = null;
$('#cal').addEventListener('touchstart', ev => {
  swipe = ev.touches.length === 1 ? { x: ev.touches[0].clientX, y: ev.touches[0].clientY } : null;
}, { passive: true });
$('#cal').addEventListener('touchend', ev => {
  if (!swipe || drag) { swipe = null; return; }
  const c = ev.changedTouches[0], dx = c.clientX - swipe.x, dy = c.clientY - swipe.y;
  swipe = null;
  if (S.view !== 'agenda' && Math.abs(dx) > 70 && Math.abs(dx) > Math.abs(dy) * 2) step(dx < 0 ? 1 : -1);
}, { passive: true });

/* ---------- lifecycle ---------- */
let resizeTimer, wasPhone = isPhone();
addEventListener('resize', () => {
  clearTimeout(resizeTimer);
  resizeTimer = setTimeout(() => {
    if (!S.dash) return;
    const phone = isPhone();
    if (phone !== wasPhone) { wasPhone = phone; load(true); }
    else if (!drag) { S.index.clear(); renderUpcoming(); renderCal(); }
  }, 120);
});
// The todo app may write to this database too, so keep up with it. This also runs in
// background tabs (browsers slow timers there to about once a minute) so the tab's
// reminder count stays right. With a dialog open or a drag under way, redrawing the
// calendar would get in the way, so only the reminders update.
const idle = () => !drag && !$('dialog[open]');
/* The server says when the database changes, from here or anywhere else, so the page is
   current within a moment. The 30-second timer still moves "now" along. */
let stale = false;
const refresh = () => { if (idle()) { stale = false; load(); } else { stale = true; checkReminders(); } };
document.addEventListener('close', () => setTimeout(() => { if (stale) refresh(); }), true);
function listen() {
  const es = new EventSource('/events');
  es.onmessage = refresh;
  // A newer page has been deployed: load it. Remembering the attempt means a stale
  // cache can't cause a reload loop.
  es.addEventListener('version', ev => {
    if (ev.data === document.documentElement.dataset.version) return;
    try {
      if (sessionStorage.getItem('reloaded') === ev.data) return;
      sessionStorage.setItem('reloaded', ev.data);
    } catch { return; }
    location.reload();
  });
}
async function checkReminders() {
  try {
    const d = await api('/dashboard');
    S.dash = { ...S.dash, outstanding: d.outstanding };
    S.now = d.now;
    pruneAlerts();
    renderAlerts();
  } catch { /* the next tick tries again */ }
}
setInterval(() => { idle() ? load() : checkReminders(); }, 30000);
addEventListener('focus', () => { if (idle()) load(); });
document.addEventListener('visibilitychange', () => { if (idle() && !document.hidden) load(); });
document.addEventListener('animationend', ev => { if (ev.animationName === 'strike-flash') $('#sky').classList.remove('strike'); });

(async function init() {
  setTheme(stored('sky', 'light'));
  const dash = await api('/dashboard').catch(() => null);
  S.today = dash?.today || toIso(new Date(Date.now() - new Date().getTimezoneOffset() * 6e4));
  S.now = dash?.now || `${S.today} 00:00`;
  S.anchor = S.today;
  S.selected = S.today;
  await load(true);
  listen();
})();
