// Who may do what: logging in, users, roles and API keys.

import { h, time } from './charts.js';
import { api, ask, enc, guard, may, me, text, toast } from './lib.js';

const HERE = 'pudu-place';

/** The page to log in. `done` is called when that worked. */
export function login(done) {
  const wrong = new URLSearchParams(location.search).get('sso_error');
  const name = h('input', { name: 'username', autocomplete: 'username', autocapitalize: 'none', spellcheck: 'false', required: true, id: 'l-name' });
  const pw = h('input', { name: 'password', type: 'password', autocomplete: 'current-password', required: true, id: 'l-pw' });
  const said = h('p', { class: 'danger', role: 'alert', hidden: !wrong }, wrong ? `Logging in did not work: ${wrong}` : '');
  const go = h('button', { class: 'primary' }, 'Log in');
  const form = h('form', { class: 'card login', onsubmit: async (e) => {
    e.preventDefault();
    go.disabled = true;
    try {
      const r = await api('POST', '/_pudu/login', { username: name.value, password: pw.value });
      me.user = r.user;
      if (wrong) history.replaceState(null, '', location.pathname + location.hash);
      done();
    } catch (x) {
      said.textContent = x.message;
      said.hidden = false;
      pw.value = '';
      pw.focus();
    } finally { go.disabled = false; }
  } }, h('h1', {}, 'Log in to Pudu'), said, h('div', { class: 'form' }, h('label', { for: 'l-name' }, 'Name'), name, h('label', { for: 'l-pw' }, 'Password'), pw),
  h('div', { class: 'right' }, me.sso && h('a', { class: 'button', href: '/_security/oidc/login', onclick: () => sessionStorage.setItem(HERE, location.hash) }, `Log in with ${me.sso}`), go));
  setTimeout(() => name.focus());
  return form;
}

/** Back to the page somebody wanted to see before they were sent elsewhere to log in. */
export function comeBack() {
  const to = sessionStorage.getItem(HERE);
  sessionStorage.removeItem(HERE);
  if (to && !location.hash) history.replaceState(null, '', `${location.pathname}${to}`);
}

/** What the header says about who is logged in. */
export function account(out) {
  const u = me.user;
  if (!me.on || !u) return [];
  const change = () => {
    const a = text('', { type: 'password', autocomplete: 'new-password', minlength: 6, required: true });
    ask('Change your password', [['New password', a]], 'Change', async () => {
      await api('POST', '/_security/user/_password', { password: a.value });
      // The session belongs to the old one.
      if (u.session) me.user = (await api('POST', '/_pudu/login', { username: u.name, password: a.value })).user;
      toast('The password has changed.');
    });
  };
  return [h('span', { class: 'muted', title: `Roles: ${u.roles.join(', ') || 'none'}` }, u.name),
    u.realm === 'native' && h('button', { class: 'link', onclick: change }, 'Password'),
    u.session && h('button', { class: 'link', onclick: guard(async () => { await api('POST', '/_pudu/logout'); me.user = null; out(); }) }, 'Log out')].filter(Boolean);
}

const names = (v) => v.split(',').map((s) => s.trim()).filter(Boolean);
const day = (t) => (t ? time(t) : '–');

function editUser(name, u, roles, done) {
  const f = {
    name: text(name, { required: true, disabled: !!name, autocomplete: 'off' }), pw: text('', { type: 'password', autocomplete: 'new-password', minlength: 6, required: !name, placeholder: name ? 'As it is' : '' }),
    roles: text((u?.roles || []).join(', '), { list: 'role-names' }), full: text(u?.full_name),
  };
  const d = ask(name ? `User ${name}` : 'New user', [['Name', f.name], ['Password', f.pw], ['Roles', f.roles], ['Full name', f.full]], 'Save', async () => {
    const b = { roles: names(f.roles.value), full_name: f.full.value || null, email: u?.email, metadata: u?.metadata, enabled: u ? u.enabled : true, ...(f.pw.value && { password: f.pw.value }) };
    const strange = b.roles.filter((r) => !roles.includes(r));
    if (strange.length) throw new Error(`There is no role ${strange.join(', ')}.`);
    await api('PUT', `/_security/user/${enc(f.name.value)}`, b);
    await done();
  }, `Roles are separated by commas. There are: ${roles.join(', ')}.`);
  d.append(h('datalist', { id: 'role-names' }, roles.map((r) => h('option', { value: r }))));
}

const EXAMPLE = { cluster: [], indices: [{ names: ['logs-*'], privileges: ['read', 'view_index_metadata'], query: { term: { team: 'a' } } }] };

/** Some names are only known so that roles made for Elasticsearch can be used as they are. */
const real = (l) => l.filter((n) => !/^none$|_ml$|_transform$|^transport|follow|cross_cluster/.test(n)).join(', ');

function editRole(name, r, known, done) {
  const n = text(name, { required: true, disabled: !!name });
  const body = h('textarea', { rows: 14, spellcheck: 'false', required: true }, JSON.stringify(r || EXAMPLE, null, 2));
  ask(name ? `Role ${name}` : 'New role', [['Name', n], ['What it may do', body]], 'Save', async () => {
    let b;
    try { b = JSON.parse(body.value); } catch (e) { throw new Error(`This is not valid JSON: ${e.message}`); }
    await api('PUT', `/_security/role/${enc(n.value)}`, b);
    await done();
  }, `With a query, only the documents that match it are seen. On indices: ${real(known.index)}. On the cluster: ${real(known.cluster)}.`);
}

function newKey(done) {
  const n = text('', { required: true }), end = text('90d', { placeholder: 'Never', pattern: '\\d+(m|h|d)' });
  const body = h('textarea', { rows: 8, spellcheck: 'false', placeholder: 'Everything that you may do' });
  ask('New API key', [['Name', n], ['Valid for', end], ['Only allow', body]], 'Make it', async () => {
    const b = { name: n.value, ...(end.value && { expiration: end.value }) };
    if (body.value.trim()) {
      try { b.role_descriptors = { key: JSON.parse(body.value) }; } catch (e) { throw new Error(`This is not valid JSON: ${e.message}`); }
    }
    const k = await api('POST', '/_security/api_key', b);
    await done();
    const shown = text(k.encoded, { readonly: true, class: 'mono', onfocus: (e) => e.target.select() });
    ask(`The key ${k.name}`, [['Key', shown], ['As id:secret', text(`${k.id}:${k.api_key}`, { readonly: true, class: 'mono' })]], 'I have copied it', async () => {},
      'It is shown only now. Programs send it as "Authorization: ApiKey …"; Beats and Logstash want id:secret.');
  }, 'A key may do what you may do, or less: say what in the form of a role.');
}

/** The section of the page Manage. */
export async function access() {
  if (!me.on) {
    return h('section', { class: 'card' }, h('div', { class: 'head' }, h('h2', {}, 'Users')),
      h('p', { class: 'muted' }, 'Everybody who can connect may do everything. Add [[auth.users]] to pudu.toml to change that.'));
  }
  const box = h('section', { class: 'card wrap' });
  const act = (n, t, f, cls = '') => h('button', { class: `link ${cls}`, 'aria-label': `${t} ${n}`, onclick: guard(f) }, t);
  const table = (head, rows) => h('div', { class: 'scroll' }, h('table', {}, h('thead', {}, h('tr', {}, head.map((t) => h('th', {}, t)))), h('tbody', {}, rows)));
  const load = async () => {
    const get = (p, on) => (on ? api('GET', `/_security/${p}`) : null);
    const [users, roles, known, keys] = await Promise.all([get('user', may('users')), get('role', may('users')), get('privilege/_builtin', may('users')), get('api_key', may('keys') || may('users'))]);
    const change = may('change_users');
    const parts = [];
    if (users) {
      const all = Object.keys(roles).sort();
      const rows = Object.entries(users).sort(([a], [b]) => a.localeCompare(b)).map(([n, u]) => {
        const fixed = u.metadata?._reserved;
        return h('tr', {}, h('td', {}, n, u.full_name && h('span', { class: 'muted' }, ` ${u.full_name}`)), h('td', {}, u.roles.join(', ') || h('span', { class: 'muted' }, 'none')), h('td', { class: u.enabled ? '' : 'danger' }, fixed ? 'In pudu.toml' : u.enabled ? 'Active' : '✕ Disabled'),
          h('td', { class: 'num nowrap' }, change && !fixed && [act(n, 'Edit', () => editUser(n, u, all, load)),
            act(n, u.enabled ? 'Disable' : 'Enable', async () => { await api('PUT', `/_security/user/${enc(n)}/${u.enabled ? '_disable' : '_enable'}`); await load(); }),
            act(n, 'Delete', async () => { if (confirm(`Delete the user ${n}? Their API keys stop working too.`)) { await api('DELETE', `/_security/user/${enc(n)}`); await load(); } }, 'danger')]));
      });
      const what = (r) => [r.cluster?.length > 0 && `cluster: ${r.cluster.join(', ')}`, ...(r.indices || []).map((i) => `${[i.names].flat().join(', ')}: ${[i.privileges].flat().join(', ')}${i.query ? ' (some documents)' : ''}${i.field_security ? ' (some fields)' : ''}`)].filter(Boolean).join('; ');
      const some = Object.entries(roles).sort(([a, x], [b, y]) => !!x.metadata?._reserved - !!y.metadata?._reserved || a.localeCompare(b)).map(([n, r]) => h('tr', {}, h('td', {}, n), h('td', {}, what(r) || h('span', { class: 'muted' }, 'nothing')),
        h('td', { class: 'num nowrap' }, r.metadata?._reserved ? h('span', { class: 'muted' }, 'Always there') : change && [act(n, 'Edit', () => editRole(n, r, known, load)),
          act(n, 'Delete', async () => { if (confirm(`Delete the role ${n}? Those who have it lose what it allows.`)) { await api('DELETE', `/_security/role/${enc(n)}`); await load(); } }, 'danger')])));
      parts.push(h('h3', {}, 'Users'), table(['Name', 'Roles', 'State', ''], rows), h('h3', {}, 'Roles'), table(['Name', 'What it may do', ''], some));
    }
    if (keys) {
      const now = Date.now();
      const rows = keys.api_keys.sort((a, b) => b.creation - a.creation).map((k) => {
        const over = k.invalidated ? '✕ Ended' : k.expiration && k.expiration <= now ? '✕ Expired' : '';
        return h('tr', {}, h('td', {}, k.name), h('td', {}, k.username), h('td', { class: 'nowrap' }, day(k.creation)), h('td', { class: 'nowrap' }, k.expiration ? day(k.expiration) : 'Never'), h('td', { class: over ? 'muted' : '' }, over || 'Active'),
          h('td', { class: 'num' }, !over && act(k.name, 'End', async () => { if (confirm(`End the API key ${k.name}? Programs that use it are refused at once.`)) { await api('DELETE', '/_security/api_key', { ids: [k.id] }); await load(); } }, 'danger')));
      });
      parts.push(h('h3', {}, 'API keys'), rows.length ? table(['Name', 'Of', 'Made', 'Expires', 'State', ''], rows) : h('p', { class: 'muted' }, 'None.'));
    }
    const all = roles && Object.keys(roles).sort();
    box.replaceChildren(h('div', { class: 'head' }, h('h2', {}, 'Users and access'), h('div', { class: 'bar' },
      change && h('button', { onclick: () => editUser('', null, all, load) }, 'New user'), change && h('button', { onclick: () => editRole('', null, known, load) }, 'New role'),
      may('keys') && h('button', { onclick: () => newKey(load) }, 'New API key'))), ...parts);
  };
  await load();
  return box;
}
