// Alert rules: what they found, and a form to change them.

import { h, num, time, timeChart } from './charts.js';
import { api, enc, fieldsOf, guard, idx, indexNames, patterns, plain, span, toast } from './lib.js';

const METRICS = {
  count: 'Number of documents', share: 'Percent of documents that …', avg: 'Average', sum: 'Sum', min: 'Minimum', max: 'Maximum',
  cardinality: 'Unique values', percentile: 'Percentile',
};
const ACTIONS = { webhook: 'Webhook', slack: 'Slack, Mattermost, Discord', email: 'Mail', log: 'Log of the server' };
const STATES = {
  firing: ['▲', 'Firing', 'danger'], error: ['✕', 'Error', 'danger'], pending: ['◔', 'Pending', ''], ok: ['✓', 'OK', 'muted'],
  waiting: ['…', 'Not run yet', 'muted'], disabled: ['–', 'Off', 'muted'], recovered: ['✓', 'Recovered', 'muted'],
};

const state = (s) => { const [icon, text, cls] = STATES[s] || ['', s, '']; return h('span', { class: `nowrap ${cls}` }, `${icon} ${text}`); };
const at = (t) => (t ? time(+new Date(t)) : '–');
const list = (x) => (Array.isArray(x) ? x : x ? [x] : []);

/** What a rule watches, in words. */
function words(r) {
  const f = plain(r.field || '');
  const what = { count: 'documents', share: 'percent of documents', cardinality: `unique ${f}`, percentile: `percentile ${r.percentile} of ${f}` }[r.metric || 'count'] || `${METRICS[r.metric].toLowerCase()} of ${f}`;
  const limit = [r.above !== undefined && r.above !== null && `above ${num(r.above)}`, r.below !== undefined && r.below !== null && `below ${num(r.below)}`].filter(Boolean).join(' or ');
  const by = list(r.group_by).map(plain).join(', ');
  return `${what} in ${r.window || '5m'} ${limit}${by && `, for each ${by}`}`;
}

/** The last messages, of one rule or of all. */
async function history(id) {
  const r = await api('POST', '/pudu-alerts/_search?ignore_unavailable=true', {
    size: 30, sort: [{ '@timestamp': 'desc' }], query: id ? { term: { 'rule.id': id } } : { match_all: {} },
  });
  const hits = r.hits.hits.map((x) => x._source);
  if (!hits.length) return h('p', { class: 'muted' }, 'Nothing yet.');
  const sent = (d) => {
    if (d.muted) return 'Muted';
    return list(d.actions).map((a) => h('div', { class: a.ok ? '' : 'danger' }, a.ok ? `✓ ${a.type}` : `✕ ${a.type}: ${a.error}`));
  };
  return h('div', { class: 'scroll' }, h('table', {},
    h('thead', {}, h('tr', {}, ['Time', '', !id && 'Rule', 'Message', 'Sent'].filter((x) => x !== false).map((t) => h('th', {}, t)))),
    h('tbody', {}, hits.map((d) => h('tr', {}, h('td', { class: 'nowrap' }, at(d['@timestamp'])), h('td', {}, state(d.status)),
      !id && h('td', {}, h('a', { href: `#/alerts/${enc(d.rule.id)}` }, d.rule.name || d.rule.id)), h('td', { class: 'lines' }, d.error || d.message), h('td', {}, sent(d)))))));
}

export async function alerts(id, page) {
  const { alive, leave, route } = page;
  if (id) return edit(id === 'new' ? null : id, page);
  const table = h('div', { class: 'card' });
  const past = h('div', {});
  const load = async () => {
    const [{ alerts: l }, rows] = await Promise.all([api('GET', '/_pudu/alert'), history()]);
    const order = Object.keys(STATES);
    l.sort((a, b) => order.indexOf(a.status) - order.indexOf(b.status) || (a.rule.name || a.id).localeCompare(b.rule.name || b.id));
    const act = (a, t, f, cls = '') => h('button', { class: `link edits ${cls}`, 'aria-label': `${t} ${a.rule.name || a.id}`, onclick: guard(async () => { await f(); await load(); }) }, t);
    const url = (a) => `/_pudu/alert/${enc(a.id)}`;
    table.replaceChildren(l.length ? h('div', { class: 'scroll' }, h('table', {},
      h('thead', {}, h('tr', {}, ['', 'Rule', 'Alerts when', 'Now', 'Last run', ''].map((t, i) => h('th', { class: i === 3 ? 'num' : '' }, t)))),
      h('tbody', {}, l.map((a) => h('tr', {},
        h('td', {}, state(a.status), a.muted_until && h('div', { class: 'muted small nowrap' }, `Muted until ${at(a.muted_until)}`)),
        h('td', {}, h('a', { href: `#/alerts/${enc(a.id)}` }, a.rule.name || a.id), h('div', { class: 'muted small' }, a.rule.index)),
        h('td', {}, words(a.rule), a.firing.length > 0 && h('div', { class: 'small' }, `Since ${at(a.firing[0].since)}`, a.firing[0].group.length > 0 && `: ${a.firing.slice(0, 5).map((f) => f.group.join(', ')).join('; ')}${a.firing.length > 5 ? ` and ${a.firing.length - 5} more` : ''}`),
          a.last?.error && h('div', { class: 'danger small' }, a.last.error), a.undelivered > 0 && h('div', { class: 'danger small' }, `${a.undelivered} not delivered yet`)),
        h('td', { class: 'num' }, a.last ? num(a.last.value) : '–'), h('td', { class: 'nowrap' }, at(a.last?.time)),
        h('td', { class: 'num nowrap' },
          a.muted_until ? act(a, 'Unmute', () => api('DELETE', `${url(a)}/_mute`)) : act(a, 'Mute 1 h', () => api('POST', `${url(a)}/_mute?for=1h`)),
          act(a, a.rule.enabled === false ? 'Turn on' : 'Turn off', () => api('PUT', url(a), { ...a.rule, updated: undefined, enabled: a.rule.enabled === false })),
          act(a, 'Delete', async () => { if (confirm(`Delete the rule "${a.rule.name || a.id}"?`)) await api('DELETE', url(a)); }, 'danger')))))))
      : h('div', { class: 'empty' }, 'No rules yet. A rule searches every so often, and tells someone when a number is too high or too low.'));
    past.replaceChildren(rows);
  };
  await load();
  if (!alive()) return null;
  let busy = false;
  const timer = setInterval(async () => {
    if (busy || document.hidden || table.contains(document.activeElement)) return;
    busy = true;
    await load().catch(() => {});
    busy = false;
  }, 5000);
  leave(() => clearInterval(timer));
  return h('div', { class: 'stack' },
    h('div', { class: 'bar' }, h('h1', { class: 'grow' }, 'Alerts'), h('button', { class: 'primary edits', onclick: () => { location.hash = '#/alerts/new'; } }, 'New rule')),
    table, h('section', { class: 'card' }, h('div', { class: 'head' }, h('h2', {}, 'Messages')), past));
}

const query = (q) => (!q || q === '*' ? { match_all: {} } : typeof q === 'object' ? q : { query_string: { query: q, default_operator: 'AND' } });

/** The number of a rule over the last windows, with its limits. */
async function preview(r) {
  const window = span(r.window);
  const step = Math.max(1000, window), to = Date.now(), from = to - step * 60;
  const t = r.time_field || '@timestamp', m = r.metric || 'count';
  const agg = m === 'share' ? { filter: query(r.match) } : m === 'percentile' ? { percentiles: { field: r.field, percents: [r.percentile], keyed: false } } : { [m]: { field: r.field } };
  const over = { date_histogram: { field: t, fixed_interval: `${step}ms`, offset: `${to % step}ms`, min_doc_count: 0, extended_bounds: { min: from, max: to - 1 } }, ...(m !== 'count' && { aggs: { v: agg } }) };
  const by = list(r.group_by)[0];
  const res = await api('POST', `/${idx(r.index)}/_search?ignore_unavailable=true`, {
    size: 0, query: { bool: { filter: [query(r.query), { range: { [t]: { gte: from, lt: to, format: 'epoch_millis' } } }] } },
    aggs: by ? { g: { terms: { field: by, size: 6 }, aggs: { over } } } : { over },
  });
  const value = (b) => (m === 'count' ? b.doc_count : m === 'share' ? (b.doc_count ? b.v.doc_count * 100 / b.doc_count : null) : m === 'percentile' ? b.v.values[0].value : b.doc_count ? b.v.value : null);
  const line = (name, slot, bs = []) => { const at = new Map(bs.map((b) => [b.key, value(b)])); return { name, slot, points: Array.from({ length: 60 }, (_, i) => ({ t: from + i * step, v: at.get(from + i * step) ?? (m === 'count' ? 0 : null) })) }; };
  const a = res.aggregations || {};
  const series = by ? (a.g?.buckets || []).map((b, i) => line(b.key_as_string || String(b.key), i + 1, b.over.buckets)) : [line('Value', 1, a.over?.buckets)];
  if (!series.length || series.every((x) => x.points.every((p) => p.v === null))) return h('p', { class: 'muted' }, 'No documents in this time.');
  const limits = [r.above !== undefined && { name: `Above ${num(r.above)}`, v: r.above }, r.below !== undefined && { name: `Below ${num(r.below)}`, v: r.below }].filter(Boolean);
  return h('div', {}, timeChart(series, { type: 'line', step, limits, height: 200, label: 'The number this rule looks at, over time' }),
    h('p', { class: 'muted small' }, `One point for every ${r.window}${by ? `, for the ${series.length} most frequent of ${plain(by)}` : ''}.`));
}

async function edit(id, { alive, leave }) {
  const [names, all] = await Promise.all([indexNames(), api('GET', '/_pudu/alert')]);
  const now = id ? all.alerts.find((a) => a.id === id) : null;
  if (id && !now) throw new Error('This rule does not exist.');
  const r = now?.rule || { index: patterns(names)[1] || '*', window: '5m', every: '1m', above: 0, actions: [] };
  const past = id ? await history(id) : null;
  if (!alive()) return null;

  const text = (v) => (v && typeof v === 'object' ? JSON.stringify(v) : v ?? '');
  const inp = (v, o = {}) => h('input', { value: text(v), spellcheck: 'false', ...o });
  const opt = (o) => Object.entries(o).map(([v, t]) => h('option', { value: v }, t));
  const sel = (v, o) => { const e = h('select', {}, opt(o)); e.value = v; return e; };
  const f = {
    name: inp(r.name, { placeholder: 'Too many errors', required: true }), index: inp(r.index, { list: 'alert-patterns', required: true }),
    query: inp(r.query, { placeholder: 'level:error' }), metric: sel(r.metric || 'count', METRICS), field: h('select', {}), percentile: inp(r.percentile ?? 95, { type: 'number', min: 0, max: 100, step: 'any' }),
    match: inp(r.match, { placeholder: 'status:>=500' }), group_by: h('select', {}), above: inp(r.above, { type: 'number', step: 'any' }), below: inp(r.below, { type: 'number', step: 'any' }),
    window: inp(r.window || '5m', { required: true, pattern: '\\d+(s|m|h|d|w)', title: 'Such as 30s, 5m or 1h' }), every: inp(r.every || '1m', { required: true, pattern: '\\d+(s|m|h|d|w)', title: 'Such as 30s, 5m or 1h' }),
    for: inp(r.for, { placeholder: 'At once', pattern: '\\d+(s|m|h|d|w)', title: 'Such as 30s, 5m or 1h' }), remind: inp(r.remind, { placeholder: 'Never', pattern: '\\d+(s|m|h|d|w)', title: 'Such as 1h or 1d' }),
    documents: inp(r.documents || 0, { type: 'number', min: 0, max: 20 }), message: h('textarea', { rows: 3, value: r.message || '', placeholder: 'Automatic. Or your own: {{rule.name}} is {{status}}: {{value}}, {{group}}', spellcheck: 'false' }),
  };
  const label = (k, t, hint) => { f[k].id = `a-${k}`; return [h('label', { for: `a-${k}`, title: hint }, t), f[k]]; };
  const rows = { field: label('field', 'Of field'), percentile: label('percentile', 'Which one'), match: label('match', '… match') };
  const sync = () => {
    const m = f.metric.value;
    const on = { field: !['count', 'share'].includes(m), percentile: m === 'percentile', match: m === 'share' };
    for (const [k, l] of Object.entries(rows)) l.forEach((e) => { e.hidden = !on[k]; });
  };
  const groups = list(r.group_by);
  const loadFields = guard(async () => {
    const l = (await fieldsOf(f.index.value || '*')).filter((x) => x.agg);
    const put = (e, v, first, items) => {
      e.replaceChildren(...first, ...items.map((x) => h('option', { value: x.agg }, x.name)));
      if (v && ![...e.options].some((o) => o.value === v)) e.append(h('option', { value: v }, v));
      e.value = v || e.options[0]?.value || '';
    };
    put(f.field, f.field.value || r.field, [], l);
    put(f.group_by, f.group_by.value || groups.join(','), [h('option', { value: '' }, 'Nothing')], l.filter((x) => x.type !== 'date'));
  });

  // ---- Actions
  const acts = h('div', { class: 'stack' });
  const addAction = (a) => {
    const kind = sel(a.type, ACTIONS), on = sel(a.on ? a.on.join() : 'firing,recovered', { 'firing,recovered': 'It begins and ends', firing: 'It begins', recovered: 'It ends' });
    const x = {
      url: inp(a.url, { type: 'url', placeholder: 'https://…' }), method: sel(a.method || 'POST', { POST: 'POST', PUT: 'PUT', PATCH: 'PATCH', GET: 'GET', DELETE: 'DELETE' }),
      headers: h('textarea', { rows: 2, spellcheck: 'false', placeholder: 'Authorization: Bearer …', value: Object.entries(a.headers || {}).map(([k, v]) => `${k}: ${v}`).join('\n') }),
      body: h('textarea', { rows: 3, spellcheck: 'false', placeholder: 'Everything about the alert as JSON. Or your own: {"text": "{{message}}"}', value: a.body && typeof a.body === 'object' ? JSON.stringify(a.body, null, 2) : a.body || '' }),
      to: inp(list(a.to).join(', '), { placeholder: 'ada@example.org, bob@example.org' }), subject: inp(a.subject, { placeholder: 'Automatic' }),
    };
    const uses = { webhook: ['url', 'method', 'headers', 'body'], slack: ['url'], email: ['to', 'subject'], log: [] };
    const titles = { url: 'Address', method: 'Method', headers: 'Headers', body: 'Body', to: 'To', subject: 'Subject' };
    const lines = Object.entries(x).map(([k, e]) => [k, [h('label', {}, titles[k]), e]]);
    lines.forEach(([k, [l, e]]) => { e.setAttribute('aria-label', titles[k]); l.onclick = () => e.focus(); });
    const show = () => lines.forEach(([k, l]) => l.forEach((e) => { e.hidden = !uses[kind.value].includes(k); }));
    kind.onchange = show;
    show();
    kind.setAttribute('aria-label', 'Kind of message');
    on.setAttribute('aria-label', 'When');
    const box = h('div', { class: 'action' }, h('div', { class: 'bar' }, kind, on, h('button', { type: 'button', class: 'link danger end', onclick: () => box.remove() }, 'Remove')),
      h('div', { class: 'form' }, lines.map(([, l]) => l)));
    box.read = () => {
      // What the form does not know stays.
      const out = a.type === kind.value ? { ...a } : { type: kind.value };
      for (const k of uses[kind.value]) {
        const v = x[k].value.trim();
        if (k === 'headers') out.headers = Object.fromEntries(v.split('\n').filter((l) => l.includes(':')).map((l) => [l.slice(0, l.indexOf(':')).trim(), l.slice(l.indexOf(':') + 1).trim()]));
        else if (k === 'to') out.to = v.split(',').map((t) => t.trim()).filter(Boolean);
        else if (k === 'body' && v.startsWith('{')) out.body = JSON.parse(v);
        else if (v) out[k] = v;
        else delete out[k];
      }
      delete out.on;
      if (on.value !== 'firing,recovered') out.on = [on.value];
      return out;
    };
    acts.append(box);
  };
  (r.actions || []).forEach(addAction);

  const read = () => {
    const out = { ...r };
    for (const k of ['updated', 'muted_until', 'field', 'percentile', 'match', 'above', 'below', 'for', 'remind', 'message', 'group_by', 'documents']) delete out[k];
    const m = f.metric.value;
    const q = (v) => (v.startsWith('{') ? JSON.parse(v) : v);
    Object.assign(out, { name: f.name.value.trim(), index: f.index.value.trim(), query: q(f.query.value.trim()), metric: m, window: f.window.value, every: f.every.value });
    if (!['count', 'share'].includes(m)) out.field = f.field.value;
    if (m === 'percentile') out.percentile = Number(f.percentile.value);
    if (m === 'share') out.match = q(f.match.value.trim());
    for (const k of ['above', 'below']) if (f[k].value !== '') out[k] = Number(f[k].value);
    for (const k of ['for', 'remind', 'message']) if (f[k].value.trim()) out[k] = f[k].value.trim();
    if (f.group_by.value) out.group_by = f.group_by.value.split(',');
    if (Number(f.documents.value)) out.documents = Number(f.documents.value);
    out.actions = [...acts.children].map((b) => b.read());
    return out;
  };

  const chart = h('div', {}), result = h('div', { class: 'stack' });
  const look = async () => {
    try {
      chart.replaceChildren(await preview(read()));
    } catch (e) { chart.replaceChildren(h('p', { class: 'muted' }, e.message)); }
  };
  const test = (send) => guard(async () => {
    look();
    const t = await api('POST', `/_pudu/alert/_test${send ? '?send=true' : ''}`, read());
    result.replaceChildren(
      h('p', {}, t.crossed ? h('b', { class: 'danger' }, '▲ This would alert now') : h('b', {}, '✓ This would not alert now'), ` (${num(t.value)}${t.groups > 1 ? `, the worst of ${num(t.groups)}` : ''})`),
      t.message && h('div', {}, h('div', { class: 'muted small' }, 'The message'), h('pre', {}, t.message)),
      ...t.actions.map((a) => h('div', { class: a.ok ? '' : 'danger' }, a.ok ? `✓ Sent: ${ACTIONS[a.type]}` : `✕ ${ACTIONS[a.type]}: ${a.error}`)));
    if (send && !t.actions.length) toast('There is nothing to send: add a message first');
  });
  let timer;
  const later = () => { clearTimeout(timer); timer = setTimeout(look, 500); };
  leave(() => clearTimeout(timer));
  f.metric.onchange = sync;
  f.index.onchange = loadFields;
  sync();
  await loadFields();
  look();

  const form = h('form', { class: 'card', onchange: later, onsubmit: guard(async (e) => {
    e.preventDefault();
    const v = read();
    if (v.above === undefined && v.below === undefined) { toast('Set a limit: above, below or both'); return; }
    // Changing a rule does not end its silence.
    if (r.muted_until) v.muted_until = r.muted_until;
    if (id) await api('PUT', `/_pudu/alert/${enc(id)}`, v);
    else await api('POST', '/_pudu/alert', v);
    location.hash = '#/alerts';
  }) },
  h('h2', {}, 'What to look at'),
  h('div', { class: 'form' }, label('name', 'Name'), label('index', 'Indices'), h('datalist', { id: 'alert-patterns' }, patterns(names).map((x) => h('option', { value: x }))), label('query', 'Only where'),
    label('metric', 'Value'), rows.field, rows.percentile, rows.match, label('group_by', 'For each'), label('window', 'Of the last')),
  h('h2', {}, 'When to alert'),
  h('div', { class: 'form' }, label('above', 'Above'), label('below', 'Below'), label('for', 'For at least'), label('every', 'Check every'), label('remind', 'Remind every')),
  h('h2', {}, 'What to send'),
  h('div', { class: 'form' }, label('message', 'Message'), label('documents', 'Quote documents', 'How many of the newest matching documents to put into the message')),
  acts,
  h('div', { class: 'bar' }, h('button', { type: 'button', onclick: () => addAction({ type: 'webhook' }) }, 'Add a receiver'), !all.email && h('span', { class: 'muted small' }, 'Mail needs [smtp] in pudu.toml.')),
  h('div', { class: 'right' }, h('button', { type: 'button', onclick: () => { location.hash = '#/alerts'; } }, 'Cancel'), h('button', { class: 'primary' }, 'Save')));

  return h('div', { class: 'stack' }, h('div', { class: 'bar' }, h('h1', { class: 'grow' }, id ? r.name || id : 'New rule'), now && state(now.status)),
    h('div', { class: 'rule' }, form, h('div', { class: 'stack' },
      h('section', { class: 'card' }, h('div', { class: 'head' }, h('h2', {}, 'Preview'), h('button', { onclick: test(false) }, 'Test'), h('button', { onclick: test(true) }, 'Test and send')), chart, result),
      past && h('section', { class: 'card' }, h('div', { class: 'head' }, h('h2', {}, 'Messages')), past))));
}
