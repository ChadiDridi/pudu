import { dataTable, h, hideTip, num, time, timeChart } from './charts.js';
import { api, big, bytes, enc, fieldsOf, flat, guard, idx, indexNames, may, me, ms, patterns, plain, rangeOf, show, stepFor, timeFilter, toast } from './lib.js';
import { access, account, comeBack, login } from './access.js';
import { alerts } from './alerts.js';
import { backups } from './backups.js';
import { METRICS, TYPES, VALUED, metricName, panel } from './panels.js';

const main = document.getElementById('main');
// ---- Time ranges -----------------------------------------------------------

const RANGES = [
  ['now-15m', 'Last 15 minutes'], ['now-1h', 'Last hour'], ['now-4h', 'Last 4 hours'], ['now-24h', 'Last 24 hours'],
  ['now-7d', 'Last 7 days'], ['now-30d', 'Last 30 days'], ['now-1y', 'Last year'], ['', 'All time'],
];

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

const pages = { discover, dashboards, alerts: (p, id, alive) => alerts(id, { alive, route, link, leave: (f) => leave.push(f) }), console: consolePage, manage };

const NEEDS = { alerts: ['alerts'], manage: ['monitor', 'users', 'keys', 'backups'] };

/** Shows only what there is for somebody. */
function head() {
  document.getElementById('account').replaceChildren(...account(route));
  document.querySelector('nav').hidden = me.on && !me.user;
  document.querySelectorAll('nav a').forEach((a) => { const n = NEEDS[a.getAttribute('href').slice(2)]; a.hidden = !!n && !n.some(may); });
}

async function route() {
  leave.forEach((f) => f());
  leave = [];
  hideTip();
  document.querySelectorAll('dialog').forEach((d) => d.close());
  const my = ++generation;
  if (me.on && !me.user) {
    document.querySelector('nav').hidden = true;
    head();
    main.replaceChildren(login(() => { head(); route(); }));
    return;
  }
  const { path, p } = parse();
  const page = pages[path[0]] ? path[0] : 'discover';
  document.querySelectorAll('nav a').forEach((a) => {
    if (a.getAttribute('href') === `#/${page}`) a.setAttribute('aria-current', 'page');
    else a.removeAttribute('aria-current');
  });
  main.classList.toggle('no-edits', !may(page === 'alerts' ? 'change_alerts' : 'save'));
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

/** What became of an import. */
function report({ dashboards: l, notes }) {
  const lines = notes.map((n) => [n.panel || 'Dashboard', `${n.skipped ? 'Left out: ' : ''}${n.text}`]);
  const dlg = h('dialog', { onclose: () => { dlg.remove(); route(); } }, h('form', { method: 'dialog', class: 'stack' }, h('h1', {}, 'Imported'),
    h('ul', {}, l.map((d) => h('li', {}, h('a', { href: `#/dashboards/${enc(d.id)}` }, d.title), ` with ${d.panels} panels`))),
    lines.length > 0 && h('div', {}, h('h2', {}, 'What is different'), h('div', { class: 'scroll tall' }, h('table', {}, h('tbody', {}, lines.map(([a, b]) => h('tr', {}, h('td', {}, a), h('td', {}, b))))))),
    h('div', { class: 'right' }, h('button', { class: 'primary' }, 'Close'))));
  document.body.append(dlg);
  dlg.showModal();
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
    const file = h('input', { type: 'file', accept: '.ndjson,.json', hidden: true, onchange: guard(async () => {
      const f = file.files[0];
      file.value = '';
      if (f) report(await api('POST', '/_pudu/import/kibana', await f.text(), 'application/x-ndjson'));
    }) });
    const rows = Object.entries(all).sort((a, b) => a[1].title.localeCompare(b[1].title));
    return h('div', {}, h('div', { class: 'bar' }, h('h1', { class: 'grow' }, 'Dashboards'), file, h('button', { class: 'edits', title: 'A file from Stack Management → Saved Objects → Export', onclick: () => file.click() }, 'Import from Kibana'), h('button', { class: 'primary edits', onclick: create }, 'New dashboard')),
      h('div', { class: 'card' }, rows.length ? h('table', {}, h('tbody', {}, rows.map(([k, d]) => h('tr', {}, h('td', {}, h('a', { href: `#/dashboards/${enc(k)}` }, d.title)), h('td', { class: 'muted' }, `${d.panels.length} panels`),
        h('td', { class: 'num' }, h('button', { class: 'link danger edits', onclick: guard(async () => { if (confirm(`Delete the dashboard "${d.title}"?`)) { await api('DELETE', `/_pudu/saved/dashboard/${enc(k)}`); route(); } }) }, 'Delete'))))))
        : h('div', { class: 'empty' }, 'No dashboards yet.')));
  }
  const d = all[id];
  if (!d) throw new Error('This dashboard does not exist.');
  if (p.from === undefined && d.range) p = { ...p, ...d.range };
  // The query it was saved with is where the search starts.
  p = { ...p, q: p.q ?? d.query ?? '' };
  const names = await indexNames();
  if (!alive()) return null;
  const go = (x) => { location.hash = link(`dashboards/${enc(id)}`, { ...p, ...x }); };
  const save = async () => { await put(id, d); route(); };
  const colours = new Map();
  const list = d.panels.map((x, i) => {
    const key = `${x.index}/${x.groups ? JSON.stringify(x.groups[1]) : x.split}`;
    if (!colours.has(key)) colours.set(key, new Map());
    return panel(x, p, d, colours.get(key), [
      i > 0 && h('button', { class: 'link small edits', 'aria-label': 'Move forward', onclick: guard(async () => { d.panels.splice(i - 1, 0, ...d.panels.splice(i, 1)); await save(); }) }, '←'),
      h('button', { class: 'link small edits', onclick: () => editPanel(x, names, async (n) => { d.panels[i] = n; await save(); }) }, 'Edit'),
      h('button', { class: 'link small danger edits', onclick: guard(async () => { if (confirm(`Remove "${x.title}"?`)) { d.panels.splice(i, 1); await save(); } }) }, 'Remove'),
    ], (a, b) => go({ from: String(a), to: String(b) }));
  });
  const load = () => Promise.all(list.map((x) => x.load()));
  const q = h('input', { type: 'search', class: 'grow', value: p.q || '', placeholder: 'Filter the whole dashboard', 'aria-label': 'Filter', spellcheck: 'false' });
  load();
  every(p, load);
  return h('div', {},
    h('div', { class: 'bar' }, h('h1', { class: 'grow' }, d.title), h('button', { class: 'edits', onclick: () => editPanel({ type: 'bar', index: patterns(names)[0], metric: 'count', width: 3 }, names, async (n) => { d.panels.push(n); await save(); }) }, 'Add panel')),
    h('form', { class: 'bar', onsubmit: (e) => { e.preventDefault(); go({ q: q.value || (d.query ? '' : undefined) }); } }, rangePicker(p, go), refresher(p, go), q),
    d.filter && h('p', { class: 'muted small' }, 'Always filtered by ', h('code', {}, d.filter.map((x) => JSON.stringify(x)).join(' AND '))),
    list.length ? h('div', { class: 'grid' }, list.map((x) => x.el)) : h('div', { class: 'card empty' }, 'Add a first panel.'));
}

/** Values and groups of an imported panel stay as they are until another is chosen. */
const KEPT = '(imported)';

function editPanel(d, names, done) {
  const opt = (o) => Object.entries(o).map(([v, t]) => h('option', { value: v }, t));
  const f = {
    title: h('input', { value: d.title || '', placeholder: 'Automatic' }), type: h('select', {}, opt(TYPES)), index: h('input', { list: 'edit-patterns', value: d.index || '*' }),
    text: h('textarea', { rows: 8, value: d.text || '' }), columns: h('input', { value: (d.columns || []).join(', '), placeholder: 'level, message', spellcheck: 'false' }),
    query: h('input', { value: d.query || '', placeholder: 'level:error', spellcheck: 'false' }), metric: h('select', {}, d.values && h('option', { value: KEPT }, d.values.map((v) => v.name).join(', ').slice(0, 60)), opt(METRICS)), field: h('select', {}), split: h('select', {}),
    width: h('select', {}, opt({ 1: 'One sixth', 1.5: 'A quarter', 2: 'One third', 3: 'Half', 4: 'Two thirds', 4.5: 'Three quarters', 6: 'Full' })),
  };
  f.type.value = d.type;
  f.metric.value = d.values ? KEPT : d.metric || 'count';
  f.width.value = d.width || 3;
  if (!f.width.value) f.width.value = 3;
  const rows = {};
  const row = (k, t) => { rows[k] = [h('label', { for: `p-${k}` }, t), f[k]]; f[k].id = `p-${k}`; return rows[k]; };
  const uses = (k, type) => ({
    text: type === 'text', columns: type === 'docs', index: type !== 'text', query: type !== 'text',
    metric: type in VALUED, field: type in VALUED && !['count', KEPT].includes(f.metric.value), split: type in VALUED && type !== 'metric',
  }[k] ?? true);
  const sync = () => Object.keys(rows).forEach((k) => rows[k].forEach((e) => { e.hidden = !uses(k, f.type.value); }));
  const loadFields = guard(async () => {
    const l = (await fieldsOf(f.index.value || '*')).filter((x) => x.agg);
    const nums = ['long', 'double', 'date'];
    f.field.replaceChildren(...l.map((x) => h('option', { value: x.agg }, x.name)));
    f.split.replaceChildren(...[d.groups && h('option', { value: KEPT }, d.groups.map((g) => g.name).join(', ').slice(0, 60)), h('option', { value: '' }, 'Nothing'), ...l.filter((x) => x.type !== 'date').map((x) => h('option', { value: x.agg }, x.name))].filter(Boolean));
    f.field.value = d.field || l.find((x) => nums.includes(x.type) && x.type !== 'date')?.agg || '';
    f.split.value = d.groups ? KEPT : d.split || '';
  });
  f.metric.onchange = sync;
  f.type.onchange = sync;
  f.index.onchange = loadFields;
  const dlg = h('dialog', { onclose: () => dlg.remove() }, h('form', { method: 'dialog', onsubmit: guard(async (e) => {
    if (e.submitter?.value === 'cancel') return;
    const n = { ...d };
    for (const k of Object.keys(rows)) {
      if (uses(k, f.type.value)) n[k] = f[k].value.trim();
      else delete n[k];
    }
    n.width = Number(n.width);
    if (n.columns !== undefined) n.columns = n.columns.split(',').map((x) => x.trim()).filter(Boolean);
    if (n.metric === KEPT) delete n.metric;
    else delete n.values;
    if (n.split === KEPT) delete n.split;
    else delete n.groups;
    if (['top', 'table'].includes(n.type) && !n.split && !n.groups) { e.preventDefault(); toast('Choose a field to split by'); return; }
    n.title ||= n.type === 'text' ? 'Note' : n.type === 'docs' ? 'Documents' : `${n.values ? n.values[0].name : metricName(n)}${n.split ? ` by ${plain(n.split)}` : ''}`;
    await done(n);
  }) }, h('h1', {}, 'Panel'),
  h('div', { class: 'form' }, row('type', 'Show'), row('text', 'Text'), row('index', 'Indices'), h('datalist', { id: 'edit-patterns' }, patterns(names).map((x) => h('option', { value: x }))), row('query', 'Only where'), row('columns', 'Columns'), row('metric', 'Value'), row('field', 'Of field'), row('split', 'Split by'), row('width', 'Width'), row('title', 'Title')),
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

const HEALTH = { green: ['✓', 'All nodes are there', 'muted'], yellow: ['▲', 'Some nodes are missing', 'danger'], red: ['✕', 'No leader: nothing can be written', 'danger'] };

function nodes(c) {
  // With divided indices, the status is also about their parts.
  const [icon, text, cls] = HEALTH[!c.leader ? 'red' : c.nodes.some((n) => n.up === false) ? 'yellow' : 'green'];
  const there = (n) => (n.up === false ? h('span', { class: 'danger nowrap' }, '▲ Away') : n.up ? '✓ There' : '–');
  return h('section', { class: 'card' }, h('div', { class: 'head' }, h('h2', { class: 'grow' }, 'Nodes'), h('span', { class: cls }, `${icon} ${text}`)),
    h('div', { class: 'scroll' }, h('table', {},
      h('thead', {}, h('tr', {}, h('th', {}, 'Name'), h('th', {}, 'State'), h('th', {}, 'Role'), h('th', { class: 'num' }, 'Changes behind'), h('th', {}, 'Address'))),
      h('tbody', {}, c.nodes.map((n) => h('tr', {}, h('td', {}, n.name, n.name === c.asked && h('span', { class: 'muted' }, ' (this one)')), h('td', {}, there(n)), h('td', {}, n.leader ? 'Leader' : 'Follower'),
        h('td', { class: 'num' }, n.behind === null || n.up === false ? '–' : num(n.behind)), h('td', {}, n.url)))))));
}

const PARTS = { green: '✓ Complete', yellow: '▲ A copy is missing or not up to date', red: '✕ Too many nodes are missing' };

/** The parts of divided indices belong to groups of nodes. */
function groups(c) {
  const list = (g, role) => g.nodes.filter((n) => n.role === role && !n.leaving).map((n) => `${n.name}${n.leader ? ' (leads)' : ''}${n.ready ? '' : ' ▲'}`).join(', ') || '–';
  const restart = async (g) => {
    const away = c.nodes.filter((n) => n.up === false).map((n) => n.name);
    const who = away.length ? `These nodes are away: ${away.join(', ')}. What only they have of group ${g.group} is given up, for good.` : `What is missing of group ${g.group} is given up, for good.`;
    if (prompt(`${who} Do it only if it will not come back. Type the number of the group to confirm.`) !== String(g.group)) return;
    await api('POST', `/_pudu/cluster/groups/${g.group}/restart?accept_data_loss=true&without=${encodeURIComponent(away.join(','))}`);
    route();
  };
  return h('section', { class: 'card' }, h('div', { class: 'head' }, h('h2', {}, 'Parts of indices')),
    h('div', { class: 'scroll' }, h('table', {},
      h('thead', {}, h('tr', {}, h('th', {}, 'Group'), h('th', {}, 'State'), h('th', {}, 'Data on'), h('th', {}, 'Votes only'), h('th', {}))),
      h('tbody', {}, c.groups.map((g) => h('tr', {}, h('td', {}, g.group), h('td', { class: g.status === 'green' ? '' : 'danger' }, PARTS[g.status]), h('td', {}, list(g, 'data')), h('td', {}, list(g, 'witness')),
        h('td', { class: 'num' }, g.status === 'red' && h('button', { class: 'link danger', 'aria-label': `Give up what is missing of group ${g.group}`, onclick: guard(() => restart(g)) }, 'Give up what is missing'))))))));
}

async function manage(p, id, alive) {
  const part = (name, f) => f.catch((e) => h('section', { class: 'card danger' }, `${name}: ${e.message}`));
  const [st, list, saved, who] = await Promise.all([may('monitor') && api('GET', '/_pudu/status'), api('GET', '/_cat/indices/*?format=json&bytes=b'),
    may('backups') && part('Backups', backups({ alive })), (!me.on || may('users') || may('keys')) && part('Users', access())]);
  if (!st) return h('div', { class: 'stack' }, h('h1', {}, 'Manage'), saved, who);
  const tile = (l, v) => h('div', { class: 'card tile' }, h('div', { class: 'muted' }, l), h('div', { class: 'v' }, v));
  const up = st.uptime_seconds;
  const act = (n, t, f, cls = '') => h('button', { class: `link ${cls}`, 'aria-label': `${t} ${n}`, onclick: guard(f) }, t);
  return h('div', { class: 'stack' }, h('h1', {}, 'Manage'),
    h('div', { class: 'tiles' }, tile('Documents', big(st.docs)), tile('Disk', bytes(st.disk_bytes)), tile('Memory', bytes(st.memory.private_bytes)), tile('Uptime', up < 60 ? `${up} s` : up < 3600 ? `${Math.floor(up / 60)} min` : up < 172800 ? `${Math.floor(up / 3600)} h` : `${Math.floor(up / 86400)} days`), tile('Version', st.version)),
    st.cluster && nodes(st.cluster),
    st.cluster?.groups?.length > 0 && groups(st.cluster),
    h('section', { class: 'card' }, h('div', { class: 'head' }, h('h2', {}, 'Indices')), h('div', { class: 'scroll' }, h('table', {},
      h('thead', {}, h('tr', {}, h('th', {}, 'Name'), h('th', { class: 'num' }, 'Documents'), h('th', { class: 'num' }, 'Disk'), h('th', { class: 'num' }, 'Bytes per document'), h('th', {}))),
      h('tbody', {}, list.map((i) => h('tr', {}, ...(i.status === 'close' ? [h('td', {}, i.index), h('td', { class: 'num muted', colspan: 3 }, 'closed')] : [
        h('td', {}, h('a', { href: link('discover', { i: i.index, from: '' }) }, i.index)), h('td', { class: 'num' }, num(Number(i['docs.count']))), h('td', { class: 'num' }, bytes(Number(i['store.size']))),
        h('td', { class: 'num' }, Number(i['docs.count']) ? num(Math.round(i['store.size'] / i['docs.count'])) : '–')]),
        h('td', { class: 'num' }, i.status === 'close'
          ? act(i.index, 'Open', async () => { await api('POST', `/${enc(i.index)}/_open`); route(); })
          : [act(i.index, 'Merge', async () => { await api('POST', `/${enc(i.index)}/_forcemerge`); route(); }),
            act(i.index, 'Close', async () => { if (confirm(`Close ${i.index}? Nobody can search it or write to it until it is opened again.`)) { await api('POST', `/${enc(i.index)}/_close`); route(); } })],
          act(i.index, 'Delete', async () => { if (prompt(`This deletes all documents of ${i.index} for good. Type its name to confirm.`) === i.index) { await api('DELETE', `/${enc(i.index)}`); route(); } }, 'danger')))))))),
    saved, who,
    h('section', { class: 'card' }, h('div', { class: 'head' }, h('h2', {}, 'Pipelines')), st.pipelines.length
      ? dataTable(['Name', 'Received', 'Stored', 'Rejected'], st.pipelines.map((x) => [x.name, x.received, x.stored, x.rejected]))
      : h('p', { class: 'muted' }, 'None. Start Pudu with --pipeline my.conf to run a Logstash-syntax pipeline.')),
    h('section', { class: 'card' }, h('div', { class: 'head' }, h('h2', {}, 'Retention')), st.retention.length
      ? h('ul', {}, st.retention.map((r) => h('li', {}, `${r.pattern}: `, [r.max_age && `delete after ${r.max_age}`, r.max_size_mb && `keep at most ${r.max_size_mb} MB`].filter(Boolean).join(', '))))
      : h('p', { class: 'muted' }, 'No rules: data is kept until it is deleted. Add [[retention]] to pudu.toml to change that.')));
}

addEventListener('hashchange', route);
addEventListener('logged-out', () => { if (me.user) { me.on = true; me.user = null; route(); } });
Object.assign(me, await api('GET', '/_pudu/login'));
comeBack();
head();
route();
