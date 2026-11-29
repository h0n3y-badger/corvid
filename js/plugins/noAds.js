// noAds: Discord's own advertising out of the client: Quests (and their
// ad decisions), Orbs, the Nitro/Shop/Quests entries, Nitro and boost
// upsells, promo banners, nag bars, trial/discount offers.
//
// Layers, each of which works without the others:
// - The host answers the ad endpoints locally with empty answers (setting
//   host.blockPromotions; see corvid-core privacy::promo_reply), so the
//   stores are simply empty: no quests, no offer, 0 promotions.
// - Dismissible content: Discord gates its banners, tooltips, coach marks and
//   upsell modals behind one "should this show" check. Every entry whose name
//   says it's promotional (Nitro/premium, boosts, quests, drops, shop,
//   collectibles, trials/offers, referrals, …) is reported as dismissed.
// - Flux: quest/promotion/offer results and promo notices are emptied or
//   dropped on the way in, in case the network answer gets through.
// - CSS for the fixed entry points (DM list Nitro/Shop/Quests, gift button,
//   Nitro/Server Boost settings pages, Orbs menu row) and upsell components.
// SPDX-License-Identifier: MIT

// Dismissible content names treated as promotional.
const PROMO_DC = /PREMIUM|NITRO|QUEST|PROMO|UPSELL|SHOP|COLLECTIBLE|GIFT|BOOST|ORB|TRIAL|OFFER|MARKETING|REFERRAL|PERK|DROPS|BOGO|DISCOUNT|STOREFRONT|ANNIVERSARY|SUBSCRIPTION|WISHLIST|BLACK_FRIDAY|HOLIDAY_SALE|SALE_/;

// Notice-bar types that are ads (billing warnings for subscribers stay).
const PROMO_NOTICE = /OUTBOUND_PROMOTION|TRIAL_ENDING|DISCOUNT_ENDING|PERK_UPSELL|OFF_PLATFORM_PREMIUM_PERK|PREMIUM_REACTIVATE|PREMIUM_UNCANCEL|PREMIUM_PROMO|QUEST|DROPS|UPSELL|OFFER/;

// CSS-module class names (before the _hash) of pure promo components.
// Wrappers that also hold real content (withUpsell, containerWithUpsell,
// charCountUpsellShowing, …) are deliberately not here.
const PROMO_CLASSES = [
    // Nitro/boost upsells
    "upsell", "upsellBanner", "upsellBar", "upsellContainer", "upsellContainerFloating", "upsellContainerInline",
    "upsellRibbonContainer", "upsellRefreshCard", "upsellsContainer", "floatingUpsell", "floatingNitroUpsell",
    "inlineUpsell", "bannerUpsell", "boostUpsell", "premiumUpsell", "nitroUpsell", "nitroUpsellContainer",
    "nitroUpsellBannerOverlay", "nitroPreviewUpsell", "premiumGroupUpsellWrapper", "reverseTrialUpsellContainer",
    "tryOutUpsellContainer", "roleStyleUpsell", "guildProfileUpsell", "badgesUpsellContainer", "adminUpsell",
    "backgroundCustomInlineUpsell", "burstReactionTooltipUpsellCta", "footerUpsellRow", "messageLengthUpsellContainer",
    "orbWalletNitroUpsellCard", "tooltipPremiumFooterContainer", "premiumOfferUnackedBadge", "premiumTrialBadge",
    "wishlistButton", "emptyGuildUpsell",
    // Quests
    "questEmbedCard", "questsEmbed", "shelfCardQuest", "questChannelCallHeaderWrapper", "questBarPreviewWrapper",
    "questPromoContent", "videoQuestPreviewCont",
    // Orbs, promotions, offers
    "orbsPill", "smallOrbContainer", "orbsBackRewardBanner", "offerNoticeContainer", "offerNoticeContainerShared",
    "offerNoticeOneLineContainer", "promotionBannerContainer", "promotionalNoticeContainer",
    "compactGiftPromotionBannerContainer", "mainPromotionCardContainer", "promoCardContainer", "promotionTakeover",
    "bountyPromotedBadgeWrapper", "marketingBadgeTooltip", "sequencedOfferCarousel",
];

// Fixed entry points. Each subject sits in a tag/attribute bucket with a
// fixed-depth (or attribute) :has(), so they cost next to nothing per recalc.
const STATIC_CSS = `
/* DM list: Nitro, Shop, Quests */
li:has(> div > a[href="/store"]), li:has(> div > a[href="/shop"]), li:has(> div > a[href^="/quest-home"]),
li:has(> div > a[href^="/quests"]),
/* chat bar gift button (English label; the giftBoxIcon rule below is locale-free) */
div[aria-label="Send a gift"],
/* settings: Nitro and Server Boost pages (Billing/Subscriptions/Gift Inventory stay) */
li[data-settings-sidebar-item="nitro_panel"], li[data-settings-sidebar-item="premium_guild_subscriptions_panel"],
/* channel list: Server Boosts row; emoji picker: Nitro emoji showcase */
li:has(> div > div[aria-label="Server Boosts"]), [aria-label="View Nitro Emojis"] { display: none !important; }
`;

// The promo classes are hidden by their real hashed names (".upsellContainer_jFJVCQ"),
// read from Discord's CSS-module export objects as the modules load: class
// selectors are bucketed, so only elements carrying them are ever tested.
// (Matching "[class*=' upsellContainer_']" instead put ~116 selectors in
// the universal bucket, tested on every element at every restyle: measured
// +6% style time on channel switches.)
const PROMO_SET = new Set([...PROMO_CLASSES, "giftBoxIcon", "orbUserStatusMenuIconWrapper"]);
const hashed = new Map(); // base name -> Set of hashed class names
let cssTimer = 0;

function scanModule(e) {
    if (typeof e !== "object" || Object.getPrototypeOf(e) !== Object.prototype) return;
    let added = false;
    for (const k in e) {
        // CSS-module exports are plain string data properties. ES-module
        // exports are getters, which may throw (TDZ) if read too early.
        const d = Object.getOwnPropertyDescriptor(e, k);
        const v = d?.value;
        if (typeof v !== "string") return;
        for (const c of v.split(" ")) {
            const i = c.length - 7; // "<name>_<6-char hash>"; the hash may contain "_"
            if (i <= 0 || c.charCodeAt(i) !== 95) continue;
            const base = c.slice(0, i);
            if (!PROMO_SET.has(base)) continue;
            let s = hashed.get(base);
            if (!s) hashed.set(base, s = new Set());
            if (!s.has(c)) { s.add(c); added = true; }
        }
    }
    // A chunk's modules run in one task: batch them in a microtask, so the
    // sheet changes once per chunk and before anything new is painted.
    if (added && !cssTimer) { cssTimer = 1; queueMicrotask(applyCss); }
}

function buildCss() {
    const sel = base => [...(hashed.get(base) ?? [])].map(c => "." + CSS.escape(c));
    const hide = [];
    for (const base of PROMO_CLASSES) hide.push(...sel(base));
    // gift button / Orbs menu row: hide the ancestor, :has() keyed on one class
    for (const c of sel("giftBoxIcon")) hide.push(`[role="button"]:has(${c})`);
    for (const c of sel("orbUserStatusMenuIconWrapper")) hide.push(`li:has(> div > div > ${c})`);
    return STATIC_CSS + (hide.length ? hide.join(",\n") + " { display: none !important; }\n" : "");
}

function applyCss() {
    cssTimer = 0;
    corvid.css.set("plugin:NoAds", p.started && p.settings.store.css ? buildCss() : null);
}

const p = corvid.definePlugin({
    name: "NoAds",
    description: "Hide Discord's own ads: Quests, Orbs, Nitro/Shop entries, Nitro and boost upsells, promo banners, nag bars and trial offers.",
    enabledByDefault: true,
    settings: {
        dismissible: { type: "boolean", default: true, description: "Treat every promotional banner, tooltip and upsell popup as already dismissed.", restartNeeded: true },
        css: { type: "boolean", default: true, description: "Hide the Nitro/Shop/Quests entries, the gift button, Nitro settings pages and upsell components." },
    },
    patches: [{
        // The dismissible-content framework's one decision function:
        // z(content, state, default) -> should it show.
        find: 'case"time_recurring_guild":{let t=',
        replacement: {
            match: /z:function\((\i),(\i),(\i)\)\{/,
            replace: "$&if($self.hideDC($1?.content))return!1;",
        },
    }],

    _promoDC: new Set(),
    _dcOn: false,
    hideDC(content) {
        return this._dcOn && p.started && content != null && this._promoDC.has(content);
    },

    start() {
        this._dcOn = !!p.settings.store.dismissible; // restartNeeded: safe to cache
        // The enum loads with the module that calls hideDC (it's an import of
        // it); waitFor still never rescans on a miss if Discord renames it.
        corvid.webpack.waitFor(corvid.webpack.filters.byProps("NAGBAR_NOTICE_PREMIUM_PROMO"), E => {
            for (const [k, v] of Object.entries(E)) if (typeof v === "number" && PROMO_DC.test(k)) p._promoDC.add(v);
        });
        this._unhook ??= corvid.webpack.onModule(scanModule);
        applyCss();
        if (corvid.flux && !this._intercepting) {
            this._intercepting = true;
            corvid.flux.addInterceptor(a => p.started && p.intercept(a));
        }
    },

    stop() {
        corvid.css.set("plugin:NoAds", null);
    },

    onSettingChange(key) {
        if (key === "css" && p.started) applyCss();
    },

    // true = drop the action; otherwise it may be edited in place.
    intercept(a) {
        switch (a.type) {
            case "QUESTS_FETCH_CURRENT_QUESTS_SUCCESS":
                a.quests = []; a.excludedQuests = [];
                return false;
            case "QUESTS_FETCH_CLAIMED_QUESTS_SUCCESS":
                a.quests = [];
                return false;
            case "QUESTS_FETCH_QUEST_TO_DELIVER_SUCCESS":
            case "QUESTS_FETCH_QUEST_HOME_HERO_SUCCESS":
            case "QUESTS_ENROLL_SUCCESS":
                return true;
            case "QUESTS_FETCH_EARNED_QUEST_TO_DELIVER_SUCCESS":
                a.serverQuests = new Map([...(a.serverQuests?.keys?.() ?? [])].map(k => [k, null]));
                return false;
            case "ACTIVE_PROMOTIONS_FETCH_SUCCESS":
                a.promotions = [];
                return false;
            case "CLAIMED_OUTBOUND_PROMOTION_CODES_FETCH_SUCCESS":
                a.claimedOutboundPromotionCodes = [];
                return false;
            case "BILLING_USER_OFFER_FETCH_SUCCESS":
                a.userTrialOffer = null; a.userDiscountOffer = null; a.shouldTriggerOffer = false;
                return false;
            case "BILLING_PREMIUM_AFFINITY_FETCH_SUCCEEDED":
                a.res = [];
                return false;
            case "SURVEY_FETCHED":
                a.survey = null;
                return false;
            case "NOTICE_SHOW":
                return PROMO_NOTICE.test(String(a.notice?.type ?? ""));
            default:
                return false;
        }
    },
});
