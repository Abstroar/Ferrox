// browser_click / browser_hover / browser_type / browser_select /
// browser_press_key — runs in the page, acts on one element.
//
// A function body, not a script: `action_script` in `ferrox-shell/src/lib.rs`
// wraps it, after `page.js`, in a function of `args`, written out as a JSON
// literal — page-supplied or model-supplied text never reaches this code as
// anything but a string value. `args` is
//
//   { op: "click" | "hover" | "type" | "select" | "press",
//     ref?: string, selector?: string,         // the target; optional for "press"
//     text?: string, clear?: bool, submit?: bool,  // "type"
//     values?: string[],                        // "select"
//     key?: string }                            // "press"
//
// Returns `{ did, element, notes }` on success, or `{ error }` with a sentence
// the model can act on. Nothing here throws on purpose: WebView2 reports a
// thrown script as `null`, which says nothing about what went wrong.
//
// The events are synthetic (`isTrusted === false`). A page's handlers run, and
// a link or a submit button does what it would on a real click, but CSS
// `:hover` does not change and a page that checks `isTrusted` will ignore it.
// Keys are the same: a synthetic keydown has no default action of its own, so
// the defaults a model relies on — Enter submits, Tab moves focus, a character
// is inserted — are performed here, and only when the page did not cancel the
// keydown. See `pressKey`.

// Every match for `selector`, in the document and in open shadow roots.
function queryDeep(root, selector, out) {
  Array.prototype.push.apply(out, root.querySelectorAll(selector));
  var all = root.querySelectorAll("*");
  for (var i = 0; i < all.length; i++) {
    if (all[i].shadowRoot) queryDeep(all[i].shadowRoot, selector, out);
  }
  return out;
}

function resolve() {
  if (args.ref) {
    var weak = reg.byRef.get(args.ref);
    if (!weak) {
      return { error: reg.next === 1
        ? "There is no " + args.ref + " on this page: no snapshot has been taken " +
          "since it loaded, and refs do not survive a navigation. Take a " +
          "browser_snapshot and use a ref from it."
        : "There is no " + args.ref + " on this page. Refs do not survive a " +
          "navigation; take a new browser_snapshot and use a ref from it." };
    }
    var el = weak.deref();
    // A removed element can outlive its removal until it is collected, so
    // dereferencing is not enough: it has to still be in the document.
    if (!el || !el.isConnected) {
      return { error: args.ref + " is stale: that element has been removed from " +
        "the page since the snapshot. Take a new browser_snapshot." };
    }
    return { el: el, notes: [] };
  }

  var matches;
  try {
    matches = queryDeep(document, args.selector, []);
  } catch (e) {
    return { error: "Not a valid CSS selector: " + JSON.stringify(args.selector) +
      " (" + e.message + ")." };
  }
  if (!matches.length) {
    return { error: "Nothing on the page matches " + JSON.stringify(args.selector) +
      ". Take a browser_snapshot to see what is there." };
  }
  // A selector naming several things is acted on at the first, but said so:
  // "the first .btn" is rarely what the model meant.
  var notes = matches.length > 1
    ? [args.selector + " matched " + matches.length + " elements; this was the first " +
       "in document order. Use a ref from browser_snapshot to pick another."]
    : [];
  return { el: matches[0], notes: notes };
}

// Whether `node` is `el` or inside it, crossing shadow boundaries upwards.
function within(node, el) {
  for (var n = node; n; n = n.parentNode || n.host) {
    if (n === el) return true;
  }
  return false;
}

// The topmost element at a point, looking through open shadow roots.
function hitAt(x, y) {
  var hit = document.elementFromPoint(x, y);
  while (hit && hit.shadowRoot) {
    var inner = hit.shadowRoot.elementFromPoint(x, y);
    if (!inner || inner === hit) break;
    hit = inner;
  }
  return hit;
}

function fire(el, type, x, y, Ctor) {
  el.dispatchEvent(new Ctor(type, {
    bubbles: type !== "mouseenter" && type !== "pointerenter",
    cancelable: true, composed: true, view: window,
    clientX: x, clientY: y, button: 0, buttons: type.endsWith("down") ? 1 : 0,
    detail: type === "click" ? 1 : 0,
    pointerId: 1, pointerType: "mouse", isPrimary: true
  }));
}


// ── Pointer: click and hover ─────────────────────────────────────────────────

function pointerAction(el, notes) {
  if (args.op === "click" && isDisabled(el)) {
    return { error: describe(el) + " is disabled, so clicking it would do nothing. " +
      "Something else on the page probably has to happen first." };
  }

  el.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
  var r = el.getBoundingClientRect();
  var x = r.left + r.width / 2;
  var y = r.top + r.height / 2;

  // Refuse rather than click through something on top — a cookie banner or a
  // modal would have taken a real click, and acting as if it had not would leave
  // the model believing in a click the user could never have made. An element
  // covered by its own label is fine: that is how custom checkboxes are built.
  var hit = hitAt(x, y);
  if (hit && !within(hit, el) &&
      !(el.labels && Array.prototype.some.call(el.labels, function (l) { return within(hit, l); }))) {
    return { error: describe(el) + " is covered by " + describe(hit) + ", which would " +
      "get the click instead. Close or dismiss that first." };
  }
  if (!hit) {
    notes.push("The element's centre is outside the viewport even after scrolling, " +
      "so nothing confirmed it was not covered.");
  }

  var P = window.PointerEvent || MouseEvent;
  fire(el, "pointerover", x, y, P);
  fire(el, "pointerenter", x, y, P);
  fire(el, "mouseover", x, y, MouseEvent);
  fire(el, "mouseenter", x, y, MouseEvent);
  fire(el, "pointermove", x, y, P);
  fire(el, "mousemove", x, y, MouseEvent);

  if (args.op === "click") {
    fire(el, "pointerdown", x, y, P);
    fire(el, "mousedown", x, y, MouseEvent);
    if (typeof el.focus === "function") el.focus({ preventScroll: true });
    fire(el, "pointerup", x, y, P);
    fire(el, "mouseup", x, y, MouseEvent);
    // A dispatched click runs activation behaviour like a real one: links
    // follow, checkboxes toggle, submit buttons submit.
    fire(el, "click", x, y, MouseEvent);
  }
  return { did: args.op === "click" ? "clicked" : "hovered", element: summary(el), notes: notes };
}

function isDisabled(el) {
  return !!el.disabled || el.getAttribute("aria-disabled") === "true";
}

// ── Keyboard: keys and the defaults a browser would perform ─────────────────

// Named keys: canonical `key`, `code`, and the legacy `keyCode` that a great
// many sites still test (`e.keyCode === 13`). The constructor ignores
// `keyCode`, so it is defined onto each event before dispatch.
var NAMED_KEYS = {
  Enter: [13, "Enter"], Tab: [9, "Tab"], Escape: [27, "Escape"],
  Backspace: [8, "Backspace"], Delete: [46, "Delete"], Insert: [45, "Insert"],
  ArrowUp: [38, "ArrowUp"], ArrowDown: [40, "ArrowDown"],
  ArrowLeft: [37, "ArrowLeft"], ArrowRight: [39, "ArrowRight"],
  Home: [36, "Home"], End: [35, "End"], PageUp: [33, "PageUp"], PageDown: [34, "PageDown"],
  " ": [32, "Space"]
};
for (var f = 1; f <= 12; f++) NAMED_KEYS["F" + f] = [111 + f, "F" + f];

var KEY_ALIASES = {
  esc: "Escape", return: "Enter", space: " ", spacebar: " ", up: "ArrowUp",
  down: "ArrowDown", left: "ArrowLeft", right: "ArrowRight", del: "Delete",
  pgup: "PageUp", pgdn: "PageDown"
};
var MODIFIERS = {
  control: "ctrl", ctrl: "ctrl", shift: "shift", alt: "alt", option: "alt",
  meta: "meta", cmd: "meta", command: "meta", win: "meta"
};

// "Shift+Tab" → { key, code, keyCode, ctrl, shift, alt, meta, label } or { error }.
function parseCombo(combo) {
  var parts = combo.split("+");
  // "Control++" and "+" name the plus key itself.
  if (parts.length > 1 && parts[parts.length - 1] === "" ) {
    parts = parts.slice(0, -2).concat(["+"]);
  }
  var out = { ctrl: false, shift: false, alt: false, meta: false };
  for (var i = 0; i < parts.length - 1; i++) {
    var m = MODIFIERS[parts[i].trim().toLowerCase()];
    if (!m) {
      return { error: JSON.stringify(parts[i]) + " is not a modifier. Use Control, Shift, " +
        "Alt or Meta, joined to the key with +, as in Shift+Tab." };
    }
    out[m] = true;
  }
  var name = parts[parts.length - 1];
  if (name.length > 1) name = name.trim();
  var key = KEY_ALIASES[name.toLowerCase()] || name;
  if (key.length > 1) {
    var canon = Object.keys(NAMED_KEYS).filter(function (k) {
      return k.toLowerCase() === key.toLowerCase();
    })[0];
    if (!canon) {
      return { error: JSON.stringify(name) + " is not a key this tool knows. Use a single " +
        "character, or one of: " + Object.keys(NAMED_KEYS).filter(function (k) {
          return k !== " ";
        }).join(", ") + ", Space." };
    }
    key = canon;
  }
  if (!key) return { error: "No key given." };
  if (out.shift && key.length === 1) key = key.toUpperCase();

  var named = NAMED_KEYS[key];
  if (named) {
    out.keyCode = named[0];
    out.code = named[1];
  } else if (/^[a-z]$/i.test(key)) {
    out.keyCode = key.toUpperCase().charCodeAt(0);
    out.code = "Key" + key.toUpperCase();
  } else if (/^[0-9]$/.test(key)) {
    out.keyCode = key.charCodeAt(0);
    out.code = "Digit" + key;
  } else {
    out.keyCode = 0;
    out.code = "";
  }
  out.key = key;
  out.printable = key.length === 1;
  out.label = ["ctrl", "alt", "shift", "meta"].filter(function (m) { return out[m]; })
    .map(function (m) { return { ctrl: "Control", alt: "Alt", shift: "Shift", meta: "Meta" }[m]; })
    .concat([key === " " ? "Space" : key]).join("+");
  return out;
}

// Dispatch one keyboard event; true unless the page cancelled it.
function keyEvent(el, type, k) {
  var e = new KeyboardEvent(type, {
    key: k.key, code: k.code, bubbles: true, cancelable: true, composed: true,
    view: window, ctrlKey: k.ctrl, shiftKey: k.shift, altKey: k.alt, metaKey: k.meta,
    charCode: type === "keypress" ? (k.key === "Enter" ? 13 : k.key.charCodeAt(0)) : 0
  });
  var legacy = type === "keypress" ? (k.key === "Enter" ? 13 : k.key.charCodeAt(0)) : k.keyCode;
  Object.defineProperty(e, "keyCode", { get: function () { return legacy; } });
  Object.defineProperty(e, "which", { get: function () { return legacy; } });
  return el.dispatchEvent(e);
}

// The element that has focus, looking into open shadow roots.
function deepActive() {
  var a = document.activeElement;
  while (a && a.shadowRoot && a.shadowRoot.activeElement) a = a.shadowRoot.activeElement;
  return a;
}

var TEXT_INPUTS = {
  "": 1, text: 1, search: 1, email: 1, url: 1, tel: 1, password: 1, number: 1
};

// "field" for an input or textarea, "rich" for contenteditable, null otherwise.
function editableKind(el) {
  var tag = el.tagName.toLowerCase();
  if (tag === "textarea") return "field";
  if (tag === "input" && TEXT_INPUTS[(el.getAttribute("type") || "").toLowerCase()]) return "field";
  if (el.isContentEditable) return "rich";
  return null;
}

function valueOf(el, kind) {
  return kind === "field" ? el.value : el.innerText;
}

function insertText(s) {
  return document.execCommand("insertText", false, s);
}

var ACTIVATES_ON_KEY = {
  a: 1, button: 1, summary: 1
};
var ACTIVATING_ROLES = {
  button: 1, link: 1, menuitem: 1, tab: 1, option: 1, checkbox: 1, radio: 1, switch: 1
};

// Whether Enter (or Space) on `el` would activate it as a click would.
function activatable(el, viaSpace) {
  var tag = el.tagName.toLowerCase();
  if (tag === "input") {
    var t = (el.type || "").toLowerCase();
    if (t === "checkbox" || t === "radio") return viaSpace;
    return t === "button" || t === "submit" || t === "reset" || t === "image";
  }
  if (tag === "a") return !viaSpace && el.hasAttribute("href");
  if (ACTIVATES_ON_KEY[tag]) return true;
  var role = el.getAttribute("role");
  return !!(role && ACTIVATING_ROLES[role.trim().split(/\s+/)[0]]);
}

// What Enter does in a single-line field: implicit form submission, as the
// HTML spec describes it — through the form's default button when it has one,
// and with no button only when the field is the form's sole text field.
function implicitSubmit(el, notes) {
  var form = el.form;
  if (!form) {
    notes.push("The field is not in a form, so the browser itself submitted nothing; " +
      "any effect is the page's own handling of the key.");
    return;
  }
  var controls = Array.prototype.slice.call(form.elements);
  var button = controls.filter(function (c) {
    var t = (c.type || "").toLowerCase();
    return (c.tagName === "BUTTON" && t === "submit") ||
      (c.tagName === "INPUT" && (t === "submit" || t === "image"));
  })[0];
  if (button) {
    if (button.disabled) {
      notes.push("Enter did not submit the form: its submit button " + describe(button) +
        " is disabled.");
      return;
    }
    button.click();
    notes.push("Enter submitted the form through " + describe(button) + ".");
    return;
  }
  var fields = controls.filter(function (c) {
    return c.tagName === "INPUT" && TEXT_INPUTS[(c.getAttribute("type") || "").toLowerCase()];
  });
  if (fields.length === 1) {
    form.requestSubmit();
    notes.push("Enter submitted the form.");
  } else {
    notes.push("Enter did not submit the form: it has no submit button and more than one " +
      "field, which is when a browser does not submit on Enter.");
  }
}

var FOCUSABLE = "a[href], area[href], button, input, select, textarea, iframe, summary, " +
  "[tabindex], [contenteditable]";

// Sequential focus navigation, as Tab performs it: positive tabindex first in
// ascending order, then everything else in document order. Open shadow roots
// and iframes are not entered.
function moveFocus(from, back, notes) {
  var all = Array.prototype.filter.call(document.querySelectorAll(FOCUSABLE), function (n) {
    if (n.tabIndex < 0 || n.disabled) return false;
    if (n.tagName === "INPUT" && n.type === "hidden") return false;
    return visible(n);
  });
  var ordered = all.map(function (n, i) { return { n: n, i: i }; }).sort(function (a, b) {
    var ta = a.n.tabIndex > 0 ? a.n.tabIndex : Infinity;
    var tb = b.n.tabIndex > 0 ? b.n.tabIndex : Infinity;
    return ta === tb ? a.i - b.i : ta - tb;
  }).map(function (o) { return o.n; });

  var idx = ordered.indexOf(from);
  var next;
  if (idx >= 0) {
    next = ordered[back ? idx - 1 : idx + 1];
  } else {
    // Focus is on something not in the order — the body, usually. Go to the
    // first element after it (or before it, backwards) in document order.
    var after = ordered.filter(function (n) {
      return from.compareDocumentPosition(n) & Node.DOCUMENT_POSITION_FOLLOWING;
    });
    var before = ordered.filter(function (n) { return after.indexOf(n) < 0 && n !== from; });
    next = back ? before[before.length - 1] : after[0];
  }
  if (!next) {
    notes.push("Focus would leave the page here — there is nothing further " +
      (back ? "back" : "forward") + " to move to.");
    return;
  }
  next.focus();
  notes.push("Focus moved to " + describe(next) + ".");
}

// Press one key combination on `el`, which has focus. Performs the browser's
// default action for the key when the page did not cancel it, and says in
// `notes` what that default was — or that there was none.
function pressKey(el, k, notes) {
  if (!keyEvent(el, "keydown", k)) {
    keyEvent(el, "keyup", k);
    notes.push("The page cancelled the " + k.label + " keydown, so the browser's default " +
      "for the key did not happen: the page handled the key itself.");
    return;
  }
  var chord = k.ctrl || k.alt || k.meta;
  if (!chord && (k.printable || k.key === "Enter") && !keyEvent(el, "keypress", k)) {
    keyEvent(el, "keyup", k);
    notes.push("The page cancelled the " + k.label + " keypress, so it was not acted on.");
    return;
  }

  var kind = editableKind(el);
  var clickAfterKeyup = false;
  if (chord) {
    notes.push("Only the key events were sent: the browser's own shortcut for " + k.label +
      " is not performed.");
  } else if (k.key === "Enter") {
    if (kind === "field" && el.tagName === "TEXTAREA") insertText("\n");
    else if (kind === "field") implicitSubmit(el, notes);
    else if (kind === "rich") document.execCommand("insertParagraph");
    else if (activatable(el, false)) {
      el.click();
      notes.push("Enter activated it, as a click would.");
    } else {
      notes.push("Enter has no default action here; only the key events were sent.");
    }
  } else if (k.key === " " && !kind) {
    if (activatable(el, true)) clickAfterKeyup = true;
    else notes.push("Space has no default action here other than scrolling, which is not " +
      "performed; use browser_scroll.");
  } else if (k.key === "Tab") {
    moveFocus(el, k.shift, notes);
  } else if (kind && (k.key === "Backspace" || k.key === "Delete")) {
    document.execCommand(k.key === "Backspace" ? "delete" : "forwardDelete");
  } else if (kind && k.printable) {
    insertText(k.key);
  } else {
    notes.push("No default action is performed for " + k.label + "; only the key events " +
      "were sent, for the page's own handlers.");
  }

  keyEvent(el, "keyup", k);
  if (clickAfterKeyup) {
    el.click();
    notes.push("Space activated it, as a click would.");
  }
}

// ── Typing ───────────────────────────────────────────────────────────────────

// Beyond this, text goes in as one insertion rather than key by key: an
// autocomplete reacts to the first few keys, and nobody needs ten thousand
// keydown handlers run for a pasted article.
var PER_KEY_LIMIT = 200;

// Set a field's value the way a framework will notice: through the native
// setter, not the instance property React wraps, then an input event.
function setNative(el, v) {
  var proto = el.tagName === "TEXTAREA" ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
  Object.getOwnPropertyDescriptor(proto, "value").set.call(el, v);
  el.dispatchEvent(new InputEvent("input", {
    bubbles: true, composed: true, inputType: "insertText", data: v
  }));
}

function typeInto(el, kind, text, clear, notes) {
  var start = valueOf(el, kind);
  el.focus({ preventScroll: true });

  // Put the caret where the text goes: over everything, or at the end.
  if (kind === "field") {
    if (clear) el.select();
    else {
      try { el.setSelectionRange(el.value.length, el.value.length); } catch (e) { /* email, number */ }
    }
  } else {
    var range = document.createRange();
    range.selectNodeContents(el);
    if (!clear) range.collapse(false);
    var sel = window.getSelection();
    sel.removeAllRanges();
    sel.addRange(range);
  }
  if (clear && text === "" && start !== "") document.execCommand("delete");

  // Key by key: keydown, keypress, the insertion, keyup — so a page that
  // filters keys or opens suggestions sees typing. `insertText` is the
  // browser's own editing path: it fires beforeinput and input, and a
  // framework sees a real edit rather than a value that changed underneath it.
  var blocked = 0;
  var keys = text.length <= PER_KEY_LIMIT ? Array.from(text) : [text];
  keys.forEach(function (ch) {
    if (keys.length === 1 && ch.length > 1) { insertText(ch); return; }
    var k = parseCombo(ch === "\n" ? "Enter" : ch);
    if (k.error) { insertText(ch); return; }
    if (!keyEvent(el, "keydown", k) || !keyEvent(el, "keypress", k)) {
      blocked++;
      keyEvent(el, "keyup", k);
      return;
    }
    insertText(ch === "\n" && kind === "field" && el.tagName !== "TEXTAREA" ? "" : ch);
    keyEvent(el, "keyup", k);
  });

  // Nothing changed and nothing was refused: editing commands are unavailable
  // here, so set the value directly instead.
  var expected = clear ? text : start + text;
  if (text !== "" && blocked === 0 && valueOf(el, kind) === start) {
    if (kind === "field") setNative(el, expected);
    else {
      if (clear) el.textContent = text;
      else el.appendChild(document.createTextNode(text));
      el.dispatchEvent(new InputEvent("input", {
        bubbles: true, composed: true, inputType: "insertText", data: text
      }));
    }
  }

  var now = valueOf(el, kind);
  if (kind === "field" && now !== start) {
    el.dispatchEvent(new Event("change", { bubbles: true }));
  }
  if (blocked) {
    notes.push("The page refused " + blocked + " of the " + keys.length + " keystrokes.");
  }
  if (kind === "field" && now !== expected) {
    notes.push(el.type === "password"
      ? "The field's value is not what was typed (not shown: it is a password field)."
      : "The field now reads " + JSON.stringify(now) + ", not what was typed: the page " +
        "limited or reformatted the input" +
        (el.maxLength >= 0 && now.length === el.maxLength
          ? ", and it holds at most " + el.maxLength + " characters." : "."));
  }
}

function typeAction(el, notes) {
  var kind = editableKind(el);
  if (!kind) {
    var tag = el.tagName.toLowerCase();
    var t = (el.type || "").toLowerCase();
    var hint = tag === "select" ? " Use browser_select to choose an option."
      : t === "file" ? " A file input cannot be filled from the page."
      : (t === "checkbox" || t === "radio" || tag === "button" || t === "submit")
        ? " Use browser_click." : "";
    return { error: describe(el) + " is not a text field, so it cannot be typed into." + hint };
  }
  if (isDisabled(el)) {
    return { error: describe(el) + " is disabled, so it cannot be typed into." };
  }
  if (el.readOnly) {
    return { error: describe(el) + " is read-only, so it cannot be typed into." };
  }
  el.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
  typeInto(el, kind, args.text, args.clear !== false, notes);
  if (args.submit) pressKey(el, parseCombo("Enter"), notes);
  return { did: "typed into", element: summary(el), notes: notes };
}

// ── Selecting ────────────────────────────────────────────────────────────────

function norm(s) {
  return (s || "").replace(/\s+/g, " ").trim();
}

function selectAction(el, notes) {
  if (el.tagName !== "SELECT") {
    var role = roleOf(el);
    return { error: describe(el) + " is not a <select> list" +
      (role === "combobox" || role === "listbox"
        ? " but a custom one built by the page. Open it with browser_click, take a " +
          "browser_snapshot, and click the option."
        : ". browser_select only chooses options in <select> elements.") };
  }
  if (isDisabled(el)) {
    return { error: describe(el) + " is disabled, so no option can be chosen." };
  }
  var values = args.values;
  if (!el.multiple && values.length > 1) {
    return { error: describe(el) + " takes one option, and " + values.length +
      " were given." };
  }

  var opts = Array.prototype.slice.call(el.options);
  var chosen = [];
  for (var i = 0; i < values.length; i++) {
    var v = values[i];
    var o = opts.filter(function (o) { return o.value === v; })[0] ||
      opts.filter(function (o) { return norm(o.label) === norm(v); })[0] ||
      opts.filter(function (o) { return norm(o.label).toLowerCase() === norm(v).toLowerCase(); })[0];
    if (!o) {
      var shown = opts.slice(0, 30).map(function (o) { return JSON.stringify(norm(o.label)); });
      return { error: "No option of " + describe(el) + " matches " + JSON.stringify(v) +
        " by value or by label. Its options are: " + shown.join(", ") +
        (opts.length > 30 ? ", and " + (opts.length - 30) + " more." : ".") };
    }
    if (o.disabled) {
      return { error: "The option " + JSON.stringify(norm(o.label)) + " of " + describe(el) +
        " is disabled." };
    }
    chosen.push(o);
  }

  el.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
  el.focus({ preventScroll: true });
  var before = opts.map(function (o) { return o.selected; });
  if (el.multiple) opts.forEach(function (o) { o.selected = chosen.indexOf(o) >= 0; });
  else if (chosen.length) chosen[0].selected = true;
  var changed = opts.some(function (o, i) { return o.selected !== before[i]; });

  var labels = opts.filter(function (o) { return o.selected; })
    .map(function (o) { return JSON.stringify(norm(o.label)); });
  if (changed) {
    el.dispatchEvent(new Event("input", { bubbles: true, composed: true }));
    el.dispatchEvent(new Event("change", { bubbles: true }));
    notes.push("Now selected: " + (labels.length ? labels.join(", ") : "nothing") + ".");
  } else {
    notes.push("Already selected: " + (labels.length ? labels.join(", ") : "nothing") +
      ". Nothing changed, so the page was not notified.");
  }
  return { did: "selected in", element: summary(el), notes: notes };
}

// ── Pressing a key ───────────────────────────────────────────────────────────

function pressAction(el, notes, targeted) {
  var k = parseCombo(args.key);
  if (k.error) return k;
  if (targeted) {
    if (isDisabled(el)) {
      return { error: describe(el) + " is disabled, so it cannot take focus or keys." };
    }
    el.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
    if (typeof el.focus === "function") el.focus({ preventScroll: true });
  }
  pressKey(el, k, notes);
  return { did: "pressed " + k.label + " on", element: summary(el), notes: notes };
}

// ── Entry ────────────────────────────────────────────────────────────────────

var targeted = !!(args.ref || args.selector);
var el, notes;
if (targeted) {
  var found = resolve();
  if (found.error) return found;
  el = found.el;
  notes = found.notes;
  if (!visible(el)) {
    return { error: describe(el) + " is not visible — it is hidden or has no size. " +
      "If it lives in a closed menu or a collapsed section, open that first." };
  }
} else {
  // Only a key press goes without a target: it goes where focus is.
  el = deepActive() || document.body;
  notes = [];
}

var act = { type: typeAction, select: selectAction, press: pressAction }[args.op] || pointerAction;
return act(el, notes, targeted);
