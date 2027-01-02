// The body of the page-text script: the page's readable text, as plain text
// with light structure — `#` headings, `- ` list items, blank lines between
// blocks — rather than one undifferentiated `innerText` dump.
//
// Called with `args = { scope }`. `scope` is "main" or "page":
//   - "page" serialises the whole body, skipping only what is not rendered and
//     what is never content (scripts, styles, templates).
//   - "main" first picks the element that holds the page's main content, the
//     way reader modes do, and also drops navigation, headers, footers, asides
//     and forms. When no element is clearly the main content, it falls back to
//     the whole body and says so.
//
// Returns `{ title, url, scope, text }`, where `scope` is what was actually
// serialised: "main" or "page".

var NEVER = { SCRIPT: 1, STYLE: 1, NOSCRIPT: 1, TEMPLATE: 1, SVG: 1, CANVAS: 1,
  IFRAME: 1, OBJECT: 1, EMBED: 1, VIDEO: 1, AUDIO: 1, MAP: 1, HEAD: 1 };
var CHROME = { NAV: 1, HEADER: 1, FOOTER: 1, ASIDE: 1, FORM: 1, BUTTON: 1,
  SELECT: 1, DIALOG: 1, MENU: 1 };
var CHROME_ROLES = { navigation: 1, banner: 1, contentinfo: 1, complementary: 1,
  search: 1, menu: 1, menubar: 1, toolbar: 1, dialog: 1, alert: 1 };
var CHROME_HINT = /(^|[\s_-])(nav|navbar|menu|header|footer|sidebar|breadcrumbs?|cookie|consent|banner|share|social|related|comments?|promo|advert|ads?|subscribe|newsletter|popup|modal)([\s_-]|$)/i;
var BLOCK = { P: 1, DIV: 1, SECTION: 1, ARTICLE: 1, MAIN: 1, BLOCKQUOTE: 1,
  FIGURE: 1, FIGCAPTION: 1, TABLE: 1, TR: 1, UL: 1, OL: 1, DL: 1, DT: 1, DD: 1,
  ADDRESS: 1, DETAILS: 1, SUMMARY: 1, HR: 1, CAPTION: 1, TBODY: 1, THEAD: 1, TFOOT: 1 };
var HEADING = { H1: 1, H2: 2, H3: 3, H4: 4, H5: 5, H6: 6 };

function isChrome(el) {
  if (CHROME[el.tagName]) return true;
  var role = el.getAttribute("role");
  if (role && CHROME_ROLES[role]) return true;
  var hint = (el.id || "") + " " + (typeof el.className === "string" ? el.className : "");
  // An element hinted as chrome that still holds most of the page's text is
  // the page itself wrapped in a badly named div, not chrome.
  return CHROME_HINT.test(hint) && textLen(el) < 2000;
}

function textLen(el) {
  return (el.textContent || "").replace(/\s+/g, " ").length;
}

function linkTextLen(el) {
  var n = 0;
  var links = el.getElementsByTagName("a");
  for (var i = 0; i < links.length; i++) n += textLen(links[i]);
  return n;
}

function shown(el) {
  if (el.hidden || el.getAttribute("aria-hidden") === "true") return false;
  if (el.checkVisibility) {
    return el.checkVisibility({ visibilityProperty: true, checkVisibilityCSS: true });
  }
  return true;
}

// The element holding the main content, or null when nothing stands out.
// An explicit <main> or a single <article> wins; otherwise each paragraph's
// text is credited to its parent and, at half weight, its grandparent, and the
// best-scoring container wins once link-heavy ones are discounted.
function mainRoot(body, bodyLen) {
  var explicit = document.querySelector("main, [role=main]");
  var articles = document.getElementsByTagName("article");
  if (!explicit && articles.length === 1) explicit = articles[0];
  if (explicit && textLen(explicit) > Math.min(500, bodyLen * 0.25)) return explicit;

  var scores = new Map();
  var paras = body.querySelectorAll("p, pre, td, blockquote, li");
  for (var i = 0; i < paras.length; i++) {
    var p = paras[i];
    var len = textLen(p);
    if (len < 25) continue;
    var score = 1 + Math.min(len / 100, 3) + (p.textContent.split(",").length - 1);
    var parent = p.parentElement;
    if (!parent) continue;
    scores.set(parent, (scores.get(parent) || 0) + score);
    var grand = parent.parentElement;
    if (grand) scores.set(grand, (scores.get(grand) || 0) + score / 2);
  }

  var best = null;
  var bestScore = 0;
  scores.forEach(function (score, el) {
    if (el === body || el === document.documentElement) return;
    var len = textLen(el) || 1;
    var adjusted = score * (1 - linkTextLen(el) / len);
    if (adjusted > bestScore) {
      best = el;
      bestScore = adjusted;
    }
  });
  // A winner holding a sliver of the page is a comment or a sidebar block,
  // not the article.
  if (!best || bestScore < 10 || textLen(best) < bodyLen * 0.2) return null;
  return best;
}

// Serialise `root` to text. Blocks are separated by blank lines; text inside a
// block has its whitespace collapsed, except in <pre>.
function serialise(root, dropChrome) {
  var out = [];
  var line = "";

  // A list item whose content starts with a block (`<li><p>…`) keeps its
  // marker for that block's text instead of emitting a bare "-".
  function flush() {
    var t = line.replace(/[ \t]+/g, " ").trim();
    if (t === "-") return;
    // A row of empty layout cells is nothing but separators.
    if (t && !/^[|\s]*$/.test(t)) out.push(t.replace(/^\|\s*\|(\s*\|)*\s*/, "| "));
    line = "";
  }

  function walk(node, pre) {
    if (node.nodeType === 3) {
      line += pre ? node.nodeValue : node.nodeValue.replace(/\s+/g, " ");
      return;
    }
    if (node.nodeType !== 1) return;
    var el = node;
    var tag = el.tagName;
    if (NEVER[tag] || !shown(el)) return;
    if (dropChrome && el !== root && isChrome(el)) return;

    if (HEADING[tag]) {
      flush();
      var h = (el.textContent || "").replace(/\s+/g, " ").trim();
      if (h) out.push(new Array(HEADING[tag] + 1).join("#") + " " + h);
      return;
    }
    if (tag === "BR") {
      flush();
      return;
    }
    if (tag === "PRE") {
      flush();
      var code = (el.innerText || el.textContent || "").replace(/\s+$/, "");
      if (code) out.push(code);
      return;
    }
    if (tag === "IMG") {
      var alt = (el.getAttribute("alt") || "").trim();
      if (alt) line += " [image: " + alt + "] ";
      return;
    }
    if (tag === "LI") {
      flush();
      line = "- ";
    } else if (tag === "TD" || tag === "TH") {
      line += " | ";
    } else if (BLOCK[tag]) {
      flush();
    }
    for (var c = el.firstChild; c; c = c.nextSibling) walk(c, pre);
    if (tag === "LI" && line.trim() === "-") line = "";
    if (BLOCK[tag] || tag === "LI") flush();
  }

  walk(root, false);
  flush();
  // Blank lines between blocks, but consecutive list items and table rows
  // stay on consecutive lines, as a list or a table reads.
  var text = "";
  for (var i = 0; i < out.length; i++) {
    if (i > 0) {
      var a = out[i - 1].charAt(0);
      var b = out[i].charAt(0);
      text += (a === b && (a === "-" || a === "|")) ? "\n" : "\n\n";
    }
    text += out[i];
  }
  return text;
}

var body = document.body;
var result = { title: document.title || "", url: location.href, scope: "page", text: "",
  contentType: document.contentType || "" };
if (body) {
  var root = null;
  if (args.scope === "main") root = mainRoot(body, textLen(body));
  if (root) {
    result.scope = "main";
    result.text = serialise(root, true);
  }
  // A main root that serialises to almost nothing — its text all hidden or all
  // chrome — is no better than not finding one.
  if (result.text.length < 200) {
    result.scope = "page";
    result.text = serialise(body, args.scope === "main");
  }
}
return result;
