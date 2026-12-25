import { barList, compact, dataTable, h, hideTip, num, time, timeChart } from './charts.js';

const main = document.getElementById('main');
const toastBox = document.getElementById('toast');
let toastTimer;

function toast(text) {
  toastBox.textContent = text;
  toastBox.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { toastBox.hidden = true; }, 6000);
}

async function api(method, path, body) {
  const r = await fetch(path, {
    method,
    headers: body === undefined ? {} : { 'Content-Type': 'application/json' },
    body: body === undefined ? undefined : typeof body === 'string' ? body : JSON.stringify(body),
  });
  const text = await r.text();
  let v = text;
  try { v = JSON.parse(text); } catch { /* plain text answers */ }
  if (!r.ok) throw new Error(v?.error?.reason || `${r.status} ${text.slice(0, 200)}`);
  return v;
}

const enc = encodeURIComponent;
const big = (v) => (Math.abs(v) < 1e6 ? num(v) : compact(v));
const idx = (i) => enc(i).replaceAll('%2C', ',').replaceAll('%2A', '*');

function guard(f) {
  return async (...a) => {
    try { return await f(...a); } catch (e) { toast(e.message); }
  };
}

// ---- Time ranges -----------------------------------------------------------

const RANGES = [
  ['now-15m', 'Last 15 minutes'], ['now-1h', 'Last hour'], ['now-4h', 'Last 4 hours'], ['now-24h', 'Last 24 hours'],
  ['now-7d', 'Last 7 days'], ['now-30d', 'Last 30 days'], ['now-1y', 'Last year'], ['', 'All time'],
];

function rangeOf(p) {
  if (p.from === undefined) return { from: 'now-24h', to: 'now' };
  return { from: p.from, to: p.to || 'now' };
}

function ms(x) {
  const m = /^now(?:-(\d+)([smhdwMy]))?$/.exec(x);
  if (!m) return Number(x);
  const unit = { s: 1e3, m: 6e4, h: 36e5, d: 864e5, w: 6048e5, M: 2592e6, y: 31536e6 }[m[2]] || 0;
  return Date.now() - Number(m[1] || 0) * unit;
}

function timeFilter(r) {
  if (!r.from) return [];
  const v = (x) => (/^\d+$/.test(x) ? Number(x) : x);
  return [{ range: { '@timestamp': { gte: v(r.from), lte: v(r.to) } } }];
}

const STEPS = [1e3, 5e3, 1e4, 3e4, 6e4, 3e5, 6e5, 18e5, 36e5, 108e5, 432e5, 864e5, 6048e5, 2592e6];

function stepFor(from, to, buckets = 60) {
  return STEPS.find((x) => (to - from) / x <= buckets) || 31536e6;
}

function rangePicker(p, go) {
  const r = rangeOf(p);
  const preset = r.to === 'now' && RANGES.some(([v]) => v === r.from);
  const local = (x) => { const d = new Date(ms(x)); return new Date(d - d.getTimezoneOffset() * 6e4).toISOString().slice(0, 19); };
  const custom = h('span', { hidden: preset },
    h('input', { type: 'datetime-local', step: 1, 'aria-label': 'From', value: r.from ? local(r.from) : '', onchange: (e) => e.target.value && go({ from: String(+new Date(e.target.value)), to: r.to === 'now' ? String(Date.now()) : r.to }) }), ' – ',
    h('input', { type: 'datetime-local', step: 1, 'aria-label': 'To', value: local(r.to), onchange: (e) => e.target.value && go({ from: String(ms(r.from || 'now-1y')), to: String(+new Date(e.target.value)) }) }));
  const sel = h('select', {
    'aria-label': 'Time range',
    onchange: () => { if (sel.value === 'custom') custom.hidden = false; else go({ from: sel.value, to: undefined }); },
  }, RANGES.map(([v, t]) => h('option', { value: v }, t)), h('option', { value: 'custom' }, 'Custom range…'));
  sel.value = preset ? r.from : 'custom';
  return [sel, custom];
}

function refresher(p, go) {
  const sel = h('select', { 'aria-label': 'Refresh', onchange: () => go({ every: sel.value || undefined }) },
    [['', 'No refresh'], ['2', 'Every 2 s'], ['10', 'Every 10 s'], ['60', 'Every minute']].map(([v, t]) => h('option', { value: v }, t)));
  sel.value = p.every || '';
  return sel;
}

// ---- Index patterns and fields ---------------------------------------------

async function indexNames() {
  const l = await api('GET', '/_cat/indices?format=json&bytes=b');
  return l.map((i) => i.index);
}

function patterns(names) {
  const out = new Set(['*']);
  for (const n of names) {
    const base = n.replace(/[-_.]\d{4}[.\-_]\d{2}([.\-_]\d{2})?.*$|-\d+$/, '');
    if (base !== n) out.add(`${base}-*`);
  }
  names.forEach((n) => out.add(n));
  return [...out];
}

async function fieldsOf(index) {
  const c = await api('GET', `/${idx(index)}/_field_caps?fields=*`);
  const f = Object.entries(c.fields).map(([name, t]) => ({ name, type: Object.keys(t)[0] }));
  const names = new Set(f.map((x) => x.name));
  // `x.keyword` is how `x` is counted and filtered, not a field of its own.
  for (const x of f) x.agg = x.type !== 'text' ? x.name : names.has(`${x.name}.keyword`) ? `${x.name}.keyword` : null;
  return f.filter((x) => !(x.name.endsWith('.keyword') && names.has(x.name.slice(0, -8)))).sort((a, b) => a.name.localeCompare(b.name));
}

function indexInput(value, list, go) {
  const id = 'patterns';
  const el = h('input', { list: id, value, size: 18, 'aria-label': 'Indices', placeholder: 'logs-*', onchange: () => go({ i: el.value.trim() || '*' }) });
  return [el, h('datalist', { id }, list.map((p) => h('option', { value: p })))];
}

// ---- Routing ---------------------------------------------------------------

let leave = [];
let generation = 0;

function parse() {
  const [path, qs] = location.hash.slice(2).split('?');
  return { path: (path || 'discover').split('/').map(decodeURIComponent), p: Object.fromEntries(new URLSearchParams(qs || '')) };
}

function link(path, p) {
  const q = new URLSearchParams(Object.entries(p).filter(([, v]) => v !== undefined));
  return `#/${path}${String(q) ? `?${q}` : ''}`;
}

const pages = { discover, dashboards, console: consolePage, manage };

async function route() {
  leave.forEach((f) => f());
  leave = [];
  hideTip();
  document.querySelectorAll('dialog').forEach((d) => d.close());
  const my = ++generation;
  const { path, p } = parse();
  const page = pages[path[0]] ? path[0] : 'discover';
  document.querySelectorAll('nav a').forEach((a) => {
    if (a.getAttribute('href') === `#/${page}`) a.setAttribute('aria-current', 'page');
    else a.removeAttribute('aria-current');
  });
  try {
    const el = await pages[page](p, path[1], () => my === generation);
    if (my === generation && el) main.replaceChildren(el);
  } catch (e) {
    if (my === generation) main.replaceChildren(h('div', { class: 'card empty' }, e.message));
  }
}

function every(p, f) {
  if (!p.every) return;
  let busy = false;
  const t = setInterval(async () => {
    if (busy || document.hidden) return;
    busy = true;
    await f();
    busy = false;
  }, Number(p.every) * 1000);
  leave.push(() => clearInterval(t));
}

// ---- Discover --------------------------------------------------------------

function flat(o, pre = '', out = []) {
  for (const [k, v] of Object.entries(o)) {
    if (v && typeof v === 'object' && !Array.isArray(v)) flat(v, `${pre}${k}.`, out);
    else out.push([pre + k, v]);
  }
  return out;
}

const show = (v) => (typeof v === 'string' ? v : Array.isArray(v) && v.every((x) => typeof x !== 'object') ? v.join(', ') : JSON.stringify(v));

const OPEN = '\u0001', CLOSE = '\u0002';

/** Text with the matches marked. */
function marked(t) {
  return t.split(OPEN).flatMap((part, i) => {
    if (!i) return [part];
    const [a, ...b] = part.split(CLOSE);
    return [h('mark', {}, a), b.join('')];
  });
}

function filterQuery(f) {
  return f.v === null ? { exists: { field: f.f } } : { term: { [f.f]: f.v } };
}

async function discover(p, _, alive) {
  const index = p.i || '*';
  const names = await indexNames();
  if (!names.length) return gettingStarted();
  const fields = await fieldsOf(index);
  if (!alive()) return null;
  const byName = new Map(fields.map((f) => [f.name, f]));
  const timed = byName.has('@timestamp');
  const cols = (p.c || '').split(',').filter(Boolean);
  let filters = [];
  try { filters = JSON.parse(p.f || '[]'); } catch { /* a damaged link */ }
  const go = (x) => { location.hash = link('discover', { ...p, ...x }); };
  const addFilter = (f, v, not) => go({ f: JSON.stringify([...filters, { f, v, not: not ? 1 : undefined }]) });
  const range = timed ? rangeOf(p) : { from: '', to: 'now' };

  const query = () => ({
    bool: {
      must: p.q ? [{ query_string: { query: p.q, default_operator: 'AND' } }] : [],
      filter: [...timeFilter(range), ...filters.filter((f) => !f.not).map(filterQuery)],
      must_not: filters.filter((f) => f.not).map(filterQuery),
    },
  });

  const q = h('input', { class: 'grow', type: 'search', value: p.q || '', 'aria-label': 'Search', spellcheck: 'false', placeholder: 'Search, for example: level:error AND "timed out" AND ms:>500' });
  const form = h('form', { class: 'bar', onsubmit: (e) => { e.preventDefault(); if ((p.q || '') === q.value) load(); else go({ q: q.value || undefined }); } },
    indexInput(index, patterns(names), (x) => go({ ...x, c: undefined, f: undefined, b: undefined })), q,
    timed && rangePicker(p, go), refresher(p, go), h('button', { class: 'primary' }, 'Search'));

  const chips = filters.length > 0 && h('div', { class: 'bar chips' }, filters.map((f, i) =>
    h('span', { class: 'chip' }, `${f.not ? 'not ' : ''}${plain(f.f)}: ${f.v === null ? 'exists' : f.v}`,
      h('button', { class: 'link', 'aria-label': 'Remove filter', onclick: () => go({ f: filters.length > 1 ? JSON.stringify(filters.filter((_x, j) => j !== i)) : undefined }) }, '✕'))));

  const total = h('h2', {}, '…');
  const split = h('select', { 'aria-label': 'Split by', onchange: () => go({ b: split.value || undefined }) },
    h('option', { value: '' }, 'No split'), fields.filter((f) => f.agg && f.type !== 'date').map((f) => h('option', { value: f.name }, `Split by ${f.name}`)));
  split.value = p.b || '';
  const chart = h('div', {});
  const body = h('tbody', {});
  const more = h('div', { class: 'empty' });
  const table = h('table', { class: 'docs' },
    h('thead', {}, h('tr', {}, h('th', {}), timed && h('th', {}, 'Time'), cols.length ? cols.map((c) => h('th', {}, c, h('button', { class: 'link', 'aria-label': `Remove column ${c}`, onclick: () => toggle(c) }, '✕'))) : h('th', {}, 'Document'))),
    body);
  const toggle = (c) => go({ c: (cols.includes(c) ? cols.filter((x) => x !== c) : [...cols, c]).join(',') || undefined });
  const slots = new Map();

  function row(hit) {
    const src = flat(hit._source);
    const map = new Map(src);
    const hl = hit.highlight || {};
    const cell = (k, v) => (hl[k] ? marked(hl[k].join(' … ')) : show(v));
    const btn = h('button', { class: 'link', 'aria-label': 'Details', 'aria-expanded': 'false', onclick: () => open() }, '▸');
    const tr = h('tr', {}, h('td', { class: 'open' }, btn),
      timed && h('td', { class: 'time' }, hit._source['@timestamp'] ? time(new Date(hit._source['@timestamp']), true) : '–'),
      cols.length
        ? cols.map((c) => h('td', {}, map.has(c) ? cell(c, map.get(c)) : h('span', { class: 'muted' }, '–')))
        : h('td', {}, h('div', { class: 'sum' }, src.filter(([k]) => k !== '@timestamp').sort((a, b) => (b[0] === 'message') - (a[0] === 'message')).slice(0, 40).map(([k, v]) => [h('span', { class: 'k' }, `${k}: `), cell(k, v), '  ']))));
    let detail;
    const open = () => {
      if (detail) { detail.remove(); detail = null; btn.textContent = '▸'; btn.setAttribute('aria-expanded', 'false'); return; }
      const act = (k, v) => {
        const f = byName.get(k);
        const one = f?.agg && !Array.isArray(v) && typeof v !== 'object';
        return h('td', { class: 'act' },
          one && h('button', { class: 'link', title: 'Only this value', 'aria-label': `Only ${k} with this value`, onclick: () => addFilter(f.agg, v) }, '+'),
          one && h('button', { class: 'link', title: 'Without this value', 'aria-label': `Without ${k} of this value`, onclick: () => addFilter(f.agg, v, true) }, '−'),
          h('button', { class: 'link', title: 'Show as column', 'aria-label': `Column ${k}`, onclick: () => toggle(k) }, '▦'));
      };
      const fieldsTab = h('table', {}, h('tbody', {}, h('tr', {}, h('td', {}, '_index / _id'), h('td', {}), h('td', {}, `${hit._index} / ${hit._id}`)),
        src.map(([k, v]) => h('tr', {}, h('td', {}, k), act(k, v), h('td', {}, cell(k, v))))));
      const json = h('pre', { hidden: true }, JSON.stringify(hit._source, null, 2));
      const sw = h('button', { class: 'link', onclick: () => { json.hidden = !json.hidden; fieldsTab.hidden = !json.hidden; sw.textContent = json.hidden ? 'JSON' : 'Fields'; } }, 'JSON');
      detail = h('tr', {}, h('td', { class: 'detail', colspan: 3 + cols.length }, h('div', {}, sw), fieldsTab, json));
      tr.after(detail);
      btn.textContent = '▾';
      btn.setAttribute('aria-expanded', 'true');
    };
    return tr;
  }

  const highlight = { pre_tags: [OPEN], post_tags: [CLOSE], number_of_fragments: 0, fields: { '*': {} } };
  const sort = timed ? [{ '@timestamp': 'desc' }, { _doc: 'desc' }] : ['_doc'];

  async function page(after) {
    const r = await api('POST', `/${idx(index)}/_search`, { query: query(), size: 50, sort, highlight: p.q ? highlight : undefined, search_after: after });
    const hits = r.hits.hits;
    return { r, hits };
  }

  function addMore(hits) {
    more.replaceChildren();
    if (hits.length < 50) return;
    more.append(h('button', { onclick: guard(async () => {
      const n = await page(hits[hits.length - 1].sort);
      body.append(...n.hits.map(row));
      addMore(n.hits);
    }) }, 'Load more'));
  }

  async function histogram() {
    let [from, to] = [ms(range.from || '0'), ms(range.to)];
    if (!range.from) {
      const r = await api('POST', `/${idx(index)}/_search`, { size: 0, query: query(), aggs: { a: { min: { field: '@timestamp' } }, b: { max: { field: '@timestamp' } } } });
      if (r.aggregations.a.value === null) return { step: 1, series: [] };
      [from, to] = [r.aggregations.a.value, r.aggregations.b.value];
    }
    const step = stepFor(from, to);
    const f = p.b && byName.get(p.b)?.agg;
    const aggs = { t: { date_histogram: { field: '@timestamp', fixed_interval: `${step}ms`, extended_bounds: { min: Math.round(from), max: Math.round(to) } }, aggs: f ? { s: { terms: { field: f, size: 50 } } } : {} } };
    if (f) aggs.names = { terms: { field: f, size: 7 } };
    const r = await api('POST', `/${idx(index)}/_search`, { size: 0, query: query(), aggs });
    return { step, series: seriesOf(r.aggregations, 't', f, (b) => b.doc_count, slots) };
  }

  async function load() {
    body.classList.add('stale');
    try {
      const [{ r, hits }, histo] = await Promise.all([page(), timed ? histogram() : null]);
      if (!alive()) return;
      total.textContent = `${num(r.hits.total.value)} ${r.hits.total.value === 1 ? 'document' : 'documents'}`;
      const open = body.querySelector('.detail');
      if (!open) {
        body.replaceChildren(...hits.map(row));
        addMore(hits);
        if (!hits.length) more.replaceChildren('Nothing matches. Try a longer time range or fewer filters.');
      }
      if (histo) chart.replaceChildren(timeChart(histo.series, { step: histo.step, label: 'Documents over time', onRange: (a, b) => go({ from: String(a), to: String(b) }) }));
    } catch (e) {
      total.textContent = 'Search failed';
      body.replaceChildren();
      more.replaceChildren(e.message);
      chart.replaceChildren();
    } finally {
      body.classList.remove('stale');
    }
  }

  // Field list, with the most common values on request.
  const list = h('ul', {});
  const search = h('input', { type: 'search', placeholder: 'Filter fields', 'aria-label': 'Filter fields', oninput: () => drawFields() });
  const drawFields = () => {
    const t = search.value.toLowerCase();
    list.replaceChildren(...fields.filter((f) => f.name.toLowerCase().includes(t)).slice(0, 300).map((f) => {
      let top;
      const li = h('li', {}, h('button', { 'aria-expanded': 'false', onclick: guard(async (e) => {
        const b = e.currentTarget;
        if (top) { top.remove(); top = null; b.setAttribute('aria-expanded', 'false'); return; }
        top = h('div', { class: 'top' }, h('div', { class: 'muted small' }, '…'));
        b.setAttribute('aria-expanded', 'true');
        li.append(top);
        const box = top;
        const kids = [h('button', { class: 'link small', onclick: () => toggle(f.name) }, cols.includes(f.name) ? 'Remove column' : 'Add as column'), h('button', { class: 'link small', onclick: () => addFilter(f.name, null) }, 'Exists')];
        if (f.agg) {
          const r = await api('POST', `/${idx(index)}/_search`, { size: 0, query: query(), aggs: { v: { terms: { field: f.agg, size: 6 } } } });
          const n = r.hits.total.value || 1;
          for (const x of r.aggregations.v.buckets) {
            const v = f.type === 'boolean' ? x.key_as_string === 'true' : x.key;
            const bar = h('i', {});
            bar.style.width = `${Math.min(100, x.doc_count / n * 100)}%`;
            kids.push(h('div', { class: 'row' }, h('span', { title: String(x.key) }, x.key_as_string ?? String(x.key)), h('span', { class: 'muted' }, `${(x.doc_count / n * 100).toFixed(1)}%`),
              h('button', { class: 'link', 'aria-label': 'Only this value', onclick: () => addFilter(f.agg, v) }, '+'), h('button', { class: 'link', 'aria-label': 'Without this value', onclick: () => addFilter(f.agg, v, true) }, '−'),
              h('div', { class: 'meter' }, bar)));
          }
        } else kids.push(h('div', { class: 'muted small' }, 'Full text: searched, not counted.'));
        box.replaceChildren(...kids);
      }) }, h('span', { class: 'type' }, f.type), h('span', { class: 'name', title: f.name }, f.name)));
      return li;
    }));
  };
  drawFields();
  load();
  every(p, load);
  return h('div', {}, form, chips, h('div', { class: 'discover' },
    h('aside', { class: 'card fields', 'aria-label': 'Fields' }, search, list),
    h('div', { class: 'stack' },
      h('section', { class: 'card' }, h('div', { class: 'head' }, total, timed && split), chart),
      h('section', { class: 'card' }, h('div', { class: 'scroll' }, table), more))));
}

/** Buckets over time as chart series; everything past the seven largest groups is "Other". */
function seriesOf(aggs, name, split, value, slots, additive = true) {
  const buckets = aggs[name].buckets;
  if (!split) return [{ name: 'Count', slot: 1, points: buckets.map((b) => ({ t: b.key, v: value(b) })) }];
  const label = (b) => b.key_as_string ?? String(b.key);
  const names = aggs.names.buckets.map(label);
  // A group keeps its colour while the page is open, whatever is filtered.
  names.forEach((n) => { if (!slots.has(n)) slots.set(n, [1, 2, 3, 4, 5, 6, 7].find((x) => ![...slots.values()].includes(x)) || 8); });
  const out = names.map((n) => ({ name: n, slot: slots.get(n), points: buckets.map((b) => { const x = b.s.buckets.find((y) => label(y) === n); return { t: b.key, v: x ? value(x) : additive ? 0 : null }; }) }));
  out.sort((a, b) => a.slot - b.slot);
  if (additive) {
    const rest = buckets.map((b, i) => ({ t: b.key, v: Math.max(0, value(b) - out.reduce((a, x) => a + x.points[i].v, 0)) }));
    if (rest.some((x) => x.v > 0)) out.push({ name: 'Other', slot: 8, points: rest });
  }
  return out;
}

function gettingStarted() {
  const o = location.origin;
  const cmd = `curl -XPOST ${o}/logs/_doc -H 'Content-Type: application/json' \\\n  -d '{"@timestamp":"${new Date().toISOString()}","level":"info","message":"hello pudu"}'`;
  return h('div', { class: 'card stack' }, h('h1', {}, 'No data yet'),
    h('p', {}, 'Send a first document, point Filebeat or any Elasticsearch client at this address, or start Pudu with a Logstash pipeline (--pipeline my.conf).'),
    h('pre', {}, cmd),
    h('div', {}, h('button', { class: 'primary', onclick: guard(async () => {
      await api('POST', '/logs/_doc?refresh=true', { '@timestamp': new Date().toISOString(), level: 'info', message: 'hello pudu' });
      route();
    }) }, 'Send it for me')));
}

// ---- Dashboards ------------------------------------------------------------

const METRICS = { count: 'Count', avg: 'Average', sum: 'Sum', min: 'Minimum', max: 'Maximum', cardinality: 'Unique values', p50: 'Median', p95: '95th percentile', p99: '99th percentile' };
const TYPES = { bar: 'Bars over time', line: 'Line over time', top: 'Top values', metric: 'Single number', table: 'Table of top values' };

function metricAgg(d) {
  if (d.metric === 'count') return null;
  if (d.metric[0] === 'p') return { percentiles: { field: d.field, percents: [Number(d.metric.slice(1))] } };
  return { [d.metric]: { field: d.field } };
}

function metricValue(d, b) {
  if (d.metric === 'count') return b.doc_count;
  return b.m.values ? Object.values(b.m.values)[0] : b.m.value;
}

/** `x.keyword` is only a technical name of `x`. */
const plain = (f) => f.replace(/\.keyword$/, '');

function metricName(d) {
  return d.metric === 'count' ? 'Count' : `${METRICS[d.metric]} of ${plain(d.field)}`;
}

function panel(d, p, slots, tools) {
  const box = h('div', {});
  let asTable = false;
  let last;
  const sw = h('button', { class: 'link small', hidden: d.type === 'metric' || d.type === 'table', onclick: () => { asTable = !asTable; sw.textContent = asTable ? 'Chart' : 'Table'; last?.(); } }, 'Table');
  const el = h('section', { class: `card w${d.width || 3}` }, h('div', { class: 'head' }, h('h2', { title: d.title }, d.title), sw, tools), box);
  const load = async () => {
    box.classList.add('stale');
    try {
      const range = rangeOf(p);
      const filter = [...timeFilter(range)];
      for (const q of [d.query, p.q]) if (q) filter.push({ query_string: { query: q, default_operator: 'AND' } });
      const m = metricAgg(d);
      const sub = m ? { m } : {};
      const search = (aggs) => api('POST', `/${idx(d.index)}/_search?ignore_unavailable=true`, { size: 0, query: { bool: { filter } }, aggs });
      const order = m ? { order: { [d.metric[0] === 'p' ? `m.${d.metric.slice(1)}` : 'm']: d.metric === 'min' ? 'asc' : 'desc' } } : {};
      if (d.type === 'metric') {
        const r = await search({ all: { filter: { match_all: {} }, aggs: sub } });
        last = () => box.replaceChildren(h('div', { class: 'hero' }, big(metricValue(d, r.aggregations.all))), h('div', { class: 'muted' }, metricName(d)));
      } else if (d.type === 'top' || d.type === 'table') {
        const r = await search({ s: { terms: { field: d.split, size: d.type === 'top' ? 10 : 50, ...order }, aggs: sub } });
        const rows = r.aggregations.s.buckets.map((b) => ({ name: b.key_as_string ?? String(b.key), value: metricValue(d, b), count: b.doc_count }));
        last = () => box.replaceChildren(d.type === 'table' || asTable
          ? dataTable(m ? [plain(d.split), metricName(d), 'Count'] : [plain(d.split), 'Count'], rows.map((x) => (m ? [x.name, x.value, x.count] : [x.name, x.value])))
          : barList(rows, { label: d.title }));
      } else {
        let [from, to] = [ms(range.from || '0'), ms(range.to)];
        if (!range.from) {
          const r = await search({ a: { min: { field: '@timestamp' } }, b: { max: { field: '@timestamp' } } });
          [from, to] = [r.aggregations.a.value ?? to - 1, r.aggregations.b.value ?? to];
        }
        const step = stepFor(from, to);
        const aggs = { t: { date_histogram: { field: '@timestamp', fixed_interval: `${step}ms`, extended_bounds: { min: Math.round(from), max: Math.round(to) } }, aggs: { ...sub, ...(d.split ? { s: { terms: { field: d.split, size: 50 }, aggs: sub } } : {}) } } };
        if (d.split) aggs.names = { terms: { field: d.split, size: 7 } };
        const r = await search(aggs);
        const additive = d.metric === 'count' || d.metric === 'sum';
        const series = seriesOf(r.aggregations, 't', d.split, (b) => metricValue(d, b), slots, additive);
        if (!d.split && series[0]) series[0].name = metricName(d);
        last = () => box.replaceChildren(asTable
          ? dataTable(['Time', ...series.map((x) => x.name)], series[0].points.map((x, i) => [time(x.t), ...series.map((y) => y.points[i].v ?? null)]))
          : timeChart(series, { type: d.type, step, height: 200, label: d.title, onRange: (a, b) => { location.hash = link(parse().path.map(enc).join('/'), { ...p, from: String(a), to: String(b) }); } }));
      }
      last();
    } catch (e) {
      box.replaceChildren(h('div', { class: 'empty' }, e.message));
    } finally {
      box.classList.remove('stale');
    }
  };
  return { el, load };
}

async function dashboards(p, id, alive) {
  const all = await api('GET', '/_pudu/saved/dashboard');
  const put = (key, d) => api('PUT', `/_pudu/saved/dashboard/${enc(key)}`, d);
  if (!id) {
    const create = guard(async () => {
      const title = prompt('Name of the dashboard');
      if (!title) return;
      const key = `${title.toLowerCase().replace(/[^a-z0-9]+/g, '-').slice(0, 40)}-${Date.now().toString(36)}`;
      await put(key, { title, panels: [] });
      location.hash = `#/dashboards/${enc(key)}`;
    });
    const rows = Object.entries(all).sort((a, b) => a[1].title.localeCompare(b[1].title));
    return h('div', {}, h('div', { class: 'bar' }, h('h1', { class: 'grow' }, 'Dashboards'), h('button', { class: 'primary', onclick: create }, 'New dashboard')),
      h('div', { class: 'card' }, rows.length ? h('table', {}, h('tbody', {}, rows.map(([k, d]) => h('tr', {}, h('td', {}, h('a', { href: `#/dashboards/${enc(k)}` }, d.title)), h('td', { class: 'muted' }, `${d.panels.length} panels`),
        h('td', { class: 'num' }, h('button', { class: 'link danger', onclick: guard(async () => { if (confirm(`Delete the dashboard "${d.title}"?`)) { await api('DELETE', `/_pudu/saved/dashboard/${enc(k)}`); route(); } }) }, 'Delete'))))))
        : h('div', { class: 'empty' }, 'No dashboards yet.')));
  }
  const d = all[id];
  if (!d) throw new Error('This dashboard does not exist.');
  const names = await indexNames();
  if (!alive()) return null;
  const go = (x) => { location.hash = link(`dashboards/${enc(id)}`, { ...p, ...x }); };
  const save = async () => { await put(id, d); route(); };
  const colours = new Map();
  const list = d.panels.map((x, i) => {
    const key = `${x.index}/${x.split}`;
    if (!colours.has(key)) colours.set(key, new Map());
    return panel(x, p, colours.get(key), [
      i > 0 && h('button', { class: 'link small', 'aria-label': 'Move forward', onclick: guard(async () => { d.panels.splice(i - 1, 0, ...d.panels.splice(i, 1)); await save(); }) }, '←'),
      h('button', { class: 'link small', onclick: () => editPanel(x, names, async (n) => { d.panels[i] = n; await save(); }) }, 'Edit'),
      h('button', { class: 'link small danger', onclick: guard(async () => { if (confirm(`Remove "${x.title}"?`)) { d.panels.splice(i, 1); await save(); } }) }, 'Remove'),
    ]);
  });
  const load = () => Promise.all(list.map((x) => x.load()));
  const q = h('input', { type: 'search', class: 'grow', value: p.q || '', placeholder: 'Filter the whole dashboard', 'aria-label': 'Filter', spellcheck: 'false' });
  load();
  every(p, load);
  return h('div', {},
    h('div', { class: 'bar' }, h('h1', { class: 'grow' }, d.title), h('button', { onclick: () => editPanel({ type: 'bar', index: patterns(names)[0], metric: 'count', width: 3 }, names, async (n) => { d.panels.push(n); await save(); }) }, 'Add panel')),
    h('form', { class: 'bar', onsubmit: (e) => { e.preventDefault(); go({ q: q.value || undefined }); } }, rangePicker(p, go), refresher(p, go), q),
    list.length ? h('div', { class: 'grid' }, list.map((x) => x.el)) : h('div', { class: 'card empty' }, 'Add a first panel.'));
}

function editPanel(d, names, done) {
  const opt = (o) => Object.entries(o).map(([v, t]) => h('option', { value: v }, t));
  const f = {
    title: h('input', { value: d.title || '', placeholder: 'Automatic' }), type: h('select', {}, opt(TYPES)), index: h('input', { list: 'edit-patterns', value: d.index }),
    query: h('input', { value: d.query || '', placeholder: 'level:error', spellcheck: 'false' }), metric: h('select', {}, opt(METRICS)), field: h('select', {}), split: h('select', {}),
    width: h('select', {}, opt({ 2: 'One third', 3: 'Half', 6: 'Full' })),
  };
  f.type.value = d.type;
  f.metric.value = d.metric;
  f.width.value = d.width || 3;
  const rows = {};
  const row = (k, t) => { rows[k] = [h('label', { for: `p-${k}` }, t), f[k]]; f[k].id = `p-${k}`; return rows[k]; };
  const sync = () => {
    rows.field.forEach((e) => { e.hidden = f.metric.value === 'count'; });
    rows.split.forEach((e) => { e.hidden = f.type.value === 'metric'; });
  };
  const loadFields = guard(async () => {
    const l = (await fieldsOf(f.index.value || '*')).filter((x) => x.agg);
    const nums = ['long', 'double', 'date'];
    f.field.replaceChildren(...l.map((x) => h('option', { value: x.agg }, x.name)));
    f.split.replaceChildren(h('option', { value: '' }, 'Nothing'), ...l.filter((x) => x.type !== 'date').map((x) => h('option', { value: x.agg }, x.name)));
    f.field.value = d.field || l.find((x) => nums.includes(x.type) && x.type !== 'date')?.agg || '';
    f.split.value = d.split || '';
  });
  f.metric.onchange = sync;
  f.type.onchange = sync;
  f.index.onchange = loadFields;
  const dlg = h('dialog', { onclose: () => dlg.remove() }, h('form', { method: 'dialog', onsubmit: guard(async (e) => {
    if (e.submitter?.value === 'cancel') return;
    const n = Object.fromEntries(Object.entries(f).map(([k, x]) => [k, x.value.trim()]));
    n.width = Number(n.width);
    if (n.metric === 'count') delete n.field;
    if (n.type === 'metric') delete n.split;
    if (['top', 'table'].includes(n.type) && !n.split) { e.preventDefault(); toast('Choose a field to split by'); return; }
    n.title ||= `${metricName(n)}${n.split ? ` by ${plain(n.split)}` : ''}`;
    await done(n);
  }) }, h('h1', {}, 'Panel'),
  h('div', { class: 'form' }, row('type', 'Show'), row('index', 'Indices'), h('datalist', { id: 'edit-patterns' }, patterns(names).map((x) => h('option', { value: x }))), row('query', 'Only where'), row('metric', 'Value'), row('field', 'Of field'), row('split', 'Split by'), row('width', 'Width'), row('title', 'Title')),
  h('div', { class: 'right' }, h('button', { value: 'cancel', formnovalidate: true }, 'Cancel'), h('button', { class: 'primary', value: 'ok' }, 'Save'))));
  document.body.append(dlg);
  sync();
  loadFields();
  dlg.showModal();
}

// ---- Console ---------------------------------------------------------------

const SAMPLE = `GET /_cat/indices?v

POST /*/_search
{
  "size": 0,
  "aggs": {
    "per_day": { "date_histogram": { "field": "@timestamp", "calendar_interval": "day" } }
  }
}`;

function consolePage() {
  let text = SAMPLE;
  try { text = localStorage.getItem('pudu-console') || SAMPLE; } catch { /* storage is off */ }
  const inp = h('textarea', { spellcheck: 'false', 'aria-label': 'Requests' });
  inp.value = text;
  const out = h('pre', { class: 'card', tabindex: 0, 'aria-label': 'Response' }, 'Put the cursor in a request and press Ctrl+Enter.');
  const run = async () => {
    try { localStorage.setItem('pudu-console', inp.value); } catch { /* storage is off */ }
    const lines = inp.value.split('\n');
    const isHead = (l) => /^\s*(GET|POST|PUT|DELETE|HEAD)\s+\S/.test(l);
    let i = inp.value.slice(0, inp.selectionStart).split('\n').length - 1;
    while (i > 0 && !isHead(lines[i])) i--;
    if (!isHead(lines[i])) { i = lines.findIndex(isHead); }
    if (i < 0) { out.textContent = 'Start with a line like: GET /_cat/indices'; return; }
    let end = i + 1;
    while (end < lines.length && !isHead(lines[end])) end++;
    const [, method, path] = /^\s*(\w+)\s+(\S+)/.exec(lines[i]);
    const body = lines.slice(i + 1, end).join('\n').trim();
    // Browsers cannot send a body with GET; the server takes POST for all such requests.
    const m = body && method === 'GET' ? 'POST' : method;
    const t = performance.now();
    try {
      const v = await api(m, path.startsWith('/') ? path : `/${path}`, body ? (/_bulk|_msearch/.test(path) ? `${body}\n` : body) : undefined);
      out.textContent = `# ${Math.round(performance.now() - t)} ms\n${typeof v === 'string' ? v : JSON.stringify(v, null, 2)}`;
    } catch (e) {
      out.textContent = `# error\n${e.message}`;
    }
  };
  inp.addEventListener('keydown', (e) => { if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) { e.preventDefault(); run(); } });
  return h('div', {}, h('div', { class: 'bar' }, h('h1', { class: 'grow' }, 'Console'), h('button', { class: 'primary', onclick: run }, 'Run (Ctrl+Enter)')), h('div', { class: 'console' }, inp, out));
}

// ---- Manage ----------------------------------------------------------------

const bytes = (b) => { let v = b; for (const u of ['B', 'KB', 'MB', 'GB']) { if (v < 1024) return `${v < 10 && u !== 'B' ? v.toFixed(1) : Math.round(v)} ${u}`; v /= 1024; } return `${v.toFixed(1)} TB`; };

async function manage() {
  const [st, list] = await Promise.all([api('GET', '/_pudu/status'), api('GET', '/_cat/indices?format=json&bytes=b')]);
  const tile = (l, v) => h('div', { class: 'card tile' }, h('div', { class: 'muted' }, l), h('div', { class: 'v' }, v));
  const up = st.uptime_seconds;
  const act = (n, t, f, cls = '') => h('button', { class: `link ${cls}`, 'aria-label': `${t} ${n}`, onclick: guard(f) }, t);
  return h('div', { class: 'stack' }, h('h1', {}, 'Manage'),
    h('div', { class: 'tiles' }, tile('Documents', big(st.docs)), tile('Disk', bytes(st.disk_bytes)), tile('Memory', bytes(st.memory.private_bytes)), tile('Uptime', up < 60 ? `${up} s` : up < 3600 ? `${Math.floor(up / 60)} min` : up < 172800 ? `${Math.floor(up / 3600)} h` : `${Math.floor(up / 86400)} days`), tile('Version', st.version)),
    h('section', { class: 'card' }, h('div', { class: 'head' }, h('h2', {}, 'Indices')), h('div', { class: 'scroll' }, h('table', {},
      h('thead', {}, h('tr', {}, h('th', {}, 'Name'), h('th', { class: 'num' }, 'Documents'), h('th', { class: 'num' }, 'Disk'), h('th', { class: 'num' }, 'Bytes per document'), h('th', {}))),
      h('tbody', {}, list.map((i) => h('tr', {}, h('td', {}, h('a', { href: link('discover', { i: i.index, from: '' }) }, i.index)), h('td', { class: 'num' }, num(Number(i['docs.count']))), h('td', { class: 'num' }, bytes(Number(i['store.size']))),
        h('td', { class: 'num' }, Number(i['docs.count']) ? num(Math.round(i['store.size'] / i['docs.count'])) : '–'),
        h('td', { class: 'num' }, act(i.index, 'Merge', async () => { await api('POST', `/${enc(i.index)}/_forcemerge`); route(); }),
          act(i.index, 'Delete', async () => { if (prompt(`This deletes all documents of ${i.index} for good. Type its name to confirm.`) === i.index) { await api('DELETE', `/${enc(i.index)}`); route(); } }, 'danger')))))))),
    h('section', { class: 'card' }, h('div', { class: 'head' }, h('h2', {}, 'Pipelines')), st.pipelines.length
      ? dataTable(['Name', 'Received', 'Stored', 'Rejected'], st.pipelines.map((x) => [x.name, x.received, x.stored, x.rejected]))
      : h('p', { class: 'muted' }, 'None. Start Pudu with --pipeline my.conf to run a Logstash-syntax pipeline.')),
    h('section', { class: 'card' }, h('div', { class: 'head' }, h('h2', {}, 'Retention')), st.retention.length
      ? h('ul', {}, st.retention.map((r) => h('li', {}, `${r.pattern}: `, [r.max_age && `delete after ${r.max_age}`, r.max_size_mb && `keep at most ${r.max_size_mb} MB`].filter(Boolean).join(', '))))
      : h('p', { class: 'muted' }, 'No rules: data is kept until it is deleted. Add [[retention]] to pudu.toml to change that.')));
}

addEventListener('hashchange', route);
route();
