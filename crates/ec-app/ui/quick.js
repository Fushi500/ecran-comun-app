// The quick menu (docs/setups.md section 0, HANDOFF Main / A-Quick-*): what this screen
// shows, the "follow" switch, and one row per extra screen with Follow / Stay on / Show and
// its mode (Off / Mirror / Extend, left or right). Esc closes it.
(function () {
  "use strict";
  var h = UI.h;
  var root = document.getElementById("qm");
  var shortcuts;
  // Four devices and more get compact rows (A-Quick-Many).
  var COMPACT_FROM = 4;

  function report(promise) {
    return Promise.resolve(promise).catch(function (error) {
      UI.toast(String(error), 6000);
    });
  }

  function close() {
    report(backend.call("app_close"));
  }

  document.addEventListener("keydown", function (e) {
    if (e.key === "Escape" && !e.defaultPrevented) close();
  });

  // ---------- Parts ----------

  function head(state) {
    var choices = [{ value: "this", label: state.device.name + " · This computer" }].concat(
      state.hosts.map(function (slot) { return { value: slot.fingerprint, label: slot.name + " · " + Model.statusText(slot) }; })
    );
    var back = state.primary !== "this" ? UI.button("text small return-here", "Return to desktop", function () {
      report(backend.call("primary", { host: "this" }).then(close));
    }, { "data-key": "return", "aria-label": "Return to desktop" }) : null;
    if (back) showReturnKey(back, state.local_slot);
    return h("div", { class: "qm-head" }, [
      h("div", { class: "qm-title" }, [h("div", { class: "lbl", text: "On this screen" }), back]),
      UI.dropdown(Model.shownName(state), choices, state.primary, function (host) {
        report(backend.call("primary", { host: host }));
      }, { "aria-label": "Switch computer", disabled: !state.hosts.length }),
    ]);
  }

  function showReturnKey(button, slot) {
    button.dataset.slot = slot;
    var key = shortcuts && shortcuts.local_slot === slot && shortcuts.keys && shortcuts.keys[slot];
    var old = button.querySelector("kbd");
    if (old) old.remove();
    if (key) {
      button.appendChild(h("kbd", { text: key }));
      button.setAttribute("aria-keyshortcuts", key.replace("Ctrl+", "Control+").replace("Win+", "Meta+"));
    } else button.removeAttribute("aria-keyshortcuts");
  }

  function failedBanner(state, failed) {
    var openDesktop = failed.host
      ? UI.button("ghost warn", "Open desktop", function () {
          report(backend.call("primary", { host: failed.host }));
        })
      : null;
    // The reason is the only hint when a device did not get a change (no host to retry).
    var sub = failed.message ? failed.still + ". " + failed.message.replace(/\.?$/, ".") : failed.still;
    return UI.banner("warn", "warning", failed.title, sub, openDesktop);
  }

  function followSwitch(state, followers) {
    var on = Model.allFollow(state);
    var label = "Follow main screen";
    var following = followers.filter(function (d) {
      return Model.follows(state, d);
    }).length;
    var text = h("div", { class: "text" }, [
      h("span", { text: label }),
      h("span", { class: "note", text: following + " of " + followers.length + " follow " + Model.shownName(state) }),
      on && !Model.currentSource(state) ? h("span", { class: "note", text: "Select a paired computer to pin screens." }) : null,
    ]);
    return h("div", { class: "qm-all" }, [
      text,
      UI.toggle(on, label, function (next) {
        report(Model.setAllFollow(state, next));
      }, on && !Model.currentSource(state)),
    ]);
  }

  // The mode button: Off / Mirror / Extend, and left or right while it extends.
  function modeButton(state, device) {
    var screen = Model.screenOf(state, device.name);
    var button = h(
      "button",
      { type: "button", class: "mode", "data-key": device.name + "-mode", "aria-haspopup": "menu", "aria-expanded": "false", "aria-label": "Mode for " + device.name },
      [Model.modeText(state, device) + " ", UI.icon("chevron", 12)]
    );
    button.addEventListener("click", function () {
      var mode = screen.mode;
      var side = Model.sideOf(screen);
      var items = [
        { label: "Off", checked: mode === "off", onpick: function () { report(Model.setMode(state, device, "off")); } },
        { label: "Mirror", checked: mode === "mirror", onpick: function () { report(Model.setMode(state, device, "mirror")); } },
        {
          label: Model.canExtend(device) ? "Extend" : "Extend (this device cannot)",
          checked: mode === "extend",
          disabled: !Model.canExtend(device),
          onpick: function () { report(Model.setMode(state, device, "extend")); },
        },
      ];
      if (mode === "extend") {
        items.push("-", { heading: "Extra screen sits" });
        items.push({ label: "Left of main screen", checked: side === "left", onpick: function () { if (side !== "left") report(Model.setSide(state, device, "left")); } });
        items.push({ label: "Right of main screen", checked: side === "right", onpick: function () { if (side !== "right") report(Model.setSide(state, device, "right")); } });
      }
      UI.menu(button, items, { label: "Mode for " + device.name, align: "end" });
    });
    return button;
  }

  // Opens the host list for Stay on / Show, or picks the only host at once.
  function pickHost(state, anchor, device, kind, current) {
    var hosts = Model.hostChoices(state);
    if (!hosts.length) return;
    if (hosts.length === 1 && current !== hosts[0].fp) {
      report(Model.choose(state, device, kind, hosts[0].fp));
      return;
    }
    UI.menu(
      anchor,
      hosts.map(function (host) {
        return {
          label: host.name,
          checked: host.fp === current,
          onpick: function () {
            report(Model.choose(state, device, kind, host.fp));
          },
        };
      }),
      { label: (kind === "stay" ? "Stay on" : "Show") + " for " + device.name }
    );
  }

  function segments(state, device) {
    var row = Model.rowChoice(state, device.name);
    var hosts = Model.hostChoices(state);
    var fallback = Model.shownHost(state) || (hosts[0] && hosts[0].fp) || null;
    var stayPick = row.kind === "stay" ? row.host : fallback;
    var showPick = row.kind === "show" ? row.host : Model.otherHost(state);
    function seg(kind, key, host) {
      var on = row.mode !== "off" && row.kind === kind;
      var name = host ? Model.hostName(state, host) : "no host";
      var kids;
      if (kind === "follow") kids = [h("span", { class: "v", text: "Follow" })];
      else kids = [h("span", { class: "k", text: key }), h("span", { class: "v" }, [h("span", { text: name }), UI.icon("chevron", 12)])];
      var button = h(
        "button",
        {
          type: "button",
          class: on ? "on" : "",
          role: "radio", "data-key": device.name + "-" + kind,
          "aria-checked": on ? "true" : "false",
          // A device that cannot extend still follows or stays in Mirror.
          disabled: kind !== "follow" && !host,
          "aria-haspopup": kind === "follow" ? null : "menu",
        },
        kids
      );
      button.addEventListener("click", function () {
        if (kind === "follow") {
          if (!on || row.mode === "off") report(Model.choose(state, device, "follow", null));
        } else if (on) {
          pickHost(state, button, device, kind, host);
        } else {
          report(Model.choose(state, device, kind, host));
        }
      });
      return button;
    }

    return UI.radioKeys(h("div", { class: "qsegs", role: "radiogroup", "aria-label": device.name }, [
      seg("follow", "", null),
      seg("stay", "Stay on", stayPick),
      seg("show", "Show", showPick),
    ]));
  }

  function deviceRow(state, device, compact) {
    var status = Model.deviceStatus(state, device);
    if (status === "offline" || status === "signed_out") {
      return h("div", { class: "dev-off" }, [
        h("span", { class: "dot offline", "aria-hidden": "true" }),
        h("span", { class: "name", text: device.name }),
        h("span", { class: "note", text: "Offline, rejoins when it's back" }),
      ]);
    }
    return h("div", { class: "dev", "data-name": device.name }, [
      h("div", { class: "dev-head" }, [compact ? null : UI.icon(Model.productIcon(device.product)), h("span", { class: "name", text: device.name }), modeButton(state, device)]),
      segments(state, device),
    ]);
  }

  // ---------- Render ----------

  function render(state, error) {
    UI.closeMenu();
    var key = document.activeElement.dataset.key;
    var listBefore = root.querySelector(".qm-list");
    var scroll = listBefore && listBefore.scrollTop;
    if (!state || !state.running) {
      root.className = "qm";
      root.replaceChildren(
        h("div", { class: "qm-head" }, [h("div", { class: "lbl", text: "Now showing" }), h("div", { class: "sub", text: state ? "Viewer stopped" : Live.downText(error) })]),
        UI.button("primary", "Start viewer", function () { report(backend.call("app_start_station")); }),
        foot()
      );
      fit();
      return;
    }
    var devices = Model.screenDevices(state);
    var followers = Model.followDevices(state);
    var compact = devices.length >= COMPACT_FROM;
    var failed = Model.failedSwitch(state);
    root.className = "qm" + (failed ? " failed" : "");
    var nodes = [head(state)];
    if (failed) nodes.push(failedBanner(state, failed));
    if (followers.length) nodes.push(followSwitch(state, followers));
    var list = h("div", { class: "qm-list" + (compact ? " many" : devices.length === 1 ? " one" : "") });
    if (!devices.length) {
      list.appendChild(
        h("p", { class: "note empty", text: "Pair a laptop or tablet to manage additional displays here." })
      );
    }
    devices.forEach(function (device) {
      list.appendChild(deviceRow(state, device, compact));
    });
    nodes.push(list);
    if (followers.some(function (d) { return Model.screenOf(state, d.name).mode === "mirror"; })) {
      nodes.push(h("p", { class: "note mirror-note", text: "Mirrors pause when the main desktop has no viewer." }));
    }
    nodes.push(foot());
    root.replaceChildren.apply(root, nodes);
    if (scroll) list.scrollTop = scroll;
    if (key) {
      var next = Array.from(root.querySelectorAll("[data-key]")).find(function (node) { return node.dataset.key === key; });
      if (next) next.focus({ preventScroll: true });
    }
    fit();
  }

  function foot() {
    return h("div", { class: "qm-foot" }, [
      UI.button("text", "Close", close),
      UI.button("link", "Open main window", function () {
        report(backend.call("app_open_main").then(close));
      }),
    ]);
  }

  // The window takes the height of what it shows.
  var fitted = 0;
  function fit() {
    // Measure unconstrained once. A menu initially opened at 520px can grow
    // to fit its content, while a small display keeps the navigation visible.
    root.classList.add("measuring");
    var natural = Math.ceil(root.getBoundingClientRect().height);
    root.classList.remove("measuring");
    var height = Math.min(natural, screen.availHeight ? Math.max(160, screen.availHeight - 36) : 900);
    if (Math.abs(height - fitted) < 2) return;
    fitted = height;
    backend.call("app_fit", { height: height }).catch(function () {});
  }

  var readNumber = 0;
  function readKeys() {
    var ticket = ++readNumber;
    backend.call("app_saved_computers").catch(function () { return null; }).then(function (config) {
      if (ticket !== readNumber) return;
      shortcuts = config;
      var button = root.querySelector(".return-here");
      if (button) {
        showReturnKey(button, Number(button.dataset.slot));
        fit();
      }
    });
  }
  readKeys();
  window.addEventListener("focus", readKeys);
  Live.watch(render);
})();
