// browser_snapshot — runs in the page, returns what the model can act on.
//
// A function body, not a script: `snapshot_script` in `ferrox-shell/src/scripts.rs`
// wraps it, after `page.js`, in a function of `limit`. The registry, `refFor`,
// `visible`, `roleOf` and `nameOf` come from there.
//
// Returns JSON-serialisable data only; formatting happens in Rust
// (`PageSnapshot::render`), where it can be tested.

// Native controls, then ARIA widgets, then the things sites build out of divs.
var NATIVE = "a[href],button,input:not([type=hidden]),select,textarea,summary";
var INTERACTIVE = NATIVE +
  ",[contenteditable=''],[contenteditable=true]" +
  ",[role=button],[role=link],[role=checkbox],[role=radio],[role=switch]" +
  ",[role=tab],[role=menuitem],[role=menuitemcheckbox],[role=menuitemradio]" +
  ",[role=option],[role=combobox],[role=textbox],[role=searchbox]" +
  ",[role=slider],[role=spinbutton],[onclick],[tabindex]:not([tabindex='-1'])";
var HEADING = "h1,h2,h3";
var WANTED = INTERACTIVE + "," + HEADING;

function valueOf(el, role) {
  var tag = el.tagName.toLowerCase();
  if (tag === "select") {
    var picked = Array.prototype.filter.call(el.options, function (o) { return o.selected; });
    return clean(picked.map(function (o) { return o.text; }).join(", "));
  }
  if (tag === "input" || tag === "textarea") {
    var type = (el.type || "").toLowerCase();
    if (INPUT_ROLES[type] && type !== "search" && type !== "number" && type !== "range") return null;
    // Never hand a password to the model, but do say whether one is filled in.
    if (type === "password") return el.value ? "••••" : "";
    return clean(el.value);
  }
  if (el.isContentEditable && (role === "textbox" || role === "searchbox")) {
    return clean(el.innerText);
  }
  return null;
}

function statesOf(el, role) {
  var out = [];
  var checked = el.getAttribute("aria-checked");
  if ((role === "checkbox" || role === "radio" || role === "switch") &&
      (el.checked === true || checked === "true")) out.push("checked");
  if (checked === "mixed" || el.indeterminate) out.push("mixed");
  if (el.disabled || el.getAttribute("aria-disabled") === "true") out.push("disabled");
  var expanded = el.getAttribute("aria-expanded");
  if (expanded === "true") out.push("expanded");
  if (expanded === "false") out.push("collapsed");
  if (el.getAttribute("aria-selected") === "true") out.push("selected");
  if (el.required || el.getAttribute("aria-required") === "true") out.push("required");
  if (el.readOnly) out.push("readonly");
  var r = el.getBoundingClientRect();
  if (r.bottom < 0 || r.top > innerHeight || r.right < 0 || r.left > innerWidth) {
    out.push("offscreen");
  }
  return out;
}

// Clickable wrappers around a real control: `<div onclick><button>` would
// otherwise list the same action twice under two refs.
function redundant(el, role) {
  if (role !== "generic") return false;
  return !!el.querySelector(NATIVE);
}

// Document order, descending into open shadow roots — a lot of the modern web
// (YouTube, anything built on Lit or Shoelace) keeps its controls there.
// Closed shadow roots and cross-origin frames cannot be reached from here.
var found = [];
function walk(root) {
  var all = root.querySelectorAll("*");
  for (var i = 0; i < all.length; i++) {
    var el = all[i];
    if (el.matches(WANTED)) found.push(el);
    if (el.shadowRoot) walk(el.shadowRoot);
  }
}
walk(document);

var elements = [];
var total = 0;
for (var i = 0; i < found.length; i++) {
  var el = found[i];
  if (!visible(el)) continue;
  var role = roleOf(el);
  if (redundant(el, role)) continue;

  var item;
  if (role === "heading" && el.matches(HEADING)) {
    var name = clean(el.innerText);
    // Past the limit a heading would only introduce actions not listed.
    if (!name || total >= limit) continue;
    // Headings are context, not targets: no ref, and they do not count
    // against the limit, which is about how many actions are listed.
    item = { role: "heading", name: name, level: Number(el.tagName[1]) };
  } else {
    total++;
    if (total > limit) continue;
    item = summary(el);
    var value = valueOf(el, role);
    if (value !== null) item.value = value;
    var tag = el.tagName.toLowerCase();
    if (tag === "input") {
      var type = (el.type || "text").toLowerCase();
      if (type !== "text" && !INPUT_ROLES[type]) item.type = type;
    }
    if (el.placeholder && clean(el.placeholder) !== item.name) {
      item.placeholder = clean(el.placeholder);
    }
    if (role === "link" && el.href && !/^javascript:/i.test(el.getAttribute("href") || "")) {
      item.href = el.href.length > 200 ? el.href.slice(0, 199) + "…" : el.href;
    }
    var states = statesOf(el, role);
    if (states.length) item.states = states;
  }
  elements.push(item);
}

return { url: location.href, title: document.title, total: total, elements: elements };
