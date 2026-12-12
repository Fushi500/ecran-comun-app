// Android home. Opening a second screen here is independent of a saved desk layout.
(function () {
  "use strict";
  var h = UI.h;
  var root = document.getElementById("home");
  var current = null;
  var update = null;

  function report(promise) {
    return Promise.resolve(promise).catch(function (error) {
      UI.toast(String(error), 6000);
    });
  }

  function artwork(side) {
    return h("div", { class: "desk-picture" + (side === "left" ? " left" : ""), "aria-hidden": "true" },
      ["desktop", "tablet"].map(function (type) {
        return h("div", { class: "display-unit " + type }, [h("div", { class: "hardware" }, [h("div", { class: "glass" })])]);
      }));
  }

  // The roster is historical. Never guess which of several online computers
  // controls this display or reopen an arbitrary one.
  function statusCard(state) {
    var screen = Model.screenOf(state, state.device.name);
    var host = Model.stayHost(screen.target) || Model.shownHost(state);
    var slot = host && Model.hostSlot(state, host);
    var saved = screen.mode !== "off";
    var title = screen.mode === "extend" ? "Second screen" : screen.mode === "mirror" ? "Mirror display" : "Remote desktop";
    var detail = "Mirror a desktop that’s open on another device. Choose Extend to drag windows onto this " + (state.device.product === 2 ? "tablet." : "phone.");
    var side = slot && screen.mode === "extend" ? Model.sideOf(screen) : null;
    if (saved && slot) detail = slot.name + (side ? " · " + (side === "left" ? "Left" : "Right") + " of main" : "");
    return h("section", { class: "status" + (saved && slot ? " saved" : ""), "aria-label": "Display setup" }, [
      artwork(side),
      h("div", { class: "what" }, [
        h("h2", { text: saved && slot ? title : "Use this screen" }),
        h("p", { text: detail }),
      ]),
      saved && slot ? UI.button("primary", "Open saved layout", function () {
        report(backend.call("app_open_screen", { host: host, mode: screen.mode, place: screen.place }));
      }, { "data-key": "resume" }) : null,
    ]);
  }

  function addressText(slot) {
    var status = Model.statusText(slot);
    if (slot.status === "refused") status = slot.reason || "Access refused. Pair again on the computer.";
    if (slot.status === "offline" && slot.last_seen_ms) status += " · last seen " + Model.ago(slot.last_seen_ms);
    var address = String(slot.address || "").replace(/:47900$/, "");
    return status + (address ? " · " + Model.routeName(slot.address) + " · " + address : "");
  }

  function hostItem(state, slot) {
    var screen = Model.screenOf(state, state.device.name);
    var fp = slot.fingerprint;
    function place(mode, side) {
      // An explicit choice saves this device’s source and position. Ordinary
      // Extend still opens temporarily and leaves a following layout intact.
      report(Model.setScreen(state.device, {
        mode: mode, place: screen.place || Model.FIRST_PLACE,
        side: side || Model.sideOf(screen), target: { stay: fp },
      }));
    }
    var more = h("button", { type: "button", class: "ib", "aria-label": "More for " + slot.name, "data-key": fp + "-more",
      "aria-haspopup": "menu", "aria-expanded": "false" }, [UI.icon("more", 22)]);
    more.addEventListener("click", function () {
      UI.menu(more, [
        { heading: "Save a layout for this device" },
        { label: "Extend on the left", icon: "extend", onpick: function () { place("extend", "left"); } },
        { label: "Extend on the right", icon: "extend", onpick: function () { place("extend", "right"); } },
        "-", {
        label: "Microphone and camera", icon: "mic",
        onpick: function () { report(backend.call("app_open_peripheral", { host: slot.fingerprint })); },
      }], { label: "More for " + slot.name, align: "end" });
    });
    function open(command, args) {
      return function (event) {
        var button = event.currentTarget;
        button.disabled = true;
        report(backend.call(command, args)).then(function () { button.disabled = false; });
      };
    }
    return h("div", { class: "mhost " + Model.statusOf(slot), role: "listitem" }, [
      h("div", { class: "host-heading" }, [
        h("span", { class: "host-screen", "aria-hidden": "true" }),
        h("div", { class: "who" }, [
          h("span", { class: "name", text: slot.name }),
          h("span", { class: "addr" }, [h("span", { class: "dot " + Model.statusOf(slot) }), addressText(slot)]),
        ]), more,
      ]),
      h("div", { class: "host-actions" }, [
        UI.button("ghost", [UI.icon("show", 18), "Open"], open("show", { name: state.device.name, host: slot.fingerprint }),
          { "aria-label": "Open " + slot.name, "data-key": fp + "-show" }),
        UI.button("ghost", [UI.icon("mirror", 18), "Mirror"],
          open("app_open_screen", { host: fp, mode: "mirror", place: screen.place || Model.FIRST_PLACE }),
          { "aria-label": "Mirror " + slot.name, "data-key": fp + "-mirror" }),
        UI.button("ghost", [UI.icon("extend", 18), "Extend"], open("extend_here", { host: slot.fingerprint }),
          { "aria-label": "Extend " + slot.name, "data-key": fp + "-extend" }),
      ]),
    ]);
  }

  function pickHere(state) {
    var failed = Model.failedSwitch(state);
    return h("section", { class: "pickhere", "aria-label": "Paired computers" }, [
      h("h2", { text: "Computers" }),
      h("p", { class: "home-hint", text: "Mirror follows an open desktop. Extend adds space for more windows." }),
      failed ? UI.banner("warn", "warning", failed.title, failed.message) : null,
      h("div", { class: "host-list", role: "list" }, state.hosts.map(function (slot) { return hostItem(state, slot); })),
    ]);
  }

  function emptyView() {
    return h("div", { class: "home-empty" }, [
      artwork(),
      h("h2", { text: "Connect your screens" }),
      h("p", { text: "On the computer, open Share my screen, start sharing and choose Pair device." }),
      h("p", { text: "Here, choose Pair a computer and scan the QR code or enter the address and PIN." }),
    ]);
  }

  // ---------- Top, update, foot ----------

  function top() {
    var gear = UI.button("text", [UI.icon("update", 18), "Updates"], openSettings, { "data-key": "updates" });
    return h("div", { class: "home-top" }, [h("img", { class: "logo", src: "icons/logo.svg", alt: "" }), h("h1", { text: "Ecran comun" }), gear]);
  }

  // update: {available: {build}|null, busy, progress?} from the app's `update` event.
  function updateBanner() {
    if (!update || !update.available) return null;
    var busy = update.busy;
    var action = UI.button(busy ? "busy" : "primary", busy ? "Downloading..." : "Install", install, { disabled: busy });
    var bar = null;
    if (busy) {
      bar = h("progress", { class: "bar", max: "1", "aria-label": "Download",
        value: typeof update.progress === "number" ? update.progress : null });
    }
    return h("div", { class: "update", role: "status" }, [
      h("div", { class: "row" }, [UI.icon("update", 20), h("span", { class: "text", text: "New version " + update.available.build }), action]),
      bar,
    ]);
  }

  function install() {
    backend.call("app_update_install").catch(function (error) {
      if (String(error) === "allow_installs") {
        UI.dialog(
          Dialogs.allowInstalls(function () {
            report(backend.call("app_open_install_settings"));
          })
        );
      } else {
        UI.dialog(Dialogs.error(String(error)));
      }
    });
  }

  // Pairing by the host's address and PIN (the app's native dialog).
  function foot(empty) {
    var pair = UI.button(empty ? "primary" : "ghost", [UI.icon("plus", 20), "Pair a computer"], function () {
      report(backend.call("app_pair"));
    });
    return h("div", { class: "home-foot" }, [pair]);
  }

  function publicUpdates(build) {
    var message = h("p", { class: "db", role: "status", text: "Check GitHub for a newer Android release. Downloads go to your Downloads folder. You choose when to install." });
    var action = UI.button("primary wide", "Check for updates", run);
    var dialog = UI.dialog({
      title: "App updates", text: build,
      body: [message, action], actions: [{ label: "Done" }],
    });
    var offer = null;
    function run() {
      if (action.disabled) return;
      var download = offer;
      action.disabled = true;
      action.textContent = download ? "Starting download…" : "Checking…";
      var work = download ? backend.call("app_update_download", { version: download.version }) : backend.call("app_update_check");
      work.then(function (result) {
        if (!dialog.isConnected) {
          if (download) UI.toast("Download queued. Check Android Downloads.");
          return;
        }
        if (download) {
          message.textContent = download.version + " queued. Open Downloads to check progress and install the APK.";
          action.hidden = true;
          dialog.querySelector(".tb").focus();
          return;
        }
        action.textContent = "Check again";
        if (result.status === "available") {
          offer = result;
          message.textContent = "Android " + result.version + " is available on GitHub." +
            (result.dev ? " A release signed with a different key can’t replace a development build." : "");
          action.textContent = "Download APK · " + (result.size / 1048576).toFixed(1) + " MB";
        } else if (result.status === "current") {
          message.textContent = "You’re up to date. The latest release is " + result.version + ".";
        } else {
          message.textContent = "No public Android release is available yet.";
        }
      }).catch(function (error) {
        if (!dialog.isConnected) { if (download) UI.toast(String(error)); return; }
        offer = null;
        message.textContent = String(error);
        action.textContent = "Check again";
      }).finally(function () { action.disabled = false; });
    }
  }

  function openSettings() {
    var u = update || {};
    if (!update) return UI.toast("Loading update settings…");
    if (u.enabled === false) return publicUpdates(u.build_text);
    UI.dialog(
      Dialogs.settings({
        address: u.address || "",
        build: u.build_text || "",
        lastCheck: u.last_check_text || "",
        save: function (text, check) {
          var address = text.trim();
          if (address && !/^https:\/\/[^\s]+$/i.test(address)) return "The address must start with https://";
          report(backend.call("app_update_save", { address: address, check: !!check }));
          return "";
        },
      })
    );
  }

  // ---------- Render ----------

  function render() {
    var state = current;
    UI.closeMenu();
    if (!state) return;
    var key = document.activeElement.dataset.key;
    var list = root.querySelector(".home-main");
    var scroll = list && list.scrollTop;
    var hosts = state.hosts || [];
    var empty = !hosts.length;
    var side = h("div", { class: "home-side" }, [top(), updateBanner(), empty ? null : statusCard(state), foot(empty)]);
    var main = h("div", { class: "home-main" }, [empty ? emptyView() : pickHere(state)]);
    root.classList.toggle("empty", empty);
    root.replaceChildren(side, main);
    if (scroll) main.scrollTop = scroll;
    if (key) {
      var next = Array.from(root.querySelectorAll("[data-key]")).find(function (node) { return node.dataset.key === key; });
      if (next) next.focus({ preventScroll: true });
    }
  }

  Live.watch(function (state, error) {
    if (!state) {
      UI.closeMenu();
      root.replaceChildren(
        h("div", { class: "home-side" }, [top()]),
        h("div", { class: "home-main" }, [h("div", { class: "home-empty" }, [h("p", { text: Live.downText(error) })])])
      );
      current = null;
      return;
    }
    current = state;
    render();
  });

  backend.on("update", function (next) {
    var key = JSON.stringify(next);
    if (key === JSON.stringify(update)) return;
    var previous = update;
    update = next;
    if (previous && JSON.stringify([previous.available, previous.busy]) === JSON.stringify([next.available, next.busy])) {
      var bar = root.querySelector("progress");
      if (bar && typeof next.progress === "number") bar.value = next.progress;
      return;
    }
    render();
  });

  backend.on("update_failed", function (message) {
    UI.dialog(Dialogs.installFailed(String(message)));
  });
})();
