// Purpose: Reload after a change, report a failed request, show times in the browser's zone, close the org menu.
// Caller: templates/base.html, after htmx.
// Dependencies: htmx.
// Side effects: Reloads the page, rewrites time texts.
document.addEventListener('htmx:afterRequest', (event) => {
  const flash = document.getElementById('flash');
  if (!event.detail.successful) flash.textContent = 'That did not work, what you see may be old. Reload the page.';
  else if (event.detail.elt.hasAttribute('data-reload')) location.reload();
  else flash.textContent = '';
});

// The server writes UTC, the browser knows the reader's zone.
const localise = () => {
  const zone = Intl.DateTimeFormat().resolvedOptions().timeZone || 'local time';
  document.querySelectorAll('[data-zone]').forEach((el) => (el.textContent = zone));
  document.querySelectorAll('[data-t]').forEach((el) => {
    const options = { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' };
    const full = el.hasAttribute('data-full');
    if (full || el.hasAttribute('data-dated')) Object.assign(options, { day: 'numeric', month: 'short' });
    if (full) options.timeZoneName = 'short';
    el.textContent = new Intl.DateTimeFormat('en-GB', options).format(el.dataset.t * 1000).replace(',', '');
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

// Live panels share one socket. Messages are kept per channel, so a reloaded panel shows them again.
const seen = new Map();
let socket;
const panels = () => [...document.querySelectorAll('[data-live]')];
const paint = (panel) => {
  const messages = seen.get(panel.dataset.channel) || [];
  if (!messages.length) return;
  const { display } = panel.dataset;
  const text = (data) => (typeof data === 'string' ? data : JSON.stringify(data, null, display === 'json' ? 2 : 0));
  panel.querySelector('[role=status]').textContent = `Messages received: ${messages.count}${messages.count > 20 ? ', the latest 20 are shown' : ''}`;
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
    panels().forEach((p) => (p.querySelector('[role=status]').textContent = 'Disconnected. Reload to listen again.')));
};
listen();
document.addEventListener('htmx:load', listen);
// A dashboard with a shared pointer marks the same place on every chart.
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
document.addEventListener('pointermove', (event) => {
  const canvas = event.target.closest?.('[data-crosshair] .canvas');
  if (!canvas) return;
  const box = canvas.getBoundingClientRect();
  mark(`${((event.clientX - box.left) / box.width) * 100}%`);
});

// A box that hides the rows that do not contain the typed words.
const filters = () => {
  document.querySelectorAll('[data-filter]:not([data-filtered])').forEach((list) => {
    list.dataset.filtered = '';
    const box = document.createElement('input');
    box.type = 'search';
    box.className = 'input filter-box';
    box.placeholder = 'Filter rows';
    box.setAttribute('aria-label', 'Filter rows');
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
    search.placeholder = 'Mark functions';
    search.setAttribute('aria-label', 'Mark functions');
    search.addEventListener('input', () => {
      const wanted = search.value.toLowerCase();
      boxes.forEach((b) => b.el.classList.toggle('match', wanted !== '' && b.el.querySelector('title').textContent.toLowerCase().includes(wanted)));
    });
    graph.parentElement.before(search);
  });
};
flames();
document.addEventListener('htmx:load', flames);

// Graphs and maps: buttons move and scale the view. Without script the whole drawing is shown.
const zoomable = () => {
  document.querySelectorAll('svg[data-zoom]:not([data-ready])').forEach((svg) => {
    svg.dataset.ready = '';
    const home = svg.getAttribute('viewBox');
    const bar = document.createElement('div');
    bar.className = 'row';
    const steps = { 'Zoom in': [0, 0, 0.8], 'Zoom out': [0, 0, 1.25], Left: [-0.2, 0, 1], Right: [0.2, 0, 1], Up: [0, -0.2, 1], Down: [0, 0.2, 1], Reset: null };
    Object.entries(steps).forEach(([name, step]) => {
      const button = document.createElement('button');
      button.type = 'button';
      button.className = 'btn';
      button.dataset.variant = 'outline';
      button.textContent = name;
      button.addEventListener('click', () => {
        if (!step) return svg.setAttribute('viewBox', home);
        const [x, y, w, h] = svg.getAttribute('viewBox').split(' ').map(Number);
        const [dx, dy, by] = step;
        svg.setAttribute('viewBox', `${x + w * dx + (w * (1 - by)) / 2} ${y + h * dy + (h * (1 - by)) / 2} ${w * by} ${h * by}`);
      });
      bar.append(button);
    });
    svg.before(bar);
  });
};
zoomable();
document.addEventListener('htmx:load', zoomable);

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
  form.querySelector('[role=status]').textContent = answer?.ok ? 'Published' : 'Not published. Publishing needs the editor role.';
  if (answer?.ok) form.querySelector('textarea').value = '';
});
