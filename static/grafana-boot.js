/* Initializes the pinned Grafana frontend from the server's inert JSON. */
window.grafanaBootData = JSON.parse(document.getElementById('zenith-boot').textContent);
window.__grafana_boot_data_promise = Promise.resolve();
window.__grafana_load_failed = function (error) {
  console.error('Zenith frontend failed to load', error);
  const loader = document.querySelector('#reactRoot > .orbit-loader');
  if (!loader) return;
  loader.classList.add('orbit-loader-failed');
  loader.querySelector('.orbit-loader-label').textContent = 'Zenith could not load. Reload the page to try again.';
};
window.public_cdn_path = window.grafanaBootData.settings.appSubUrl + '/public/build/';
