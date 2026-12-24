// Purpose: Reload after an org switch, report a failed one, close the org menu.
// Caller: templates/base.html, after htmx.
// Dependencies: htmx.
// Side effects: Reloads the page.
document.addEventListener('htmx:afterRequest', (event) => {
  if (event.detail.successful) location.reload();
  else document.getElementById('flash').textContent = 'That did not work. Reload the page and try again.';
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
