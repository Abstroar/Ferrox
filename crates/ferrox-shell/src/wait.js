// browser_wait_for — one probe: is the awaited condition true right now?
//
// A function body, wrapped by `wait_script` in `ferrox-shell/src/waits.rs` after
// `page.js`, as a function of `args`:
//
//   { kind: "element", ref?: string, selector?: string, visible: bool }
//   { kind: "text", text: string, visible: bool }
//   { kind: "settled", quiet: number }       // milliseconds without a change
//
// The waiting is not done here. A WebView2 script cannot be awaited, and a
// navigation would kill a script that tried, so Rust runs this probe every
// ~100 ms until it says `met` or the timeout passes (`WaitJob` in waits.rs). A
// probe that lands on a new document after a navigation simply answers for
// that document, which is what a model waiting on "the confirmation page"
// wants.
//
// Returns `{ met, observed }`, where `observed` is a sentence saying what the
// page shows — the success message when met, the reason it is still waiting
// when not — or `{ error }` when waiting can never succeed.

function elementProbe() {
  if (args.ref) {
    var weak = reg.byRef.get(args.ref);
    if (!weak) {
      return { error: "There is no " + args.ref + " on this page, so there is nothing to " +
        "wait for. Refs do not survive a navigation; take a browser_snapshot, or wait " +
        "for a selector or text instead." };
    }
    var el = weak.deref();
    if (!el || !el.isConnected) {
      return args.visible
        ? { error: args.ref + " has been removed from the page, and a removed element " +
            "does not come back. Wait for a selector or text instead." }
        : { met: true, observed: args.ref + " has been removed from the page." };
    }
    var shown = visible(el);
    return {
      met: shown === args.visible,
      observed: describe(el) + (shown ? " is visible." : " is on the page but not visible.")
    };
  }

  var matches;
  try {
    matches = queryDeep(document, args.selector, []);
  } catch (e) {
    return { error: "Not a valid CSS selector: " + JSON.stringify(args.selector) +
      " (" + e.message + ")." };
  }
  var shownEl = matches.filter(visible)[0];
  var sel = JSON.stringify(args.selector);
  if (shownEl) {
    return { met: args.visible, observed: describe(shownEl) + ", matching " + sel + ", is visible." };
  }
  return {
    met: !args.visible,
    observed: matches.length
      ? matches.length + " element" + (matches.length > 1 ? "s match " : " matches ") + sel +
        ", but none is visible."
      : "Nothing on the page matches " + sel + "."
  };
}

function textProbe() {
  // Rendered text only, as a person reads it: whitespace runs collapsed and
  // case ignored, so a line break or a CSS text-transform does not hide a match.
  var hay = norm(document.body ? document.body.innerText : "").toLowerCase();
  var needle = norm(args.text).toLowerCase();
  var found = hay.indexOf(needle) >= 0;
  var quoted = JSON.stringify(args.text);
  return {
    met: found === args.visible,
    observed: found ? quoted + " is on the page." : quoted + " is not on the page."
  };
}

var QUIET_KEY = "__ferroxQuiet";

function settledProbe() {
  // One observer per document, installed by the first probe and left in place:
  // it only records the time of the latest change. A navigation replaces the
  // window, and with it the observer, so a new page starts its quiet period
  // from its first probe.
  var q = window[QUIET_KEY];
  if (!q) {
    q = { last: Date.now() };
    Object.defineProperty(window, QUIET_KEY, { value: q, enumerable: false });
    new MutationObserver(function () { q.last = Date.now(); })
      .observe(document.documentElement, {
        subtree: true, childList: true, attributes: true, characterData: true
      });
  }
  if (document.readyState !== "complete") {
    return { met: false, observed: "The page is still loading (" + document.readyState + ")." };
  }
  var quiet = Date.now() - q.last;
  return quiet >= args.quiet
    ? { met: true, observed: "The page has loaded and has not changed for " + quiet + " ms." }
    : { met: false, observed: "The page is still changing: its last change was " + quiet +
        " ms ago." };
}

function norm(s) {
  return (s || "").replace(/\s+/g, " ").trim();
}

var probe = { element: elementProbe, text: textProbe, settled: settledProbe }[args.kind];
return probe ? probe() : { error: "Unknown wait kind " + JSON.stringify(args.kind) + "." };
