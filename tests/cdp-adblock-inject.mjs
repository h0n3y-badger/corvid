// Ad blocker HTML rewriting, live, against a local server (no internet):
// framed pages without any <script>, with a late first <script> (past the
// hold-back limit), with a <script> tag split across chunks under a
// nonce-only CSP. corvid runs on tests/blank.html with tests/smoke-wait.js
// and --remote-debugging-port=PORT (see tests/adblock-inject.sh).
//   node tests/cdp-adblock-inject.mjs PORT
import http from "node:http";

const port = process.argv[2];
const sleep = ms => new Promise(r => setTimeout(r, ms));
const filler = "<p>" + "lorem ipsum ".repeat(50000) + "</p>"; // ~600 KB, no script

const pages = {
    "/noscript.html": [["<!doctype html><html><body><p id=t>hello</p></body></html>"]],
    "/late.html": [["<!doctype html><html><body>", filler, "<p id=t>late</p><script>document.getElementById('t').dataset.ran=1</script></body></html>"]],
    "/split.html": [[
        "<!doctype html><html><head><title>x</title><scr",
        "ipt nonce=\"n0nce\">window.pageRan=1</script></head><body><p id=t>split</p></body></html>",
    ], { "Content-Security-Policy": "script-src 'nonce-n0nce'" }],
};
const server = http.createServer(async (q, s) => {
    const [chunks, headers = {}] = pages[q.url] ?? [[""]];
    s.writeHead(chunks[0] ? 200 : 404, { "Content-Type": "text/html; charset=utf-8", ...headers });
    for (const c of chunks) { s.write(c); await sleep(150); } // separate network reads
    s.end();
}).listen(18744, "127.0.0.1");

async function connect(url) {
    const ws = new WebSocket(url);
    await new Promise((r, j) => { ws.addEventListener("open", r); ws.addEventListener("error", j); });
    let id = 0;
    return (method, params = {}) => new Promise(res => {
        const my = ++id;
        ws.addEventListener("message", function h(e) {
            const m = JSON.parse(e.data);
            if (m.id === my) { ws.removeEventListener("message", h); res(m.result); }
        });
        ws.send(JSON.stringify({ id: my, method, params }));
    });
}
const list = async () => (await fetch(`http://127.0.0.1:${port}/json`)).json();
const page = (await list()).find(t => t.type === "page");
const send = await connect(page.webSocketDebuggerUrl);
const results = {};
for (const path of Object.keys(pages)) {
    // localhost under a file:// page is cross-site: an out-of-process frame
    await send("Runtime.evaluate", { expression: `(() => { const f = document.createElement("iframe");
        f.src = "http://127.0.0.1:18744${path}"; document.body.appendChild(f); })()` });
    let t;
    for (let i = 0; i < 40 && !t; i++) {
        await sleep(250);
        t = (await list()).find(x => x.type === "iframe" && x.url.endsWith(path));
    }
    if (!t) { results[path] = "no frame target"; continue; }
    await sleep(1500);
    const fs = await connect(t.webSocketDebuggerUrl);
    const r = await fs("Runtime.evaluate", { returnByValue: true, expression: `({
        text: document.getElementById("t")?.textContent,
        injected: document.documentElement.outerHTML.includes("corvidAdblock"),
        sheet: document.adoptedStyleSheets.length,
        ran: document.getElementById("t")?.dataset.ran ?? null,
        pageRan: window.pageRan ?? null,
        scriptlet: window.corvidAdblockTest ?? null,
        bytes: document.documentElement.outerHTML.length,
    })` });
    results[path] = r?.result?.value;
}
console.log(JSON.stringify(results, null, 1));
server.close();
process.exit(0);
