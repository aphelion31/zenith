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
