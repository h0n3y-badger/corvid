// Theme :has() rewriting (js/core.js): run by tests/has-watch.sh.
// The same CSS is applied raw (as a plugin sheet, never rewritten) and as a
// theme; every element's computed style must match after each DOM change.
const c = window[Object.getOwnPropertyNames(window).find(n => n.startsWith("__cv"))];
const frames = async () => { for (let i = 0; i < 2; i++) await Promise.race([new Promise(requestAnimationFrame), new Promise(r => setTimeout(r, 500))]); };
const row = '<div class="row"><img class="avatar"><svg><path></path></svg><div class="name"><span>a</span></div><div class="text">b</div></div>';
const app = document.createElement("div");
app.id = "app-mount";
app.innerHTML = `<div class="base"><div class="bar"><i class="trailing"></i></div><div class="page"><div class="chat"><div class="messages">${row.repeat(400)}</div><div class="form"></div></div></div></div><div class="outer"><div class="outer inner"><b class="leaf"></b></div></div>`;
document.body.append(app);
const $ = s => document.querySelector(s);
const css = `
.chat:has(> .form > .typing) .messages::before { content: "x"; height: 26px; display: block }
#app-mount:has(.page > div .panel, .page > [data-open="yes"]) .trailing { right: 5px; color: rgb(1, 2, 3) }
.page .trailing, .bar .trailing.trailing { color: rgb(9, 9, 9) }
.base { &:has(:is(& > .page .panel) > .idle) .trailing { opacity: 0.5; &:not(.q) { width: 7px } } .chat:has(.panel) .messages { margin-top: 3px } }
.outer:has(> .flag) .leaf { top: 4px }
.leaf, body:has(.panel) { left: 1px } body:has(.panel) { --p: 1; padding: 2px }
.text, .chat:has(.panel) > .form { border-radius: 2px }
@media (min-width: 1px) { .page:has(.weird\\:name, [title="a,b)"]) .form { padding: 4px } }`;
// Like Discord's own sheet: never matches, but widens what Blink restyles.
c.css.set("plugin:base", ".zz:has([data-l]) img, .zz:has(.y) svg, .zz:has(.y) path, .zz:has(.y) span { z-index: 0 }");
// Must stay as written: state, subject, sibling, pseudo-element, two :has().
const keep = `.chat:has(:hover) .form { top: 1px } .row:has(> .name) { top: 1px } .bar:has(.trailing) + .page { top: 1px } .row:has(.name)::after { content: "" } .base:has(.bar) .page:has(.chat) .form { top: 1px } .chat:hover:has(.form) .messages { top: 1px }`;
const steps = {
    start() {},
    typing() { $(".form").innerHTML = '<u class="typing"></u>'; },
    panel() { $(".messages").insertAdjacentHTML("beforeend", '<div class="panel"><div class="idle"></div></div>'); },
    typingOff() { $(".form").innerHTML = ""; },
    idleOff() { $(".idle").className = ""; },
    attr() { $(".panel").remove(); $(".chat").dataset.open = "yes"; },
    attrOff() { $(".chat").dataset.open = "no"; },
    flag() { $(".inner").insertAdjacentHTML("beforeend", '<u class="flag"></u>'); },
    flagOuter() { $(".outer").append($(".flag")); },
    escaped() { $(".form").classList.add("weird:name"); },
    quoted() { $(".form").classList.remove("weird:name"); $(".form").title = "a,b)"; },
    moved() { $(".page").append($(".bar")); $(".messages").insertAdjacentHTML("afterbegin", '<div class="panel"></div>'); },
};
const props = ["content", "height", "width", "right", "top", "left", "color", "opacity", "padding", "marginTop", "borderRadius", "display"];
const look = () => [...document.querySelectorAll("body, body *")].flatMap(e => [null, "::before"].map(p => { const s = getComputedStyle(e, p); return props.map(k => s[k]).join("|"); }));
const run = async id => {
    const html = app.innerHTML, seen = [];
    c.css.set(id, css);
    await frames();
    for (const k in steps) { steps[k](); await frames(); seen.push(look()); }
    c.css.set(id, null);
    app.innerHTML = html;
    return seen;
};
const text = () => document.adoptedStyleSheets.map(s => [...s.cssRules].map(r => r.cssText).join("\n")).join("\n");
const out = {};
await new Promise(r => setTimeout(r, 5000)); // let the window settle: its size changes every width
const size = innerWidth + "x" + innerHeight;
const raw = await run("plugin:raw"), tamed = await run("theme:t.css");
out.resized = size !== innerWidth + "x" + innerHeight;
out.different = Object.keys(steps).filter((_, i) => raw[i].some((v, j) => v !== tamed[i][j]));
out.statesDistinct = new Set(raw.map(r => r.join())).size;
c.css.set("theme:t.css", css);
out.rewritten = c._internal.hasMarked.size;
out.hasLeft = text().replace(/\.zz:has/g, "").match(/:has\(/g)?.length ?? 0;
c.css.set("theme:t.css", null);
out.cleanedUp = c._internal.hasMarked.size === 0 && !document.documentElement.outerHTML.includes("data-h");
c.css.set("theme:t.css", keep);
out.keptAsWritten = c._internal.hasMarked.size === 0;
c.css.set("theme:t.css", null);
// Cost of one small, unrelated insert, including our own re-check.
const cost = async id => {
    const html = app.innerHTML; app.innerHTML = html; // fresh elements: Blink's :has() flags stick
    c.css.set(id, css);
    await frames();
    const m = $(".messages"), t0 = performance.now();
    for (let i = 0; i < 300; i++) {
        const x = document.createElement("div"); m.append(x);
        getComputedStyle($(".row")).color; document.body.offsetHeight;
        x.remove();
        getComputedStyle($(".row")).color; document.body.offsetHeight;
    }
    await frames(); // theme: includes our own re-check
    const ms = (performance.now() - t0) / 600;
    c.css.set(id, null);
    return +ms.toFixed(3);
};
out.insertMs = { raw: await cost("plugin:raw"), theme: await cost("theme:t.css") };
out.pass = !out.resized && !out.different.length && out.statesDistinct > 8 && out.cleanedUp && out.keptAsWritten && out.rewritten >= 8;
return JSON.stringify(out);
