// What the pages read from the station's state and the requests they send
// (docs/setups.md sections 0 and 6). Uses only `backend`; every name and host comes from
// the state.
(function () {
  "use strict";

  var OWN_SCREEN = 1;
  var HOST = 2;
  var EXTEND = 4;
  var STATION = 8;
  var FIRST_PLACE = 2;
  var MAX_PLACE = 4;
  var PRODUCTS = { 0: "Unknown", 1: "Laptop", 2: "Tablet", 3: "Phone", 4: "Desktop" };
  var SYSTEMS = { 0: "Other", 1: "macOS", 2: "Windows", 3: "Linux", 4: "Android", 5: "iOS" };
  var ICONS = { 1: "laptop", 2: "tablet", 3: "phone", 4: "desktop" };

  function stayHost(target) {
    return target && typeof target === "object" ? target.stay : null;
  }

  // Label the address, never infer connection quality or reachability from it.
  function routeName(addr) {
    var ip = String(addr).toLowerCase().replace(/^\[/, "");
    if (ip.startsWith("fd7a:115c:a1e0:") || /^100\.(6[4-9]|[7-9]\d|1[01]\d|12[0-7])\./.test(ip)) return "Tailscale";
    if (/^(127\.|::1\])/.test(ip)) return "Loopback";
    return "LAN";
  }

  function statusOf(slot) {
    return slot.status || (slot.connected ? "online" : "offline");
  }

  function statusText(slot) {
    var labels = { online: "Connected", offline: "Offline", connecting: "Connecting…", refused: "Access refused", signed_out: "Signed out" };
    return labels[statusOf(slot)] || "Unavailable";
  }

  // Hosts the user can pick: the station's hosts, then remembered devices that host.
  function hostChoices(state) {
    var list = [];
    var seen = {};
    (state.hosts || []).forEach(function (host) {
      if (seen[host.fingerprint]) return;
      seen[host.fingerprint] = true;
      list.push({ fp: host.fingerprint, name: host.name, status: host.status || (host.connected ? "online" : "offline") });
    });
    (state.roster || []).forEach(function (device) {
      var fp = device.host_fingerprint;
      if (!fp || seen[fp]) return;
      seen[fp] = true;
      list.push({ fp: fp, name: device.name, status: "offline" });
    });
    return list;
  }

  // The remembered device with this fingerprint (any of its identities).
  function deviceOf(state, fp) {
    return (
      (state.roster || []).filter(function (d) {
        return d.host_fingerprint === fp || (d.fingerprints || []).indexOf(fp) >= 0;
      })[0] || null
    );
  }

  function hostName(state, fp) {
    if (!fp) return "";
    var found = hostChoices(state).filter(function (host) {
      return host.fp === fp;
    })[0];
    if (found) return found.name;
    var device = deviceOf(state, fp);
    return device ? device.name : "another host";
  }

  function hostSlot(state, fp) {
    return (
      (state.hosts || []).filter(function (h) {
        return h.fingerprint === fp;
      })[0] || null
    );
  }

  // The host this screen shows, or null for its own desktop.
  function shownHost(state) {
    return state.primary === "this" ? null : state.primary;
  }

  function shownName(state) {
    var fp = shownHost(state);
    return fp ? hostName(state, fp) : state.device.name;
  }

  // Remembered devices with their own screen that can extend or show a host, other than
  // this one.
  function screenDevices(state) {
    return (state.roster || []).filter(function (device) {
      return device.caps & OWN_SCREEN && device.caps & (EXTEND | STATION) && device.name !== state.device.name;
    });
  }

  function canExtend(device) {
    return (device.caps & EXTEND) !== 0;
  }

  // The station's link to a device, when the device also hosts: its status, else null.
  function deviceStatus(state, device) {
    var slot = (state.hosts || []).filter(function (h) {
      return h.fingerprint === device.host_fingerprint || (device.fingerprints || []).indexOf(h.fingerprint) >= 0;
    })[0];
    return slot ? slot.status || (slot.connected ? "online" : "offline") : null;
  }

  function screenOf(state, name) {
    return (state.arrangement || {})[name] || { mode: "off", place: FIRST_PLACE, target: "follow" };
  }

  function sideOf(screen) {
    return screen && screen.side === "left" ? "left" : "right";
  }

  // A device's row: the target (follow, stay, show) and the mode (off, mirror, extend, view).
  function rowChoice(state, name) {
    var screen = screenOf(state, name);
    var stay = stayHost(screen.target);
    if (screen.mode === "view") return { kind: "show", host: stay || shownHost(state), mode: "view" };
    return { kind: stay ? "stay" : "follow", host: stay, mode: screen.mode };
  }

  // A place for each name: its own when free, else the first free one from the 2nd.
  function placesFor(state, names) {
    var arrangement = state.arrangement || {};
    var taken = {};
    Object.keys(arrangement).forEach(function (name) {
      var screen = arrangement[name];
      if (names.indexOf(name) < 0 && screen.mode === "extend") taken[screen.place] = true;
    });
    var places = {};
    names.forEach(function (name) {
      var own = arrangement[name] && arrangement[name].place;
      var place = own && own >= FIRST_PLACE && !taken[own] ? own : null;
      for (var p = FIRST_PLACE; place === null; p++) if (!taken[p]) place = p;
      taken[place] = true;
      places[name] = place;
    });
    return places;
  }

  function listNames(names) {
    if (names.length <= 1) return names.join("");
    return names.slice(0, -1).join(", ") + " and " + names[names.length - 1];
  }

  // ---------- Requests ----------

  // `side` is new in the contract: a station built before it refuses the field. Then the
  // request goes again without it, and later ones leave it out.
  var sideKnown = true;

  function refusedSide(error) {
    return /unknown field `?side`?/.test(String(error));
  }

  function withoutSide(change) {
    var copy = Object.assign({}, change);
    delete copy.side;
    return copy;
  }

  function sendScreen(change) {
    if (!sideKnown) return backend.call("screen", withoutSide(change));
    return backend.call("screen", change).catch(function (error) {
      if (!refusedSide(error)) throw error;
      sideKnown = false;
      return backend.call("screen", withoutSide(change));
    });
  }

  function sendScreens(changes) {
    if (!sideKnown) return backend.call("screens", { screens: changes.map(withoutSide) });
    return backend.call("screens", { screens: changes }).catch(function (error) {
      if (!refusedSide(error)) throw error;
      sideKnown = false;
      return backend.call("screens", { screens: changes.map(withoutSide) });
    });
  }

  function targetValue(kind, host) {
    return kind === "stay" && host ? { stay: host } : "follow";
  }

  // The mode a device takes when it is set to follow or stay: its mode when it shows one,
  // else Extend when it can, else Mirror.
  function activeMode(device, current) {
    if (current.mode === "mirror" || current.mode === "extend") return current.mode;
    return canExtend(device) ? "extend" : "mirror";
  }

  // Follow, Stay on `host` or Show `host` for one device.
  function choose(state, device, kind, host) {
    if (kind === "show") return backend.call("show", { name: device.name, host: host });
    var screen = screenOf(state, device.name);
    var current = rowChoice(state, device.name);
    return sendScreen({
      name: device.name,
      mode: activeMode(device, current),
      place: placesFor(state, [device.name])[device.name],
      target: targetValue(kind, host),
      side: sideOf(screen),
    });
  }

  // Off, Mirror or Extend for one device, keeping where it follows or stays.
  function setMode(state, device, mode) {
    var screen = screenOf(state, device.name);
    var current = rowChoice(state, device.name);
    var target = current.kind === "show" ? "follow" : targetValue(current.kind, current.host);
    return sendScreen({
      name: device.name,
      mode: mode,
      place: placesFor(state, [device.name])[device.name],
      target: target,
      side: sideOf(screen),
    });
  }

  // Left or right of this screen, for a device that extends.
  function setSide(state, device, side) {
    var screen = screenOf(state, device.name);
    return sendScreen({
      name: device.name,
      mode: screen.mode,
      place: screen.place || FIRST_PLACE,
      target: screen.target || "follow",
      side: side,
    });
  }

  // Every field of one screen, as the main window's list sets it.
  function setScreen(device, change) {
    return sendScreen(Object.assign({ name: device.name }, change));
  }

  // A group change must never light up an unused screen, undo a standalone
  // view, renumber displays or move a screen pinned to a different computer.
  function followDevices(state) {
    return screenDevices(state).filter(function (d) {
      var mode = screenOf(state, d.name).mode;
      return mode === "extend" || mode === "mirror";
    });
  }

  function currentSource(state) {
    // A name alone cannot identify the local host. Only pin to a primary
    // fingerprint reported by the station.
    return shownHost(state);
  }

  function setAllFollow(state, on) {
    var here = currentSource(state);
    if (!on && !here) return Promise.reject("Choose a paired computer before pinning screens.");
    var changes = followDevices(state).filter(function (d) {
      return follows(state, d) !== on;
    }).map(function (device) {
      var s = screenOf(state, device.name);
      return { name: device.name, mode: s.mode, place: s.place, side: sideOf(s),
        target: on ? "follow" : { stay: here } };
    });
    return changes.length ? sendScreens(changes) : Promise.resolve();
  }

  // Arrange two screens in one atomic update. Keep each display's identity,
  // source and number. The host needs only the new side of each extension.
  function flank(state, left, right) {
    var devices = [left, right];
    var names = devices.map(function (d) { return d.name; });
    var places = placesFor(state, names);
    return sendScreens(devices.map(function (device, i) {
      return { name: device.name, mode: "extend", place: places[device.name],
        side: i ? "right" : "left", target: "follow" };
    }));
  }

  function allFollow(state) {
    var followers = followDevices(state);
    return (
      followers.length > 0 &&
      followers.every(function (d) {
        return follows(state, d);
      })
    );
  }

  // A device that follows this screen's host (in Mirror or Extend).
  function follows(state, device) {
    var row = rowChoice(state, device.name);
    return row.kind === "follow" && row.mode !== "off";
  }

  // The host "Show" offers first: one this screen does not show, else any.
  function otherHost(state) {
    var here = shownHost(state);
    var hosts = hostChoices(state);
    var other = hosts.filter(function (host) {
      return host.fp !== here;
    })[0];
    return other ? other.fp : here;
  }

  // ---------- Words ----------

  function modeText(state, device) {
    var screen = screenOf(state, device.name);
    if (screen.mode === "view") return "Full screen";
    if (screen.mode === "off") return "Off";
    return screen.mode === "extend" ? "Extend · " + (sideOf(screen) === "left" ? "Left" : "Right") : "Mirror";
  }

  function productIcon(product) {
    return ICONS[product] || "desktop";
  }

  function systemName(os) {
    return SYSTEMS[os] || SYSTEMS[0];
  }

  // "Windows laptop", "Android tablet".
  function kindText(device) {
    var product = PRODUCTS[device.product];
    if (!device.product || !product) return systemName(device.os);
    return systemName(device.os) + " " + product.toLowerCase();
  }

  // What a host does: "station, host, extra screen" from its caps.
  function rolesText(caps) {
    var roles = [];
    if (caps & STATION) roles.push("station");
    if (caps & HOST) roles.push("host");
    if (caps & EXTEND) roles.push("extra screen");
    return roles.join(", ");
  }

  function ago(ms) {
    var seconds = Math.max(0, Math.round((Date.now() - ms) / 1000));
    if (seconds < 60) return "just now";
    var minutes = Math.round(seconds / 60);
    if (minutes < 60) return minutes === 1 ? "a minute ago" : minutes + " minutes ago";
    var hours = Math.round(minutes / 60);
    if (hours < 24) return hours === 1 ? "an hour ago" : hours + " hours ago";
    var days = Math.round(hours / 24);
    return days === 1 ? "yesterday" : days + " days ago";
  }

  // The failed switch to show, if any: {title, sub, host}.
  function failedSwitch(state) {
    var notice = state.notice;
    if (!notice || notice.kind !== "switch_failed") return null;
    var title = notice.host ? "Couldn't switch to " + hostName(state, notice.host) : "Couldn't switch";
    return { title: title, still: "Still on " + shownName(state), message: notice.message, host: notice.host };
  }

  window.Model = {
    OWN_SCREEN: OWN_SCREEN,
    HOST: HOST,
    EXTEND: EXTEND,
    STATION: STATION,
    FIRST_PLACE: FIRST_PLACE,
    MAX_PLACE: MAX_PLACE,
    PRODUCTS: PRODUCTS,
    stayHost: stayHost,
    hostChoices: hostChoices,
    deviceOf: deviceOf,
    hostName: hostName,
    hostSlot: hostSlot,
    statusOf: statusOf,
    routeName: routeName,
    statusText: statusText,
    shownHost: shownHost,
    shownName: shownName,
    screenDevices: screenDevices,
    canExtend: canExtend,
    deviceStatus: deviceStatus,
    screenOf: screenOf,
    sideOf: sideOf,
    rowChoice: rowChoice,
    placesFor: placesFor,
    listNames: listNames,
    sendScreen: sendScreen,
    choose: choose,
    setMode: setMode,
    setSide: setSide,
    setScreen: setScreen,
    currentSource: currentSource,
    flank: flank,
    followDevices: followDevices,
    setAllFollow: setAllFollow,
    allFollow: allFollow,
    follows: follows,
    otherHost: otherHost,
    modeText: modeText,
    productIcon: productIcon,
    systemName: systemName,
    kindText: kindText,
    rolesText: rolesText,
    ago: ago,
    failedSwitch: failedSwitch,
  };
})();
