// Small SVG charts. Names come from log data, so they only ever go in as text nodes.

const NS = 'http://www.w3.org/2000/svg';

export function h(tag, attrs, ...kids) {
  return fill(document.createElement(tag), attrs, kids);
}

function s(tag, attrs, ...kids) {
  return fill(document.createElementNS(NS, tag), attrs, kids);
}

function fill(el, attrs, kids) {
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v === null || v === undefined || v === false) continue;
    if (k.startsWith('on')) el.addEventListener(k.slice(2), v);
    else if (k === 'value') el.value = v;
    else el.setAttribute(k, v === true ? '' : v);
  }
  for (const c of kids.flat(9)) if (c !== null && c !== undefined && c !== false) el.append(c);
  return el;
}

export function num(v) {
  if (v === null || v === undefined || Number.isNaN(v)) return '–';
  const a = Math.abs(v);
  return v.toLocaleString('en', { maximumFractionDigits: a >= 100 ? 0 : a >= 1 ? 2 : 4 });
}

export function compact(v) {
  if (v === null || v === undefined || Number.isNaN(v)) return '–';
  return Math.abs(v) < 10000 ? num(v) : v.toLocaleString('en', { notation: 'compact', maximumFractionDigits: 1 });
}

const pad = (n, w = 2) => String(n).padStart(w, '0');

export function time(ms, withMs) {
  const d = new Date(ms);
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}` +
    (withMs ? '.' + pad(d.getMilliseconds(), 3) : '');
}

function shortTime(ms, span) {
  const d = new Date(ms);
  const hm = `${pad(d.getHours())}:${pad(d.getMinutes())}`;
  if (span < 600e3) return `${hm}:${pad(d.getSeconds())}`;
  if (span < 2 * 864e5) return hm;
  const day = d.toLocaleDateString('en', { month: 'short', day: 'numeric' });
  return span < 7 * 864e5 ? `${day} ${hm}` : day;
}

const tip = document.getElementById('tip');

function showTip(x, y, title, rows, format = num) {
  tip.replaceChildren(h('div', { class: 'muted' }, title), ...rows.map((r) =>
    h('div', { class: 'r' }, r.slot && h('i', { class: `key line c${r.slot}` }), h('b', {}, format(r.value)), h('span', { class: 'muted' }, r.name))));
  tip.hidden = false;
  const b = tip.getBoundingClientRect();
  tip.style.left = `${Math.min(x + 14, innerWidth - b.width - 8)}px`;
  tip.style.top = `${Math.max(8, Math.min(y + 14, innerHeight - b.height - 8))}px`;
}

export function hideTip() {
  tip.hidden = true;
}

function ticks(min, max, whole, n = 4) {
  if (!(max > min)) return [0, 1];
  const raw = (max - min) / n;
  const mag = 10 ** Math.floor(Math.log10(raw));
  let step = [1, 2, 2.5, 5, 10].find((m) => m * mag >= raw) * mag;
  if (whole) step = Math.max(1, Math.ceil(step));
  const out = [];
  for (let i = Math.floor(min / step); i * step < max + step * 0.999; i++) out.push(Number((i * step).toPrecision(12)));
  return out;
}

export function legend(series, line) {
  if (series.length < 2) return null;
  return h('div', { class: 'legend' }, series.map((x) =>
    h('span', {}, h('i', { class: `key ${line ? 'line' : ''} c${x.slot}` }), x.name)));
}

/** Values over time. `series`: [{name, slot, points: [{t, v}]}], all with the same times. `limits`: [{name, v}]. */
export function timeChart(series, { type = 'bar', height = 160, step, onRange, label, format, limits = [] }) {
  const box = h('div', {});
  const draw = () => {
    const W = Math.max(280, box.clientWidth || 600), H = height, L = 44, B = 20, T = 8, R = 8;
    const times = series[0]?.points.map((p) => p.t) || [];
    if (!times.length) return box.replaceChildren(h('div', { class: 'empty' }, 'No data in this time range'));
    const stacked = type === 'bar';
    const add = (i, sign) => series.reduce((a, x) => a + Math.max(0, (x.points[i].v || 0) * sign), 0) * sign;
    const tops = times.map((_, i) => (stacked ? add(i, 1) : Math.max(...series.map((x) => x.points[i].v ?? 0))));
    const lows = times.map((_, i) => (stacked ? add(i, -1) : Math.min(...series.map((x) => x.points[i].v ?? 0))));
    const lines = limits.map((l) => l.v);
    const ys = ticks(Math.min(0, ...lows, ...lines), Math.max(0, ...tops, ...lines), !format && [...tops, ...lows].every(Number.isInteger));
    const [yMin, yMax] = [ys[0], ys[ys.length - 1]];
    const y = (v) => T + (H - T - B) * (1 - (v - yMin) / (yMax - yMin));
    const slot = (W - L - R) / times.length;
    const x = (i) => L + slot * (i + 0.5);
    const span = times[times.length - 1] - times[0] + (step || 0);
    const svg = s('svg', { class: 'chart', viewBox: `0 0 ${W} ${H}`, height: H, role: 'img', 'aria-label': label || 'Values over time' });
    for (const v of ys) {
      svg.append(s('line', { class: v === 0 ? 'axis' : 'gridline', x1: L, x2: W - R, y1: y(v), y2: y(v) }),
        s('text', { x: L - 6, y: y(v) + 4, 'text-anchor': 'end' }, (format || compact)(v)));
    }
    const every = Math.max(1, Math.ceil(times.length / Math.max(2, Math.floor((W - L) / 110))));
    times.forEach((t, i) => {
      if (i % every === 0 && x(i) < W - 40) svg.append(s('text', { x: x(i), y: H - 4, 'text-anchor': i ? 'middle' : 'start' }, shortTime(t, span)));
    });
    const groups = [];
    if (stacked) {
      const w = Math.max(1, Math.min(24, slot - Math.min(2, slot * 0.25)));
      times.forEach((_, i) => {
        const g = s('g', {});
        for (const up of [1, -1]) {
          const parts = series.filter((q) => q.points[i].v * up > 0);
          let base = 0;
          parts.forEach((q, n) => {
            const y1 = y(base), long = Math.abs(y1 - y(base + q.points[i].v)), last = n === parts.length - 1;
            base += q.points[i].v;
            const hgt = Math.max(0.5, long - (last || long < 4 ? 0 : 2));
            const r = last ? Math.min(4, w / 2, hgt) : 0;
            const xl = x(i) - w / 2;
            g.append(s('path', { class: `fill c${q.slot}`, d: `M${xl},${y1}V${y1 - (hgt - r) * up}q0,${-r * up} ${r},${-r * up}H${xl + w - r}q${r},0 ${r},${r * up}V${y1}Z` }));
          });
        }
        groups.push(g);
        svg.append(g);
      });
    } else {
      for (const q of series) {
        let d = '', pen = false, first = null, lastI = null;
        q.points.forEach((p, i) => {
          if (p.v === null || p.v === undefined) { pen = false; return; }
          d += `${pen ? 'L' : 'M'}${x(i)},${y(p.v)}`;
          pen = true;
          first ??= i;
          lastI = i;
        });
        if (series.length === 1 && first !== null && !/M.*M/.test(d)) svg.append(s('path', { class: `area c${q.slot}`, d: `${d}L${x(lastI)},${y(0)}L${x(first)},${y(0)}Z` }));
        svg.append(s('path', { class: `stroke c${q.slot}`, d }));
        q.points.forEach((p, i) => {
          const alone = p.v != null && q.points[i - 1]?.v == null && q.points[i + 1]?.v == null;
          if (alone) svg.append(s('circle', { class: `dot c${q.slot}`, cx: x(i), cy: y(p.v), r: 4 }));
        });
      }
    }
    const cross = s('line', { class: 'cross', y1: T, y2: H - B, visibility: 'hidden' });
    const sel = s('rect', { class: 'c1 area', y: T, height: H - B - T, visibility: 'hidden' });
    let from = null, cur = -1;
    const at = (e) => {
      const b = svg.getBoundingClientRect();
      return Math.max(0, Math.min(times.length - 1, Math.floor(((e.clientX - b.left) / b.width * W - L) / slot)));
    };
    const show = (i, cx, cy) => {
      groups[cur]?.classList.remove('on');
      cur = i;
      groups[i]?.classList.add('on');
      if (!stacked) {
        cross.setAttribute('x1', x(i));
        cross.setAttribute('x2', x(i));
        cross.setAttribute('visibility', 'visible');
      }
      const rows = series.map((q) => ({ name: q.name, slot: series.length > 1 && q.slot, value: q.points[i].v }));
      showTip(cx, cy, time(times[i]), rows.filter((r) => series.length < 5 || r.value).reverse(), format);
    };
    const leave = () => {
      groups[cur]?.classList.remove('on');
      cross.setAttribute('visibility', 'hidden');
      hideTip();
    };
    const hit = s('rect', {
      class: 'hit', x: L, y: 0, width: W - L - R, height: H, tabindex: 0,
      'aria-label': 'Use the arrow keys to read values',
      onpointermove: (e) => {
        const i = at(e);
        show(i, e.clientX, e.clientY);
        if (from !== null) {
          const [a, b] = [Math.min(from, i), Math.max(from, i)];
          sel.setAttribute('x', L + a * slot);
          sel.setAttribute('width', (b - a + 1) * slot);
          sel.setAttribute('visibility', 'visible');
        }
      },
      onpointerleave: () => { leave(); },
      onpointerdown: (e) => { if (onRange) { from = at(e); hit.setPointerCapture(e.pointerId); } },
      onpointerup: (e) => {
        if (from === null) return;
        const [a, b] = [Math.min(from, at(e)), Math.max(from, at(e))];
        from = null;
        leave();
        sel.setAttribute('visibility', 'hidden');
        onRange(times[a], times[b] + step);
      },
      onkeydown: (e) => {
        const d = { ArrowLeft: -1, ArrowRight: 1 }[e.key];
        if (!d) return;
        e.preventDefault();
        const i = Math.max(0, Math.min(times.length - 1, cur + d));
        const b = svg.getBoundingClientRect();
        show(i, b.left + x(i) / W * b.width, b.top + 20);
      },
      onblur: leave,
    });
    for (const l of limits) {
      svg.append(s('line', { class: 'limit', x1: L, x2: W - R, y1: y(l.v), y2: y(l.v) }),
        s('text', { class: 'val', x: W - R, y: y(l.v) - 5 < T + 6 ? y(l.v) + 14 : y(l.v) - 5, 'text-anchor': 'end' }, l.name));
    }
    svg.append(sel, cross, hit);
    box.replaceChildren(svg, legend(series, !stacked) || '');
  };
  new ResizeObserver(() => { if (box.clientWidth !== box.dataset.w * 1) { box.dataset.w = box.clientWidth; draw(); } }).observe(box);
  return box;
}

/** One bar per category, largest first. */
export function barList(rows, { onPick, label, format } = {}) {
  if (!rows.length) return h('div', { class: 'empty' }, 'No data in this time range');
  const box = h('div', {});
  const draw = () => {
    const W = Math.max(260, box.clientWidth || 500), RH = 28, L = Math.min(200, W * 0.36), R = 64;
    const max = Math.max(...rows.map((r) => r.value || 0), 0) || 1;
    const svg = s('svg', { class: 'chart', viewBox: `0 0 ${W} ${rows.length * RH}`, height: rows.length * RH, role: 'img', 'aria-label': label || 'Values by category' });
    rows.forEach((r, i) => {
      const w = Math.max(1, (W - L - R) * Math.max(0, r.value || 0) / max), y = i * RH + 5, k = Math.min(4, w);
      const room = Math.floor(L / 7) - 1;
      const g = s('g', {},
        s('text', { x: L - 8, y: y + 13, 'text-anchor': 'end' }, r.name.length > room ? r.name.slice(0, room - 1) + '…' : r.name),
        s('path', { class: 'fill c1', d: `M${L},${y}H${L + w - k}q${k},0 ${k},${k}V${y + 18 - k}q0,${k} ${-k},${k}H${L}Z` }),
        s('text', { class: 'val', x: L + w + 6, y: y + 13 }, (format || compact)(r.value)));
      const on = (x0, y0) => { g.classList.add('on'); showTip(x0, y0, '', [{ name: r.name, value: r.value }], format); };
      const off = () => { g.classList.remove('on'); hideTip(); };
      g.append(s('rect', {
        class: 'hit', x: 0, y: i * RH, width: W, height: RH, tabindex: 0, 'aria-label': `${r.name}: ${(format || num)(r.value)}`,
        onpointermove: (e) => on(e.clientX, e.clientY), onpointerleave: off, onblur: off,
        onfocus: () => { const b = g.getBoundingClientRect(); on(b.left + L, b.top + 10); },
        onclick: onPick && (() => { off(); onPick(r.name); }),
      }));
      svg.append(g);
    });
    box.replaceChildren(svg);
  };
  new ResizeObserver(() => { if (box.clientWidth !== box.dataset.w * 1) { box.dataset.w = box.clientWidth; draw(); } }).observe(box);
  return box;
}

/** The first columns are names, the others numbers. */
export function dataTable(heads, rows, names = 1) {
  return h('div', { class: 'scroll' }, h('table', {},
    h('thead', {}, h('tr', {}, heads.map((t, i) => h('th', { class: i < names ? '' : 'num' }, t)))),
    h('tbody', {}, rows.map((r) => h('tr', {}, r.map((c, i) => h('td', { class: i < names ? '' : 'num' }, typeof c === 'number' || c === null ? num(c) : c)))))));
}
