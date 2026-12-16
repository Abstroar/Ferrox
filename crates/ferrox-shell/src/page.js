// Shared page-side helpers — the ref registry, visibility, role and name.
//
// Not a script on its own. `page_script` in `ferrox-shell/src/scripts.rs` splices
// this file into the function body of every page-side tool script (`snapshot.js`,
// `action.js`), ahead of that script's own body, so a ref handed out by a
// snapshot is resolved and described by exactly the same code that issued it.
// Declarations only: nothing here may run for effect except creating the
// registry, and nothing may `return`.
//
// Refs live in a per-document registry on `window`. A navigation replaces the
// window and with it the registry, which is exactly the invalidation wanted: a
// ref from the previous page cannot resolve to anything on this one. Within one
// document the same element keeps the same ref across snapshots, so a model can
// snapshot, scroll, snapshot again and still use what it was told the first time.

var KEY = "__ferroxRefs";
var reg = window[KEY];
if (!reg) {
  reg = { next: 1, byEl: new WeakMap(), byRef: new Map() };
  // Non-enumerable, so the page's own `for (k in window)` loops do not trip on it.
  Object.defineProperty(window, KEY, { value: reg, enumerable: false });
}

function refFor(el) {
  var ref = reg.byEl.get(el);
  if (!ref) {
    ref = "e" + reg.next++;
    reg.byEl.set(el, ref);
    reg.byRef.set(ref, new WeakRef(el));
  }
  return ref;
}

var TEXT_CAP = 100;

function clean(s) {
  s = (s || "").replace(/\s+/g, " ").trim();
  return s.length > TEXT_CAP ? s.slice(0, TEXT_CAP - 1) + "…" : s;
}

function visible(el) {
  if (el.checkVisibility &&
      !el.checkVisibility({ visibilityProperty: true, checkVisibilityCSS: true })) {
    return false;
  }
  var r = el.getBoundingClientRect();
  return r.width > 0 && r.height > 0;
}

var INPUT_ROLES = {
  checkbox: "checkbox", radio: "radio", range: "slider", number: "spinbutton",
  search: "searchbox", button: "button", submit: "button", reset: "button",
  image: "button", file: "file", color: "colorpicker"
};

function roleOf(el) {
  var explicit = el.getAttribute("role");
  if (explicit) return explicit.trim().split(/\s+/)[0];
  var tag = el.tagName.toLowerCase();
  if (tag === "a") return "link";
  if (tag === "button" || tag === "summary") return "button";
  if (tag === "select") return el.multiple ? "listbox" : "combobox";
  if (tag === "textarea") return "textbox";
  if (tag === "input") return INPUT_ROLES[(el.type || "text").toLowerCase()] || "textbox";
  if (/^h[1-6]$/.test(tag)) return "heading";
  if (el.isContentEditable) return "textbox";
  return "generic";
}

function textOfIds(ids) {
  return ids.split(/\s+/).map(function (id) {
    var n = document.getElementById(id);
    return n ? (n.innerText || n.textContent || "") : "";
  }).join(" ");
}

// An approximation of the accessible name: the sources a screen reader would
// try, in roughly the order it would try them. Not the full accname spec —
// enough to tell a model which button is which.
function nameOf(el, role) {
  var s = el.getAttribute("aria-label");
  if (s && s.trim()) return clean(s);
  s = el.getAttribute("aria-labelledby");
  if (s && (s = textOfIds(s)).trim()) return clean(s);
  if (el.labels && el.labels.length) {
    s = Array.prototype.map.call(el.labels, function (l) { return l.innerText; }).join(" ");
    if (s.trim()) return clean(s);
  }
  var tag = el.tagName.toLowerCase();
  if (tag === "input") {
    var type = (el.type || "").toLowerCase();
    if (type === "button" || type === "submit" || type === "reset") return clean(el.value || type);
    if (type === "image") return clean(el.alt || "submit");
  }
  // Typed-into controls have no name in their content; their content is the value.
  if (role !== "textbox" && role !== "searchbox" && role !== "combobox" && tag !== "select") {
    s = el.innerText;
    if (s && s.trim()) return clean(s);
    s = el.getAttribute("title");
    if (s && s.trim()) return clean(s);
    // Icon-only controls: the name is on whatever is inside. Every candidate
    // is tried, not just the first — Wikipedia's logo link opens with a
    // decorative `alt=""` and only its second image says "Wikipedia".
    return clean(
      firstNonEmpty(el, "img[alt]", function (n) { return n.alt; }) ||
      firstNonEmpty(el, "[aria-label]", function (n) { return n.getAttribute("aria-label"); }) ||
      firstNonEmpty(el, "svg title", function (n) { return n.textContent; }) ||
      firstNonEmpty(el, "[title]", function (n) { return n.getAttribute("title"); })
    );
  }
  return clean(el.getAttribute("title") || "");
}

function firstNonEmpty(el, selector, read) {
  var all = el.querySelectorAll(selector);
  for (var i = 0; i < all.length; i++) {
    var s = read(all[i]);
    if (s && s.trim()) return s;
  }
  return "";
}

// The ref, role and name of an element — the head of its snapshot line, as the
// JSON `SnapshotElement` reads. Gives the element a ref if it had none.
function summary(el) {
  var role = roleOf(el);
  return { ref: refFor(el), role: role, name: nameOf(el, role) };
}

// `[e8] button "Pay now"` — the same thing as text, for error messages, which
// reach the model as they are.
function describe(el) {
  var s = summary(el);
  return "[" + s.ref + "] " + s.role + (s.name ? " " + JSON.stringify(s.name) : "");
}

// Every match for `selector`, in the document and in open shadow roots.
function queryDeep(root, selector, out) {
  Array.prototype.push.apply(out, root.querySelectorAll(selector));
  var all = root.querySelectorAll("*");
  for (var i = 0; i < all.length; i++) {
    if (all[i].shadowRoot) queryDeep(all[i].shadowRoot, selector, out);
  }
  return out;
}

// The element a tool call names: `t.ref`, from a snapshot, or else the first
// match for `t.selector`. Returns `{ el, notes }`, or `{ error }` with a
// sentence the model can act on.
function resolveTarget(t) {
  if (t.ref) {
    var weak = reg.byRef.get(t.ref);
    if (!weak) {
      return { error: reg.next === 1
        ? "There is no " + t.ref + " on this page: no snapshot has been taken " +
          "since it loaded, and refs do not survive a navigation. Take a " +
          "browser_snapshot and use a ref from it."
        : "There is no " + t.ref + " on this page. Refs do not survive a " +
          "navigation; take a new browser_snapshot and use a ref from it." };
    }
    var el = weak.deref();
    // A removed element can outlive its removal until it is collected, so
    // dereferencing is not enough: it has to still be in the document.
    if (!el || !el.isConnected) {
      return { error: t.ref + " is stale: that element has been removed from " +
        "the page since the snapshot. Take a new browser_snapshot." };
    }
    return { el: el, notes: [] };
  }

  var matches;
  try {
    matches = queryDeep(document, t.selector, []);
  } catch (e) {
    return { error: "Not a valid CSS selector: " + JSON.stringify(t.selector) +
      " (" + e.message + ")." };
  }
  if (!matches.length) {
    return { error: "Nothing on the page matches " + JSON.stringify(t.selector) +
      ". Take a browser_snapshot to see what is there." };
  }
  // A selector naming several things is acted on at the first, but said so:
  // "the first .btn" is rarely what the model meant.
  var notes = matches.length > 1
    ? [t.selector + " matched " + matches.length + " elements; this was the first " +
       "in document order. Use a ref from browser_snapshot to pick another."]
    : [];
  return { el: matches[0], notes: notes };
}
