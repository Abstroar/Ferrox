// Whether a browser_click or browser_press_key would submit a form, asked
// before it runs when the profile sets `[mcp] confirm_submits`.
//
// A function body: `submit_check_script` in `ferrox-shell/src/gate.rs` wraps
// it, after `page.js`, in a function of `args`:
//
//   { mode: "click" | "enter", ref?: string, selector?: string }
//
// "click" looks at the target; "enter" at the target, or with none at what
// has focus. Returns `{ submits: bool, to?: string }`, `to` being the form's
// action. It errs towards asking: Enter in any form field counts, though a
// browser submits on Enter only in some (action.js's implicitSubmit). A
// target that cannot be found answers `submits: false`, and the action
// itself then reports why.

function deepActive() {
  var el = document.activeElement;
  while (el && el.shadowRoot && el.shadowRoot.activeElement) el = el.shadowRoot.activeElement;
  return el;
}

// The submit button `node` is, or is inside, crossing shadow roots upwards.
function submitter(node) {
  for (var n = node; n && n !== document; n = n.parentNode || n.host) {
    if (n.nodeType !== 1) continue;
    var t = (n.getAttribute("type") || "").toLowerCase();
    if (n.tagName === "BUTTON") return (t === "" || t === "submit") && n.form ? n : null;
    if (n.tagName === "INPUT") return (t === "submit" || t === "image") && n.form ? n : null;
  }
  return null;
}

function answer(form) {
  return { submits: true, to: form.action || location.href };
}

var el;
if (args.ref || args.selector) {
  var found = resolveTarget(args);
  if (found.error) return { submits: false };
  el = found.el;
} else {
  el = deepActive();
}
if (!el) return { submits: false };

var button = submitter(el);
if (button) return answer(button.form);
if (args.mode === "enter" && el.tagName === "INPUT" && el.form) return answer(el.form);
return { submits: false };
