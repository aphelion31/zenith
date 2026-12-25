// Purpose: Dashboards by keyboard and pointer: shortcuts and their list, copying and dragging a time range, links to menus.
// Caller: templates/base.html, after app.js.
// Dependencies: app.js (say, stamp).
// Side effects: Changes the address, reads and writes the clipboard when asked, stores whether shortcuts are on.

(() => {
  // A link or button names its keys itself, `data-key="d s"`. Pressing them clicks it, and the list
  // of shortcuts is what this page offers.
  const SHORTCUTS = 'zenith-shortcuts';
  const listening = () => {
    try {
      return localStorage.getItem(SHORTCUTS) !== 'off';
    } catch {
      return true;
    }
  };
  const keyed = (root) => [...root.querySelectorAll('[data-key]')].filter((el) => !el.disabled && !el.hidden);
  const outside = () => keyed(document).filter((el) => !el.closest('.panel'));
  // The panel under the pointer, else the one that holds the focus.
  const current = () => document.querySelector('.panel:hover') ?? document.activeElement?.closest('.panel');
  const bound = (keys) => {
    const panel = current();
    return (panel ? keyed(panel) : []).concat(outside()).find((el) => el.dataset.key === keys);
  };
  const NAMES = { ArrowLeft: 'left', ArrowRight: 'right', Escape: 'esc', ' ': 'space', '=': '+' };
  let pressed = '';
  let pressedAt = 0;
  // A playlist shows dashboards in a frame, its keys work from inside too.
  const outer = window.frameElement?.matches('.playing') && window.parent;
  document.addEventListener('keydown', (event) => {
    if (outer && ['Escape', 'ArrowLeft', 'ArrowRight', ' '].includes(event.key)) {
      outer.document.dispatchEvent(new outer.KeyboardEvent('keydown', { key: event.key, bubbles: true }));
      return;
    }
    if (event.defaultPrevented || event.isComposing || event.altKey || event.repeat) return;
    const held = event.ctrlKey || event.metaKey;
    const key = `${held ? 'ctrl+' : ''}${NAMES[event.key] ?? event.key.toLowerCase()}`;
    // Saving works while typing, letters are what is typed.
    if (!held && event.target.closest?.('input, textarea, select, [contenteditable]')) return;
    // An open menu or window closes first.
    if (document.querySelector('dialog[open], :popover-open, details.orgs[open]')) return;
    if (!held && !listening()) return;
    const both = pressed && event.timeStamp - pressedAt < 1000 ? `${pressed} ${key}` : key;
    const found = bound(both) ?? (both === key ? undefined : bound(key));
    // The first of two keys waits for the second one.
    pressed = found ? '' : key;
    pressedAt = event.timeStamp;
    if (!found) return;
    event.preventDefault();
    found.click();
  });

  const shortcuts = () => {
    const dialog = document.createElement('dialog');
    dialog.className = 'shortcuts';
    dialog.setAttribute('aria-labelledby', 'shortcuts-h');
    const part = (heading, items) => {
      if (!items.length) return;
      const list = document.createElement('dl');
      const said = new Set();
      items.forEach((el) => {
        if (said.has(el.dataset.key)) return;
        said.add(el.dataset.key);
        const keys = document.createElement('dt');
        el.dataset.key.split(' ').forEach((key) => keys.append(Object.assign(document.createElement('kbd'), { textContent: key })));
        const name = el.dataset.name || el.getAttribute('aria-label') || el.textContent.trim();
        list.append(keys, Object.assign(document.createElement('dd'), { textContent: name }));
      });
      dialog.append(Object.assign(document.createElement('h3'), { textContent: heading }), list);
    };
    dialog.append(Object.assign(document.createElement('h2'), { id: 'shortcuts-h', textContent: say('Keyboard shortcuts') }));
    part(say('On this page'), outside());
    const panel = current() ?? [...document.querySelectorAll('.panel')].find((el) => keyed(el).length);
    if (panel) part(say('On the panel under the pointer'), keyed(panel));
    const label = Object.assign(document.createElement('label'), { className: 'check' });
    const box = Object.assign(document.createElement('input'), { type: 'checkbox', checked: listening() });
    box.addEventListener('change', () => {
      try {
        localStorage.setItem(SHORTCUTS, box.checked ? 'on' : 'off');
      } catch {
        // Storage can be blocked, then they stay on.
      }
    });
    label.append(box, ` ${say('Use these keys')}`);
    const close = Object.assign(document.createElement('button'), { type: 'button', className: 'btn', textContent: say('Close') });
    close.addEventListener('click', () => dialog.close());
    dialog.addEventListener('close', () => dialog.remove());
    dialog.append(label, close);
    document.body.append(dialog);
    dialog.showModal();
  };
  document.querySelectorAll('[data-shortcuts]').forEach((button) => {
    button.hidden = false;
    button.addEventListener('click', shortcuts);
  });

  // A time range goes from one page to another over the clipboard, in the form others use too.
  const here = (from, to) => {
    const address = new URL(location.href);
    ['time', 'time.window'].forEach((name) => address.searchParams.delete(name));
    address.searchParams.set('from', from);
    address.searchParams.set('to', to);
    return address;
  };
  const flashed = (text) => {
    document.getElementById('flash').textContent = say(text);
  };
  document.querySelectorAll('[data-time-copy], [data-time-paste]').forEach((button) => {
    button.hidden = !navigator.clipboard;
  });
  document.addEventListener('click', async (event) => {
    const copy = event.target.closest?.('[data-time-copy]');
    const paste = event.target.closest?.('[data-time-paste]');
    // Where the range is typed in a form, as in Explore, the two fields hold it.
    const typed = (copy || paste)?.closest('form')?.elements;
    if (copy) {
      const from = typed?.from?.value ?? copy.dataset.from;
      const to = typed?.to?.value ?? copy.dataset.to;
      await navigator.clipboard.writeText(JSON.stringify({ from, to })).then(
        () => flashed('Time range copied.'),
        () => flashed('The browser did not allow copying.'),
      );
    }
    if (paste) {
      try {
        const { from, to } = JSON.parse(await navigator.clipboard.readText());
        if (!from || !to) throw new Error('no range');
        if (typed?.from) {
          [typed.from.value, typed.to.value] = [from, to];
          paste.form.requestSubmit(paste.form.querySelector('[name=action][value=run]'));
        } else {
          location.assign(here(from, to));
        }
      } catch {
        flashed('There is no time range on the clipboard.');
      }
    }
  });

  // Typed times: a range in numbers is shown as dates, and a typed date means the reader's zone
  // unless the dashboard names its own.
  const zoned = (el) => el.closest('[data-tz]')?.dataset.tz;
  document.querySelectorAll('input[data-time]').forEach((input) => {
    if (/^\d+$/.test(input.value)) input.value = stamp(Number(input.value), 'YYYY-MM-DD HH:mm:ss', zoned(input));
  });
  document.addEventListener('formdata', (event) => {
    event.target.querySelectorAll('input[data-time]').forEach((input) => {
      if (zoned(input) || !/^\d{4}-\d\d-\d\d[ T]\d/.test(input.value)) return;
      const ms = new Date(input.value.trim().replace(' ', 'T')).getTime();
      if (!Number.isNaN(ms)) event.formData.set(input.name, ms);
    });
  });

  // Dragging over a chart shows that part of the time, a double click shows more around it.
  document.addEventListener('pointerdown', (event) => {
    const canvas = event.target.closest?.('#panels[data-zoom] .canvas[data-span]');
    if (!canvas || event.button || event.pointerType === 'touch' || event.target.closest('a')) return;
    const box = canvas.getBoundingClientRect();
    const part = (x) => Math.max(0, Math.min(1, (x - box.left) / box.width));
    const start = part(event.clientX);
    // With Shift the drag moves the range along instead of picking a part of it.
    const panning = event.shiftKey;
    let band;
    const move = (now) => {
      const end = part(now.clientX);
      if (panning || (!band && Math.abs(end - start) * box.width < 6)) return;
      if (!band) {
        band = document.createElementNS('http://www.w3.org/2000/svg', 'rect');
        band.setAttribute('class', 'drag');
        band.setAttribute('height', '100%');
        canvas.append(band);
      }
      band.setAttribute('x', `${Math.min(start, end) * 100}%`);
      band.setAttribute('width', `${Math.abs(end - start) * 100}%`);
    };
    const stop = (now) => {
      document.removeEventListener('pointermove', move);
      document.removeEventListener('pointerup', stop);
      document.removeEventListener('pointercancel', stop);
      const moved = panning && Math.abs(part(now.clientX) - start) * box.width >= 6;
      if (!band && !moved) return;
      band?.remove();
      if (now.type === 'pointercancel') return;
      const [first, last] = canvas.dataset.span.split(' ').map(Number);
      const at = (share) => Math.round((first + share * (last - first)) * 1000);
      const end = part(now.clientX);
      if (moved) return location.assign(here(at(start - end), at(1 + start - end)));
      location.assign(here(at(Math.min(start, end)), at(Math.max(start, end))));
    };
    // No text is selected on the way.
    event.preventDefault();
    document.addEventListener('pointermove', move);
    document.addEventListener('pointerup', stop);
    document.addEventListener('pointercancel', stop);
  });
  document.addEventListener('dblclick', (event) => {
    if (event.target.closest?.('#panels[data-zoom] .canvas[data-span]')) bound('t -')?.click();
  });

  // Panels that share the height of the screen take what is left below the controls.
  const fitted = () => document.querySelectorAll('.fit > .grid-panels').forEach((grid) => {
    grid.style.setProperty('--above', `${grid.getBoundingClientRect().top + window.scrollY + 8}px`);
  });
  fitted();
  document.addEventListener('htmx:load', fitted);
  window.addEventListener('resize', fitted);

  // The automatic refresh follows the width of the window.
  document.addEventListener('htmx:configRequest', (event) => {
    if (event.detail.elt.id === 'panels') event.detail.parameters.width = window.innerWidth;
  });

  // An address can open a menu, such as the one for sharing.
  const asked = location.hash && document.getElementById(location.hash.slice(1));
  if (asked?.matches('[popover]')) asked.showPopover();
})();
