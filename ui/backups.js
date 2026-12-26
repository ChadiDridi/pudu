// Snapshots: where they are kept, what is there, going back to one, and making them by the clock.

import { h, num, time } from './charts.js';
import { api, bytes, enc, guard, toast } from './lib.js';

const STATES = { SUCCESS: ['✓', 'Complete', ''], PARTIAL: ['▲', 'Parts are missing', 'danger'], IN_PROGRESS: ['◔', 'Being made', 'muted'] };
const at = (t) => (t ? time(+new Date(t)) : '–');
const text = (v, o = {}) => h('input', { value: v ?? '', spellcheck: 'false', ...o });
const slug = (d) => d.toISOString().slice(0, 16).replaceAll(':', '-').toLowerCase();

/** A dialog with a form. `rows` are pairs of a title and a field. */
function ask(title, rows, action, done, hint) {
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

function addRepository(o, route) {
  const type = h('select', {}, h('option', { value: 'fs' }, 'Directory'), h('option', { value: 's3' }, 'S3'));
  const name = text('backup', { required: true }), place = text(o.paths[0] || '', { required: true });
  const base = text('', { placeholder: 'Nothing: the whole bucket' });
  const client = h('select', {}, o.clients.map((c) => h('option', {}, c)));
  if (!o.paths.length) type.value = 's3';
  const label = (e) => document.querySelector(`label[for="${e.id}"]`);
  const sync = () => {
    const s3 = type.value === 's3';
    label(place).textContent = s3 ? 'Bucket' : 'Directory';
    if (s3 && place.value === o.paths[0]) place.value = '';
    for (const e of [base, client]) { e.hidden = !s3; label(e).hidden = !s3; }
  };
  type.onchange = sync;
  ask('Add a repository', [['Name', name], ['Kind', type], ['Directory', place], ['Path in it', base], ['Access', client]], 'Add', async () => {
    const settings = type.value === 'fs' ? { location: place.value } : { bucket: place.value, client: client.value, ...(base.value && { base_path: base.value }) };
    await api('PUT', `/_snapshot/${enc(name.value)}`, { type: type.value, settings });
    route();
  }, 'All nodes have to see the same place. If there is a repository already, it is used as it is.');
  sync();
}

function restore(repo, s, route) {
  const what = text('*', { required: true }), prefix = text('restored-');
  const state = h('input', { type: 'checkbox', class: 'check', disabled: !s.include_global_state });
  ask(`Restore from ${s.snapshot}`, [['Indices', what], ['Prefix of the names', prefix], ['Templates, pipelines …', state]], 'Restore', async () => {
    const b = { indices: what.value, include_global_state: state.checked };
    if (prefix.value) Object.assign(b, { rename_pattern: '^', rename_replacement: prefix.value.replaceAll('$', '\\$') });
    await api('POST', `/_snapshot/${enc(repo)}/${enc(s.snapshot)}/_restore`, b);
    route();
  }, `${s.indices.length} ${s.indices.length === 1 ? 'index' : 'indices'}: ${s.indices.slice(0, 12).join(', ')}${s.indices.length > 12 ? ' …' : ''}. Without a prefix, indices of the same names have to be deleted first.`);
}

function policy(o, id, route) {
  const p = o.policies[id]?.policy || { schedule: '0 30 1 * * ?', name: '<nightly-{now/d}>', retention: { expire_after: '30d', min_count: 3 } };
  const f = {
    id: text(id || 'nightly', { required: true, disabled: !!id }), schedule: text(p.schedule, { required: true, title: 'Seconds, minutes, hours, day, month, weekday, in UTC. Or an interval such as 12h' }),
    name: text(p.name, { required: true }), repo: h('select', {}, Object.keys(o.repositories).map((r) => h('option', {}, r))),
    indices: text([p.config?.indices ?? '*'].flat().join(','), { required: true }), age: text(p.retention?.expire_after, { placeholder: 'Never', pattern: '\\d+(m|h|d)' }),
    min: text(p.retention?.min_count, { type: 'number', min: 1 }), max: text(p.retention?.max_count, { type: 'number', min: 1 }),
  };
  if (p.repository) f.repo.value = p.repository;
  ask(id ? `Schedule ${id}` : 'New schedule', [['Name', f.id], ['When', f.schedule], ['Names of snapshots', f.name], ['Repository', f.repo], ['Indices', f.indices], ['Delete after', f.age], ['Keep at least', f.min], ['Keep at most', f.max]], 'Save', async () => {
    const retention = { ...(f.age.value && { expire_after: f.age.value }), ...(f.min.value && { min_count: +f.min.value }), ...(f.max.value && { max_count: +f.max.value }) };
    const b = { schedule: f.schedule.value, name: f.name.value, repository: f.repo.value, config: { ...p.config, indices: f.indices.value } };
    if (Object.keys(retention).length) b.retention = retention;
    await api('PUT', `/_slm/policy/${enc(f.id.value)}`, b);
    route();
  }, 'Times are in UTC: seconds, minutes, hours, day, month, weekday. Old snapshots are deleted after a new one was made.');
}

/** The section of the page Manage. `alive` says whether it is still shown. */
export async function backups({ alive }) {
  const box = h('section', { class: 'card wrap' });
  const act = (n, t, f, cls = '') => h('button', { class: `link ${cls}`, 'aria-label': `${t} ${n}`, onclick: guard(f) }, t);
  const load = async () => {
    const o = await api('GET', '/_pudu/snapshots');
    const repos = Object.keys(o.repositories);
    const lists = await Promise.all(repos.map((r) => api('GET', `/_snapshot/${enc(r)}/_all?order=desc`).then((l) => l.snapshots, (e) => e.message)));
    const [last] = o.jobs;
    const progress = last?.running && h('p', { role: 'status' }, `◔ ${last.kind} ${last.snapshot || last.repository}: ${bytes(last.moved.bytes)}${last.moved.total_bytes ? ` of ${bytes(last.moved.total_bytes)}` : ''}`);
    const failed = last?.error && h('p', { class: 'danger' }, `✕ ${last.kind} ${last.snapshot || last.repository}: ${last.error}`);
    const none = !o.paths.length && !o.clients.length;
    const head = h('div', { class: 'head' }, h('h2', {}, 'Backups'), h('div', { class: 'bar' },
      repos.length > 0 && h('button', { onclick: () => policy(o, null, load) }, 'New schedule'), !none && h('button', { onclick: () => addRepository(o, load) }, 'Add a repository')));
    const rows = (r, l) => l.map((s) => {
      const [icon, t, cls] = STATES[s.state] || ['', s.state, ''];
      const busy = s.state === 'IN_PROGRESS';
      return h('tr', {}, h('td', {}, s.snapshot), h('td', { class: `nowrap ${cls}` }, `${icon} ${t}`), h('td', { class: 'nowrap' }, at(s.start_time)),
        h('td', { class: 'num' }, busy ? '–' : num(s.indices.length)), h('td', { class: 'num' }, busy ? '–' : num(s.pudu.docs)), h('td', { class: 'num' }, bytes(s.pudu.moved.bytes)), h('td', { class: 'num' }, bytes(s.pudu.moved.sent_bytes)),
        h('td', { class: 'num nowrap' }, !busy && act(s.snapshot, 'Restore', () => restore(r, s, load)),
          act(s.snapshot, busy ? 'Give up' : 'Delete', async () => { if (busy || confirm(`Delete the snapshot ${s.snapshot}? This cannot be undone.`)) { await api('DELETE', `/_snapshot/${enc(r)}/${enc(s.snapshot)}`); await load(); } }, 'danger')));
    });
    const repo = (r, i) => h('div', {}, h('div', { class: 'head' }, h('h3', {}, r, h('span', { class: 'muted' }, ` ${o.repositories[r].settings.location || o.repositories[r].settings.bucket || ''}`)), h('div', { class: 'bar' },
      act(r, 'Make a snapshot', async () => { await api('PUT', `/_snapshot/${enc(r)}/manual-${slug(new Date())}-${Math.random().toString(36).slice(2, 6)}`); await load(); }),
      act(r, 'Forget', async () => { if (confirm(`Forget the repository ${r}? Its snapshots stay where they are.`)) { await api('DELETE', `/_snapshot/${enc(r)}`); await load(); } }, 'danger'))),
    typeof lists[i] === 'string' ? h('p', { class: 'danger' }, `✕ ${lists[i]}`) : lists[i].length ? h('div', { class: 'scroll' }, h('table', {},
      h('thead', {}, h('tr', {}, ['Snapshot', 'State', 'Begun'].map((t) => h('th', {}, t)), ['Indices', 'Documents', 'Size', 'New in it'].map((t) => h('th', { class: 'num' }, t)), h('th', {}))),
      h('tbody', {}, rows(r, lists[i])))) : h('p', { class: 'muted' }, 'No snapshots yet.'));
    const plans = Object.entries(o.policies);
    const schedules = plans.length > 0 && h('div', {}, h('h3', {}, 'Schedules'), h('div', { class: 'scroll' }, h('table', {},
      h('thead', {}, h('tr', {}, ['Name', 'When', 'Next', 'Last', ''].map((t) => h('th', {}, t)))),
      h('tbody', {}, plans.map(([id, p]) => {
        const bad = p.last_failure && !(p.last_success?.time > p.last_failure.time);
        return h('tr', {}, h('td', {}, id), h('td', { class: 'mono' }, p.policy.schedule), h('td', { class: 'nowrap' }, at(p.next_execution)),
          h('td', { class: bad ? 'danger' : '' }, bad ? `✕ ${at(p.last_failure.time)}: ${p.last_failure.details}` : p.last_success ? `✓ ${at(p.last_success.time)}` : '–'),
          h('td', { class: 'num nowrap' }, act(id, 'Run now', async () => { toast(`Making ${(await api('POST', `/_slm/policy/${enc(id)}/_execute`)).snapshot_name}`); await load(); }), act(id, 'Edit', () => policy(o, id, load)),
            act(id, 'Delete', async () => { if (confirm(`Delete the schedule ${id}? Its snapshots stay.`)) { await api('DELETE', `/_slm/policy/${enc(id)}`); await load(); } }, 'danger')));
      })))));
    box.replaceChildren(...[head, progress, failed, ...repos.map(repo), schedules,
      !repos.length && h('p', { class: 'muted' }, none ? 'Snapshots are off. Say in pudu.toml where they may be kept: [snapshots] paths = ["/mnt/backup"], or an S3 server.' : 'No repository yet. Snapshots are kept outside of the data directory, and only what is new is copied.')].filter(Boolean));
    if (last?.running) setTimeout(() => { if (alive() && !document.querySelector('dialog[open]')) load().catch(() => {}); }, 1000);
  };
  await load();
  return box;
}
