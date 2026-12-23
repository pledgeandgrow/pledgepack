// PledgePack dev HMR client (served as /__pledge_hmr_client.js).
//
// CONTRACT §6 / ROADMAP goal 36: an external script (no inline <script>),
// and every DOM sink is Trusted-Types-safe: script URLs go through the
// `pledge#hmr` policy (same-origin paths only), and the error overlay is
// built with createElement/textContent — never innerHTML or inline
// handlers. Works unchanged when Trusted Types are not enforced.
var __pledge_tt = (function () {
    if (!window.trustedTypes || !window.trustedTypes.createPolicy) return null;
    try {
        return window.trustedTypes.createPolicy('pledge#hmr', {
            createScriptURL: function (url) {
                var u = new URL(url, location.href);
                if (u.origin !== location.origin) {
                    throw new TypeError('[pledge] refusing cross-origin HMR script URL');
                }
                return u.pathname + u.search;
            },
        });
    } catch (e) {
        return null; // policy already created (client loaded twice)
    }
})();
function __pledge_script_url(url) {
    return __pledge_tt ? __pledge_tt.createScriptURL(url) : url;
}

// HMR runtime registries for framework component hot replacement
window.__pledge_vue_components = window.__pledge_vue_components || {};
window.__pledge_svelte_components = window.__pledge_svelte_components || {};
window.__pledge_solid_hmr = window.__pledge_solid_hmr || [];
window.__pledge_fast_refresh = window.__pledge_fast_refresh || function(name, reload) {
  (window.__pledge_fast_refresh_registry = window.__pledge_fast_refresh_registry || {})[name] = reload;
};
// HMR module registry: path -> module hot data
window.__pledge_hmr_modules = window.__pledge_hmr_modules || {};

// WebSocket with exponential backoff reconnection
let __pledge_ws;
let __pledge_ws_reconnect_delay = 1000;
let __pledge_ws_max_delay = 30000;
let __pledge_ws_current_delay = __pledge_ws_reconnect_delay;
let __pledge_ws_closed_by_user = false;

function __pledge_connect_ws() {
    const ws = new WebSocket((location.protocol === 'https:' ? 'wss://' : 'ws://') + location.host + '/__pledge_hmr');
    window.__pledge_ws = ws;

    ws.onmessage = (event) => {
        const data = JSON.parse(event.data);
        if (typeof data.type === 'string' && data.type.indexOf('pledge:') === 0) {
            // CONTRACT-V3 §6 messages: re-dispatched on window for devtools
            // (`addEventListener('pledge:diagnostics', e => e.detail)`).
            window.dispatchEvent(new CustomEvent(data.type, { detail: data }));
            if (data.type === 'pledge:update') __pledge_contract_update(data);
            return;
        }
        if (data.type === 'update') {
            __pledge_ws_current_delay = __pledge_ws_reconnect_delay;
            __pledge_update(data);
        } else if (data.type === 'error') {
            showPledgeError(data.message, data.file, data.stack, data.line, data.column);
        } else if (data.type === 'connected') {
            console.log('[pledge] HMR connected');
        } else if (data.type === 'server-reload') {
            console.log('[pledge] Server reloading:', data.message);
            showPledgeServerReload(data.message);
        } else if (data.type === 'server-reload-complete') {
            console.log('[pledge] Server reloaded:', data.message);
            clearPledgeServerReload();
        }
    };
    ws.onopen = () => {
        console.log('[pledge] HMR connected');
        __pledge_ws_current_delay = __pledge_ws_reconnect_delay;
    };
    ws.onclose = () => {
        if (__pledge_ws_closed_by_user) return;
        console.warn('[pledge] HMR disconnected — reconnecting in ' + __pledge_ws_current_delay + 'ms');
        setTimeout(() => {
            __pledge_ws_current_delay = Math.min(__pledge_ws_current_delay * 2, __pledge_ws_max_delay);
            __pledge_connect_ws();
        }, __pledge_ws_current_delay);
    };
    ws.onerror = () => {
        // onclose will handle reconnection
    };
}

// The page's copy of a changed module, if it loaded it.
function __pledge_loaded(path) {
    return (window.__pledge_hmr_modules || {})[path];
}

// Import the new version of a module. Its old copy cleans up first and may
// leave data for the new one (`import.meta.hot.dispose`).
function __pledge_reimport(path) {
    const old = __pledge_loaded(path);
    const data = {};
    (old ? old.dispose : []).forEach((cb) => {
        try { cb(data); } catch (e) { console.error('[pledge] HMR dispose error:', e); }
    });
    (window.__pledge_hot_data = window.__pledge_hot_data || {})[path] = data;
    return import('/' + path + '?import&t=' + Date.now());
}

function __pledge_reload(reason) {
    console.log('[pledge] page reload:', reason);
    location.reload();
}

// A changed stylesheet: its <link> or its <style> gets the new text; class
// names that changed are only right after a reload. Returns whether the page
// uses it.
function __pledge_update_css(path, text) {
    let used = false;
    document.querySelectorAll('link[rel~="stylesheet"][href]').forEach((link) => {
        const url = new URL(link.href, location.href);
        if (url.origin !== location.origin || decodeURIComponent(url.pathname).slice(1) !== path) return;
        used = true;
        url.searchParams.set('t', Date.now());
        // The old sheet stays until the new one is there: no unstyled flash.
        const next = link.cloneNode();
        next.href = url.pathname + url.search;
        next.addEventListener('load', () => link.remove());
        next.addEventListener('error', () => next.remove());
        link.after(next);
    });
    if (document.getElementById('__pledge_style_' + path)) {
        used = true;
        const classes = () => JSON.stringify((window.__pledge_css_classes || {})[path]);
        const before = classes();
        import('/' + path + '?import&t=' + Date.now()).then(() => {
            if (classes() !== before) return __pledge_reload(path + ' changed its class names');
            console.log('[pledge] CSS HMR:', path);
            window.dispatchEvent(new CustomEvent('pledge:hmr-success'));
        }).catch((err) => console.error('[pledge] CSS HMR failed:', err));
    } else if (!used && typeof text === 'string') {
        // Styles the page got another way (inlined by the server).
        updatePledgeCSS(path, text);
        used = true;
    }
    return used;
}

const __pledge_is_css = (path) => /\.(css|scss|sass|less)$/.test(path);

function __pledge_update(data) {
    const path = String(data.path || '').replace(/^\/+/, '').split('?')[0];
    if (!path) return;
    const dependents = data.deps || [];
    // A page showing a build error may have stopped half way: start over.
    const broken = !!document.getElementById('__pledge_error_overlay');
    if (__pledge_is_css(path)) {
        clearPledgeError();
        __pledge_update_css(path, data.css);
        dependents.filter(__pledge_is_css).forEach((p) => __pledge_update_css(p));
        return;
    }
    if (broken) return __pledge_reload('build error fixed');
    if (/\.html?$/.test(path)) return __pledge_reload(path + ' changed');

    const record = __pledge_loaded(path);
    const users = dependents.filter(__pledge_loaded);
    if (!record && !users.length) return; // not on this page
    const failed = (err) => {
        console.error('[pledge] HMR failed, reloading:', err);
        location.reload();
    };
    const done = (what) => {
        console.log('[pledge] ' + what + ':', path);
        window.dispatchEvent(new CustomEvent('pledge:hmr-success'));
    };
    if (record && !record.declined) {
        const refresh = window.__pledge_refresh;
        if (refresh && refresh.has(path)) {
            __pledge_reimport(path).then(() => refresh.perform()).then(() => done('Fast Refresh')).catch(failed);
            return;
        }
        if (record.self) {
            // The callbacks of the old copy: the new one registers its own.
            const callbacks = ((window.__pledge_hot_accept_callbacks || {})[path] || []).slice();
            __pledge_reimport(path).then((module) => {
                callbacks.forEach((cb) => cb(module));
                done('HMR accept');
            }).catch(failed);
            return;
        }
    }
    // An importer that accepts this module: `hot.accept('./dep.js', cb)`.
    const accepting = [];
    users.forEach((user) => __pledge_loaded(user).deps.forEach((dep) => {
        if (dep.paths.includes(path)) accepting.push(dep);
    }));
    if (accepting.length) {
        __pledge_reimport(path).then((module) => {
            accepting.forEach(({ list, paths, cb }) => {
                if (cb) cb(list ? paths.map((p) => (p === path ? module : undefined)) : module);
            });
            done('HMR accept');
        }).catch(failed);
        return;
    }
    // Framework components (.vue, .svelte) and everything else nobody
    // accepts: a page that shows the new code is a new page.
    __pledge_reload(path + ' changed');
}

// CONTRACT-V3 §6 `pledge:update`: "refresh" re-imports the modules (their
// React Refresh registrations run again) and performs a refresh; "reload"
// reloads the page; "css" is applied by the accompanying legacy message.
function __pledge_contract_update(data) {
    const modules = data.modules || [];
    if (data.kind === 'reload') {
        location.reload();
        return;
    }
    if (data.kind !== 'refresh') return;
    const t = Date.now();
    Promise.all(modules.map((m) => import('/' + m.replace(/^\/+/, '') + '?t=' + t)))
        .then(() => {
            if (!window.__pledge_refresh) throw new Error('React Refresh runtime not loaded');
            return window.__pledge_refresh.perform();
        })
        .then(() => {
            clearPledgeError();
            window.dispatchEvent(new CustomEvent('pledge:hmr-success'));
        })
        .catch((err) => {
            // A module that failed to compile is served as one that throws
            // `Transform error: …`. Reloading would lose the error (and the
            // reloaded page would fail to link against the module's missing
            // exports), so keep the page: the error is shown, and the next
            // `pledge:update` refreshes once the file is fixed. The error is
            // also raised on window, for overlays that missed `pledge:error`.
            const message = String((err && err.message) || err);
            if (message.indexOf('Transform error: ') !== -1) {
                console.error('[pledge] Build error, keeping the page:', message);
                window.dispatchEvent(new ErrorEvent('error', { message: message, error: err }));
                return;
            }
            console.error('[pledge] Fast Refresh failed, reloading:', err);
            location.reload();
        });
}

__pledge_connect_ws();

// Put CSS text in the page: one <style> per file.
function updatePledgeCSS(path, cssContent) {
    const styleId = '__pledge_style_' + path;
    let existing = document.getElementById(styleId);
    if (!existing) {
        existing = document.createElement('style');
        existing.id = styleId;
        document.head.appendChild(existing);
    }
    existing.textContent = cssContent;
    console.log('[pledge] CSS HMR:', path);
}

// Pledge Error Overlay — built from DOM nodes (Trusted Types safe:
// no innerHTML, no inline handlers).
function __pledge_el(tag, style, text) {
    var el = document.createElement(tag);
    if (style) el.style.cssText = style;
    if (text !== undefined && text !== null) el.textContent = String(text);
    return el;
}
function showPledgeError(message, file, stack, line, column) {
    var overlay = document.getElementById('__pledge_error_overlay');
    if (!overlay) {
        overlay = document.createElement('div');
        overlay.id = '__pledge_error_overlay';
        overlay.style.cssText = 'position:fixed;inset:0;z-index:99999;background:rgba(0,0,0,0.92);font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;padding:2rem;overflow:auto;display:flex;flex-direction:column;';
        document.body.appendChild(overlay);
    }
    overlay.replaceChildren();
    var box = __pledge_el('div', 'max-width:900px;margin:0 auto;flex:1;');
    var title = __pledge_el('div', 'display:flex;align-items:center;gap:0.5rem;margin-bottom:1rem;');
    title.appendChild(__pledge_el('span', 'color:#ff4444;font-size:1.5rem;', '\u26A0'));
    title.appendChild(__pledge_el('span', 'color:#ff4444;font-size:1.3rem;font-weight:600;', 'Pledge Build Error'));
    box.appendChild(title);
    if (file) {
        var loc = String(file) + (line ? ':' + Number(line) + (column ? ':' + Number(column) : '') : '');
        box.appendChild(__pledge_el('div', 'color:#888;margin-bottom:1rem;font-size:0.9rem;', loc));
    }
    var src = __pledge_el('div', 'background:#1a1a1a;border:1px solid #333;border-radius:8px;padding:1rem;margin-bottom:1rem;overflow:auto;');
    var lines = String(message).split('\n');
    if (lines.length > 1) {
        lines.forEach(function (l) {
            var color = l.indexOf('error') >= 0 || l.indexOf('Error') >= 0 ? 'color:#ff4444;' : 'color:#e0e0e0;';
            src.appendChild(__pledge_el('div', color + 'white-space:pre;padding-left:2rem;', l));
        });
    } else {
        src.appendChild(__pledge_el('pre', 'color:#fff;white-space:pre-wrap;font-size:0.9rem;', message));
    }
    box.appendChild(src);
    if (stack) {
        box.appendChild(__pledge_el('div', 'color:#888;font-size:0.8rem;margin-top:1rem;margin-bottom:0.5rem;', 'Stack Trace:'));
        var st = __pledge_el('div', 'background:#111;border:1px solid #222;border-radius:8px;padding:1rem;margin-bottom:1rem;overflow:auto;');
        String(stack).split('\n').forEach(function (s) {
            st.appendChild(__pledge_el('div', 'color:#aaa;white-space:pre;padding-left:2rem;font-size:0.85rem;', s));
        });
        box.appendChild(st);
    }
    box.appendChild(__pledge_el('div', 'color:#666;font-size:0.8rem;', 'Fix the error and save to reload. The overlay will disappear automatically.'));
    var close = __pledge_el('button', 'margin-top:1rem;padding:0.5rem 1rem;background:#333;color:#fff;border:1px solid #555;border-radius:4px;cursor:pointer;font-family:inherit;', 'Close');
    close.addEventListener('click', clearPledgeError);
    box.appendChild(close);
    overlay.appendChild(box);
}
function clearPledgeError() {
    let overlay = document.getElementById('__pledge_error_overlay');
    if (overlay) overlay.remove();
}
function showPledgeServerReload(message) {
    let banner = document.getElementById('__pledge_server_reload');
    if (!banner) {
        banner = document.createElement('div');
        banner.id = '__pledge_server_reload';
        banner.style.cssText = 'position:fixed;top:0;left:0;right:0;z-index:99998;background:#1a1a2e;color:#7c3aed;font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;padding:0.75rem;text-align:center;font-size:0.9rem;border-bottom:1px solid #7c3aed;';
        document.body.appendChild(banner);
    }
    banner.textContent = '⟳ ' + (message || 'Server reloading...');
}
function clearPledgeServerReload() {
    let banner = document.getElementById('__pledge_server_reload');
    if (banner) banner.remove();
}
// Listen for successful HMR updates to clear errors
window.addEventListener('pledge:hmr-success', clearPledgeError);

// Runtime error overlay — catch unhandled browser errors and display in overlay
window.addEventListener('error', function(event) {
    if (event.error || event.message) {
        var msg = event.error && event.error.message ? event.error.message : (event.message || 'Unknown runtime error');
        var file = event.filename || '';
        var line = event.lineno || 0;
        var col = event.colno || 0;
        var stack = event.error && event.error.stack ? event.error.stack : '';
        showPledgeError(msg, file, stack, line, col);
    }
});

// Catch unhandled promise rejections and display in overlay
window.addEventListener('unhandledrejection', function(event) {
    var reason = event.reason;
    var msg = reason && reason.message ? reason.message : String(reason);
    var stack = reason && reason.stack ? reason.stack : '';
    showPledgeError('Unhandled Promise Rejection: ' + msg, '', stack, 0, 0);
});
    
