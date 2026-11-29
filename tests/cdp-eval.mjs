// Evaluate JS in corvid's Discord page over CDP and print the JSON result.
// corvid must run with --remote-debugging-port=PORT.
//   node tests/cdp-eval.mjs PORT 'expression'      (or - to read stdin)
// The expression may be async (awaited). Read-only use is up to the caller.
const [port, arg] = process.argv.slice(2);
const expr = arg === "-" ? await new Promise(r => { let s = ""; process.stdin.on("data", d => s += d).on("end", () => r(s)); }) : arg;
const targets = await (await fetch(`http://127.0.0.1:${port}/json`)).json();
const page = targets.find(t => t.type === "page" && /^https:\/\/(ptb\.|canary\.)?discord\.com/.test(t.url));
if (!page) { console.error("no discord page"); process.exit(1); }
const ws = new WebSocket(page.webSocketDebuggerUrl);
await new Promise(r => ws.addEventListener("open", r));
ws.send(JSON.stringify({ id: 1, method: "Runtime.evaluate", params: { expression: `(async () => { ${expr} })()`, awaitPromise: true, returnByValue: true } }));
ws.addEventListener("message", e => {
    const m = JSON.parse(e.data);
    if (m.id !== 1) return;
    const r = m.result;
    if (r?.exceptionDetails) console.log("EXCEPTION", r.exceptionDetails.exception?.description ?? r.exceptionDetails.text);
    else console.log(JSON.stringify(r?.result?.value, null, 1));
    process.exit(0);
});
