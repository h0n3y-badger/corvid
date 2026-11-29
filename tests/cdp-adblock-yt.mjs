// Ad blocker, live: a YouTube embed framed by a discord.com page (as Discord
// embeds it), inspected over CDP. corvid must run with
// --remote-debugging-port=PORT on a discord.com page (login page is fine):
//   node tests/cdp-adblock-yt.mjs PORT VIDEO_ID [seconds]
// Prints JSON: whether corvid's uBO injection ran in the embed, the ad keys
// left in the player response, and whether the player ever showed an ad.
const [port, video = "dQw4w9WgXcQ", secs = "25"] = process.argv.slice(2);
const sleep = ms => new Promise(r => setTimeout(r, ms));

async function connect(url) {
    const ws = new WebSocket(url);
    await new Promise((r, j) => { ws.addEventListener("open", r); ws.addEventListener("error", j); });
    let id = 0;
    const send = (method, params = {}, sessionId) => new Promise(res => {
        const my = ++id;
        ws.addEventListener("message", function h(e) {
            const m = JSON.parse(e.data);
            if (m.id === my) { ws.removeEventListener("message", h); res(m.result ?? { error: m.error }); }
        });
        ws.send(JSON.stringify({ id: my, method, params, sessionId }));
    });
    return { ws, send };
}

const targets = await (await fetch(`http://127.0.0.1:${port}/json`)).json();
const page = targets.find(t => t.type === "page" && t.url.startsWith("https://discord.com"));
if (!page) { console.error("no discord page"); process.exit(1); }
const p = await connect(page.webSocketDebuggerUrl);
await p.send("Runtime.evaluate", { expression: `(() => {
    const f = document.createElement("iframe");
    f.id = "cv-yt"; f.width = 640; f.height = 360;
    f.allow = "autoplay; fullscreen";
    f.src = "https://www.youtube.com/embed/${video}?autoplay=1&auto_play=1&mute=1";
    f.style = "position:fixed;top:0;left:0;z-index:99999";
    document.body.appendChild(f);
})()` });

// The embed is an out-of-process iframe: find its target.
let frame;
for (let i = 0; i < 40 && !frame; i++) {
    await sleep(250);
    const ts = await (await fetch(`http://127.0.0.1:${port}/json`)).json();
    frame = ts.find(t => t.type === "iframe" && t.url.includes(`youtube.com/embed/${video}`));
}
if (!frame) { console.error("embed iframe target not found"); process.exit(1); }
const f = await connect(frame.webSocketDebuggerUrl);
const ev = async expr => (await f.send("Runtime.evaluate", { expression: expr, returnByValue: true, awaitPromise: true })).result?.value;

// Sample the player: did it ever show an ad?
const probe = `(() => {
    const mp = document.getElementById("movie_player");
    const r = mp?.getPlayerResponse?.() ?? null;
    return {
        injected: document.documentElement.outerHTML.includes("corvidAdblock"),
        player: !!mp,
        adShowing: !!mp?.classList.contains("ad-showing") || !!document.querySelector(".ad-showing, .ytp-ad-player-overlay, .ytp-ad-module *"),
        state: mp?.getPlayerState?.(),
        time: mp?.getCurrentTime?.(),
        title: r?.videoDetails?.title,
        adKeys: r ? ["adPlacements", "playerAds", "adSlots", "adBreakHeartbeatParams"].filter(k => k in r) : null,
        playability: r?.playabilityStatus?.status,
        cookies: document.cookie.split(";").filter(Boolean).map(c => c.split("=")[0].trim()),
    };
})()`;
const samples = [];
for (let i = 0; i < Number(secs) * 2; i++) {
    await sleep(500);
    // Start playback once the player exists (autoplay can be refused).
    await ev(`document.getElementById("movie_player")?.getPlayerState?.() === 5 || document.getElementById("movie_player")?.getPlayerState?.() === -1 ? document.getElementById("movie_player").playVideo() : 0`);
    samples.push(await ev(probe));
}
// Cookies the browser stored for YouTube/Google (HttpOnly ones included):
// none while third-party cookies are blocked.
const bws = (await (await fetch(`http://127.0.0.1:${port}/json/version`)).json()).webSocketDebuggerUrl;
const b = await connect(bws);
const jar = (await b.send("Storage.getCookies")).cookies ?? [];
const thirdParty = jar.filter(c => /youtube\.com|google\.com|doubleclick\.net|ytimg\.com/.test(c.domain)).map(c => c.domain + ":" + c.name + (c.partitionKey ? "@" + (c.partitionKey.topLevelSite ?? JSON.stringify(c.partitionKey)) : ""));
const last = samples.at(-1) ?? {};
console.log(JSON.stringify({
    video,
    injected: last.injected,
    title: last.title,
    playability: last.playability,
    adKeys: last.adKeys,
    everAdShowing: samples.some(s => s?.adShowing),
    played: samples.some(s => s?.time > 1),
    finalTime: last.time,
    // third-party cookies are blocked: the framed YouTube page sees none
    cookies: last.cookies,
    cookieJar: thirdParty,
}));
process.exit(0);
