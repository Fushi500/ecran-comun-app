// The host runs independently of the viewer. Keep its status visible even when
// the Computers page is open. Never mistake a failed status read for "off".
(function () {
  "use strict";
  var h = UI.h;
  var platform, root, last, devices, onStatus;
  var pending = false;
  var outputsPending = false;
  var action = "";
  var issue = "";
  var statusError = "";
  var displayError = "";
  var output = null;
  var revision = 0;
  var drawn = null;
  var timer = null;
  var permissions = [
    ["screen_recording", "Screen Recording", "Share your display"],
    ["accessibility", "Accessibility", "Use a remote mouse and keyboard"],
    ["system_audio", "System Audio", "Stream computer audio"],
  ];

  function accept(view) {
    var changed = !last || view.running !== last.running || statusError;
    last = view;
    statusError = "";
    if (changed) {
      devices = null;
      output = null;
      displayError = "";
      onStatus(view.running);
    }
    draw();
  }

  function refresh() {
    clearTimeout(timer);
    if (document.hidden || action || pending) return;
    pending = true;
    var request = revision;
    var full = !!root;
    backend.call(full ? "app_host_status" : "app_host_running").then(function (view) {
      if (request !== revision || document.hidden) return;
      if (full && root) accept(view);
      else if (!root) onStatus(full ? view.running : view);
    }, function (error) {
      if (request !== revision || document.hidden) return;
      statusError = String(error);
      last = null;
      onStatus(null);
      draw();
    }).finally(function () {
      pending = false;
      if (!document.hidden) timer = setTimeout(refresh, request !== revision || full !== !!root ? 0 : root ? 1000 : 5000);
    });
  }

  function act(name, args) {
    if (action) return;
    var request = ++revision;
    action = name;
    issue = "";
    draw();
    backend.call(name, args).then(function (view) {
      if (view && request === revision && root && !document.hidden) accept(view);
      if (name === "app_host_revoke") UI.toast("Device access revoked.");
    }, function (error) {
      if (request === revision) issue = String(error);
      else UI.toast(String(error));
    }).finally(function () {
      action = "";
      draw();
      refresh();
    });
  }

  function listOutputs() {
    if (outputsPending) return;
    outputsPending = true;
    displayError = "";
    devices = null;
    draw();
    backend.call("app_host_outputs").then(function (result) {
      devices = result;
      if (!devices.outputs.some(function (d) { return d.name === output; })) output = devices.selected;
      if (!devices.outputs.length) displayError = "No available displays. Check your Wayland session and reconnect the monitor.";
    }, function (error) {
      displayError = String(error);
    }).finally(function () {
      outputsPending = false;
      draw();
    });
  }

  function displayChoice() {
    if (platform !== "linux") return null;
    if (!devices && !displayError && !outputsPending && !document.hidden) {
      queueMicrotask(listOutputs);
    }
    var choices = (devices ? devices.outputs : []).map(function (d) {
      var text = d.name;
      if (d.width && d.height) text += " · " + d.width + " × " + d.height;
      if (d.refresh_hz) text += " · " + d.refresh_hz + " Hz";
      return { value: d.name, label: text };
    });
    var selected = choices.find(function (c) { return c.value === output; });
    var warning = devices && devices.configured && !choices.some(function (c) { return c.value === devices.configured; })
      ? "Configured display " + devices.configured + " is unavailable. Select another for this session." : "";
    return h("div", { class: "display-picker" }, [
      h("span", { class: "lbl", text: "Display to share" }),
      h("div", { class: "flex-line" }, [
        UI.dropdown(selected ? selected.label : devices || displayError ? "Select display" : "Finding displays…",
          choices, output, function (next) { output = next; draw(); },
          { disabled: !choices.length || !!action, "aria-label": "Display to share" }),
        UI.button("ghost small", "Refresh", listOutputs, { disabled: outputsPending || !!action }),
      ]),
      displayError || warning ? h("p", { class: "note", text: displayError || warning }) : null,
    ]);
  }

  function runCard(view) {
    var running = view.running;
    var ready = platform && (platform !== "linux" || (output && devices && !displayError));
    var addresses = (view.addrs || []).map(function (addr) {
      var code = h("code", { text: addr, title: "Select to copy" });
      function select() {
        var range = document.createRange();
        range.selectNodeContents(code);
        var selection = window.getSelection();
        selection.removeAllRanges();
        selection.addRange(range);
        UI.toast("Address selected. Use your keyboard to copy it.");
      }
      return h("div", { class: "address" }, [
        h("span", { class: "note", text: Model.routeName(addr) }),
        code,
        UI.button("text small", [UI.icon("copy", 18)], function () {
          if (!navigator.clipboard || !navigator.clipboard.writeText) return select();
          navigator.clipboard.writeText(addr).then(function () { UI.toast("Address copied."); }, select);
        }, { "aria-label": "Copy " + Model.routeName(addr) + " address", title: "Copy address" }),
      ]);
    });
    var button = running
      ? UI.button("stop", action === "app_host_stop" ? "Stopping…" : "Stop sharing", function () { act("app_host_stop"); }, { disabled: !!action })
      : UI.button("primary", [UI.icon("show", 18), action === "app_host_start" ? "Starting…" : "Start sharing"], function () {
          act("app_host_start", platform === "linux" ? { output: output } : null);
        }, { disabled: !!action || !ready });
    return h("section", { class: "card host-run" }, [
      h("div", { class: "host-header" }, [
        h("div", {}, [
          h("div", { class: "status-line" }, [
            h("span", { class: "dot " + (running ? "online" : "offline") }),
            running ? "Sharing on" + (view.output ? " · " + view.output : "") : "Sharing off",
          ]),
          h("h1", { text: running ? view.name || "This computer" : "Share my screen" }),
        ]),
        running ? button : null,
      ]),
      running ? h("div", { class: "addresses" }, addresses.length ? addresses : [
        h("p", { class: "note", text: "No address found. Check your LAN or Tailscale connection." }),
      ]) : displayChoice(),
      h("p", { class: "note", text: running
        ? "Paired devices can reconnect while sharing is on, even if you close this window."
        : "Paired devices may view and control this computer and access its audio and clipboard. Only pair devices you trust." }),
      running ? null : button,
    ]);
  }

  function clock(seconds) {
    var s = Math.max(0, seconds | 0);
    return Math.floor(s / 60) + ":" + String(s % 60).padStart(2, "0");
  }

  function pairingCard(view) {
    var pair = view.pairing;
    if (!pair) {
      return h("section", { class: "card host-pair" }, [
        h("h2", { text: "Connect another device" }),
        h("p", { class: "note", text: "Open a 90-second pairing window. Use the QR code on Android or enter the address and PIN on another computer." }),
        UI.button("primary", [UI.icon("pair", 18), "Pair device"], function () { act("app_host_pair"); }, { disabled: !!action }),
      ]);
    }
    return h("section", { class: "card host-pair" }, [
      h("h2", { text: "Pair a device" }),
      h("div", { class: "pair-body" }, [
        pair.qr_svg ? h("img", { class: "qr", alt: "Scan with Ecran comun on Android", src: "data:image/svg+xml;charset=utf-8," + encodeURIComponent(pair.qr_svg) }) : null,
        h("div", { class: "pair-text" }, [
          h("span", { class: "lbl", text: "Pairing PIN" }),
          h("span", { class: "pin", text: pair.pin }),
          h("span", { class: "countdown", role: "timer", text: "Expires in " + clock(pair.seconds_left) }),
        ]),
      ]),
      h("p", { class: "note", text: (pair.qr_svg ? "On Android, choose Pair a computer and scan the code. " : "") +
        "On a computer, choose Pair a computer and enter an address above and this PIN." }),
    ]);
  }

  function devicesCard(view) {
    var rows = (view.devices || []).map(function (device) {
      return UI.hostRow({
        status: device.connected ? "online" : "offline",
        name: device.name,
        cap: device.connected ? "Connected" : "Disconnected",
        action: UI.button("ghost", "Revoke", function () {
          UI.dialog({
            title: "Revoke access for " + device.name + "?",
            text: "This disconnects the device immediately. It will need a new PIN to reconnect.",
            actions: [
              { label: "Cancel", kind: "muted" },
              { label: "Revoke", kind: "danger", onpick: function () { act("app_host_revoke", { fingerprint: device.fingerprint }); } },
            ],
          });
        }, { disabled: !!action, "aria-label": "Revoke access for " + device.name }),
      });
    });
    return h("section", { class: "card" }, [
      h("h2", { text: "Paired devices" }),
      rows.length ? h("div", { role: "list" }, rows) :
        h("p", { class: "note", text: "Devices you pair will appear here. You can revoke access at any time." }),
    ]);
  }

  function permissionsCard(view) {
    var rows = permissions.map(function (p) {
      var state = view.permissions && view.permissions[p[0]];
      var allowed = state === "granted";
      var action = allowed ? h("span", { class: "end", text: "Allowed" })
        : UI.button("ghost", "Open Settings", function () {
            backend.call("app_open_privacy", { which: p[0] }).catch(function (error) { UI.toast(String(error)); });
          }, { "aria-label": "Open System Settings for " + p[1] });
      return UI.hostRow({ status: allowed ? "online" : "offline", name: p[1], cap: p[2], action: action });
    });
    return h("section", { class: "card" }, [
      h("h2", { text: "Mac permissions" }),
      h("div", { role: "list" }, rows),
      h("details", { class: "mac-help" }, [
        h("summary", { text: "Can’t reach this Mac?" }),
        h("p", { class: "note", text: "If both devices use Tailscale, try this Mac’s Tailscale address. For a direct LAN connection, check Local Network under Privacy & Security in System Settings." }),
        h("p", { class: "note", text: "In System Settings, open Network → Firewall → Options and check whether Ecran comun can accept incoming connections." }),
      ]),
    ]);
  }

  function draw() {
    if (!root) return;
    // The ticking clock must not reset focus, close menus or decode the QR every second.
    var pair = last && last.pairing;
    var key = JSON.stringify([last, platform, devices, output, displayError, statusError, issue, action, outputsPending],
      function (k, v) { return k === "seconds_left" || k === "qr_svg" ? undefined : v; });
    if (drawn === key) {
      var clockNode = root.querySelector(".countdown");
      if (pair && clockNode) clockNode.textContent = "Expires in " + clock(pair.seconds_left);
      return;
    }
    drawn = key;
    UI.closeMenu();
    if (!last) {
      root.replaceChildren(statusError
        ? UI.banner("warn", "warning", "Couldn’t check screen sharing", statusError, UI.button("ghost", "Retry", refresh))
        : h("p", { class: "note", text: "Checking screen sharing…" }));
      return;
    }
    var primary = [runCard(last)];
    if (issue) primary.push(UI.banner("warn", "warning", "Couldn’t complete the request", issue));
    if (last.running) primary.push(pairingCard(last));
    var side = [];
    if (platform === "macos") side.push(permissionsCard(last));
    if (last.running) side.push(devicesCard(last));
    else side.push(h("section", { class: "guide" }, [
      HostPanel.illustration(),
      h("h2", { text: "Add a second screen" }),
      h("p", { class: "note", text: "Start sharing, then choose Pair device. On a tablet, scan the QR code. On a laptop, pair this computer and choose Use as second screen." }),
    ]));
    root.replaceChildren(h("div", { class: "sharing" }, [h("div", { class: "stack" }, primary), h("div", { class: "stack" }, side)]));
  }

  function watch(callback) {
    onStatus = callback;
    backend.call("app_platform").then(function (os) {
      platform = os;
      draw();
    }, function (error) { issue = String(error); draw(); });
    document.addEventListener("visibilitychange", function () {
      if (document.hidden) {
        revision++;
        clearTimeout(timer);
        if (last && last.pairing) {
          last = null;
          draw();
        }
      } else {
        draw();
        refresh();
      }
    });
    refresh();
  }

  function show(node) {
    root = node;
    drawn = null;
    draw();
    refresh();
  }

  function hide() {
    revision++;
    issue = "";
    root = null;
    // Do not keep a PIN or present an expired code on the next visit.
    last = null;
    statusError = "";
    drawn = null;
  }

  window.HostPanel = { show: show, hide: hide, watch: watch };
})();
