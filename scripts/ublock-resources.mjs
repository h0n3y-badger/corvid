#!/usr/bin/env node
// Converts uBlock Origin's scriptlets and redirect resources into the
// resources.json format of Brave's adblock-rust (what corvid's blocker loads).
//
//   node scripts/ublock-resources.mjs <uBlock source dir> <out.json>
//
// The uBO source is a release tarball of https://github.com/gorhill/uBlock
// (GPL-3.0); the output is data corvid reads at runtime, not linked code.
// SPDX-License-Identifier: MIT
import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const [src, out] = process.argv.slice(2);
if (!src || !out) {
    console.error('usage: ublock-resources.mjs <uBlock source dir> <out.json>');
    process.exit(2);
}
const res = path.resolve(src, 'src/js/resources/scriptlets.js');
const { builtinScriptlets } = await import(pathToFileURL(res).href);
const redirects = (await import(pathToFileURL(path.resolve(src, 'src/js/redirect-resources.js')).href)).default;

const b64 = s => Buffer.from(s).toString('base64');
// adblock-rust's PermissionMask: uBO's "trusted" scriptlets need bit 0,
// which corvid grants only to uBO's own lists.
const TRUSTED = 1;

const resources = [];
const names = new Set();
for (const s of builtinScriptlets) {
    if (names.has(s.name)) continue;
    names.add(s.name);
    const r = {
        name: s.name,
        aliases: s.aliases ?? [],
        kind: { mime: s.name.endsWith('.fn') ? 'fn/javascript' : 'application/javascript' },
        content: b64(s.fn.toString()),
    };
    if (s.dependencies?.length) r.dependencies = s.dependencies;
    if (s.requiresTrust) r.permission = TRUSTED;
    resources.push(r);
}

const MIME = {
    '.js': 'application/javascript', '.gif': 'image/gif', '.png': 'image/png',
    '.html': 'text/html', '.txt': 'text/plain', '.mp3': 'audio/mp3', '.mp4': 'video/mp4',
    '.xml': 'text/xml', '.json': 'application/json', '.css': 'text/css',
};
const war = path.resolve(src, 'src/web_accessible_resources');
for (const [name, details] of redirects) {
    const mime = MIME[path.extname(name)];
    const file = path.join(war, name);
    if (!mime || !fs.existsSync(file) || names.has(name)) continue;
    names.add(name);
    const aliases = details.alias ? [].concat(details.alias) : [];
    resources.push({ name, aliases, kind: { mime }, content: fs.readFileSync(file).toString('base64') });
}

fs.writeFileSync(out, JSON.stringify(resources));
console.log(`${resources.length} resources (${builtinScriptlets.length} scriptlets) -> ${out}`);
