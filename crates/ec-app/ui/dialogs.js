// Android update dialogs. Builds without a release key show manual release checks in home.js.
(function () {
  "use strict";
  var h = UI.h;

  function settings(updates) {
    var address = UI.field({ label: "Update address", value: updates.address, type: "url", hint: "Must start with https://" });
    var body = [
      h("div", { class: "dsec gap" }, [
        h("span", { class: "lbl", text: "Updates" }),
        address.node,
        h("div", { class: "dinfo" }, [h("span", { text: updates.build }), h("span", { text: updates.lastCheck })]),
      ])
    ];
    function save(check) {
      var error = updates.save(address.input.value, check);
      address.error(error);
      return !!error;
    }
    return {
      title: "Settings",
      body: body,
      split: true,
      actions: [
        { label: "Check now", onpick: function () { return save(true); } },
        { label: "Cancel", kind: "muted" },
        { label: "Save", kind: "fill", onpick: function () { return save(false); } },
      ],
    };
  }

  function allowInstalls(onopen) {
    return {
      title: "Allow installs from this app",
      text: "Android blocks updates from apps it doesn't know. In the next screen, turn on \"Allow from this source\", then come back.",
      actions: [
        { label: "Cancel", kind: "muted" },
        { label: "Open settings", kind: "fill", onpick: onopen },
      ],
    };
  }

  function error(message) {
    return { title: "Something went wrong", text: message || null, actions: [{ label: "OK", kind: "fill" }] };
  }

  function installFailed(reason) {
    return { title: "Update not installed", text: "The update did not install: " + reason, actions: [{ label: "OK", kind: "fill" }] };
  }

  window.Dialogs = {
    settings: settings,
    allowInstalls: allowInstalls,
    error: error,
    installFailed: installFailed,
  };
})();
