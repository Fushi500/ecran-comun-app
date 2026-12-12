// The page's only way to the device: backend.call(name, args) returns a promise, and
// backend.on(event, fn) delivers pushed events. Names and JSON shapes are the station's
// control endpoint's (docs/setups.md section 6); names starting with "app_" are the app's.
// Desktop: Tauri invoke and listen. Android: a WebView bridge that answers through
// backend._resolve(id, json) and pushes events through backend._emit(event, json).
(function () {
  "use strict";
  var tauri = window.__TAURI__;
  var pending = {};
  var listeners = {};
  var nextId = 1;

  function deliver(event, payload) {
    (listeners[event] || []).forEach(function (fn) {
      try {
        fn(payload);
      } catch (e) {
        console.error(e);
      }
    });
  }

  // Development only: a page opened in a plain browser with `?fake=<sample>` loads sample
  // state from `../ui-dev/fake.js`, which is not part of the app (not in this folder).
  var fake = null;
  if (!(tauri && tauri.core) && !window.EcranComunBridge && /[?&]fake=/.test(location.search)) {
    fake = new Promise(function (resolve, reject) {
      var script = document.createElement("script");
      script.src = "../ui-dev/fake.js";
      script.onload = function () {
        resolve(window.FakeBackend.start(backend, deliver));
      };
      script.onerror = reject;
      document.head.appendChild(script);
    });
  }

  var backend = {
    call: function (name, args) {
      if (tauri && tauri.core) {
        return tauri.core.invoke("call", { name: name, args: args || null });
      }
      if (window.EcranComunBridge) {
        var id = nextId++;
        return new Promise(function (resolve, reject) {
          pending[id] = { resolve: resolve, reject: reject };
          window.EcranComunBridge.postMessage(JSON.stringify({ id: id, name: name, args: args || null }));
        });
      }
      if (fake) return fake.then(function (f) { return f.call(name, args); });
      return Promise.reject("This page needs the Ecran comun app.");
    },
    on: function (event, fn) {
      (listeners[event] = listeners[event] || []).push(fn);
      if (tauri && tauri.event) {
        tauri.event.listen(event, function (e) {
          fn(e.payload);
        });
      }
    },
    // Android bridge entry points.
    _resolve: function (id, json) {
      var p = pending[id];
      if (!p) return;
      delete pending[id];
      var reply = typeof json === "string" ? JSON.parse(json) : json;
      if (reply && reply.error !== undefined) p.reject(reply.error);
      else p.resolve(reply ? reply.value : null);
    },
    _emit: function (event, json) {
      deliver(event, typeof json === "string" ? JSON.parse(json) : json);
    },
  };
  window.backend = backend;
})();
