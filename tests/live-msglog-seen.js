// MessageLogger: only messages that rendered reach the seen cache. Read-only:
// opens the "test" text channel of the one server you own with "test" in its
// name, watches gateway traffic for a while and checks that live messages from
// other channels never went to `msglog.seen`.
//   CORVID_JS_DIR=$PWD/js corvid --smoke-js=tests/live-msglog-seen.js
const k = Object.getOwnPropertyNames(window).find(n => n.startsWith("__cv"));
const c = window[k], wp = c.webpack;
const sleep = ms => new Promise(r => setTimeout(r, ms));
const t0 = performance.now();
while (!document.querySelector('[data-list-id="guildsnav"]') && performance.now() - t0 < 30000) await sleep(100);
await sleep(2000);
const ML = c.plugins.MessageLogger;
const me = c.stores.UserStore.getCurrentUser();
const mine = Object.values(c.stores.GuildStore.getGuilds()).filter(g => g.ownerId === me.id && /test/i.test(g.name));
if (mine.length !== 1) return JSON.stringify({ error: "need exactly one server you own with \"test\" in its name" });
const guild = mine[0];
const ch = c.stores.GuildChannelStore.getChannels(guild.id).SELECTABLE.map(x => x.channel).find(x => /test/i.test(x.name) && x.type === 0);
if (!ch) return JSON.stringify({ error: "no test text channel" });

const seen = [], pages = [], creates = new Map();
const host = ML.host;
ML.host = function (cmd, args) {
    if (cmd === "seen") for (const m of args.messages) seen.push({ id: m.id, ch: m.channel_id });
    if (cmd === "page") pages.push({ ch: args.channelId, n: args.messages.length, record: args.record });
    return host.call(this, cmd, args);
};
const onCreate = a => { if (!a.optimistic) creates.set(a.message?.id, a.channelId); };
c.flux.subscribe("MESSAGE_CREATE", onCreate);

const navMod = wp.findModuleByCode("transitionTo - Transitioning to");
const go = navMod && Object.values(navMod).find(f => typeof f === "function" && String(f).includes("Transitioning to"));
if (!go) return JSON.stringify({ error: "router transitionTo not found" });
go(`/channels/${guild.id}/${ch.id}`);
await sleep(60000);  // let gateway traffic from other channels come in

// Synthetic messages, dispatched locally only (nothing reaches Discord):
// A in the open test channel (renders → seen; its delete is logged), B in a
// channel the store hasn't loaded (never seen; its delete is not logged).
const deletes = [];
const host2 = ML.host;
ML.host = function (cmd, args) {
    if (cmd === "delete") for (const it of args.items) deletes.push(it.id);
    return host2.call(this, cmd, args);
};
const sf = n => String(((BigInt(Date.now()) - 1420070400000n) << 22n) + BigInt(n));
const author = { id: me.id, username: me.username, global_name: me.globalName ?? null, avatar: me.avatar, discriminator: me.discriminator ?? "0", bot: false };
const fake = (id, channel_id, content) => ({ id, channel_id, guild_id: guild.id, content, author, timestamp: new Date().toISOString(), edited_timestamp: null, flags: 0, type: 0, attachments: [], embeds: [], mentions: [], mention_roles: [], mention_everyone: false, tts: false, pinned: false });
const A = sf(1), B = sf(2), otherCh = "1000000000000000001";
c.flux.dispatch({ type: "MESSAGE_CREATE", channelId: ch.id, message: fake(A, ch.id, "msglog seen test A (local only)"), optimistic: false });
c.flux.dispatch({ type: "MESSAGE_CREATE", channelId: otherCh, message: fake(B, otherCh, "msglog seen test B (local only)"), optimistic: false });
await sleep(2500);
const aRendered = !!document.getElementById(`chat-messages-${ch.id}-${A}`);
ML.flushSeen();
await sleep(300);
c.flux.dispatch({ type: "MESSAGE_DELETE", id: A, channelId: ch.id });
c.flux.dispatch({ type: "MESSAGE_DELETE", id: B, channelId: otherCh });
await sleep(1500);
const synthetic = {
    aRendered,
    aSeen: seen.some(s => s.id === A),
    bSeen: seen.some(s => s.id === B),
    aDeleteLogged: deletes.includes(A),
    bDeleteLogged: deletes.includes(B),
};
// Clean up: out of the store, the log and the seen cache.
c.flux.dispatch({ type: "MESSAGE_DELETE", id: A, channelId: ch.id, corvidRemove: true });
await host("remove", { channelId: ch.id, id: A });
await host("forget", { channelId: ch.id, ids: [A] });
synthetic.cleanedUp = (await host("lookup", { channelId: ch.id, ids: [A] }))?.length === 0 && !document.getElementById(`chat-messages-${ch.id}-${A}`);

ML.flushSeen();
c.flux.unsubscribe("MESSAGE_CREATE", onCreate);
ML.host = host;

const selected = c.stores.SelectedChannelStore.getChannelId();
const rendered = new Set([...document.querySelectorAll('[id^="chat-messages-"]')].map(e => e.id.split("-").pop()));
const byCh = {};
for (const s of seen) byCh[s.ch] = (byCh[s.ch] ?? 0) + 1;
const otherCreates = [...creates].filter(([id, cid]) => cid !== selected && id !== B);
const leaked = otherCreates.filter(([id]) => seen.some(s => s.id === id));
// Logged deletes have no fresh copy to send; only live rows must be in `seen`.
const testRows = c.stores.MessageStore.getMessages(ch.id).toArray().filter(m => !m.corvidLog?.deleted).map(m => m.id).filter(id => rendered.has(id));
const testSeen = new Set(seen.filter(s => s.ch === ch.id).map(s => s.id));
return JSON.stringify({
    selectedIsTest: selected === ch.id,
    getMessagesReady: c.stores.MessageStore.getMessages(ch.id)?.ready,
    pages,
    seenByChannel: byCh,
    liveCreatesOtherChannels: otherCreates.length,
    otherChannelsWithCreates: new Set(otherCreates.map(([, cid]) => cid)).size,
    leakedToSeen: leaked.length,
    renderedTestRows: testRows.length,
    renderedTestRowsSeen: testRows.filter(id => testSeen.has(id)).length,
    synthetic,
    pass: selected === ch.id && leaked.length === 0 && Object.keys(byCh).every(x => x === ch.id) && testRows.every(id => testSeen.has(id))
        && synthetic.aRendered && synthetic.aSeen && !synthetic.bSeen && synthetic.aDeleteLogged && !synthetic.bDeleteLogged && synthetic.cleanedUp,
});
