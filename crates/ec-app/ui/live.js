// The station's state as it changes: the first read, then the app's `state` events.
// `onState(state)` runs when the state changes (null when no station answers, with the
// reason); a control the user is using keeps its value until it loses focus.
(function () {
  "use strict";

  function watch(onState) {
    var last = null;
    var waiting = null;

    function busy() {
      var active = document.activeElement;
      // Only typing is protected: a select applies its choice at once, and the new state
      // should show it.
      return active && /^(INPUT|TEXTAREA)$/.test(active.tagName) && active.type !== "checkbox" && active.type !== "radio";
    }

    function apply(event) {
      var key = JSON.stringify(event);
      if (key === last) {
        waiting = null;
        return;
      }
      if (busy()) {
        waiting = event;
        return;
      }
      last = key;
      waiting = null;
      onState(event.ok ? event.state : null, event.ok ? null : event.error);
    }

    document.addEventListener("focusout", function () {
      setTimeout(function () {
        if (waiting && !busy()) apply(waiting);
      }, 0);
    });

    // A push that arrives during the first read is newer than that read.
    var pushed = false;
    backend.on("state", function (event) {
      pushed = true;
      apply(event);
    });
    backend.call("state").then(
      function (state) {
        if (!pushed) apply({ ok: true, state: state });
      },
      function (error) {
        if (!pushed) apply({ ok: false, error: String(error) });
      }
    );
  }

  // Shows the outcome of a request in `node` (errors stay until the next request).
  function reporter(node) {
    return function (promise) {
      node.textContent = "";
      node.className = "notice";
      return Promise.resolve(promise).then(
        function () {},
        function (error) {
          node.textContent = String(error);
          node.className = "notice error";
        }
      );
    };
  }

  // Plain words for "no station answers".
  function downText(error) {
    if (/no station is running|XDG_RUNTIME_DIR/.test(error || "")) return "The station is not running on this device.";
    return "The station does not answer: " + error;
  }

  window.Live = { watch: watch, reporter: reporter, downText: downText };
})();
