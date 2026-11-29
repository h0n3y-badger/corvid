#!/bin/bash
# Fetch uBlock Origin's latest release and write corvid's adblock resources
# (uBO scriptlets + redirect stand-ins) to OUT.
#   scripts/ublock-resources.sh OUT.json
# Honours the usual https_proxy env var, like curl.
set -euo pipefail
out=$1
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
# The small temp dir (uBO tarball + source) is left in $TMPDIR; nothing is deleted.

tag=$(curl -fsSL https://api.github.com/repos/gorhill/uBlock/releases/latest | grep -m1 '"tag_name"' | cut -d'"' -f4)
[[ $tag =~ ^[0-9][0-9.a-z]*$ ]] || { echo "bad uBO release tag '$tag'" >&2; exit 1; }
curl -fsSL -o "$work/ubo.tgz" "https://github.com/gorhill/uBlock/archive/refs/tags/$tag.tar.gz"
mkdir "$work/src"
tar -xzf "$work/ubo.tgz" -C "$work/src" --strip-components=1
# Run from outside the extracted tree; the converter only imports uBO's
# resource modules by path.
(cd "$here" && node ./ublock-resources.mjs "$work/src" "$work/resources.json")
install -m 644 "$work/resources.json" "$out"
echo "uBO $tag -> $out"
