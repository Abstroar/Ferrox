// browser_screenshot with a ref or selector — measure one element so Rust can
// crop it out of a viewport capture.
//
// A function body, wrapped by `element_capture_script` in
// `ferrox-shell/src/shots.rs` after `page.js`, as a function of `args`,
// `{ ref?: string, selector?: string }`.
//
// An element not wholly on screen is scrolled to first: centred if it fits,
// its top-left at the viewport's if it does not, so a tall element is captured
// from its start. `scrolled` tells Rust to give the page a moment to paint
// before capturing. The box is in CSS pixels relative to the viewport; Rust
// scales it by the capture's own width over `viewport_width`.

var found = resolveTarget(args);
if (found.error) return found;
var el = found.el;

if (!visible(el)) {
  return { error: describe(el) + " is not visible — it is hidden or has no size — so " +
    "there is nothing to photograph. If it lives in a closed menu or a collapsed " +
    "section, open that first." };
}

var r = el.getBoundingClientRect();
var fits = r.width <= window.innerWidth && r.height <= window.innerHeight;
var inView = r.left >= 0 && r.top >= 0 &&
  r.right <= window.innerWidth && r.bottom <= window.innerHeight;
var scrolled = false;
if (!inView) {
  var where = fits ? "center" : "start";
  el.scrollIntoView({ block: where, inline: where, behavior: "instant" });
  r = el.getBoundingClientRect();
  scrolled = true;
}

var measured = {
  element: summary(el), notes: found.notes, scrolled: scrolled,
  x: r.left, y: r.top, width: r.width, height: r.height,
  viewport_width: window.innerWidth
};
return measured;
