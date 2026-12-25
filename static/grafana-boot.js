/* Initializes the pinned Grafana frontend from the server's inert JSON. */
window.grafanaBootData = JSON.parse(document.getElementById('zenith-boot').textContent);
window.__grafana_boot_data_promise = Promise.resolve();
window.__grafana_load_failed = function (error) { console.error('Zenith frontend failed to load', error); };
window.public_cdn_path = window.grafanaBootData.settings.appSubUrl + '/public/build/';
