// The panels of a dashboard. Simple ones have a metric, a field and a split; imported ones may
// have several values made of formulas, and several groups.

import { barList, dataTable, h, time, timeChart } from './charts.js';
import { UNITS, api, flat, idx, move, ms, pick, plain, rangeOf, show, span, stepFor, timeFilter, writer } from './lib.js';

export const METRICS = { count: 'Count', avg: 'Average', sum: 'Sum', min: 'Minimum', max: 'Maximum', cardinality: 'Unique values', p50: 'Median', p95: '95th percentile', p99: '99th percentile' };
/** The panels that show numbers. */
export const VALUED = { bar: 'Bars over time', line: 'Line over time', top: 'Top values', metric: 'Single number', table: 'Table of top values' };
export const TYPES = { ...VALUED, docs: 'Newest documents', text: 'Text' };

export function metricName(d) {
  return d.metric === 'count' ? 'Count' : `${METRICS[d.metric]} of ${plain(d.field)}`;
}

/** Kibana reads `a b` as "a or b", so imported panels say which operator they mean. */
const lucene = (query, operator = 'AND') => ({ query_string: { query, default_operator: operator } });

// ---- Values ----------------------------------------------------------------

function valuesOf(d) {
  return d.values || [{ name: metricName(d), parts: { p: { metric: d.metric, field: d.field } }, math: 'p' }];
}

function groupsOf(d, timed) {
  const time = d.time ?? '@timestamp';
  const l = d.groups || (d.split ? [{ field: d.split, name: plain(d.split), size: d.type === 'top' ? 10 : 50, value: 0 }] : []);
  return timed && !l[0]?.time ? [{ time, name: 'Time' }, ...l] : l;
}

/** The aggregation of a number, `null` for counting documents. */
function metricAgg({ metric, field, value, sort }) {
  if (metric === 'count') return null;
  if (/^p[\d.]+$/.test(metric)) return { percentiles: { field, percents: [Number(metric.slice(1))] } };
  if (metric === 'rank') return { percentile_ranks: { field, values: [value] } };
  if (metric === 'std_deviation') return { extended_stats: { field } };
  if (metric === 'last') return { top_metrics: { metrics: [{ field }], sort: { [sort || '@timestamp']: 'desc' } } };
  return { [metric]: { field } };
}

/** The aggregations of all values that look at the same time range. */
function aggsOf(values, shift, r) {
  const out = {};
  values.forEach((v, i) => Object.entries(v.parts).forEach(([k, x]) => {
    if ((x.shift || '') !== shift) return;
    const m = metricAgg(x);
    const only = [x.query && lucene(x.query, r.operator), x.recent && { range: { [r.time]: { gt: Math.round(r.to - span(x.recent)), lte: Math.round(r.to) } } }].filter(Boolean);
    if (only.length) out[`${i}${k}`] = { filter: { bool: { filter: only } }, ...(m && { aggs: { m } }) };
    else if (m) out[`${i}${k}`] = m;
  }));
  return out;
}

const filtered = (x) => x.query || x.recent;

function partOf(x, b) {
  if (!b) return x.metric === 'count' || x.metric === 'sum' || x.metric === 'cardinality' ? 0 : null;
  if (x.metric === 'count') return b.doc_count;
  const m = filtered(x) ? b.m : b;
  if (x.metric === 'std_deviation') return m.std_deviation;
  if (x.metric === 'last') return m.top[0]?.metrics[x.field] ?? null;
  return m.values ? Object.values(m.values)[0] ?? null : m.value;
}

function readParts(values, shift, bucket, into) {
  values.forEach((v, i) => Object.entries(v.parts).forEach(([k, x]) => {
    if ((x.shift || '') !== shift) return;
    const own = filtered(x) || x.metric !== 'count';
    into[`${i}${k}`] = partOf(x, bucket && (own ? bucket[`${i}${k}`] : bucket));
  }));
}

/** The parts of a bucket that does not exist. */
function nothing(values) {
  const out = {};
  values.forEach((v) => Object.values(v.parts).forEach((x) => readParts(values, x.shift || '', null, out)));
  return out;
}

/** How a bucket is found by the value at `i`, to sort by it. */
function orderPath(values, i) {
  const x = Object.values(values[i]?.parts || {})[0];
  if (!x || typeof values[i].math !== 'string' || x.shift || x.metric === 'last') return '_count';
  const at = `${i}${values[i].math}`;
  if (x.metric === 'count') return filtered(x) ? `${at}>_count` : '_count';
  const inner = filtered(x) ? `${at}>m` : at;
  if (x.metric[0] === 'p' || x.metric === 'rank') return `${inner}.${x.metric === 'rank' ? x.value : x.metric.slice(1)}`;
  return x.metric === 'std_deviation' ? `${inner}.std_deviation` : inner;
}

const PLAIN = {
  add: (a, b) => a + b, subtract: (a, b) => a - b, multiply: (a, b) => a * b, divide: (a, b) => a / b,
  mod: (a, b) => a % b, pow: (a, b) => a ** (b ?? 2), log: (a, b) => (b ? Math.log(a) / Math.log(b) : Math.log(a)),
  abs: Math.abs, cbrt: Math.cbrt, ceil: Math.ceil, floor: Math.floor, fix: Math.trunc, sqrt: Math.sqrt, exp: Math.exp,
  square: (a) => a * a, cube: (a) => a ** 3, clamp: (a, lo, hi) => Math.min(hi, Math.max(lo, a)),
  round: (a, n = 0) => Math.round(a * 10 ** n) / 10 ** n, pick_max: Math.max, pick_min: Math.min,
  gt: (a, b) => a > b, gte: (a, b) => a >= b, lt: (a, b) => a < b, lte: (a, b) => a <= b,
};

/** The value of a formula for the row `i`. Some functions look at the rows before, or at all. */
function evaluate(math, rows, i, pre, r) {
  if (math === null || typeof math === 'number') return math;
  if (typeof math === 'string') return rows[i]?.parts[pre + math] ?? null;
  const at = (n, j) => evaluate(math.args[n], rows, j, pre, r);
  const known = (l) => l.filter((v) => v !== null && v !== undefined);
  const all = () => known(rows.map((_, j) => at(0, j)));
  const sum = (l) => l.reduce((a, b) => a + b, 0);
  const now = math.fn === 'ifelse' || !math.args.length ? null : at(0, i);
  switch (math.fn) {
    case 'ifelse': return at(at(0, i) ? 1 : 2, i);
    case 'time_range': return r.to - r.from;
    case 'interval': return r.width;
    case 'now': return Date.now();
    // Nothing compares to a missing value but itself.
    case 'ne': return now !== at(1, i);
    case 'eq': return now === at(1, i);
    case 'and': return Boolean(now && at(1, i));
    case 'or': return Boolean(now || at(1, i));
    case 'defaults': return now ?? at(1, i);
    case 'cumulative_sum': return sum(known(rows.slice(0, i + 1).map((_, j) => at(0, j))));
    case 'differences': case 'counter_rate': {
      const old = i ? at(0, i - 1) : null;
      if (old === null || now === null) return null;
      return math.fn === 'counter_rate' && now < old ? now : now - old;
    }
    case 'moving_average': {
      const l = known(rows.slice(Math.max(0, i - math.args[1]), i).map((_, j) => at(0, j + Math.max(0, i - math.args[1]))));
      return l.length ? sum(l) / l.length : null;
    }
    case 'per': return now === null || !r.width ? now : now * span(`1${math.args[1]}`) / r.width;
    case 'overall_sum': return sum(all());
    case 'overall_average': return sum(all()) / all().length;
    case 'overall_min': return Math.min(...all());
    case 'overall_max': return Math.max(...all());
    default: {
      const args = math.args.map((_, n) => at(n, i));
      if (args.includes(null)) return null;
      const v = PLAIN[math.fn](...args);
      return typeof v !== 'number' || Number.isFinite(v) ? v : null;
    }
  }
}

const valueAt = (v, n, rows, i, r) => evaluate(v.math, rows, i, String(n), r);

// ---- Groups ----------------------------------------------------------------

/** Every group with what is needed to ask for it, for one time range. */
function groupAgg(g, values, r) {
  if (g.time) {
    const cal = /^1[dwMqy]$/.test(g.interval || '') && !r.step ? { calendar_interval: g.interval } : { fixed_interval: `${r.step || span(g.interval)}ms` };
    const zone = cal.calendar_interval && Intl.DateTimeFormat().resolvedOptions().timeZone;
    return { date_histogram: { field: g.time, ...cal, ...(zone && { time_zone: zone }), min_doc_count: r.whole ? 0 : 1, ...(r.whole && { extended_bounds: { min: Math.round(r.from), max: Math.round(r.to) } }) } };
  }
  if (g.filters) return { filters: { filters: Object.fromEntries(g.filters.map((f, i) => [`f${i}`, f.query ? lucene(f.query, r.operator) : { match_all: {} }])) } };
  if (g.ranges) return { range: { field: g.field, ranges: g.ranges.map(({ name, from, to }) => ({ key: name, from, to })) } };
  if (g.histogram) return { histogram: { field: g.field, interval: g.every || g.histogram, min_doc_count: 1 } };
  const by = g.sort === 'key' ? '_key' : g.value === undefined ? '_count' : orderPath(values, g.value);
  const least = g.value !== undefined && Object.values(values[g.value]?.parts || {})[0]?.metric === 'min';
  return { terms: { field: g.field, size: g.size || 10, order: { [by]: g.asc || least ? 'asc' : 'desc' }, missing: g.missing, include: g.include, exclude: g.exclude } };
}

function bucketsOf(g, agg, r) {
  if (g.filters) return g.filters.map((f, i) => ({ ...agg.buckets[`f${i}`], key: `f${i}`, label: f.name }));
  return agg.buckets.map((b) => ({ ...b, label: g.time ? (r.width < UNITS.d ? time(b.key) : time(b.key).slice(0, 10)) : b.key_as_string ?? String(b.key) }));
}

/** The numeric steps of `histogram: auto` depend on the values. */
async function sized(groups, ask) {
  for (const g of groups) {
    if (g.histogram !== 'auto') continue;
    const r = await ask({ a: { min: { field: g.field } }, b: { max: { field: g.field } } });
    const raw = ((r.b.value ?? 1) - (r.a.value ?? 0)) / 20 || 1;
    const mag = 10 ** Math.floor(Math.log10(raw));
    g.every = [1, 2, 2.5, 5, 10].find((m) => m * mag >= raw) * mag;
  }
}

// ---- Panels ----------------------------------------------------------------

/** Buckets as rows: the labels of their groups, and the parts of their values. */
async function rowsOf(groups, values, r, ask) {
  const shifts = [...new Set(['', ...values.flatMap((v) => Object.values(v.parts).map((x) => x.shift || ''))])];
  const rows = new Map();
  let names = null;
  const answers = await Promise.all(shifts.map((s) => {
    const at = { ...r, from: s ? move(r.from, s, true) : r.from, to: s ? move(r.to, s, true) : r.to };
    const own = aggsOf(values, s, at);
    const nested = groups.reduceRight((aggs, g) => ({ g: { ...groupAgg(g, values, at), aggs } }), own);
    // What is sorted by may be missing in another time range.
    const aggs = { all: { filter: { match_all: {} }, aggs: { ...own, ...nested } } };
    if (s === '' && r.whole && groups[1]) aggs.names = { ...groupAgg({ ...groups[1], size: Math.min(r.most, groups[1].size || r.most) }, values, at), aggs: own };
    return ask(aggs, s && at);
  }));
  answers.forEach((a, n) => {
    if (a.names) names = bucketsOf(groups[1], a.names, r).slice(0, r.most).map((b) => b.label);
    const starts = [...rows.values()].map((x) => x.keys[0]);
    const walk = (depth, bucket, keys, labels) => {
      if (depth === groups.length) {
        const id = JSON.stringify(keys);
        if (!rows.has(id)) {
          // Only the time range that is shown decides which rows there are.
          if (n) return;
          rows.set(id, { keys, labels, count: bucket.doc_count, parts: nothing(values) });
        }
        readParts(values, shifts[n], bucket, rows.get(id).parts);
        return;
      }
      const g = groups[depth];
      for (const b of bucketsOf(g, bucket.g, r)) {
        let key = b.key;
        if (g.time && n) {
          const t = move(key, shifts[n]);
          key = depth ? t : starts.reduce((x, y) => (Math.abs(y - t) < Math.abs(x - t) ? y : x), starts[0]);
        }
        walk(depth + 1, b, [...keys, key], [...labels, b.label]);
      }
    };
    walk(0, a.all, [], []);
  });
  return { rows: [...rows.values()], names, all: answers[0].all };
}

/** Lines or stacked bars: one for each value and each of the largest groups. */
function seriesFrom(values, groups, { rows, names, all }, slots, r) {
  const times = all.g.buckets.map((b) => b.key);
  const line = (list, v, n, additive) => times.map((t, i) => ({ t, v: valueAt(v, n, list, i, r) ?? (additive ? 0 : null) }));
  const none = { parts: nothing(values) };
  if (!groups[1]) {
    const by = new Map(rows.map((r) => [r.keys[0], r]));
    const list = times.map((t) => by.get(t) || none);
    return values.map((v, n) => ({ name: v.name, slot: n % 8 + 1, of: n, points: line(list, v, n, false) }));
  }
  // A group keeps its colour while the page is open, whatever is filtered.
  const many = values.length > 1;
  const free = () => [1, 2, 3, 4, 5, 6, 7].find((x) => ![...slots.values()].includes(x)) || 8;
  const out = [];
  for (const name of names || []) {
    const by = new Map(rows.filter((r) => r.labels[1] === name).map((r) => [r.keys[0], r]));
    values.forEach((v, n) => {
      const label = many ? `${name} · ${v.name}` : name;
      if (!slots.has(label)) slots.set(label, free());
      const list = times.map((t) => by.get(t) || none);
      out.push({ name: label, slot: slots.get(label), of: n, points: line(list, v, n, additive(v)) });
    });
  }
  out.sort((a, b) => a.slot - b.slot);
  if (r.rest && !many && additive(values[0]) && !groups[1].filters && !groups[1].ranges) {
    const total = all.g.buckets.map((b) => { const parts = {}; readParts(values, '', b, parts); return { parts }; });
    const rest = times.map((t, i) => ({ t, v: Math.max(0, valueAt(values[0], 0, total, i, r) - out.reduce((a, x) => a + x.points[i].v, 0)) }));
    if (rest.some((x) => x.v > 0)) out.push({ name: 'Other', slot: 8, points: rest });
  }
  return out;
}

/** One line for each value from those of all groups. */
function combined(series, values) {
  return values.map((v, n) => {
    const own = series.filter((x) => x.of === n);
    const at = (i) => {
      const l = own.map((x) => x.points[i].v).filter((x) => x !== null && x !== undefined);
      if (!l.length) return null;
      if (v.combine === 'min' || v.combine === 'max') return Math[v.combine](...l);
      return l.reduce((a, b) => a + b, 0) / (v.combine === 'mean' ? l.length : 1);
    };
    let points = (series[0]?.points || []).map((x, i) => ({ t: x.t, v: at(i) }));
    if (v.combine === 'overall_sum') {
      const total = points.reduce((a, x) => a + (x.v || 0), 0);
      points = points.map((x) => ({ ...x, v: total }));
    }
    return { name: v.name, slot: n % 8 + 1, of: n, points };
  });
}

/** The newest value of a line, of a bucket that is over if there is one. */
function newest(s, r) {
  const known = s.points.filter((x) => x.v !== null && x.v !== undefined);
  return (known.filter((x) => x.t + r.width <= r.to).pop() || known.pop())?.v ?? null;
}

/** Whether the values of groups add up to that of all documents. */
function additive(v) {
  return typeof v.math === 'string' && ['count', 'sum'].includes(v.parts[v.math].metric) && !v.parts[v.math].shift;
}

function percentages(series) {
  return series.map((s) => ({ ...s, points: s.points.map((x, i) => {
    const total = series.reduce((a, y) => a + Math.abs(y.points[i].v || 0), 0);
    return { t: x.t, v: total ? (x.v || 0) / total : null };
  }) }));
}

/** One screen of documents. */
async function documents(d, query) {
  const time = d.time ?? '@timestamp';
  const r = await api('POST', `/${idx(d.index)}/_search?ignore_unavailable=true`, { size: 50, query, runtime_mappings: d.runtime, sort: d.sort || (time ? [{ [time]: { order: 'desc', unmapped_type: 'date' } }] : undefined) });
  if (!r.hits.hits.length) return h('div', { class: 'empty' }, 'No data in this time range');
  const cols = d.columns || [];
  return h('div', { class: 'scroll tall' }, h('table', { class: 'docs' },
    h('thead', {}, h('tr', {}, time && h('th', {}, 'Time'), cols.length ? cols.map((c) => h('th', {}, c)) : h('th', {}, 'Document'))),
    h('tbody', {}, r.hits.hits.map((hit) => {
      const src = flat(hit._source);
      return h('tr', {}, time && h('td', { class: 'time' }, pick(hit._source, time).length ? moment(pick(hit._source, time)[0]) : '–'),
        cols.length
          ? cols.map((c) => { const l = pick(hit._source, c); return h('td', {}, l.length ? show(l.length > 1 ? l : l[0]) : h('span', { class: 'muted' }, '–')); })
          : h('td', {}, h('div', { class: 'sum' }, src.filter(([k]) => k !== time).sort((a, b) => (b[0] === 'message') - (a[0] === 'message')).slice(0, 40).map(([k, v]) => [h('span', { class: 'k' }, `${k}: `), show(v), '  ']))));
    }))));
}

const moment = (v) => { const d = new Date(v); return Number.isNaN(+d) ? show(v) : time(d, true); };

/** The parts of Markdown that notes on dashboards use. The text only goes in as text. */
export function markdown(text) {
  const spans = (s) => {
    const out = [];
    let rest = s;
    const re = /\*\*(.+?)\*\*|__(.+?)__|`([^`]+)`|!?\[([^\]]*)\]\(([^)\s]+)[^)]*\)|\*([^*\s][^*]*)\*/;
    for (let m = re.exec(rest); m; m = re.exec(rest)) {
      out.push(rest.slice(0, m.index));
      if (m[1] || m[2]) out.push(h('b', {}, m[1] || m[2]));
      else if (m[3]) out.push(h('code', {}, m[3]));
      else if (m[5]) out.push(/^https?:\/\//.test(m[5]) ? h('a', { href: m[5], rel: 'noreferrer', target: '_blank' }, m[4] || m[5]) : m[4]);
      else out.push(h('i', {}, m[6]));
      rest = rest.slice(m.index + m[0].length);
    }
    return [...out, rest];
  };
  const out = [];
  let list = null;
  for (const block of text.replace(/\r/g, '').split(/\n\s*\n/)) {
    let para = [];
    const end = () => { if (para.length) out.push(h('p', {}, para.flatMap((x, i) => (i ? [' ', ...spans(x)] : spans(x))))); para = []; };
    list = null;
    for (const l of block.split('\n')) {
      const head = /^\s*(#{1,6})\s+(.*)$/.exec(l);
      const item = /^\s*(?:[-*+]|\d+\.)\s+(.*)$/.exec(l);
      if (head) { end(); out.push(h(head[1].length < 3 ? 'h2' : 'h3', {}, spans(head[2]))); } else if (item) {
        end();
        if (!list) { list = h('ul', {}); out.push(list); }
        list.append(h('li', {}, spans(item[1])));
      } else if (/^\s*(?:-{3,}|\*{3,})\s*$/.test(l)) { end(); out.push(h('hr', {})); } else if (l.trim()) para.push(l.trim());
    }
    end();
  }
  return h('div', { class: 'text' }, out);
}

/** One large number, or several smaller ones. */
function numbers(list, title) {
  const one = list.length === 1;
  return list.map((x) => h('div', { class: one ? '' : 'part' }, h('div', { class: one ? 'hero' : 'v' }, x.write(x.value)), x.name !== title && h('div', { class: 'muted' }, x.name)));
}

/** A panel, and a function that loads it. `all`: what the dashboard filters by. */
export function panel(d, p, all, slots, tools, onRange) {
  const box = h('div', {});
  let asTable = false;
  let last;
  const drawn = ['bar', 'line', 'top'].includes(d.type);
  const sw = h('button', { class: 'link small', hidden: !drawn, onclick: () => { asTable = !asTable; sw.textContent = asTable ? 'Chart' : 'Table'; last?.(); } }, 'Table');
  const own = d.filter?.length && h('span', { class: 'muted small', title: JSON.stringify(d.filter, null, 1) }, 'filtered');
  const el = h('section', { class: `card s${Math.min(12, Math.max(1, Math.round((d.width || 3) * 2)))}` }, h('div', { class: 'head' }, h('h2', { title: d.title }, d.title), own, h('span', { class: 'tools' }, sw, tools)), box);
  const draw = async () => {
    if (d.type === 'text') return () => box.replaceChildren(markdown(d.text || ''));
    const field = d.time ?? '@timestamp';
    const range = rangeOf(d.range || p);
    const where = (r) => {
      const filter = [...timeFilter(r, field), ...(all.filter || []), ...(d.filter || [])];
      for (const [q, o] of [[d.query, d.operator], [p.q, all.operator]]) if (q) filter.push(lucene(q, o));
      return { bool: { filter } };
    };
    if (d.type === 'docs') { const t = await documents(d, where(range)); return () => box.replaceChildren(t); }
    const ask = async (aggs, at) => (await api('POST', `/${idx(d.index)}/_search?ignore_unavailable=true`, { size: 0, query: where(at ? { from: String(Math.round(at.from)), to: String(Math.round(at.to)) } : range), runtime_mappings: d.runtime, aggs })).aggregations || {};
    const chart = d.type === 'bar' || d.type === 'line';
    // The newest value is that of the last bucket over time.
    const timed = chart || d.last;
    const values = valuesOf(d);
    const groups = groupsOf(d, timed).map((g) => ({ ...g }));
    await sized(groups, ask);
    let [from, to] = [ms(range.from || '0'), ms(range.to, true)];
    const g = groups.find((x) => x.time);
    if (!range.from && g) {
      const r = await ask({ a: { min: { field: g.time } }, b: { max: { field: g.time } } });
      [from, to] = [r.a?.value ?? to - 1, r.b?.value ?? to];
    }
    // The interval that was asked for, unless that would be too many buckets.
    const fits = g?.interval && span(g.interval) && (to - from) / span(g.interval) <= 400;
    const step = g && (fits ? span(g.interval) : stepFor(from, to));
    const together = values.some((v) => v.combine);
    const r = { from, to, most: together || d.last ? 200 : 7, rest: chart && !together, time: field, operator: d.operator, width: step, whole: timed, step: fits && /^1[dwMqy]$/.test(g.interval) ? 0 : step };
    const found = await rowsOf(groups, values, r, ask);
    if (!found.all) return () => box.replaceChildren(h('div', { class: 'empty' }, 'No index matches'));
    const as = (v) => JSON.stringify([v.format, v.prefix, v.suffix]);
    const write = writer(d.percent ? { format: 'percent' } : values.every((v) => as(v) === as(values[0])) ? values[0] : {});
    if (timed) {
      let series = seriesFrom(values, groups, found, slots, r);
      if (together) series = combined(series, values);
      // What is still being counted would look like a drop.
      if (/"fn":"(per|differences|counter_rate)"/.test(JSON.stringify(values))) {
        series = series.map((s) => ({ ...s, points: s.points.map((x) => (x.t + step > to ? { t: x.t, v: null } : x)) }));
      }
      if (d.percent) series = percentages(series);
      if (!chart) {
        const list = series.map((s) => ({ name: s.name, value: newest(s, r), write: writer(values[s.of]) }));
        if (d.type === 'metric') return () => box.replaceChildren(...numbers(list, d.title));
        list.sort((a, b) => b.value - a.value);
        return () => box.replaceChildren(d.type === 'table' || asTable
          ? h('div', { class: 'tall' }, dataTable(['', 'Value'], list.map((x) => [x.name, x.write(x.value)])))
          : barList(list.slice(0, 20), { label: d.title, format: write }));
      }
      return () => box.replaceChildren(asTable
        ? dataTable(['Time', ...series.map((x) => x.name)], (series[0]?.points || []).map((x, i) => [time(x.t), ...series.map((y) => write(y.points[i].v))]))
        : timeChart(series, { type: d.type, step, height: 200, label: d.title, format: write, onRange }));
    }
    const { rows } = found;
    // Functions over time stay within the other groups.
    const at = groups.findIndex((x) => x.time);
    const parts = new Map();
    rows.forEach((x) => { const k = at < 0 ? '' : JSON.stringify(x.keys.filter((_, i) => i !== at)); if (!parts.has(k)) parts.set(k, []); parts.get(k).push(x); x.list = parts.get(k); x.i = x.list.length - 1; });
    const cells = rows.map((x) => values.map((v, n) => valueAt(v, n, x.list, x.i, r)));
    if (d.type === 'metric' || !groups.length) {
      return () => box.replaceChildren(...numbers(values.map((v, n) => ({ name: v.name, value: cells[0][n], write: writer(v) })), d.title));
    }
    const writers = values.map(writer);
    const count = !d.values && d.metric !== 'count';
    const table = () => dataTable([...groups.map((x) => x.name || ''), ...values.map((v) => v.name), ...(count ? ['Count'] : [])],
      rows.map((x, i) => [...x.labels, ...cells[i].map((v, n) => writers[n](v)), ...(count ? [x.count] : [])]), groups.length);
    const negative = cells.some((x) => x[0] < 0);
    return () => box.replaceChildren(d.type === 'table' || asTable || negative
      ? h('div', { class: 'tall' }, rows.length ? table() : h('div', { class: 'empty' }, 'No data in this time range'))
      : barList(rows.map((x, i) => ({ name: x.labels.join(' · '), value: cells[i][0] })), { label: d.title, format: write }));
  };
  const load = async () => {
    box.classList.add('stale');
    try {
      last = await draw();
      last();
    } catch (e) {
      box.replaceChildren(h('div', { class: 'empty' }, e.message));
    } finally {
      box.classList.remove('stale');
    }
  };
  return { el, load };
}
