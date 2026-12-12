// Development only, never shipped: sample states for the menu pages, so they open in a
// plain browser (`?fake=<sample>`, see README.md). backend.js loads this file only when no
// app backend is there and the page asks for it. Names and addresses are made up.
(function () {
  "use strict";

  var OWN = 1;
  var HOST = 2;
  var EXT = 4;
  var STA = 8;
  function fp(byte) {
    return byte.repeat(32);
  }
  var DESK = fp("d1");
  var MAC = fp("a1");
  var SERVER = fp("b2");
  var LAPTOP = fp("c3");
  var TABLET = fp("e4");
  var PHONE = fp("f5");
  var WORK = fp("a6");
  var LIVING = fp("b7");
  var OLD = fp("c8");
  var KITCHEN = fp("d9");
  var HOUR = 3600 * 1000;

  function dev(name, os, product, caps, host, sure) {
    return { name: name, os: os, product: product, caps: caps, sure: sure !== false, fingerprints: [host], host_fingerprint: caps & HOST ? host : undefined };
  }
  function slot(n, name, fingerprint, status, extra) {
    return Object.assign(
      { slot: n, name: name, address: n === 1 ? "100.64.0.9:47900" : "192.0.2." + (10 + n) + ":47900", fingerprint: fingerprint, connected: status === "online", status: status, last_seen_ms: null, reason: null },
      extra || {}
    );
  }
  function screen(mode, place, stay, side) {
    return { mode: mode, place: place, target: stay ? { stay: stay } : "follow", side: side || "right" };
  }
  var desk = { name: "Desk Linux", os: 3, product: 4, caps: OWN | HOST | STA, sure: false };

  function desktop(extra) {
    return Object.assign(
      {
        device: desk,
        roster: [],
        arrangement: {},
        primary: MAC,
        running: true,
        local_slot: 4,
        hosts: [],
        notice: null,
      },
      extra
    );
  }

  var mac = dev("Mac mini", 1, 4, OWN | HOST, MAC);
  var server = dev("Server", 3, 4, HOST, SERVER);
  var laptop = dev("Laptop", 3, 1, OWN | HOST | EXT | STA, LAPTOP);
  var tablet = dev("Tablet", 4, 2, OWN | HOST | EXT, TABLET);
  var phone = dev("Phone", 4, 3, OWN | STA, PHONE);

  var SAMPLES = {
    // Three extra screens in the quick menu.
    quick: function () {
      return desktop({
        roster: [mac, server, laptop, tablet, phone],
        arrangement: { Laptop: screen("extend", 2), Tablet: screen("mirror", 3), Phone: screen("view", 2, SERVER) },
        hosts: [slot(1, "Mac mini", MAC, "online"), slot(2, "Server", SERVER, "online")],
      });
    },
    "quick-one": function () {
      return desktop({
        roster: [mac, server, laptop],
        arrangement: { Laptop: screen("extend", 2) },
        hosts: [slot(1, "Mac mini", MAC, "online"), slot(2, "Server", SERVER, "online")],
      });
    },
    "quick-many": function () {
      var all = OWN | EXT | STA;
      return desktop({
        roster: [mac, server, dev("Laptop", 3, 1, all, LAPTOP), dev("Tablet", 4, 2, all, TABLET), dev("Work laptop", 1, 1, all, WORK), dev("Phone", 4, 3, all, PHONE), dev("Old tablet", 4, 2, all, OLD), dev("Kitchen tablet", 4, 2, all, KITCHEN)],
        arrangement: {
          Laptop: screen("extend", 2),
          Tablet: screen("mirror", 3),
          "Work laptop": screen("extend", 4),
          Phone: screen("view", 2, SERVER),
          "Old tablet": screen("extend", 2, MAC),
          "Kitchen tablet": screen("view", 2, SERVER),
        },
        hosts: [slot(1, "Mac mini", MAC, "online"), slot(2, "Server", SERVER, "online")],
      });
    },
    "quick-error": function () {
      return desktop({
        roster: [mac, server, laptop, tablet],
        arrangement: { Laptop: screen("extend", 2), Tablet: screen("mirror", 3) },
        hosts: [slot(1, "Mac mini", MAC, "online"), slot(2, "Server", SERVER, "online"), slot(3, "Tablet", TABLET, "offline", { last_seen_ms: Date.now() - 2 * HOUR })],
        notice: { kind: "switch_failed", message: "Server did not answer.", host: SERVER },
      });
    },
    // A setup that reached no host carrying the tablet: no host to try again.
    "quick-unreached": function () {
      var state = SAMPLES["quick-error"]();
      state.primary = "this";
      state.notice = {
        kind: "switch_failed",
        message: "Tablet is not connected to a host this machine reaches, so the change did not get there.",
        host: null,
      };
      return state;
    },
    window: function () {
      return desktop({
        roster: [mac, server, laptop, tablet, dev("Phone", 4, 3, OWN | EXT | STA, PHONE)],
        arrangement: { Laptop: screen("extend", 2, null, "left"), Tablet: screen("extend", 3, MAC), Phone: screen("off", 4) },
        hosts: [
          slot(1, "Mac mini", MAC, "online"),
          slot(2, "Server", SERVER, "online"),
          slot(3, "Laptop", LAPTOP, "online"),
        ],
      });
    },
    // Every host row state and a failed switch.
    states: function () {
      var work = dev("Work laptop", 1, 1, OWN | HOST | EXT, WORK);
      var living = dev("Living room", 3, 4, OWN | HOST, LIVING);
      return desktop({
        roster: [mac, server, laptop, tablet, work, living],
        arrangement: { Laptop: screen("extend", 2, null, "left"), Tablet: screen("mirror", 3, MAC) },
        hosts: [
          slot(1, "Mac mini", MAC, "online"),
          slot(2, "Laptop", LAPTOP, "connecting"),
          slot(3, "Server", SERVER, "refused", { reason: "Refused the connection. This device is not trusted there." }),
          slot(5, "Tablet", TABLET, "offline", { last_seen_ms: Date.now() - 2 * HOUR }),
          slot(6, "Living room", LIVING, "signed_out"),
          slot(7, "Work laptop", WORK, "online"),
        ],
        notice: { kind: "switch_failed", message: "Server did not answer.", host: SERVER },
      });
    },
    update: function () {
      var state = SAMPLES.window();
      state.notice = { kind: "update", message: "Version 1.4 is ready", host: null };
      return state;
    },
    // A stopped station that never had another device.
    firstrun: function () {
      return desktop({ device: Object.assign({}, desk, { name: "desk-linux" }), running: false, primary: "this" });
    },
    // Host-only view (no running station, e.g. Mac mini or Linux host panel).
    host: function () {
      return null;
    },
    "full-desk": function () {
      var state = SAMPLES.window();
      state.hosts.push(slot(5, "Living room", LIVING, "offline"), slot(6, "Office", OLD, "online"),
        slot(7, "Kitchen", KITCHEN, "online"), slot(8, "Work", WORK, "online"), slot(9, "Travel", TABLET, "online"));
      return state;
    },
    // Android home.
    home: function () {
      return {
        device: { name: "This phone", os: 4, product: 3, caps: OWN | EXT | STA, sure: true },
        roster: [dev("Desk Linux", 3, 4, OWN | HOST | STA, DESK), mac, server],
        arrangement: { "This phone": screen("extend", 3) },
        primary: "this",
        running: true,
        local_slot: 0,
        hosts: [slot(2, "Desk Linux", DESK, "online"), slot(1, "Mac mini", MAC, "online"), slot(0, "Server", SERVER, "online")],
        notice: null,
      };
    },
    "home-saved": function () {
      var state = SAMPLES.home();
      state.arrangement[state.device.name] = screen("extend", 3, DESK);
      return state;
    },
    // A switch that failed on the phone: the viewer could not open.
    "home-failed": function () {
      var state = SAMPLES.home();
      state.notice = { kind: "switch_failed", message: "Refused the extra screen. This device's extender is not trusted there.", host: DESK };
      return state;
    },
    "home-empty": function () {
      var state = SAMPLES.home();
      state.hosts = [];
      state.roster = [];
      state.arrangement = {};
      return state;
    },
    tablet: function () {
      var state = SAMPLES.home();
      state.device = { name: "Tablet", os: 4, product: 2, caps: OWN | EXT | STA, sure: true };
      state.arrangement = { Tablet: screen("extend", 3) };
      state.hosts.push(slot(18, "Work laptop", WORK, "online"));
      return state;
    },
    // Enough hosts to scroll the list on phones and tablets.
    "home-many": function () {
      var state = SAMPLES.home();
      state.hosts.push(
        slot(18, "Work laptop", WORK, "online"),
        slot(19, "Living room", LIVING, "offline", { last_seen_ms: Date.now() - 2 * HOUR }),
        slot(20, "Old laptop", OLD, "online"),
        slot(21, "Kitchen", KITCHEN, "online")
      );
      return state;
    },
    "tablet-many": function () {
      var state = SAMPLES["home-many"]();
      state.device = { name: "Tablet", os: 4, product: 2, caps: OWN | EXT | STA, sure: true };
      state.arrangement = { Tablet: screen("extend", 3) };
      return state;
    },
  };

  var UPDATES = {
    "home-update": { available: { build: "b42" }, busy: true, progress: 0.62 },
    "tablet-update": { available: { build: "b42" }, busy: false },
  };

  function start(backend, deliver) {
    var sample = new URLSearchParams(location.search).get("fake");
    var make = SAMPLES[sample.replace(/-update$/, "")];
    var state = make ? make() : null;
    var settingsInfo = { enabled: sample.endsWith("-update"), address: "https://updates.example.com", build_text: "Ecran comun 0.1.0+dev", last_check_text: "Last check 22:40: up to date" };

    function emit() {
      deliver("state", state ? { ok: true, state: JSON.parse(JSON.stringify(state)) } : { ok: false, error: "no station is running" });
    }
    function emitUpdate() {
      var update = Object.assign({}, settingsInfo, UPDATES[sample] || { available: null, busy: false });
      deliver("update", update);
    }
    setTimeout(emitUpdate, 0);

    function byName(name) {
      return state.arrangement[name] || (state.arrangement[name] = { mode: "off", place: 2, target: "follow", side: "right" });
    }

    function requirePaired(host) {
      if (!state.hosts.some(function (s) { return s.fingerprint === host; })) throw "unknown computer";
    }

    var handlers = {
      state: function () {
        if (!state) throw "no station is running";
        return JSON.parse(JSON.stringify(state));
      },
      primary: function (args) {
        state.primary = args.host;
        state.notice = null;
      },
      screen: function (args) {
        state.arrangement[args.name] = { mode: args.mode, place: args.place, target: args.target, side: args.side || "right" };
      },
      screens: function (args) {
        args.screens.forEach(function (s) {
          handlers.screen(s);
        });
      },
      show: function (args) {
        if (args.name === state.device.name) {
          state.primary = args.host;
          return;
        }
        var s = byName(args.name);
        s.mode = "view";
        s.target = { stay: args.host };
      },
      stop: function () {
        state.running = false;
        state.primary = "this";
        state.notice = null;
      },
      start: function () {
        state.running = true;
      },
      rename: function (args) {
        state.device.name = args.name;
      },
      change_product: function (args) {
        state.device.product = args.product;
        state.device.sure = true;
      },
      pair_extender: function (args) {
        requirePaired(args.host);
        if (!/^\d{6}$/.test(args.pin || "")) throw "invalid PIN";
      },
      extend_here: function (args) {
        requirePaired(args.host);
        state.primary = args.host;
      },
      pair_host: function (args) {
        if (!args.address || !/^\d{6}$/.test(args.pin || "")) {
          throw "invalid address or 6-digit PIN";
        }
        var nextSlot = 1;
        while (state.hosts.some(function (h) { return h.slot === nextSlot || nextSlot === state.local_slot; })) {
          nextSlot++;
        }
        state.hosts.push(slot(nextSlot, args.address.split(":")[0], fp("aa"), "online"));
      },
    };

    var hostView = {
      running: sample !== "down" && sample !== "firstrun",
      name: "desk-linux",
      output: "DP-1",
      addrs: ["192.0.2.10:47900", "100.64.0.9:47900"],
      pairing: null,
      devices: [
        { fingerprint: LAPTOP, name: "Laptop", connected: true },
        { fingerprint: TABLET, name: "Tablet", connected: false },
      ],
      permissions: null,
    };

    var appHandlers = {
      app_saved_computers: function () {
        var config = state || (sample === "saved" && SAMPLES.window());
        if (!config) return null;
        var keys = { 4: "Ctrl+Alt+4" };
        config.hosts.forEach(function (host) { keys[host.slot] = "Ctrl+Alt+" + host.slot; });
        if (sample === "saved") Object.assign(keys, { 2: "Ctrl+Shift+M", 3: "Win+3" });
        return { hosts: config.hosts.slice(), keys: keys, local_slot: 4, max_hosts: 8 };
      },
      app_update_check: function () {
        return { status: "available", version: "v0.2.0", size: 12582912, dev: true };
      },
      app_update_download: function (args) {
        if (args.version !== "v0.2.0") throw "Check for updates again.";
      },
      app_start_station: function () {
        if (!state && sample === "saved") state = SAMPLES.window();
        state = state || SAMPLES.firstrun();
        state.running = true;
        emit();
        return handlers.state();
      },
      app_open_screen: function (args) {
        requirePaired(args.host);
        state.primary = args.host;
        emit();
      },
      app_update_save: function (args) {
        settingsInfo.address = args.address;
        emitUpdate();
      },
      app_update_install: function () {
        throw "allow_installs";
      },
      app_host_outputs: function () {
        return { outputs: [
          { name: "DP-1", width: 2560, height: 1440, refresh_hz: 144 },
          { name: "HDMI-A-1", width: 1920, height: 1080, refresh_hz: 60 },
        ], selected: "DP-1", configured: "DP-1" };
      },
      app_platform: function () {
        return sample === "mac" ? "macos" : "linux";
      },
      app_host_running: function () { return hostView.running; },
      app_host_status: function () {
        return JSON.parse(JSON.stringify(hostView));
      },
      app_host_start: function (args) {
        hostView.output = args.output;
        hostView.running = true;
        return JSON.parse(JSON.stringify(hostView));
      },
      app_host_stop: function () {
        hostView.running = false;
        hostView.pairing = null;
        return JSON.parse(JSON.stringify(hostView));
      },
      app_host_pair: function () {
        hostView.pairing = { pin: "000000", qr_svg: "", seconds_left: 90 };
        return JSON.parse(JSON.stringify(hostView));
      },
      app_host_revoke: function (args) {
        hostView.devices = hostView.devices.filter(function (d) { return d.fingerprint !== args.fingerprint; });
        return JSON.parse(JSON.stringify(hostView));
      },
    };

    return {
      call: function (name, args) {
        return new Promise(function (resolve, reject) {
          setTimeout(function () {
            try {
              if (name.indexOf("app_") === 0) {
                var ah = appHandlers[name];
                return resolve(ah ? ah(args || {}) : null);
              }
              var handler = handlers[name];
              if (!handler) return reject("unknown request " + name);
              var value = handler(args || {});
              resolve(value === undefined ? null : value);
              if (name !== "state") emit();
            } catch (e) {
              reject(e);
            }
          }, 0);
        });
      },
    };
  }

  window.FakeBackend = { start: start };
})();
