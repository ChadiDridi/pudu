// Shared by the pages: requests, time ranges and values.

import { compact, h, num } from './charts.js';

/** Who is logged in. Without users, that is everybody. */
export const me = { on: false, sso: null, user: null };

/** Whether they may do something, see `door.rs`. */
export const may = (what) => !me.on || !!me.user?.can[what];

export async function api(method, path, body, type = 'application/json') {
  const r = await fetch(path, {
    method,
    // Without this, a browser would show its own window to log in.
    headers: { 'X-Pudu-Ui': '1', ...(body !== undefined && { 'Content-Type': type }) },
    body: body === undefined ? undefined : typeof body === 'string' ? body : JSON.stringify(body),
  });
  const text = await r.text();
  let v = text;
  try { v = JSON.parse(text); } catch { /* plain text answers */ }
  if (r.status === 401 && path !== '/_pudu/login') dispatchEvent(new Event('logged-out'));
  if (!r.ok) throw new Error(v?.error?.reason || `${r.status} ${text.slice(0, 200)}`);
  return v;
}

export const enc = encodeURIComponent;
export const idx = (i) => enc(i).replaceAll('%2C', ',').replaceAll('%2A', '*');
export const big = (v) => (Math.abs(v) < 1e6 ? num(v) : compact(v));

/** `x.keyword` is only a technical name of `x`. */
export const plain = (f) => f.replace(/\.keyword$/, '');

export const bytes = (b) => {
  let v = b;
  for (const u of ['B', 'KB', 'MB', 'GB']) {
    if (Math.abs(v) < 1024) return `${Math.abs(v) < 10 && u !== 'B' ? v.toFixed(1) : Math.round(v)} ${u}`;
    v /= 1024;
  }
  return `${v.toFixed(1)} TB`;
};

/** How a value is written. */
export function writer({ format, prefix = '', suffix = '' }) {
  const other = { percent: (v) => `${(v * 100 + 0).toLocaleString('en', { maximumFractionDigits: 2 })} %`, bytes }[format] || big;
  return (v) => (typeof v === 'string' ? v : v === null || v === undefined || Number.isNaN(v) ? '–' : prefix + other(v) + suffix);
}

// ---- Time ranges -----------------------------------------------------------

export const UNITS = { ms: 1, s: 1e3, m: 6e4, h: 36e5, d: 864e5, w: 6048e5, M: 2592e6, q: 7776e6, y: 31536e6 };

/** The length of `5m` in milliseconds. */
export function span(x) {
  const m = /^(\d+)(ms|[smhdwMqy])$/.exec(x);
  return m ? Number(m[1]) * UNITS[m[2]] : 0;
}

/** Moves a time by `1w`, or back by it. Months and years follow the calendar. */
export function move(t, by, back) {
  const m = /^(\d+)([smhdwMqy])$/.exec(by);
  if (!m) return t;
  const n = Number(m[1]) * (back ? -1 : 1);
  if (!'Mqy'.includes(m[2])) return t + n * UNITS[m[2]];
  const d = new Date(t);
  d.setMonth(d.getMonth() + n * { M: 1, q: 3, y: 12 }[m[2]]);
  return +d;
}

export function rangeOf(p) {
  if (p.from === undefined) return { from: 'now-24h', to: 'now' };
  return { from: p.from, to: p.to || 'now' };
}

/** `now-1d/d` and the like, or a number of milliseconds. */
export function ms(x, end) {
  const m = /^now((?:[-+]\d+[smhdwMqy])*)(?:\/([smhdwMqy]))?$/.exec(x);
  if (!m) return /^\d+$/.test(x) ? Number(x) : +new Date(x);
  let t = Date.now();
  for (const [, sign, by] of m[1].matchAll(/([-+])(\d+[smhdwMqy])/g)) t = move(t, by, sign === '-');
  if (!m[2]) return t;
  const d = new Date(t);
  const from = ['y', 'q', 'M', 'w', 'd', 'h', 'm', 's'].indexOf(m[2]);
  if (from <= 7) d.setMilliseconds(0);
  if (from <= 6) d.setSeconds(0);
  if (from <= 5) d.setMinutes(0);
  if (from <= 4) d.setHours(0);
  if (m[2] === 'w') d.setDate(d.getDate() - (d.getDay() + 6) % 7);
  if (from <= 2) d.setDate(1);
  if (m[2] === 'q') d.setMonth(d.getMonth() - d.getMonth() % 3);
  if (m[2] === 'y') d.setMonth(0);
  return end ? move(+d, `1${m[2]}`) - 1 : +d;
}

export function timeFilter(r, field = '@timestamp') {
  if (!r.from || !field) return [];
  const v = (x) => (/^\d+$/.test(x) ? Number(x) : x);
  return [{ range: { [field]: { gte: v(r.from), lte: v(r.to) } } }];
}

const STEPS = [1e3, 5e3, 1e4, 3e4, 6e4, 3e5, 6e5, 18e5, 36e5, 108e5, 432e5, 864e5, 6048e5, 2592e6];

export function stepFor(from, to, buckets = 60) {
  return STEPS.find((x) => (to - from) / x <= buckets) || 31536e6;
}

// ---- Documents -------------------------------------------------------------

export function flat(o, pre = '', out = []) {
  for (const [k, v] of Object.entries(o)) {
    if (v && typeof v === 'object' && !Array.isArray(v)) flat(v, `${pre}${k}.`, out);
    else out.push([pre + k, v]);
  }
  return out;
}

/** The values of a field, also those inside lists of objects. */
export function pick(o, path) {
  if (o === null || o === undefined) return [];
  if (Array.isArray(o)) return o.flatMap((x) => pick(x, path));
  if (!path) return [o];
  if (typeof o !== 'object') return [];
  // Names may contain dots.
  return Object.keys(o).flatMap((k) => (k === path ? pick(o[k], '') : path.startsWith(`${k}.`) ? pick(o[k], path.slice(k.length + 1)) : []));
}

export const show = (v) => (typeof v === 'string' ? v : Array.isArray(v) && v.every((x) => typeof x !== 'object') ? v.join(', ') : JSON.stringify(v));

// ---- Messages --------------------------------------------------------------

const toastBox = document.getElementById('toast');
let toastTimer;

export function toast(text) {
  toastBox.textContent = text;
  toastBox.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { toastBox.hidden = true; }, 6000);
}

export function guard(f) {
  return async (...a) => {
    try { return await f(...a); } catch (e) { toast(e.message); }
  };
}

// ---- Forms -----------------------------------------------------------------

export const text = (v, o = {}) => h('input', { value: v ?? '', spellcheck: 'false', ...o });

/** A dialog with a form. `rows` are pairs of a title and a field. */
export function ask(title, rows, action, done, hint) {
  const dlg = h('dialog', { 'aria-label': title, onclose: () => dlg.remove() }, h('form', { method: 'dialog', onsubmit: guard(async (e) => {
    e.preventDefault();
    go.disabled = true;
    try { await done(); dlg.close(); } finally { go.disabled = false; }
  }) }, h('h2', {}, title), hint && h('p', { class: 'muted' }, hint),
  h('div', { class: 'form' }, rows.map(([t, e], i) => { e.id = `b-${i}`; return [h('label', { for: e.id }, t), e]; })),
  h('div', { class: 'right' }, h('button', { type: 'button', onclick: () => dlg.close() }, 'Cancel'), h('button', { class: 'primary', id: 'b-go' }, action))));
  const go = dlg.querySelector('#b-go');
  document.body.append(dlg);
  dlg.showModal();
  return dlg;
}

// ---- Index patterns and fields ---------------------------------------------

export async function indexNames() {
  const l = await api('GET', '/_resolve/index/*');
  return [...l.indices, ...l.data_streams, ...l.aliases].map((i) => i.name);
}

export function patterns(names) {
  const out = new Set(['*']);
  for (const n of names) {
    const base = n.replace(/[-_.]\d{4}[.\-_]\d{2}([.\-_]\d{2})?.*$|-\d+$/, '');
    if (base !== n) out.add(`${base}-*`);
  }
  names.forEach((n) => out.add(n));
  return [...out];
}

export async function fieldsOf(index) {
  const c = await api('GET', `/${idx(index)}/_field_caps?fields=*`);
  const f = Object.entries(c.fields).map(([name, t]) => ({ name, type: Object.keys(t)[0] }));
  const names = new Set(f.map((x) => x.name));
  // `x.keyword` is how `x` is counted and filtered, not a field of its own.
  for (const x of f) x.agg = x.type !== 'text' ? x.name : names.has(`${x.name}.keyword`) ? `${x.name}.keyword` : null;
  return f.filter((x) => !(x.name.endsWith('.keyword') && names.has(x.name.slice(0, -8)))).sort((a, b) => a.name.localeCompare(b.name));
}
