// Computers and screen sharing are independent. Changing pages never starts or
// stops either process. The station is started only by an explicit viewer action.
(function () {
  "use strict";
  var h = UI.h;
  var page = document.getElementById("page");
  var computers = document.getElementById("computers");
  var sharing = document.getElementById("sharing");
  var update = document.getElementById("update");
  var current, lastError, laterUpdate, starting, saved;
  var hostOpen = false;
  var sharingOn = false;

  function report(promise) {
    return Promise.resolve(promise).catch(function (error) { UI.toast(String(error), 6000); });
  }

  function start() {
    if (current && current.running) return Promise.resolve(current);
    if (!starting) {
      starting = backend.call("app_start_station").then(function (state) {
        if (state && state.device) {
          current = state;
          lastError = null;
          if (!hostOpen) render();
        }
      }).finally(function () { starting = null; });
    }
    return starting;
  }

  function startButton(text) {
    var button = UI.button("ghost", text, function () {
      button.disabled = true;
      button.textContent = "Starting…";
      report(start()).finally(function () {
        button.disabled = false;
        button.textContent = text;
      });
    });
    return button;
  }

  function pair() { Connect.pair(start); }

  function pairButton(hosts, wide) {
    if (saved && saved.max_hosts && hosts.length >= saved.max_hosts) {
      return h("p", { class: "note full-desk", text: "All " + saved.max_hosts +
        " computers are paired. To pair one again, open its connection details in My desk." });
    }
    return UI.button(wide ? "ghost wide small" : "text", [UI.icon("plus", wide ? 18 : 16), "Pair a computer"],
      pair, { "data-key": "pair" });
  }

  // Read only the current saved destinations. No network connection or viewer
  // is started until the user picks a computer, pairs, or starts the viewer.
  var readNumber = 0;
  function readSaved() {
    var ticket = ++readNumber;
    backend.call("app_saved_computers").catch(function () { return null; }).then(function (view) {
      if (ticket !== readNumber || JSON.stringify(view) === JSON.stringify(saved)) return;
      saved = view;
      if (!hostOpen && current !== undefined) render();
    });
  }
  readSaved();
  window.addEventListener("focus", readSaved);

  function shortcut(slot, fp) {
    if (!saved || !saved.keys) return null;
    var matches = fp === "this" ? saved.local_slot === slot :
      saved.hosts.some(function (s) { return s.slot === slot && s.fingerprint === fp; });
    return matches && saved.keys[slot] ? h("kbd", { text: saved.keys[slot] }) : null;
  }

  // A slow viewer start can span several key presses. Only the last choice
  // should take over the screen, even if the earlier one was a click.
  var pendingLaunch;
  function showPending() {
    var status = page.querySelector(".launch-status");
    if (!status || !saved) return;
    var slot = pendingLaunch && saved.hosts.find(function (s) { return s.fingerprint === pendingLaunch.host; });
    var home = saved.keys && saved.keys[saved.local_slot];
    status.textContent = slot ? "Opening " + slot.name + "…" + (home ? " Press " + home + " to stay here." : "") :
      "Choose a computer or use its shortcut while this window is active.";
  }

  function launch(slot) {
    var request = pendingLaunch = { host: slot.fingerprint };
    showPending();
    return report(start().then(function () {
      if (request === pendingLaunch) return backend.call("primary", request);
    }).finally(function () {
      if (request === pendingLaunch) {
        pendingLaunch = null;
        showPending();
      }
    }));
  }

  // While stopped there are no native station bindings. Match the physical
  // keys in the focused launcher only. Never intercept a PIN or another form.
  document.addEventListener("keydown", function (event) {
    if (event.defaultPrevented || event.isComposing || event.repeat || hostOpen ||
        !saved || !saved.keys || (current && current.running) ||
        !page.querySelector(".saved-list, .workspace") ||
        document.querySelector('[role="dialog"], [role="menu"]') ||
        event.target.isContentEditable || /^(INPUT|SELECT|TEXTAREA)$/.test(event.target.tagName)) return;
    var key = /^(?:Key([A-Z])|Digit([0-9]))$/.exec(event.code);
    if (!key) return;
    var chord = (event.ctrlKey ? "Ctrl+" : "") + (event.shiftKey ? "Shift+" : "") +
      (event.altKey ? "Alt+" : "") + (event.metaKey ? "Win+" : "") + (key[1] || key[2]);
    if (pendingLaunch && saved.keys[saved.local_slot] === chord) {
      event.preventDefault();
      pendingLaunch = null;
      showPending();
      return;
    }
    var slot = saved.hosts.find(function (s) { return saved.keys[s.slot] === chord; });
    if (!slot) return;
    if (current && !current.hosts.some(function (s) {
      return s.slot === slot.slot && s.fingerprint === slot.fingerprint;
    })) return;
    event.preventDefault();
    launch(slot);
  });

  function savedLaunch() {
    return h("div", { class: "launch" }, [
      h("h1", { text: "Open a computer" }),
      h("p", { class: "note launch-status", role: "status" }),
      h("div", { class: "saved-list" }, saved.hosts.map(function (slot) {
        return h("button", { class: "computer", type: "button", onclick: function () { launch(slot); } }, [
          UI.icon("desktop", 22),
          h("span", { class: "computer-text" }, [
            h("strong", { text: slot.name }),
            h("span", { class: "detail", text: Model.routeName(slot.address) + " · " + slot.address }),
          ]), shortcut(slot.slot, slot.fingerprint),
        ]);
      })),
      h("div", { class: "welcome-actions" }, [
        startButton("Open desk layout"),
        pairButton(saved.hosts, false),
      ]),
    ]);
  }

  function switchPage(host) {
    if (hostOpen === host) return;
    hostOpen = host;
    UI.closeMenu();
    computers.setAttribute("aria-pressed", String(!host));
    sharing.setAttribute("aria-pressed", String(host));
    if (host) HostPanel.show(page);
    else {
      HostPanel.hide();
      render();
    }
    window.scrollTo(0, 0);
  }

  computers.onclick = function () { switchPage(false); };
  sharing.onclick = function () { switchPage(true); };
  document.getElementById("open-quick").onclick = function () { report(backend.call("app_open_quick")); };

  HostPanel.watch(function (running) {
    if (sharingOn === running) return;
    sharingOn = running;
    var status = document.getElementById("sharing-status");
    status.hidden = running === false;
    status.className = "dot " + (running ? "online" : "refused");
    status.title = running ? "Screen sharing is on" : "Screen sharing status unavailable";
    sharing.setAttribute("aria-label", "Share my screen" + (running === false ? "" : ". " + status.title));
    if (current !== undefined && !hostOpen && !current) render();
  });

  function renderUpdate() {
    var notice = current && current.notice;
    update.hidden = !notice || notice.kind !== "update" || notice.message === laterUpdate;
    if (update.hidden) return;
    update.className = "update-bar";
    update.setAttribute("role", "status");
    update.replaceChildren(UI.icon("update", 18), h("span", { text: notice.message }),
      UI.button("text small", "Later", function () { laterUpdate = notice.message; renderUpdate(); }));
  }

  function welcome() {
    var problem = lastError && !/no station is running/i.test(lastError);
    if (!problem && saved && saved.hosts.length) return savedLaunch();
    return h("section", { class: "welcome" }, [
      h("div", { class: "welcome-art", "aria-hidden": "true" }, [illustration()]),
      h("h1", { text: "Set up your desk" }),
      h("p", { class: "intro", text: "Pair with another computer to control it or extend its desktop. To add a screen to this computer, start sharing here." }),
      problem ? UI.banner("warn", "warning", "Couldn’t reach the viewer", String(lastError)) : null,
      h("div", { class: "welcome-actions" }, [
        UI.button("primary", [UI.icon("plus", 18), "Pair a computer"], pair),
        UI.button("ghost", [UI.icon("share", 18), sharingOn ? "Manage sharing" : "Share my screen"], sharing.onclick),
      ]),
      startButton("Open desk layout"),
    ]);
  }

  function settings(state) {
    var name = UI.field({ label: "Computer name", value: state.device.name, hint: "Use 1–16 lowercase letters, numbers or dashes." });
    name.input.maxLength = 16;
    var type = h("select", { id: "product", class: "inp" }, [4, 1, 2, 3].map(function (value) {
      return h("option", { value: value, selected: state.device.product === value, text: Model.PRODUCTS[value] });
    }));
    var card = UI.dialog({
      title: "This computer",
      text: Model.systemName(state.device.os) + " · " + (Model.rolesText(state.device.caps) || "viewer"),
      body: [name.node, h("div", { class: "fld" }, [h("label", { for: "product", text: "Device type" }), type])],
      actions: [
        { label: "Cancel", kind: "muted" },
        { label: "Save", kind: "fill", onpick: function () {
          var next = name.input.value.trim();
          var rename = next !== state.device.name;
          if (rename && !/^[a-z0-9-]{1,16}$/.test(next)) {
            name.error("Use 1–16 lowercase letters, numbers or dashes.");
            name.input.focus();
            return true;
          }
          var product = Number(type.value);
          var changed = product !== state.device.product || !state.device.sure;
          var button = card.querySelector(".fill");
          button.disabled = true;
          var save = rename ? backend.call("rename", { name: next }) : Promise.resolve();
          save.then(function () {
            if (changed) return backend.call("change_product", { name: next, product: product });
          }).then(function () {
            if (card.isConnected) UI.closeDialog();
          }, function (error) {
            button.disabled = false;
            if (card.isConnected) name.error(String(error));
            else UI.toast(String(error));
          });
          return true;
        } },
      ],
    });
    name.input.onkeydown = function (event) {
      if (event.key === "Enter" && !event.isComposing) card.querySelector(".fill").click();
    };
  }

  function computer(state, slot) {
    var local = !slot;
    var device = local ? state.device : Model.deviceOf(state, slot.fingerprint);
    var fp = local ? "this" : slot.fingerprint;
    var chosen = state.primary === fp;
    var name = local ? device.name : slot.name;
    var status = local ? "here" : Model.statusOf(slot);
    var detail = local ? Model.systemName(device.os) : Model.statusText(slot);
    if (!local && !state.running) detail = "Viewer stopped";
    if (!local && chosen && status === "online") detail = "Viewing";
    var key = shortcut(local ? state.local_slot : slot.slot, fp);
    var button = h("button", {
      type: "button", class: "computer", "aria-pressed": String(chosen),
      "data-key": fp, title: local ? "Return to this desktop" : slot.reason || slot.address,
      onclick: function () {
        if (local && chosen) return;
        launch({ fingerprint: fp });
      },
    }, [
      UI.icon(Model.productIcon(device && device.product), 22),
      h("span", { class: "computer-text" }, [
        h("strong", { text: name }),
        h("span", { class: "detail" }, [local ? null : h("span", { class: "dot " + status }), detail]),
      ]),
      key || (chosen ? UI.icon("check", 16) : null),
    ]);
    if (local) {
      if (!key && state.hosts.length) button.querySelector(".detail").textContent += " · Slot " + state.local_slot;
      return button;
    }
    var more = UI.button("text", [UI.icon("more")], function () {
      UI.menu(more, [
        { label: "Use as second screen", icon: "extend", disabled: !state.running,
          onpick: function () { Connect.extend(slot, report); } },
        { label: "Pair second screen", icon: "pair", onpick: function () { Connect.pair(start, slot); } },
        { label: "Connection details", icon: "host", onpick: function () {
          UI.dialog({ title: slot.name, text: slot.address, body: [
            h("p", { class: "note", text: slot.reason || detail }),
            slot.last_seen_ms && status !== "online" ? h("p", { class: "note", text: "Last seen " + Model.ago(slot.last_seen_ms) }) : null,
          ], actions: [
            { label: "Pair again", kind: "muted", onpick: function () {
              var full = saved && saved.max_hosts && state.hosts.length >= saved.max_hosts;
              setTimeout(function () { Connect.pair(start, null, slot, full); }, 0);
            } },
            { label: "Done", kind: "fill" },
          ] });
        } },
      ], { label: name, align: "end" });
    }, { "aria-label": "Options for " + name, "aria-haspopup": "menu", "aria-expanded": "false", "data-key": fp + "-more" });
    return h("div", { class: "computer-item" }, [button, more]);
  }

  function sidebar(state) {
    return h("aside", { class: "sidebar", "aria-label": "Computers" }, [
      h("div", { class: "rail-title" }, [
        h("h2", { class: "lbl", text: "This computer" }),
        UI.button("text small", [UI.icon("settings", 18)], function () { settings(state); }, { "aria-label": "Computer settings" }),
      ]),
      computer(state, null),
      h("h2", { class: "lbl rail-paired", text: "Paired computers" }),
      h("div", { class: "computer-list" }, state.hosts.length ? state.hosts.map(function (s) { return computer(state, s); }) :
        [h("p", { class: "note", text: "Use the address and PIN from Share my screen on the other computer." })]),
      pairButton(state.hosts, true),
      h("div", { class: "rail-foot" }, [
        state.running ? UI.button("text small", [UI.icon("power", 16), "Stop viewer"], function () {
          report(backend.call("stop"));
        }, { title: "Disconnect the viewer. Screen sharing runs separately." }) : startButton("Start viewer"),
      ]),
    ]);
  }

  // The pictures are a layout guide. They never contain captured desktop pixels.
  function display(kind, label, badge, off) {
    return h("div", { class: "display-unit " + kind + (off ? " asleep" : "") }, [
      h("div", { class: "hardware" }, [
        h("div", { class: "glass" }, [badge ? h("span", { class: "number", text: String(badge) }) : null]),
      ]),
      label ? h("span", { class: "display-label", title: label, text: label }) : null,
    ]);
  }

  function illustration() {
    return h("div", { class: "desk-picture" }, [display("laptop"), display("desktop"), display("tablet")]);
  }

  function stage(state, devices) {
    var items = devices.map(function (device) {
      return { device: device, screen: Model.screenOf(state, device.name) };
    }).filter(function (item) { return item.screen.mode === "mirror" || item.screen.mode === "extend"; });
    function order(item) {
      if (item.here) return 0;
      var side = item.screen.mode === "extend" && Model.sideOf(item.screen) === "left" ? -1 : 1;
      return item.screen.place * side;
    }
    items.push({ here: true });
    items.sort(function (a, b) { return order(a) - order(b); });
    var node = h("div", { class: "desk-picture", "aria-label": "Display arrangement", role: "group" });
    var here = display(Model.productIcon(state.device.product), state.device.name, 1);
    here.classList.add("main-display");
    here.appendChild(h("span", { class: "display-source", text: "Main screen" }));
    items.forEach(function (item) {
      if (item.here) return node.appendChild(here);
      var d = item.device;
      var unit = display(Model.productIcon(d.product), d.name, item.screen.mode === "mirror" ? 1 : item.screen.place);
      var stay = Model.stayHost(item.screen.target);
      var text = item.screen.mode === "mirror" ? "Mirror" :
        Model.sideOf(item.screen) === "left" ? "Left" : "Right";
      var source = stay ? Model.hostName(state, stay) : Model.shownName(state);
      unit.appendChild(h("span", { class: "display-source", title: text + " · " + source }, [
        stay ? UI.icon("stay", 14) : null, stay ? source : text,
      ]));
      node.appendChild(unit);
      if (item.screen.mode !== "extend" || !state.running) return;
      var side = Model.sideOf(item.screen);
      function move(next) { if (next !== side) report(Model.setSide(state, d, next)); }
      unit.classList.add("movable");
      unit.tabIndex = 0;
      unit.setAttribute("role", "button");
      unit.setAttribute("aria-label", d.name + " on the " + side + ". Drag or use arrow keys to reposition.");
      unit.dataset.key = "drag-" + d.name;
      unit.onkeydown = function (event) {
        if (event.key === "ArrowLeft") move("left");
        else if (event.key === "ArrowRight") move("right");
        else if (event.key === "Enter" || event.key === " ") move(side === "left" ? "right" : "left");
        else return;
        event.preventDefault();
      };
      unit.onpointerdown = function (event) {
        if (event.button !== 0 || !event.isPrimary) return;
        var origin = event.clientX;
        var left = unit.getBoundingClientRect().left;
        var bounds = node.getBoundingClientRect();
        unit.setPointerCapture(event.pointerId);
        unit.classList.add("dragging");
        function reset() {
          unit.onpointermove = unit.onpointercancel = unit.onpointerup = unit.onlostpointercapture = null;
          unit.classList.remove("dragging");
          unit.style.removeProperty("transform");
        }
        unit.onpointermove = function (e) {
          var x = Math.max(bounds.left - left, Math.min(bounds.right - left - unit.offsetWidth, e.clientX - origin));
          unit.style.setProperty("transform", "translateX(" + x + "px)");
        };
        unit.onpointerup = function (e) {
          var main = here.getBoundingClientRect();
          reset();
          if (Math.abs(e.clientX - origin) > 5) move(e.clientX < main.left + main.width / 2 ? "left" : "right");
        };
        unit.onpointercancel = unit.onlostpointercapture = reset;
      };
    });
    return node;
  }

  function screenRow(state, device) {
    var screen = Model.screenOf(state, device.name);
    var off = screen.mode === "off";
    var extend = screen.mode === "extend";
    var standalone = screen.mode === "view";
    var stay = Model.stayHost(screen.target);
    var name = device.name;
    var mode = UI.segs((standalone ? [{ value: "view", label: "Full screen" }] : []).concat([
      { value: "off", label: "Off" }, { value: "mirror", label: "Mirror" },
      { value: "extend", label: "Extend", disabled: !Model.canExtend(device), title: Model.canExtend(device) ? null : "This device can only mirror" },
    ]), screen.mode, function (next) { report(Model.setMode(state, device, next)); }, name + " mode");
    mode.querySelectorAll("button").forEach(function (button) { button.dataset.key = name + "-" + button.textContent; });
    function menu() {
      var items = [];
      function updateScreen(change) { report(Model.setScreen(device, Object.assign({}, screen, change))); }
      if (extend) {
        items.push({ heading: "Position" });
        ["left", "right"].forEach(function (side) {
          items.push({ label: side === "left" ? "Left" : "Right", checked: Model.sideOf(screen) === side,
            onpick: function () { if (Model.sideOf(screen) !== side) report(Model.setSide(state, device, side)); } });
        });
        items.push("-", { heading: "Display number" });
        for (let p = Model.FIRST_PLACE; p <= Math.max(Model.MAX_PLACE, screen.place); p++) {
          var taken = Object.keys(state.arrangement || {}).some(function (key) {
            var other = state.arrangement[key];
            return key !== name && other.mode === "extend" && other.place === p;
          });
          items.push({ label: String(p), checked: screen.place === p, disabled: taken, onpick: function () { updateScreen({ place: p }); } });
        }
        items.push("-");
      }
      items.push({ heading: "Source" }, {
        label: "Follow " + state.device.name, checked: !stay,
        onpick: function () { report(Model.choose(state, device, "follow", null)); },
      });
      Model.hostChoices(state).forEach(function (host) {
        items.push({ label: "Stay on " + host.name, checked: stay === host.fp,
          onpick: function () { report(Model.choose(state, device, "stay", host.fp)); } });
      });
      UI.menu(options, items, { label: "Display options for " + name, align: "end" });
    }
    var where = stay ? Model.hostName(state, stay) : "Follow";
    var source = Model.currentSource(state);
    var pin = UI.button("text pin-screen", [UI.icon("stay", 18)], function () {
      report(Model.choose(state, device, stay ? "follow" : "stay", stay ? null : source));
    }, {
      disabled: !stay && !source,
      "aria-pressed": String(!!stay), "data-key": name + "-pin",
      "aria-label": stay ? "Unpin " + name : "Pin " + name,
      title: stay ? "Follow the main screen again" : source ? "Keep " + name + " on " + Model.shownName(state) + " when switching" : "Select a paired computer to pin this display",
    });
    var options = UI.button("ghost small", [h("span", { text: where, title: where }), UI.icon("chevron", 14)], menu, {
      "aria-haspopup": "menu", "aria-expanded": "false", "aria-label": "Display options for " + name,
      "data-key": name + "-options",
    });
    return h("div", { class: standalone ? "screen-row standalone" : "screen-row" }, [
      h("div", { class: "screen-id" }, [
        h("span", { class: "badge" }, [off || standalone ? UI.icon(Model.productIcon(device.product), 18) : String(screen.mode === "mirror" ? 1 : screen.place)]),
        h("div", {}, [
          h("strong", { text: name }),
          h("span", { class: "detail", text: off ? Model.kindText(device) : standalone ? "Full screen" :
            extend ? (Model.sideOf(screen) === "left" ? "Left" : "Right") + " of main" : "Same picture" }),
        ]),
      ]),
      mode, standalone ? h("span", { class: "detail off-note", text: Model.hostName(state, stay || Model.shownHost(state)) }) :
        off ? h("span", { class: "detail off-note", text: "Inactive" }) : h("div", { class: "source-switch" }, [options, pin]),
    ]);
  }

  function desk(state) {
    var fp = Model.shownHost(state);
    var slot = fp && Model.hostSlot(state, fp);
    var devices = Model.screenDevices(state);
    var active = Model.followDevices(state);
    var moving = active.filter(function (d) { return Model.screenOf(state, d.name).mode === "extend"; });
    var separate = moving.filter(function (d) {
      var host = Model.stayHost(Model.screenOf(state, d.name).target);
      return host && host !== fp;
    });
    var dragHint = separate.length ? separate.map(function (d) {
      return d.name + " stays on " + Model.hostName(state, Model.stayHost(Model.screenOf(state, d.name).target)) + ".";
    }).join(" ") + " Windows move only between displays on the same computer." :
      "Drag a display left or right. Move windows across the matching edge.";
    var follow = Model.allFollow(state);
    var lock = active.length && state.running ? UI.button("text small", [
      UI.icon(follow ? "stay" : "follow", 16), follow ? "Pin all" : "Follow all",
    ], function () { report(Model.setAllFollow(state, !follow)); }, {
      disabled: follow && !Model.currentSource(state), "data-key": "follow-all",
      title: follow ? "Keep active displays on the current computer" : "Make active displays follow the main screen",
    }) : null;
    var arrange = UI.button("text small", [UI.icon("extend", 18), "Arrange pair"], function () {
      var can = devices.filter(Model.canExtend);
      var first = moving.find(function (d) { return Model.canExtend(d); }) || can[0];
      var second = moving.find(function (d) { return d !== first && Model.canExtend(d); }) || can.find(function (d) { return d !== first; });
      var left = first, right = second;
      if (Model.sideOf(Model.screenOf(state, first.name)) === "right") { left = second; right = first; }
      function picker(label, selected) {
        var select = h("select", { class: "inp", "aria-label": label }, can.map(function (d) {
          return h("option", { value: d.name, text: d.name, selected: d === selected });
        }));
        return h("label", { class: "fld" }, [label, select]);
      }
      var l = picker("Left screen", left), r = picker("Right screen", right);
      var ls = l.querySelector("select"), rs = r.querySelector("select");
      ls.onchange = function () { if (ls.value === rs.value) rs.value = left.name; read(); };
      rs.onchange = function () { if (ls.value === rs.value) ls.value = right.name; read(); };
      function read() {
        left = can.find(function (d) { return d.name === ls.value; });
        right = can.find(function (d) { return d.name === rs.value; });
      }
      UI.dialog({
        title: "One screen on each side",
        text: "Both screens will extend " + Model.shownName(state) + " and follow when you switch computers. Other screens keep their settings.",
        body: [l, r],
        actions: [
          { label: "Cancel", kind: "muted" },
          { label: "Apply layout", kind: "fill", onpick: function () {
            if (!current || !current.running || current.primary !== state.primary || JSON.stringify([state.roster, state.arrangement]) !== JSON.stringify([current.roster, current.arrangement])) {
              UI.toast("The desk changed. Check the screens and try again.");
              return;
            }
            report(Model.flank(state, left, right));
          } },
        ],
      });
    }, { "data-key": "arrange-pair" });
    var failed = Model.failedSwitch(state);
    var subtitle = !state.running ? "Viewer stopped" : slot ? Model.statusText(slot) + " · " + Model.routeName(slot.address) + " · " + slot.address : "This computer";
    var action = !state.running ? startButton("Start viewer") : fp
      ? UI.button("ghost small", [UI.icon("back", 16), "Return to desktop"], function () { report(backend.call("primary", { host: "this" })); })
      : null;
    var extra = (state.hosts || []).filter(function (s) { return s.connected; });
    function openExtend() {
      if (slot && slot.connected) return Connect.extend(slot, report);
      if (extra.length === 1) return Connect.extend(extra[0], report);
      UI.menu(extend, extra.map(function (s) {
        return { label: s.name, onpick: function () { Connect.extend(s, report); } };
      }), { label: "Extend a computer", align: "end" });
    }
    var extend = UI.button("text small", [UI.icon("extend", 18), "Use as second screen"], openExtend, { "data-key": "extend" });
    return h("div", { class: "desk" }, [
      h("div", { class: "desk-head" }, [
        h("div", {}, [
          h("h1", { text: Model.shownName(state) }),
          h("div", { class: "status-line" }, [
            h("span", { class: "dot " + (!state.running ? "offline" : slot ? Model.statusOf(slot) : "online") }), subtitle,
          ]),
        ]), h("div", { class: "desk-actions" }, [state.running && extra.length && (!slot || slot.connected) ? extend : null, action]),
      ]),
      failed ? UI.banner("warn", "warning", failed.title, failed.message, failed.host
        ? UI.button("ghost small", "Open desktop", function () { report(backend.call("primary", { host: failed.host })); }) : null) : null,
      h("div", { class: "section-title" }, [
        h("h2", { text: "Display layout" }),
        state.running && devices.filter(Model.canExtend).length >= 2 ? arrange : null,
      ]),
      h("div", { class: "stage" }, [stage(state, devices)]),
      moving.length && state.running ? h("p", { class: "stage-tip note", text: dragHint }) : null,
      h("div", { class: "section-title" }, [
        h("h2", { text: "Extra displays" }), lock,
      ]),
      devices.length ? h("fieldset", { class: "display-list", disabled: !state.running, "aria-label": "Display settings" },
        devices.map(function (d) { return screenRow(state, d); })) :
        h("section", { class: "card empty-displays" }, [
          h("p", { class: "note", text: "Pair a laptop or tablet with the computer you want to extend. Keep Ecran comun open on both devices." }),
          UI.button("ghost small", "Set up sharing", sharing.onclick),
        ]),
      active.some(function (d) { return Model.screenOf(state, d.name).mode === "mirror"; })
        ? h("p", { class: "source-note note" }, [UI.icon("mirror", 16), "A mirror needs the main desktop open on another viewer. A pinned mirror can pause when you switch away."]) : null,
      active.length ? h("p", { class: "source-note note" }, [UI.icon("stay", 16), "Pin a display to keep it on one computer. Follow switches it with the main screen."]) : null,
    ]);
  }

  function render() {
    UI.closeMenu();
    var key = document.activeElement.dataset.key;
    var canvas = page.querySelector(".stage");
    var x = canvas && canvas.scrollLeft;
    var list = page.querySelector(".computer-list");
    var scroll = list && list.scrollLeft;
    if (!current) {
      page.replaceChildren(welcome());
      showPending();
    }
    else page.replaceChildren(h("div", { class: "workspace" }, [sidebar(current), desk(current)]));
    if (current && scroll) page.querySelector(".computer-list").scrollLeft = scroll;
    if (current && x) page.querySelector(".stage").scrollLeft = x;
    if (key) {
      var next = Array.from(page.querySelectorAll("[data-key]")).find(function (node) { return node.dataset.key === key; });
      if (next) next.focus({ preventScroll: true });
    }
  }

  Live.watch(function (state, error) {
    if (current && (!state || current.local_slot !== state.local_slot ||
        current.hosts.length !== state.hosts.length || current.hosts.some(function (old, i) {
          var next = state.hosts[i];
          return old.fingerprint !== next.fingerprint || old.slot !== next.slot || old.address !== next.address;
        }))) readSaved();
    current = state;
    lastError = error;
    renderUpdate();
    if (!hostOpen) render();
  });

  // Reuse the same artwork in the sharing guide, without embedding a mock desk.
  HostPanel.illustration = illustration;
})();
