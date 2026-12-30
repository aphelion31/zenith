// Purpose: Reload after a change, report a failed request, show times in the browser's zone, close the org menu.
// Caller: templates/base.html, after htmx.
// Dependencies: htmx.
// Side effects: Reloads the page, rewrites time texts.
// What the server hands over in the reader's language; English is what is written here.
const words = JSON.parse(document.documentElement.dataset.words || '{}');
const say = (text, ...values) => (words[text] || text).replace(/\{\}/g, () => values.shift());
const lang = document.documentElement.lang;
// English keeps the day before the month.
const tongue = lang === 'en' ? 'en-GB' : lang;

document.addEventListener('htmx:afterRequest', (event) => {
  const flash = document.getElementById('flash');
  if (!event.detail.successful) flash.textContent = say('That did not work, what you see may be old. Reload the page.');
  else if (event.detail.elt.hasAttribute('data-reload')) location.reload();
  else flash.textContent = '';
});

// The server writes UTC, the browser knows the reader's zone.
// Patterns an operator set, from /dates.js. Anything left unset keeps the form below.
const dates = window.zenithDates || {};
// The same wall clock as in `zone`, as a date of the browser's own zone. Nothing named keeps the browser's.
const inZone = (ms, zone) => {
  if (!zone) return new Date(ms);
  const parts = {};
  const form = new Intl.DateTimeFormat('en-GB', { timeZone: zone, hourCycle: 'h23', year: 'numeric', month: 'numeric', day: 'numeric', hour: 'numeric', minute: 'numeric', second: 'numeric' });
  for (const { type, value } of form.formatToParts(ms)) parts[type] = Number(value);
  return new Date(parts.year, parts.month - 1, parts.day, parts.hour, parts.minute, parts.second);
};
const stamp = (ms, pattern, zone) => {
  const d = inZone(ms, zone);
  const pad = (n) => String(n).padStart(2, '0');
  const month = d.toLocaleString(tongue, { month: 'long' });
  const values = {
    YYYY: d.getFullYear(), YY: pad(d.getFullYear() % 100), MMMM: month, MMM: month.slice(0, 3),
    MM: pad(d.getMonth() + 1), M: d.getMonth() + 1, DD: pad(d.getDate()), D: d.getDate(),
    HH: pad(d.getHours()), H: d.getHours(), hh: pad(d.getHours() % 12 || 12), h: d.getHours() % 12 || 12,
    mm: pad(d.getMinutes()), ss: pad(d.getSeconds()), A: d.getHours() < 12 ? 'AM' : 'PM',
  };
  return pattern.replace(/\[([^\]]*)\]|YYYY|YY|MMMM|MMM|MM|M|DD|D|HH|H|hh|h|mm|ss|A/g, (token, literal) => literal ?? values[token]);
};
// An axis is labelled by how far apart its ticks are and how much time they cover.
const interval = (el) => {
  const ticks = [...el.parentElement.querySelectorAll(':scope > [data-t]')].map((t) => Number(t.dataset.t));
  if (ticks.length < 2) return el.hasAttribute('data-dated') ? 'interval_hour' : 'interval_minute';
  const step = ticks[1] - ticks[0];
  if (step < 60) return 'interval_second';
  if (ticks[ticks.length - 1] - ticks[0] <= 86400) return 'interval_minute';
  if (step < 86400) return 'interval_hour';
  if (step < 28 * 86400) return 'interval_day';
  return step < 365 * 86400 ? 'interval_month' : 'interval_year';
};
const localise = () => {
  const own = Intl.DateTimeFormat().resolvedOptions().timeZone || say('local time');
  // A dashboard or a pane of Explore may name its zone.
  const named = (el) => el.closest('[data-tz]')?.dataset.tz;
  document.querySelectorAll('[data-zone]').forEach((el) => (el.textContent = named(el) ?? own));
  document.querySelectorAll('[data-t]').forEach((el) => {
    const timeZone = named(el);
    const options = { hour: '2-digit', minute: '2-digit', hourCycle: 'h23', timeZone };
    const full = el.hasAttribute('data-full');
    if (full || el.hasAttribute('data-dated')) Object.assign(options, { day: 'numeric', month: 'short' });
    if (full) options.timeZoneName = 'short';
    const local = dates.use_browser_locale === 'true';
    const axis = el.tagName === 'text';
    const pattern = !local && dates[axis ? interval(el) : full || el.hasAttribute('data-dated') ? 'full_date' : 'interval_second'];
    if (pattern) {
      el.textContent = stamp(el.dataset.t * 1000, pattern, timeZone);
      return;
    }
    // With no locale named the browser uses the reader's.
    el.textContent = new Intl.DateTimeFormat(local ? undefined : tongue, options).format(el.dataset.t * 1000).replace(',', '');
  });
};
localise();
document.addEventListener('htmx:load', localise);
// A picked date and time means the reader's zone, the server gets the instant.
document.addEventListener('formdata', (event) => {
  // The dashboard names its own zone, the server reads the typed time in it.
  if (event.target.hasAttribute('data-server-zone')) return;
  event.target.querySelectorAll('input[type=datetime-local]').forEach((input) => {
    const ms = new Date(input.value).getTime();
    if (!Number.isNaN(ms)) event.formData.set(input.name, ms);
  });
});

const menu = () => document.querySelector('.orgs[open]');
document.addEventListener('keydown', (event) => {
  if (event.key !== 'Escape' || !menu()) return;
  menu().querySelector('summary').focus();
  menu().open = false;
});
document.addEventListener('click', (event) => {
  if (menu() && !menu().contains(event.target)) menu().open = false;
});

document.addEventListener('keydown', (event) => {
  const finder = document.querySelector('[data-find]');
  if (!finder || event.key.toLowerCase() !== 'k' || !(event.ctrlKey || event.metaKey) || event.shiftKey || event.altKey) return;
  event.preventDefault();
  location.assign(finder.href);
});

// Live panels share one socket. Messages are kept per channel, so a reloaded panel shows them again.
const seen = new Map();
let socket;
const panels = () => [...document.querySelectorAll('[data-live]')];
const paint = (panel) => {
  const messages = seen.get(panel.dataset.channel) || [];
  if (!messages.length) return;
  const { display } = panel.dataset;
  const text = (data) => (typeof data === 'string' ? data : JSON.stringify(data, null, display === 'json' ? 2 : 0));
  panel.querySelector('[role=status]').textContent = say(messages.count > 20 ? 'Messages received: {}, the latest 20 are shown' : 'Messages received: {}', messages.count);
  panel.querySelector('pre').textContent = display === 'none' ? '' : messages.map(text).join('\n');
};
const listen = () => {
  if (!panels().length) return;
  panels().forEach(paint);
  const subscribe = () => panels().forEach((p) => socket.send(JSON.stringify({ subscribe: p.dataset.channel })));
  if (socket?.readyState === WebSocket.OPEN) return subscribe();
  if (socket?.readyState === WebSocket.CONNECTING) return;
  const address = new URL(panels()[0].dataset.live, location.href);
  address.protocol = address.protocol === 'https:' ? 'wss:' : 'ws:';
  socket = new WebSocket(address);
  socket.addEventListener('open', subscribe);
  socket.addEventListener('message', (event) => {
    const { channel, data, error } = JSON.parse(event.data);
    if (data === undefined && !error) return;
    const old = seen.get(channel) || [];
    const messages = [error || data, ...old].slice(0, 20);
    messages.count = (old.count || 0) + 1;
    seen.set(channel, messages);
    panels().filter((p) => p.dataset.channel === channel).forEach(paint);
  });
  socket.addEventListener('close', () =>
    panels().forEach((p) => (p.querySelector('[role=status]').textContent = say('Disconnected. Reload to listen again.'))));
};
listen();
document.addEventListener('htmx:load', listen);
// A dashboard with a shared pointer marks the same place on every chart, and the row of every
// table that is nearest in time.
const mark = (at) => {
  document.querySelectorAll('[data-crosshair] .canvas').forEach((canvas) => {
    let line = canvas.querySelector('.crosshair');
    if (!line) {
      line = document.createElementNS('http://www.w3.org/2000/svg', 'line');
      line.setAttribute('class', 'crosshair');
      line.setAttribute('y1', '0');
      line.setAttribute('y2', '100%');
      canvas.append(line);
    }
    line.setAttribute('x1', at);
    line.setAttribute('x2', at);
  });
};
const spanned = (canvas) => (canvas.dataset.span || '').split(' ').map(Number);
const markRows = (time) => {
  document.querySelectorAll('[data-crosshair] table.data tbody').forEach((body) => {
    let nearest;
    let distance = Infinity;
    body.querySelectorAll(':scope > tr').forEach((row) => {
      row.classList.remove('crossed');
      const cell = row.querySelector('[data-t]');
      const off = cell ? Math.abs(cell.dataset.t - time) : Infinity;
      if (off < distance) [nearest, distance] = [row, off];
    });
    nearest?.classList.add('crossed');
  });
};
document.addEventListener('pointermove', (event) => {
  const canvas = event.target.closest?.('[data-crosshair] .canvas');
  if (canvas) {
    const box = canvas.getBoundingClientRect();
    const part = (event.clientX - box.left) / box.width;
    mark(`${part * 100}%`);
    const [first, last] = spanned(canvas);
    if (last > first) markRows(first + part * (last - first));
    return;
  }
  const cell = event.target.closest?.('[data-crosshair] table.data tbody tr')?.querySelector('[data-t]');
  if (!cell) return;
  const time = Number(cell.dataset.t);
  markRows(time);
  // Each chart places the time on its own scale.
  mark('-10');
  document.querySelectorAll('[data-crosshair] .canvas[data-span]').forEach((chart) => {
    const [first, last] = spanned(chart);
    const line = chart.querySelector('.crosshair');
    const at = `${((time - first) / (last - first)) * 100}%`;
    line.setAttribute('x1', at);
    line.setAttribute('x2', at);
  });
});

// A box that hides the rows that do not contain the typed words.
const filters = () => {
  document.querySelectorAll('[data-filter]:not([data-filtered])').forEach((list) => {
    list.dataset.filtered = '';
    const box = document.createElement('input');
    box.type = 'search';
    box.className = 'input filter-box';
    box.placeholder = say('Filter this list');
    box.setAttribute('aria-label', box.placeholder);
    box.addEventListener('input', () => {
      const wanted = box.value.toLowerCase();
      list.querySelectorAll(list.dataset.filter).forEach((row) => (row.hidden = !row.textContent.toLowerCase().includes(wanted)));
    });
    list.before(box);
  });
};
filters();
document.addEventListener('htmx:load', filters);

// Flame graphs: type to mark functions, press a box to widen it, press the top box to go back.
const flames = () => {
  document.querySelectorAll('svg[data-flame]:not([data-ready])').forEach((graph) => {
    graph.dataset.ready = '';
    const boxes = [...graph.querySelectorAll(':scope > svg')].map((el) => ({
      el,
      x: parseFloat(el.getAttribute('x')),
      y: Number(el.getAttribute('y')),
      w: parseFloat(el.getAttribute('width')),
    }));
    const zoom = (to) => boxes.forEach((b) => {
      const left = Math.max(0, ((b.x - to.x) / to.w) * 100);
      const right = Math.min(100, ((b.x + b.w - to.x) / to.w) * 100);
      // Rounding leaves neighbours a hair inside the range.
      b.el.style.display = right - left > 0.05 ? '' : 'none';
      b.el.setAttribute('x', `${left}%`);
      b.el.setAttribute('width', `${Math.max(0, right - left)}%`);
    });
    boxes.forEach((b) => {
      b.el.setAttribute('tabindex', '0');
      b.el.setAttribute('role', 'button');
      b.el.addEventListener('click', () => zoom(b));
      b.el.addEventListener('keydown', (event) => {
        if (event.key !== 'Enter' && event.key !== ' ') return;
        event.preventDefault();
        zoom(b);
      });
    });
    // Buttons inside an image would be hidden from screen readers.
    graph.setAttribute('role', 'group');
    const search = document.createElement('input');
    search.type = 'search';
    search.className = 'input filter-box';
    search.placeholder = say('Mark functions');
    search.setAttribute('aria-label', search.placeholder);
    search.addEventListener('input', () => {
      const wanted = search.value.toLowerCase();
      boxes.forEach((b) => b.el.classList.toggle('match', wanted !== '' && b.el.querySelector('title').textContent.toLowerCase().includes(wanted)));
    });
    graph.parentElement.before(search);
  });
};
flames();
document.addEventListener('htmx:load', flames);

// Errors go to the address the server names on <html>, when it names one.
const { log, logKinds = '', logKey } = document.documentElement.dataset;
if (log) {
  // With tracing on, every htmx request of this page carries one W3C trace id, and so do reports.
  const hex = (bytes) => Array.from(crypto.getRandomValues(new Uint8Array(bytes)),
    (byte) => byte.toString(16).padStart(2, '0')).join('');
  const trace = logKinds.includes('tracing') ? hex(16) : undefined;
  if (trace) {
    document.addEventListener('htmx:configRequest', (event) => {
      event.detail.headers.traceparent = `00-${trace}-${hex(8)}-01`;
    });
  }
  const headers = { 'content-type': 'application/json' };
  if (logKey) headers['x-api-key'] = logKey;
  const send = (kind, message) => fetch(log, {
    method: 'POST',
    headers,
    body: JSON.stringify({ kind, message: String(message), page: location.pathname, trace }),
    keepalive: true,
  }).catch(() => {});
  window.addEventListener('error', (event) => send('error', event.message));
  window.addEventListener('unhandledrejection', (event) => send('rejection', event.reason));
  if (logKinds.includes('csp')) {
    document.addEventListener('securitypolicyviolation', (event) =>
      send('csp', `${event.violatedDirective} ${event.blockedURI}`));
  }
  if (logKinds.includes('performance')) {
    // How long the page took, and what it fetched: only scripted requests unless all or none are asked for.
    window.addEventListener('load', () => setTimeout(() => {
      const [page] = performance.getEntriesByType('navigation');
      const fetched = logKinds.includes('no-resources') ? [] : performance.getEntriesByType('resource')
        .filter((entry) => logKinds.includes('all-resources') || ['fetch', 'xmlhttprequest'].includes(entry.initiatorType))
        .map((entry) => `${new URL(entry.name).pathname} ${Math.round(entry.duration)}ms`);
      send('performance', [`load ${Math.round(page?.duration ?? 0)}ms`, ...fetched].join(', '));
    }));
  }
  if (logKinds.includes('console')) {
    const write = console.error.bind(console);
    console.error = (...values) => {
      send('console', values.join(' '));
      write(...values);
    };
  }
}
// An open dashboard is told when someone saves it.
document.querySelectorAll('[data-saves]').forEach((notice) => {
  const address = new URL(notice.dataset.saves, location.href);
  address.protocol = address.protocol === 'https:' ? 'wss:' : 'ws:';
  const saves = new WebSocket(address);
  saves.addEventListener('open', () => saves.send(JSON.stringify({ subscribe: notice.dataset.channel })));
  saves.addEventListener('message', (event) => {
    const { data } = JSON.parse(event.data);
    if (data?.version > Number(notice.dataset.version) || data?.action === 'delete') notice.hidden = false;
  });
});

// Going from one dashboard to another keeps the chosen time range and variables, unless the
// link says its own.
document.addEventListener('click', (event) => {
  const link = event.target.closest?.('a[href]');
  if (!link || !/\/d\/[^/]+/.test(location.pathname)) return;
  const to = new URL(link.href, location.href);
  const uid = (path) => path.match(/\/d\/([^/]+)/)?.[1];
  if (to.origin !== location.origin || !uid(to.pathname) || uid(to.pathname) === uid(location.pathname)) return;
  const kept = [...new URLSearchParams(location.search)].filter(([key]) =>
    (key === 'from' || key === 'to' || key.startsWith('var-')) && !to.searchParams.has(key));
  if (!kept.length) return;
  kept.forEach(([key, value]) => to.searchParams.append(key, value));
  link.href = to.href;
});

// Graphs and maps: buttons move and scale the view. Without script the whole drawing is shown.
const zoomable = () => {
  document.querySelectorAll('svg[data-zoom]:not([data-ready])').forEach((svg) => {
    svg.dataset.ready = '';
    const home = svg.getAttribute('viewBox');
    const bar = document.createElement('div');
    bar.className = 'zoom';
    const steps = [['Zoom in', '+', [0, 0, 0.8]], ['Zoom out', '−', [0, 0, 1.25]], ['Left', '←', [-0.2, 0, 1]], ['Right', '→', [0.2, 0, 1]], ['Up', '↑', [0, -0.2, 1]], ['Down', '↓', [0, 0.2, 1]], ['Reset', '↺', null]];
    steps.forEach(([name, sign, step]) => {
      const button = document.createElement('button');
      button.type = 'button';
      button.title = say(name);
      button.setAttribute('aria-label', say(name));
      button.textContent = sign;
      button.addEventListener('click', () => {
        if (!step) return svg.setAttribute('viewBox', home);
        const [x, y, w, h] = svg.getAttribute('viewBox').split(' ').map(Number);
        const [dx, dy, by] = step;
        svg.setAttribute('viewBox', `${x + w * dx + (w * (1 - by)) / 2} ${y + h * dy + (h * (1 - by)) / 2} ${w * by} ${h * by}`);
      });
      bar.append(button);
    });
    svg.closest('figure').querySelector('figcaption').append(bar);
  });
};
zoomable();
document.addEventListener('htmx:load', zoomable);

// Boxes that only count for some choices of another box show with those, or while they are filled in.
// Without script every box shows.
const matching = () => document.querySelectorAll('[data-when]').forEach((box) => {
  const by = box.closest('form')?.elements.namedItem(box.dataset.when);
  const filled = [...box.querySelectorAll('input, select, textarea')].some((x) =>
    x.type === 'hidden' ? false : x.type === 'checkbox' ? x.checked !== x.hasAttribute('data-unset') : x.tagName === 'SELECT' ? x.selectedIndex > 0 : x.value !== '');
  box.hidden = Boolean(by) && !filled && !box.dataset.is.split('|').includes(by.value);
});
matching();
document.addEventListener('htmx:load', matching);
document.addEventListener('change', matching);

// Debug panels list what the browser does, the latest first.
const note = (kind, text) => document.querySelectorAll(`[data-debug="${kind}"]`).forEach((list) => {
  const item = document.createElement('li');
  item.textContent = `${new Date().toLocaleTimeString()} ${text}`;
  list.prepend(item);
  while (list.children.length > 20) list.lastElementChild.remove();
});
['htmx:load', 'htmx:afterRequest', 'resize', 'visibilitychange'].forEach((name) =>
  (name === 'resize' ? window : document).addEventListener(name, () => note('events', name)));
document.addEventListener('pointerover', (event) => {
  const title = event.target.closest?.('.hover, .state')?.querySelector('title');
  if (title) note('cursor', title.textContent);
});

// Live panels may publish to their stream.
document.addEventListener('submit', async (event) => {
  const form = event.target.closest('form[data-publish]');
  if (!form) return;
  event.preventDefault();
  const answer = await fetch(form.dataset.publish, { method: 'POST', body: form.querySelector('textarea').value }).catch(() => null);
  form.querySelector('[role=status]').textContent = say(answer?.ok ? 'Published' : 'Not published. Publishing needs the editor role.');
  if (answer?.ok) form.querySelector('textarea').value = '';
});

// SQL expressions: coloured keywords, and completion of keywords, query names and their columns.
const sqlWords = ['select', 'from', 'where', 'group', 'by', 'order', 'having', 'limit', 'join', 'left', 'inner', 'on', 'as', 'and', 'or', 'not', 'in', 'is', 'null', 'like', 'between', 'case', 'when', 'then', 'else', 'end', 'union', 'all', 'distinct', 'asc', 'desc', 'with', 'count', 'sum', 'avg', 'min', 'max', 'round', 'coalesce', 'cast'];
const sqlBoxes = () => document.querySelectorAll('textarea[data-sql]:not([data-ready])').forEach((box) => {
  box.dataset.ready = '';
  const queries = JSON.parse(box.dataset.queries);
  const names = new Set(queries.map((query) => query.refId));
  const wrap = document.createElement('div');
  const paint = document.createElement('pre');
  const offers = document.createElement('div');
  wrap.className = 'sql-code';
  paint.className = 'textarea mono';
  paint.setAttribute('aria-hidden', 'true');
  offers.className = 'sql-offers';
  box.before(wrap);
  wrap.append(paint, box);
  wrap.after(offers);
  const colour = () => {
    paint.replaceChildren(...box.value.split(/('(?:[^']|'')*'?|\b[A-Za-z_]\w*\b|\b\d+(?:\.\d+)?\b)/).map((part) => {
      const span = document.createElement('span');
      span.textContent = part;
      if (part.startsWith("'")) span.className = 'sql-text';
      else if (/^\d/.test(part)) span.className = 'sql-number';
      else if (names.has(part)) span.className = 'sql-name';
      else if (sqlWords.includes(part.toLowerCase())) span.className = 'sql-word';
      return span;
    }), '\n');
    paint.scrollTop = box.scrollTop;
  };
  const columns = new Set();
  let asked = false;
  // The columns are what the other queries answer with now, asked for on first use.
  const learn = async () => {
    if (asked || !queries.length) return;
    asked = true;
    const answer = await fetch(box.dataset.sql, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ queries, from: 'now-6h', to: 'now' }),
    });
    if (!answer.ok) return;
    const { results = {} } = await answer.json();
    Object.values(results).flatMap((result) => result.frames || []).flatMap((frame) => frame.schema?.fields || []).forEach((field) => {
      columns.add(field.name.toLowerCase());
      Object.keys(field.labels || {}).forEach((label) => columns.add(label));
    });
  };
  const typed = () => box.value.slice(0, box.selectionStart).match(/[A-Za-z_]\w*$/)?.[0] || '';
  const take = (word) => {
    box.setRangeText(word, box.selectionStart - typed().length, box.selectionStart, 'end');
    offers.replaceChildren();
    colour();
    box.focus();
  };
  const offer = () => {
    const start = typed().toLowerCase();
    const found = start ? [...names, ...columns, ...sqlWords].filter((word) => word.toLowerCase().startsWith(start) && word.toLowerCase() !== start) : [];
    offers.replaceChildren(...found.slice(0, 6).map((word) => {
      const button = document.createElement('button');
      button.type = 'button';
      button.className = 'btn mono';
      button.dataset.variant = 'outline';
      button.textContent = word;
      button.addEventListener('click', () => take(word));
      return button;
    }));
  };
  box.addEventListener('focus', () => learn().catch(() => {}));
  box.addEventListener('input', () => { colour(); offer(); });
  box.addEventListener('scroll', () => (paint.scrollTop = box.scrollTop));
  // Tab takes the first offer, and moves on as usual when there is none.
  box.addEventListener('keydown', (event) => {
    if (event.key === 'Escape') offers.replaceChildren();
    if (event.key !== 'Tab' || event.shiftKey || !offers.firstChild) return;
    event.preventDefault();
    take(offers.firstChild.textContent);
  });
  colour();
});
sqlBoxes();
document.addEventListener('htmx:load', sqlBoxes);

// The panel editor draws its preview again after each change. A refused change says why there.
document.addEventListener('htmx:beforeSwap', (event) => {
  if (event.detail.xhr.status === 400 && event.detail.requestConfig.elt.closest('#editor')) event.detail.shouldSwap = true;
});
// A box the browser refuses may stand in a closed group, where nobody would see why.
document.addEventListener('invalid', (event) => {
  for (let box = event.target.closest('details'); box; box = box.parentElement.closest('details')) box.open = true;
}, true);
// A refresh of the panels would close the menu someone has open.
document.addEventListener('htmx:beforeRequest', (event) => {
  if (event.target.id === 'panels' && event.target.querySelector(':popover-open')) event.preventDefault();
});

// The canvas editor: drag an element, or its corner to resize it. The number boxes are what is sent.
const canvasEditor = () => {
  document.querySelectorAll('[data-canvas-editor]:not([data-ready])').forEach((editor) => {
    editor.dataset.ready = '';
    const svg = editor.querySelector('svg');
    const input = (at, key) => editor.querySelector(`[data-row="${at}"] [data-k="${key}"]`);
    const read = (at, key) => Number(input(at, key).value) || 0;
    const draw = (group) => {
      const at = group.dataset.el;
      const [x, y, w, h] = ['x', 'y', 'width', 'height'].map((key) => read(at, key));
      const [body, text, grip] = group.children;
      for (const [name, value] of [['x', x], ['y', y], ['width', w], ['height', h]]) body.setAttribute(name, value);
      text.setAttribute('x', x + 4);
      text.setAttribute('y', y + 14);
      grip.setAttribute('x', x + w - 10);
      grip.setAttribute('y', y + h - 10);
    };
    editor.addEventListener('input', (event) => {
      const row = event.target.closest('[data-row]');
      const group = row && svg.querySelector(`[data-el="${row.dataset.row}"]`);
      if (group) draw(group);
    });
    svg.addEventListener('pointerdown', (event) => {
      const group = event.target.closest('[data-el]');
      if (!group) return;
      event.preventDefault();
      const point = (e) => new DOMPoint(e.clientX, e.clientY).matrixTransform(svg.getScreenCTM().inverse());
      const at = group.dataset.el;
      const keys = event.target.classList.contains('grip') ? ['width', 'height'] : ['x', 'y'];
      const from = point(event);
      const start = keys.map((key) => read(at, key));
      const move = (e) => {
        const to = point(e);
        [to.x - from.x, to.y - from.y].forEach((by, i) => {
          input(at, keys[i]).value = Math.round(Math.min(4000, Math.max(0, start[i] + by)));
        });
        draw(group);
      };
      const done = () => {
        svg.removeEventListener('pointermove', move);
        svg.removeEventListener('pointerup', done);
        svg.removeEventListener('pointercancel', done);
      };
      svg.setPointerCapture(event.pointerId);
      svg.addEventListener('pointermove', move);
      svg.addEventListener('pointerup', done);
      svg.addEventListener('pointercancel', done);
      editor.querySelector(`[data-row="${at}"]`).open = true;
    });
  });
};
canvasEditor();
document.addEventListener('htmx:load', canvasEditor);

// Maps with a tile server load the tiles of the view they show, as it is zoomed and moved.
const tiledMaps = () => {
  document.querySelectorAll('svg[data-tiles]:not([data-tiled])').forEach((svg) => {
    svg.dataset.tiled = '';
    const dark = () => svg.dataset.night && document.documentElement.classList.contains('dark');
    const load = () => {
      const [left, top, width, height] = svg.getAttribute('viewBox').split(' ').map(Number);
      const z = Math.min(18, Math.max(0, Math.round(Math.log2(360 / width) + 1) + 1));
      const count = 2 ** z;
      const size = 360 / count;
      const at = (v) => Math.min(count - 1, Math.max(0, Math.floor((v + 180) / size)));
      const tiles = [];
      for (let row = at(top); row <= at(top + height); row += 1) {
        for (let column = at(left); column <= at(left + width) && tiles.length < 32; column += 1) {
          const image = document.createElementNS('http://www.w3.org/2000/svg', 'image');
          const place = { class: 'tile', href: `${svg.dataset.tiles}/${z}/${column}/${row}${(dark() ? svg.dataset.night : svg.dataset.query) || ''}`, x: column * size - 180, y: row * size - 180, width: size, height: size, preserveAspectRatio: 'none' };
          Object.entries(place).forEach(([name, value]) => image.setAttribute(name, value));
          tiles.push(image);
        }
      }
      svg.querySelectorAll('image.tile').forEach((old) => old.remove());
      svg.querySelector('desc').after(...tiles);
    };
    new MutationObserver(load).observe(svg, { attributes: true, attributeFilter: ['viewBox'] });
    if (!svg.dataset.night) return;
    // The page was drawn with the light tiles.
    new MutationObserver(load).observe(document.documentElement, { attributes: true, attributeFilter: ['class'] });
    if (dark()) load();
  });
};
tiledMaps();
document.addEventListener('htmx:load', tiledMaps);
// Vector basemaps ask for the drawings of the view they show, and keep them for moving back.
const vectorMaps = () => {
  document.querySelectorAll('svg[data-vector]:not([data-drawn])').forEach((svg) => {
    svg.dataset.drawn = '';
    const kept = new Map();
    let turn = 0;
    let wait;
    const load = async () => {
      turn += 1;
      const mine = turn;
      const [left, top, width, height] = svg.getAttribute('viewBox').split(' ').map(Number);
      const z = Math.min(18, Math.max(0, Math.round(Math.log2(360 / width) + 1)));
      const count = 2 ** z;
      const size = 360 / count;
      const at = (v) => Math.min(count - 1, Math.max(0, Math.floor((v + 180) / size)));
      const asked = [];
      for (let row = at(top); row <= at(top + height); row += 1) {
        for (let column = at(left); column <= at(left + width) && asked.length < 12; column += 1) {
          asked.push(`${svg.dataset.vector}/${z}/${column}/${row}`);
        }
      }
      if (kept.size > 100) kept.clear();
      const found = await Promise.all(asked.map((address) => {
        if (!kept.has(address)) {
          // A failed tile is asked for again next time. A redirect is the sign-in page, not a tile.
          kept.set(address, fetch(address).then((answer) => {
            if (answer.ok && !answer.redirected) return answer.text();
            kept.delete(address);
            return '';
          }).catch(() => { kept.delete(address); return ''; }));
        }
        return kept.get(address);
      }));
      // The view moved on meanwhile.
      if (mine !== turn) return;
      const tiles = found.filter(Boolean).map((text) => document.importNode(new DOMParser().parseFromString(text, 'image/svg+xml').documentElement, true));
      svg.querySelectorAll(':scope > svg.vt').forEach((old) => old.remove());
      svg.querySelector('desc').after(...tiles);
    };
    new MutationObserver(() => {
      clearTimeout(wait);
      wait = setTimeout(load, 200);
    }).observe(svg, { attributes: true, attributeFilter: ['viewBox'] });
  });
};
vectorMaps();
document.addEventListener('htmx:load', vectorMaps);
// Log lines load more at both ends while scrolling. The links above and below the list do the
// same without script, by changing the time of the page.
document.addEventListener('scroll', async (event) => {
  const box = event.target;
  const list = box.querySelector?.(':scope > ol.logs');
  if (!list) return;
  const end = box.scrollTop + box.clientHeight >= box.scrollHeight - 40 ? 'end' : box.scrollTop <= 0 ? 'start' : '';
  const figure = box.parentElement;
  const link = end && figure.querySelector(`a[data-more="${end}"]`);
  if (!link || link.dataset.busy) return;
  link.dataset.busy = '1';
  const answer = await fetch(link.href).catch(() => null);
  const page = answer?.ok && new DOMParser().parseFromString(await answer.text(), 'text/html');
  // The same panel on the fetched page: its link stands at the same place among its kind.
  const place = [...document.querySelectorAll(`a[data-more="${end}"]`)].indexOf(link);
  const same = page && page.querySelectorAll(`a[data-more="${end}"]`)[place];
  if (same) {
    const shown = new Set([...list.children].map((line) => line.textContent));
    const found = [...(same.closest('p').parentElement.querySelector('ol.logs')?.children || [])]
      .filter((line) => !shown.has(line.textContent));
    const before = box.scrollHeight;
    if (end === 'end') list.append(...found);
    else {
      list.prepend(...found);
      box.scrollTop += box.scrollHeight - before;
    }
    link.href = same.getAttribute('href');
    // Nothing new: stop asking until the reader presses the link.
    if (!found.length) return;
    document.dispatchEvent(new CustomEvent('htmx:load'));
  }
  delete link.dataset.busy;
}, true);

// Styling a table takes from its data, only the properties on this list.
const STYLED = ['color', 'backgroundColor', 'fontWeight', 'fontStyle', 'textDecoration', 'textAlign'];
const styledCells = () => {
  document.querySelectorAll('[data-style]:not([data-styled])').forEach((cell) => {
    cell.dataset.styled = '';
    let wanted;
    try { wanted = JSON.parse(cell.dataset.style); } catch { return; }
    STYLED.filter((name) => typeof wanted[name] === 'string').forEach((name) => { cell.style[name] = wanted[name]; });
  });
};
// Heatmaps: the sizes the panel asks for, and a tooltip with the values of the column.
const heatmaps = () => {
  document.querySelectorAll('table.heat:not([data-ready])').forEach((table) => {
    table.dataset.ready = '';
    const { axisWidth, tipWidth, tipHeight } = table.dataset;
    if (axisWidth) table.closest('figure').style.setProperty('--names', `${axisWidth}px`);
    table.querySelectorAll('tr[data-height] td').forEach((cell) => { cell.style.height = `${cell.parentElement.dataset.height}px`; });
    if (!('tip' in table.dataset)) return;
    const tip = document.createElement('div');
    tip.className = 'heat-tip';
    tip.hidden = true;
    if (tipWidth) tip.style.maxWidth = `${tipWidth}px`;
    if (tipHeight) tip.style.maxHeight = `${tipHeight}px`;
    table.after(tip);
    table.addEventListener('pointerover', (event) => {
      const cell = event.target.closest('td');
      if (!cell) return;
      // The browser's own tooltip would cover this one.
      if (cell.title) { cell.dataset.text = cell.title; cell.removeAttribute('title'); }
      const rows = [...table.tBodies[0].rows];
      const line = (text) => Object.assign(document.createElement('p'), { textContent: text });
      tip.replaceChildren(line(`${cell.parentElement.querySelector('th').textContent}: ${cell.dataset.text || ''}`));
      if ('tipHistogram' in table.dataset) {
        rows.forEach((row) => {
          const other = row.cells[cell.cellIndex];
          const strength = /heat-(q?)(\d+)/.exec(other.className);
          tip.append(line(`${strength ? '▮'.repeat(Math.floor(strength[2] / (strength[1] ? 4 : 1)) + 1) : '·'} ${row.querySelector('th').textContent}`));
        });
      }
      tip.hidden = false;
    });
    table.addEventListener('pointerleave', () => { tip.hidden = true; });
  });
};
[styledCells, heatmaps].forEach((run) => {
  run();
  document.addEventListener('htmx:load', run);
});

// Maps and node graphs: the wheel zooms about the pointer, and two clicks measure a distance.
const views = () => {
  document.querySelectorAll('svg[data-wheel]:not([data-wheeled]), svg.map:not([data-wheeled])').forEach((svg) => {
    svg.dataset.wheeled = '';
    const at = (event) => new DOMPoint(event.clientX, event.clientY).matrixTransform(svg.getScreenCTM().inverse());
    const box = () => svg.getAttribute('viewBox').split(' ').map(Number);
    if (svg.dataset.wheel) {
      svg.addEventListener('wheel', (event) => {
        if (svg.dataset.wheel !== 'greedy' && !event.ctrlKey && !event.metaKey) return;
        event.preventDefault();
        const [x, y, w, h] = box();
        const by = event.deltaY > 0 ? 1.15 : 1 / 1.15;
        const point = at(event);
        svg.setAttribute('viewBox', `${point.x - (point.x - x) * by} ${point.y - (point.y - y) * by} ${w * by} ${h * by}`);
      }, { passive: false });
    }
    if (!svg.classList.contains('map')) return;
    const figure = svg.closest('figure');
    const latitude = (y) => ('mercator' in svg.dataset ? (Math.atan(Math.sinh((-y * Math.PI) / 180)) * 180) / Math.PI : -y);
    new MutationObserver(() => {
      const [x, y, w, h] = box();
      const view = figure.querySelector('[data-view]');
      if (view) view.textContent = say('Middle {}, {}. Zoom {}.', latitude(y + h / 2).toFixed(4), (x + w / 2).toFixed(4), (Math.log2(360 / w) + 1).toFixed(2));
      const use = figure.querySelector('[data-view-variable]');
      if (use) {
        const address = new URL(window.location.href);
        address.searchParams.set(`var-${use.dataset.viewVariable}`, [x, latitude(y + h), x + w, latitude(y)].map((v) => v.toFixed(5)).join(','));
        use.href = address;
        use.hidden = false;
      }
    }).observe(svg, { attributes: true, attributeFilter: ['viewBox'] });
    if (!('measure' in svg.dataset)) return;
    const said = document.createElement('p');
    said.className = 'muted zone';
    said.setAttribute('role', 'status');
    said.textContent = say('Click two places to measure between them.');
    svg.after(said);
    let from = null;
    svg.addEventListener('click', (event) => {
      const point = at(event);
      const here = [latitude(point.y), point.x].map((v) => (v * Math.PI) / 180);
      if (!from) { from = here; said.textContent = say('Now click the second place.'); return; }
      const half = Math.sin((here[0] - from[0]) / 2) ** 2 + Math.cos(from[0]) * Math.cos(here[0]) * Math.sin((here[1] - from[1]) / 2) ** 2;
      said.textContent = say('{} km between the two places.', Math.round(12742 * Math.asin(Math.sqrt(half))));
      from = null;
    });
  });
};
// Debug panels count how often this tab drew them and how often what they were given changed.
const counted = () => {
  document.querySelectorAll('[data-counters]:not([data-ready])').forEach((list) => {
    list.dataset.ready = '';
    const key = `counters ${window.location.pathname} ${list.dataset.counters}`;
    const table = list.parentElement.querySelector('table');
    const now = {
      data: table ? table.tBodies[0].textContent : '',
      schema: table ? [...table.tBodies[0].rows].map((row) => `${row.cells[2].textContent} ${row.cells[3].textContent}`).join() : '',
    };
    const before = JSON.parse(sessionStorage.getItem(key) || 'null');
    const counts = {
      render: (before?.counts.render || 0) + 1,
      dataChanged: (before?.counts.dataChanged || 0) + (before && before.data !== now.data ? 1 : 0),
      schemaChanged: (before?.counts.schemaChanged || 0) + (before && before.schema !== now.schema ? 1 : 0),
    };
    sessionStorage.setItem(key, JSON.stringify({ ...now, counts }));
    list.querySelectorAll('[data-count]').forEach((count) => { count.textContent = counts[count.dataset.count]; });
    list.hidden = false;
  });
};
[views, counted].forEach((run) => {
  run();
  document.addEventListener('htmx:load', run);
});

// Maps that share their view move together. A table cell that may be inspected opens in a window.
const shared = () => {
  document.querySelectorAll('svg[data-shared]:not([data-linked])').forEach((svg) => {
    svg.dataset.linked = '';
    new MutationObserver(() => {
      const view = svg.getAttribute('viewBox');
      document.querySelectorAll('svg[data-shared]').forEach((other) => {
        if (other.getAttribute('viewBox') !== view) other.setAttribute('viewBox', view);
      });
    }).observe(svg, { attributes: true, attributeFilter: ['viewBox'] });
  });
  document.querySelectorAll('td[data-inspect]:not([data-ready])').forEach((cell) => {
    cell.dataset.ready = '';
    const value = cell.textContent.trim();
    const button = Object.assign(document.createElement('button'), { type: 'button', className: 'btn', textContent: 'Inspect' });
    button.dataset.variant = 'ghost';
    button.addEventListener('click', () => {
      const dialog = document.createElement('dialog');
      dialog.className = 'inspect';
      const close = Object.assign(document.createElement('button'), { type: 'button', className: 'btn', textContent: 'Close' });
      close.addEventListener('click', () => dialog.close());
      dialog.addEventListener('close', () => dialog.remove());
      dialog.append(Object.assign(document.createElement('pre'), { textContent: value }), close);
      document.body.append(dialog);
      dialog.showModal();
    });
    cell.append(' ', button);
  });
};
shared();
document.addEventListener('htmx:load', shared);

// A choice that changes the rest of its form sends the form at once, by the button it names.
document.addEventListener('change', ({ target }) => {
  if (target.dataset?.submit) target.form.requestSubmit(target.form.querySelector(`button[value="${target.dataset.submit}"]`));
});

// Copying needs script, so its buttons stay hidden without it.
const copies = () => {
  document.querySelectorAll('button[data-copy][hidden]').forEach((button) => {
    button.hidden = false;
    const [offer, done] = button.children;
    button.addEventListener('click', async () => {
      const from = document.getElementById(button.dataset.copy);
      try {
        await navigator.clipboard.writeText(from.href ?? from.textContent);
      } catch {
        // Not allowed here: the text is selected, for the reader to copy.
        getSelection().selectAllChildren(from);
        return;
      }
      offer.hidden = true;
      done.hidden = false;
      setTimeout(() => {
        offer.hidden = false;
        done.hidden = true;
      }, 2000);
    });
  });
};
copies();
document.addEventListener('htmx:load', copies);
// A legend on the right can ask for its width.
const legendWidths = () => document.querySelectorAll('[data-legend-width]').forEach((figure) => {
  figure.style.gridTemplateColumns = `minmax(0, 1fr) ${figure.dataset.legendWidth}px`;
});
legendWidths();
document.addEventListener('htmx:load', legendWidths);

// Arrow keys walk the readings of a chart and read each one out.
document.addEventListener('keydown', (event) => {
  const chart = event.target.closest?.('svg[data-keys]');
  const step = { ArrowLeft: -1, ArrowRight: 1 }[event.key];
  if (!chart || !step) return;
  const readings = [...chart.querySelectorAll('.hover')].map((el) => el.querySelector('title')?.textContent).filter(Boolean);
  if (!readings.length) return;
  event.preventDefault();
  let said = chart.parentElement.querySelector('[role=status]');
  if (!said) {
    said = document.createElement('p');
    said.setAttribute('role', 'status');
    said.className = 'muted reading';
    said.setAttribute('translate', 'no');
    chart.parentElement.append(said);
  }
  const at = Number(chart.dataset.at ?? (step > 0 ? -1 : readings.length));
  chart.dataset.at = Math.max(0, Math.min(readings.length - 1, at + step));
  said.textContent = readings[chart.dataset.at];
});

// A table can ask for the least width of a column and the most height of a row.
const tableSizes = () => {
  document.querySelectorAll('th[data-min-width]').forEach((th) => { th.style.minWidth = `${th.dataset.minWidth}px`; });
  document.querySelectorAll('table[data-row-height] tbody td').forEach((td) => {
    if (td.dataset.boxed) return;
    td.dataset.boxed = '';
    const box = document.createElement('div');
    box.style.maxHeight = `${td.closest('table').dataset.rowHeight}px`;
    box.style.overflow = 'auto';
    box.append(...td.childNodes);
    td.append(box);
  });
};
tableSizes();
document.addEventListener('htmx:load', tableSizes);
// The names of a state panel can ask for their width.
const namesWidths = () => document.querySelectorAll('[data-names-width] li').forEach((row) => {
  row.style.gridTemplateColumns = `${row.parentElement.dataset.namesWidth}px minmax(0, 1fr)`;
});
namesWidths();
document.addEventListener('htmx:load', namesWidths);

// Live tail: pausing holds back the next poll, clearing empties the list and keeps the poll.
document.addEventListener('click', (event) => {
  const tail = event.target.closest?.('[data-tail]');
  if (!tail) return;
  const pause = event.target.closest('[data-tail-pause]');
  if (pause) {
    const paused = tail.toggleAttribute('data-paused');
    pause.setAttribute('aria-pressed', String(paused));
  }
  if (event.target.closest('[data-tail-clear]')) tail.querySelectorAll('li:not([hx-get])').forEach((line) => line.remove());
});
document.addEventListener('htmx:beforeRequest', (event) => {
  if (event.target.closest?.('[data-tail][data-paused]')) event.preventDefault();
});

// Legends: pressing a series shows it alone, pressing it again brings the others back. A heading of a
// legend table sorts by its column.
const legends = () => {
  document.querySelectorAll('.zchart .legend li:not([data-ready]), .zchart .legend-table tbody th:not([data-ready])').forEach((item) => {
    const series = item.querySelector('.key')?.getAttribute('class').match(/\bs\d+\b/)?.[0];
    if (!series) return;
    item.dataset.ready = '';
    item.dataset.series = series;
    item.tabIndex = 0;
    item.setAttribute('role', 'button');
    item.setAttribute('aria-pressed', 'false');
  });
  document.querySelectorAll('.zchart .legend-table thead th:not([data-ready])').forEach((head) => {
    head.dataset.ready = '';
    head.dataset.sorts = '';
    head.tabIndex = 0;
  });
};
const isolate = (item) => {
  const figure = item.closest('.zchart');
  const only = item.getAttribute('aria-pressed') === 'true' ? null : item.dataset.series;
  figure.querySelectorAll('[data-series]').forEach((other) => other.setAttribute('aria-pressed', String(other === item && only !== null)));
  figure.querySelectorAll('.canvas [class]').forEach((drawn) => {
    const series = drawn.getAttribute('class').match(/\bs\d+\b/)?.[0];
    if (series) drawn.style.opacity = only && series !== only ? '0.08' : '';
  });
};
const sortLegend = (head) => {
  const body = head.closest('table').tBodies[0];
  const at = head.cellIndex;
  const down = head.getAttribute('aria-sort') !== 'descending';
  head.parentElement.querySelectorAll('th').forEach((other) => other.removeAttribute('aria-sort'));
  head.setAttribute('aria-sort', down ? 'descending' : 'ascending');
  const text = (row) => row.cells[at].textContent.trim();
  [...body.rows]
    .sort((a, b) => (down ? -1 : 1) * text(a).localeCompare(text(b), undefined, { numeric: true }))
    .forEach((row) => body.append(row));
};
const onLegend = (event) => {
  if (event.target.closest?.('a')) return false;
  const item = event.target.closest?.('[data-series]');
  const head = event.target.closest?.('th[data-sorts]');
  if (item) isolate(item);
  if (head) sortLegend(head);
  return Boolean(item || head);
};
document.addEventListener('click', onLegend);
document.addEventListener('keydown', (event) => {
  if ((event.key === 'Enter' || event.key === ' ') && onLegend(event)) event.preventDefault();
});
legends();
document.addEventListener('htmx:load', legends);
