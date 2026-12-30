// Purpose: Light and dark theme: apply it before first paint and handle the toggle.
// Caller: Every page head, loaded without defer so the page never flashes the other theme.
// Dependencies: None. Basecoat follows the `dark` class on <html>.
// Side effects: Sets the `dark` class on <html>, stores the choice in localStorage.
(() => {
  const KEY = 'zenith-theme';
  const system = window.matchMedia('(prefers-color-scheme: dark)');
  const stored = () => {
    try {
      return localStorage.getItem(KEY);
    } catch {
      return null;
    }
  };
  const apply = (dark) => {
    document.documentElement.classList.toggle('dark', dark);
    document.querySelector('[data-theme-toggle]')?.setAttribute('aria-pressed', String(dark));
  };
  // The server can name a theme for browsers that have not chosen one.
  const preset = document.documentElement.dataset.defaultTheme;
  const preferred = () => preset === 'dark' || (preset !== 'light' && system.matches);
  // An address can ask for one theme, for this page only.
  const wanted = new URLSearchParams(window.location.search).get('theme');
  const choice = ['light', 'dark'].includes(wanted) ? wanted : stored();
  apply(choice ? choice === 'dark' : preferred());
  system.addEventListener('change', () => {
    if (!stored()) apply(preferred());
  });
  // The toggle is parsed after this script.
  document.addEventListener('DOMContentLoaded', () =>
    apply(document.documentElement.classList.contains('dark')));
  document.addEventListener('click', (event) => {
    if (!event.target.closest('[data-theme-toggle]')) return;
    const dark = !document.documentElement.classList.contains('dark');
    try {
      localStorage.setItem(KEY, dark ? 'dark' : 'light');
    } catch {
      // Storage can be blocked. The theme still changes for this page.
    }
    apply(dark);
  });
})();
