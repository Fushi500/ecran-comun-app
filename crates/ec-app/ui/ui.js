// The components every page builds from (HANDOFF "Components to build once"): buttons,
// segmented controls, the switch, dropdowns with their menu, banners, host rows, toasts and
// dialogs. Plain DOM, no inline styles (the pages run under a CSP without them).
(function () {
  "use strict";

  // h("div", {class: "x", onclick: fn}, [children or text])
  function h(tag, attrs, children) {
    var node = document.createElement(tag);
    Object.keys(attrs || {}).forEach(function (key) {
      var value = attrs[key];
      if (value === undefined || value === null || value === false) return;
      if (key.slice(0, 2) === "on") node.addEventListener(key.slice(2), value);
      else if (key === "text") node.textContent = value;
      else if (value === true) node.setAttribute(key, "");
      else node.setAttribute(key, String(value));
    });
    (children || []).forEach(function (child) {
      if (child === null || child === undefined || child === false) return;
      node.appendChild(typeof child === "string" ? document.createTextNode(child) : child);
    });
    return node;
  }

  // An icon from icons/*.svg, coloured by the text colour. `size` is one of the .sN classes.
  function icon(name, size) {
    return h("span", { class: "i i-" + name + (size ? " s" + size : ""), "aria-hidden": "true" });
  }

  function button(cls, label, onclick, extra) {
    var attrs = Object.assign({ type: "button", class: "btn " + cls, onclick: onclick }, extra || {});
    return h("button", attrs, Array.isArray(label) ? label : [label]);
  }

  // A switch (52 by 32): `on`, `label` for screen readers, `onchange(next)`.
  function toggle(on, label, onchange, disabled) {
    return h("button", {
      type: "button",
      class: "switch",
      role: "switch",
      "aria-checked": on ? "true" : "false",
      "aria-label": label,
      disabled: !!disabled,
      onclick: function () {
        onchange(!on);
      },
    });
  }

  // A segmented control: items [{value, label, disabled}], the selected value, onpick(value).
  function segs(items, selected, onpick, label) {
    var group = h("div", { class: "segs", role: "radiogroup", "aria-label": label });
    items.forEach(function (item) {
      var on = item.value === selected;
      group.appendChild(h("button", {
        type: "button", role: "radio", "aria-checked": String(on),
        class: on ? "on" : "", disabled: !!item.disabled,
        title: item.title, text: item.label,
        onclick: function () { if (!on) onpick(item.value); },
      }));
    });
    return radioKeys(group);
  }

  // Radio groups, including the quick menu, work with a single tab stop and arrows.
  function radioKeys(group) {
    var buttons = Array.from(group.querySelectorAll('[role="radio"]:not(:disabled)'));
    var active = buttons.find(function (b) { return b.getAttribute("aria-checked") === "true"; }) || buttons[0];
    buttons.forEach(function (b) { b.tabIndex = b === active ? 0 : -1; });
    group.addEventListener("keydown", function (event) {
      var dir = { ArrowRight: 1, ArrowDown: 1, ArrowLeft: -1, ArrowUp: -1 }[event.key];
      if (!dir || !buttons.length) return;
      event.preventDefault();
      var next = buttons[(buttons.indexOf(event.target) + dir + buttons.length) % buttons.length];
      next.focus();
      next.click();
    });
    return group;
  }

  // ---------- Popup menu ----------

  var openMenu = null;

  function closeMenu() {
    if (!openMenu) return;
    var menu = openMenu;
    openMenu = null;
    menu.node.remove();
    document.removeEventListener("pointerdown", menu.outside, true);
    document.removeEventListener("keydown", menu.keys, true);
    window.removeEventListener("resize", closeMenu);
    if (menu.anchor && menu.anchor.isConnected) {
      menu.anchor.setAttribute("aria-expanded", "false");
      if (menu.refocus) menu.anchor.focus();
    }
    if (menu.onclose) menu.onclose();
  }

  // Opens a menu under `anchor`. items: [{label, checked, icon, onpick, disabled}], "-" for a
  // divider, {heading} for a small label. One menu is open at a time.
  function menu(anchor, items, options) {
    options = options || {};
    var wasOpen = openMenu && openMenu.anchor === anchor;
    closeMenu();
    if (wasOpen) return;
    var radio = items.some(function (item) {
      return item && item.checked !== undefined;
    });
    var node = h(
      "div",
      { class: "menu", role: "menu", "aria-label": options.label },
      items.map(function (item) {
        if (item === "-") return h("div", { class: "sep", role: "separator" });
        if (item.heading) return h("div", { class: "lbl mlabel", text: item.heading });
        var attrs = {
          type: "button",
          role: radio ? "menuitemradio" : "menuitem",
          class: item.icon ? "lead" : "",
          disabled: !!item.disabled,
          onclick: function () {
            openMenu.refocus = true;
            closeMenu();
            item.onpick();
          },
        };
        if (radio) attrs["aria-checked"] = item.checked ? "true" : "false";
        var kids = [];
        if (item.icon) kids.push(icon(item.icon));
        kids.push(h("span", { text: item.label }));
        if (item.checked) kids.push(icon("check", 16));
        return h("button", attrs, kids);
      })
    );
    document.body.appendChild(node);
    place(node, anchor, options.align);
    anchor.setAttribute("aria-expanded", "true");
    openMenu = {
      node: node,
      anchor: anchor,
      onclose: options.onclose,
      refocus: false,
      outside: function (e) {
        if (!node.contains(e.target) && !anchor.contains(e.target)) closeMenu();
      },
      keys: function (e) {
        var buttons = Array.prototype.slice.call(node.querySelectorAll("button:not(:disabled)"));
        var at = buttons.indexOf(document.activeElement);
        if (e.key === "Escape") {
          e.preventDefault();
          e.stopPropagation();
          openMenu.refocus = true;
          closeMenu();
        } else if (e.key === "ArrowDown" || e.key === "ArrowUp") {
          e.preventDefault();
          var next = e.key === "ArrowDown" ? at + 1 : at - 1;
          if (buttons.length) buttons[(next + buttons.length) % buttons.length].focus();
        } else if (e.key === "Tab") {
          openMenu.refocus = true;
          closeMenu();
        }
      },
    };
    document.addEventListener("pointerdown", openMenu.outside, true);
    document.addEventListener("keydown", openMenu.keys, true);
    window.addEventListener("resize", closeMenu);
    var first = node.querySelector('button[aria-checked="true"]:enabled') || node.querySelector("button:not(:disabled)");
    if (first && options.focus !== false) first.focus({ preventScroll: true });
    return node;
  }

  // Puts `node` (fixed) under `anchor`, or above it when there is no room, inside the window.
  function place(node, anchor, align) {
    var a = anchor.getBoundingClientRect();
    var m = node.getBoundingClientRect();
    var gap = 6;
    var left = align === "end" ? a.right - m.width : a.left;
    left = Math.max(8, Math.min(left, window.innerWidth - m.width - 8));
    var top = a.bottom + gap;
    if (top + m.height > window.innerHeight - 8 && a.top - gap - m.height >= 8) top = a.top - gap - m.height;
    top = Math.max(8, Math.min(top, window.innerHeight - m.height - 8));
    node.style.setProperty("left", left + "px");
    node.style.setProperty("top", top + "px");
  }

  // A dropdown button (with a chevron) that opens a menu of `choices` [{value, label}].
  function dropdown(text, choices, selected, onpick, attrs) {
    var node = h(
      "button",
      Object.assign({ type: "button", class: "pick", "aria-haspopup": "menu", "aria-expanded": "false" }, attrs || {}),
      [h("span", { text: text }), icon("chevron", 14)]
    );
    node.addEventListener("click", function () {
      menu(
        node,
        choices.map(function (choice) {
          return {
            label: choice.label,
            checked: choice.value === selected,
            disabled: choice.disabled,
            onpick: function () {
              if (choice.value !== selected) onpick(choice.value);
            },
          };
        }),
        { label: attrs && attrs["aria-label"] }
      );
    });
    return node;
  }

  // ---------- Banners ----------

  // kind: accent | warn | danger. title, sub (optional), action (optional element).
  function banner(kind, iconName, title, sub, action) {
    return h("div", { class: "banner " + kind, role: kind === "accent" ? "status" : "alert" }, [
      icon(iconName, 18),
      h("div", { class: "body" }, [h("span", { class: "title", text: title }), sub ? h("span", { class: "sub", text: sub }) : null]),
      action || null,
    ]);
  }

  // ---------- Host row ----------

  // One host in a desktop list. row: {status, name, cap, endText, action}. Status classes:
  // online, here, connecting, offline, refused, signed_out, new.
  function hostRow(row) {
    var lead =
      row.status === "connecting"
        ? h("span", { class: "spin", "aria-hidden": "true" })
        : h("span", { class: "dot " + (row.status === "here" ? "online" : row.status), "aria-hidden": "true" });
    var end = row.action || (row.tag ? h("span", { class: "tag accent", text: row.tag }) : h("span", { class: "end", text: row.endText || "" }));
    if (row.tag) end.classList.add("end-tag");
    return h("div", { class: "host-row " + row.status, role: "listitem" }, [
      lead,
      h("div", { class: "who" }, [h("span", { class: "name", text: row.name }), h("span", { class: "cap", text: row.cap || "" })]),
      end,
    ]);
  }

  // ---------- Toast ----------

  var toastBox = null;

  function toast(text, ms) {
    if (!toastBox || !toastBox.isConnected) {
      toastBox = h("div", { class: "toasts", "aria-live": "polite" });
      document.body.appendChild(toastBox);
    }
    var node = h("div", { class: "toast", role: "status", text: text });
    toastBox.appendChild(node);
    setTimeout(function () {
      node.remove();
    }, ms || 4000);
    return node;
  }

  // ---------- Dialog ----------

  var openDialog = null;

  function closeDialog() {
    if (!openDialog) return;
    var d = openDialog;
    openDialog = null;
    d.scrim.remove();
    if (d.onclose) d.onclose();
    document.removeEventListener("keydown", d.keys, true);
    if (d.back && d.back.isConnected) d.back.focus();
  }

  // The split layout puts the first action on the left.
  function dialogCard(spec) {
    var acts = (spec.actions || []).map(function (action) {
      return h("button", {
        type: "button",
        class: "tb " + (action.kind || ""),
        text: action.label,
        onclick: function () {
          var keep = action.onpick ? action.onpick() : false;
          if (keep !== true) closeDialog();
        },
      });
    });
    var row;
    if (spec.split && acts.length > 1) {
      row = h("div", { class: "acts split" }, [acts[0], h("span", {}, acts.slice(1))]);
    } else {
      row = h("div", { class: "acts" }, acts);
    }
    var titleId = "dlg-" + Math.random().toString(36).slice(2);
    return h("div", { class: "dlg", role: "dialog", "aria-modal": "true", "aria-labelledby": titleId }, [
      h("h2", { class: "dt", id: titleId, text: spec.title }),
    ]
      .concat(spec.text ? [h("p", { class: "db", text: spec.text })] : [])
      .concat(spec.body || [])
      .concat([row]));
  }

  function dialog(spec) {
    closeDialog();
    closeMenu();
    var card = dialogCard(spec);
    var scrim = h("div", { class: "scrim" }, [card]);
    scrim.addEventListener("pointerdown", function (e) {
      if (e.target === scrim && !card.hasAttribute("aria-busy")) closeDialog();
    });
    document.body.appendChild(scrim);
    openDialog = {
      scrim: scrim,
      onclose: spec.onclose,
      back: document.activeElement,
      keys: function (e) {
        if (e.key === "Escape") {
          e.preventDefault();
          e.stopPropagation();
          if (!card.hasAttribute("aria-busy")) closeDialog();
        } else if (e.key === "Tab") {
          var stops = Array.from(card.querySelectorAll("button:enabled, input:enabled, select:enabled, textarea:enabled, a[href], [tabindex='0']"));
          var next = stops.indexOf(document.activeElement) + (e.shiftKey ? -1 : 1);
          e.preventDefault();
          if (stops.length) stops[(next + stops.length) % stops.length].focus();
        }
      },
    };
    document.addEventListener("keydown", openDialog.keys, true);
    var focus = card.querySelector("input") || card.querySelector(".tb.fill") || card.querySelector("button");
    if (focus) focus.focus();
    return card;
  }

  // A text field for dialogs: {id, label, value, type, hint}. Returns {node, input, error(text)}.
  function field(spec) {
    var id = spec.id || "f-" + Math.random().toString(36).slice(2);
    var input = h("input", { id: id, class: "inp", value: spec.value || "", type: spec.type || "text", autocomplete: "off", inputmode: spec.inputmode });
    var hint = spec.hint ? h("span", { class: "note", id: id + "-hint", text: spec.hint }) : null;
    if (hint) input.setAttribute("aria-describedby", hint.id);
    var error = h("span", { class: "em", id: id + "-error", role: "alert", hidden: true });
    return {
      node: h("div", { class: "fld" }, [h("label", { for: id, text: spec.label }), input, hint, error]),
      input: input,
      error: function (text) {
        error.textContent = text || "";
        error.hidden = !text;
        input.classList.toggle("err", !!text);
        input.setAttribute("aria-invalid", String(!!text));
        if (text || hint) input.setAttribute("aria-describedby", text ? error.id : hint.id);
        else input.removeAttribute("aria-describedby");
        if (hint) hint.hidden = !!text;
      },
    };
  }

  window.UI = {
    h: h,
    icon: icon,
    button: button,
    toggle: toggle,
    segs: segs,
    radioKeys: radioKeys,
    menu: menu,
    closeMenu: closeMenu,
    dropdown: dropdown,
    banner: banner,
    hostRow: hostRow,
    toast: toast,
    dialog: dialog,
    closeDialog: closeDialog,
    field: field,
  };
})();
