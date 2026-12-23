// Pledge HMR polyfill — import.meta.hot API
if (!import.meta.hot && typeof window !== 'undefined') {
  const id = __PLEDGE_ID__;
  const registry = (name) => (window[name] = window[name] || {});
  const callbacks = (registry('__pledge_hot_accept_callbacks')[id] = []);
  const record = (registry('__pledge_hmr_modules')[id] = { self: false, declined: false, deps: [], dispose: [] });
  const here = new URL(import.meta.url);
  const pathOf = (dep) => decodeURIComponent(new URL(dep, here).pathname).slice(1);
  import.meta.hot = {
    data: registry('__pledge_hot_data')[id] || {},
    accept(deps, cb) {
      if (typeof deps === 'string' || Array.isArray(deps)) {
        record.deps.push({ list: Array.isArray(deps), paths: [].concat(deps).map(pathOf), cb });
        return;
      }
      record.self = true;
      if (typeof deps === 'function') callbacks.push(deps);
    },
    dispose(cb) { if (typeof cb === 'function') record.dispose.push(cb); },
    prune() {},
    decline() { record.declined = true; },
    invalidate() { location.reload(); },
    on(type, cb) { window.addEventListener(type, (e) => cb(e.detail)); },
  };
}
