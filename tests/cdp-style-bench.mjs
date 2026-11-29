// Style/layout cost of a plugin's CSS, interleaved in one session.
// corvid runs with --smoke-js=tests/smoke-wait-long.js (full test API) and
// --remote-debugging-port=PORT, logged in. Workload per sample: switch
// between the text and forum channels of the one server you own whose name
// contains "test" N times and open/close the emoji picker (read-only).
//   node tests/cdp-style-bench.mjs PORT [plugin=NoAds] [rounds=6] [switches=6] [alt.css]
// Modes, interleaved: "cur" = the plugin's sheet as currently applied,
// "off" = none, "alt" = the given CSS file (e.g. an older version).
import fs from "node:fs";
const [port, plugin = "NoAds", rounds = "6", switches = "6", altFile] = process.argv.slice(2);
const alt = altFile ? fs.readFileSync(altFile, "utf8") : null;
const targets = await (await fetch(`http://127.0.0.1:${port}/json`)).json();
const page = targets.find(t => t.type === "page" && t.url.startsWith("https://discord.com"));
const ws = new WebSocket(page.webSocketDebuggerUrl);
await new Promise(r => ws.addEventListener("open", r));
let id = 0;
const send = (method, params = {}) => new Promise(res => {
    const my = ++id;
    ws.addEventListener("message", function h(e) { const m = JSON.parse(e.data); if (m.id === my) { ws.removeEventListener("message", h); res(m.result); } });
    ws.send(JSON.stringify({ id: my, method, params }));
});
const ev = async expr => (await send("Runtime.evaluate", { expression: `(async () => { ${expr} })()`, awaitPromise: true, returnByValue: true })).result?.value;
await send("Performance.enable");
const metrics = async () => Object.fromEntries((await send("Performance.getMetrics")).metrics.map(m => [m.name, m.value]));

const setup = await ev(`
    const k = Object.getOwnPropertyNames(window).find(n => n.startsWith("__cv")); const c = window[k];
    // The plugin's applied sheet: the adopted sheet with its marker rule.
    const cur = document.adoptedStyleSheets.map(s => [...s.cssRules].map(r => r.cssText).join("\\n")).find(t => t.includes("nitro_panel")) ?? null;
    window.__sb = { c, modes: { cur, off: null, alt: ${JSON.stringify(alt)} } };
    const GS = c.webpack.findByProps("getGuilds", "getGuild"), me = c.webpack.findByProps("getCurrentUser", "getUser").getCurrentUser();
    const g = Object.values(GS.getGuilds()).find(g => g.ownerId === me.id && /test/i.test(g.name));
    const chans = c.webpack.findByProps("getChannels", "getDefaultChannel").getChannels(g.id).SELECTABLE.map(x => x.channel);
    window.__sb.links = [chans.find(x => x.type === 0), chans.find(x => x.type === 15) ?? chans.find(x => x.type === 0)].map(x => "/channels/" + g.id + "/" + x.id);
    document.querySelector('[data-list-item-id="guildsnav___' + g.id + '"]')?.click();
    await new Promise(r => setTimeout(r, 2000));
    return { guild: g.name, curBytes: cur?.length, curRules: cur?.split("\\n").length, altBytes: window.__sb.modes.alt?.length };`);
console.log("setup", JSON.stringify(setup));

const workload = `
    const sleep = ms => new Promise(r => setTimeout(r, ms));
    for (let i = 0; i < ${switches}; i++) {
        document.querySelector('a[href="' + __sb.links[i % 2] + '"]')?.click(); await sleep(700);
    }
    document.querySelector('[aria-label="Add Emoji"]')?.click(); await sleep(900);
    document.querySelector('[aria-label="Add Emoji"]')?.click(); await sleep(500);
    return document.querySelectorAll("*").length;`;
const modes = ["cur", "off", ...(alt ? ["alt"] : [])];
const res = Object.fromEntries(modes.map(m => [m, []]));
for (let r = 0; r < Number(rounds); r++) {
    for (const mode of r % 2 ? [...modes].reverse() : modes) {
        await ev(`__sb.c.css.set("plugin:${plugin}", __sb.modes.${mode}); await new Promise(r => setTimeout(r, 300));`);
        const a = await metrics();
        const nodes = await ev(workload);
        const b = await metrics();
        const d = k => +((b[k] - a[k]) * 1000).toFixed(1);
        res[mode].push({ style: d("RecalcStyleDuration"), layout: d("LayoutDuration"), styleCount: b.RecalcStyleCount - a.RecalcStyleCount, nodes });
    }
}
await ev(`__sb.c.css.set("plugin:${plugin}", __sb.modes.cur)`); // leave it as it was
const med = (xs, k) => { const v = xs.map(x => x[k]).sort((a, b) => a - b); return v[Math.floor(v.length / 2)]; };
for (const m of modes) console.log(m.padEnd(3), "style ms", res[m].map(x => x.style).join(" "), "| median style", med(res[m], "style"), "layout", med(res[m], "layout"), "recalcs", med(res[m], "styleCount"), "nodes", med(res[m], "nodes"));
process.exit(0);
