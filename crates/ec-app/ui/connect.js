// Desktop pairing. The native station owns the connection, including the
// separate identity used when this computer is another computer's display.
(function () {
  "use strict";
  var h = UI.h;

  function pair(start, slot, known, atCapacity) {
    var addr = slot ? null : UI.field({
      label: "Computer address",
      hint: atCapacity ? "All slots are full. You can pair this saved address again." :
        known ? "Check this address against the one on " + known.name + "." :
        "Enter the LAN or Tailscale IP, with the port if shown.",
      value: known ? known.address : "",
    });
    if (addr) {
      addr.input.placeholder = "192.168.1.20:47900";
      addr.input.spellcheck = false;
      addr.input.readOnly = !!atCapacity;
    }
    var pin = UI.field({ label: "6-digit PIN", inputmode: "numeric" });
    pin.input.maxLength = 6;
    pin.input.placeholder = "000000";
    pin.input.classList.add("pin-input");
    pin.input.addEventListener("input", function () {
      pin.input.value = pin.input.value.replace(/[^0-9]/g, "");
    });
    pin.input.addEventListener("paste", function (event) {
      var code = event.clipboardData.getData("text").replace(/[ -]/g, "").trim();
      if (/^[0-9]{6}$/.test(code)) {
        event.preventDefault();
        pin.input.value = code;
      }
    });
    var problem = h("div", { hidden: true });
    var card = UI.dialog({
      title: slot ? "Pair as a second screen" : known ? "Pair " + known.name + " again" : "Pair a computer",
      text: slot
        ? "On " + slot.name + ", open Share my screen and choose Pair device again. A second screen needs its own PIN."
        : "On the other computer, open Share my screen and choose Pair device. Pair only computers you trust. When you share your own screen, this computer can also connect to you.",
      body: [problem, addr ? addr.node : null, pin.node],
      onclose: function () { pin.input.value = ""; },
      actions: [
        { label: "Cancel", kind: "muted" },
        { label: "Pair", kind: "fill", onpick: submit },
      ],
    });
    if (known) pin.input.focus();
    var instructions = card.querySelector(".db");
    var button = card.querySelector(".tb.fill");
    card.addEventListener("keydown", function (event) {
      if (event.key === "Enter" && event.target.tagName === "INPUT" && !event.isComposing) {
        event.preventDefault();
        if (addr && event.target === addr.input && !pin.input.value) pin.input.focus();
        else button.click();
      }
    });

    function submit() {
      if (button.disabled) return true;
      var address = addr && addr.input.value.trim();
      var code = pin.input.value;
      problem.hidden = true;
      instructions.hidden = false;
      if (addr) addr.error("");
      pin.error("");
      if (addr && !address) {
        addr.error("Enter the IP shown on the other computer.");
        addr.input.focus();
        return true;
      }
      if (!/^[0-9]{6}$/.test(code)) {
        pin.error("Enter all six digits.");
        pin.input.focus();
        return true;
      }
      pin.input.value = "";
      button.disabled = true;
      button.textContent = "Pairing…";
      // Dismissing an in-flight dialog must never close a newer one. A submitted
      // request can still succeed, so always acknowledge its result.
      card.querySelector(".muted").textContent = "Hide";
      start().then(function () {
        return slot
          ? backend.call("pair_extender", { host: slot.fingerprint, pin: code })
          : backend.call("pair_host", { address: address, pin: code });
      }).then(function () {
        if (card.isConnected) {
          UI.closeDialog();
          if (slot) {
            UI.dialog({
              title: "Second screen paired.",
              text: "Extend " + slot.name + " onto this screen now?",
              actions: [
                { label: "Later", kind: "muted" },
                { label: "Extend", kind: "fill", onpick: function () {
                  backend.call("extend_here", { host: slot.fingerprint }).catch(function (error) { UI.toast(String(error), 6000); });
                } },
              ],
            });
            return;
          }
        }
        UI.toast(slot ? "Second screen paired." : "Computer paired. Select it to open the desktop.");
      }, function (error) {
        if (!card.isConnected) return UI.toast(String(error), 6000);
        button.disabled = false;
        button.textContent = "Pair";
        card.querySelector(".muted").textContent = "Cancel";
        var message = String(error);
        if (addr && !addr.input.readOnly && /invalid host address|host address .* must be a private/.test(message)) {
          addr.error(message);
          addr.input.focus();
        } else if (/wrong PIN|PIN must contain|Enter a six-digit PIN/.test(message)) {
          pin.error(message);
          pin.input.focus();
        } else {
          instructions.hidden = true;
          problem.replaceChildren(UI.banner("warn", "warning", "Pairing failed", message));
          problem.hidden = false;
          (addr && !addr.input.readOnly ? addr : pin).input.focus();
          problem.scrollIntoView({ block: "nearest" });
        }
      });
      return true;
    }
  }

  function extend(slot, report) {
    UI.dialog({
      title: "Use this screen for " + slot.name + "?",
      text: "Drag windows from " + slot.name + " onto this display. If this is your first time extending it, pair this screen once with a new PIN.",
      actions: [
        { label: "Cancel", kind: "muted" },
        { label: "Pair screen", onpick: function () {
          // Wait for this dialog to close before opening the next one.
          setTimeout(function () { pair(function () { return Promise.resolve(); }, slot); }, 0);
        } },
        { label: "Extend", kind: "fill", onpick: function () {
          report(backend.call("extend_here", { host: slot.fingerprint }));
        } },
      ],
    });
  }

  window.Connect = { pair: pair, extend: extend };
})();
