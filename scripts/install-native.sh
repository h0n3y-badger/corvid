#!/bin/bash
# Install corvid-native (the GPUI client) for the current user, next to the
# CEF client (scripts/install.sh) without touching it:
#   ~/.local/opt/corvid-native/              binary + licenses
#   ~/.local/bin/corvid-native               symlink
#   ~/.local/share/applications/corvid-native.desktop
#
# Env override: PREFIX (default ~/.local/opt/corvid-native).
# Files are only ever copied over; nothing is deleted. The previously
# installed binary is kept as corvid-native.prev.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
prefix=${PREFIX:-$HOME/.local/opt/corvid-native}
bindir=$HOME/.local/bin
appdir=$HOME/.local/share/applications

echo "== tests + release build"
cargo test -q -p corvid-discord -p corvid-voice -p corvid-native --manifest-path "$repo/Cargo.toml"
cargo build --release -p corvid-native --manifest-path "$repo/Cargo.toml"

echo "== installing to $prefix"
install -d "$prefix" "$prefix/LICENSES"
if [[ -f $prefix/corvid-native ]] && ! cmp -s "$repo/target/release/corvid-native" "$prefix/corvid-native"; then
    install -m 755 "$prefix/corvid-native" "$prefix/corvid-native.prev"
fi
install -m 755 "$repo/target/release/corvid-native" "$prefix/corvid-native"
install -m 644 "$repo/LICENSE" "$prefix/LICENSE"
install -m 644 "$repo"/LICENSES/* "$prefix/LICENSES/"

echo "== launcher"
install -d "$bindir" "$appdir"
ln -sfn "$prefix/corvid-native" "$bindir/corvid-native"
cat >| "$appdir/corvid-native.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=corvid (native)
GenericName=Discord client
Comment=Native Discord client (GPUI, no Chromium)
Exec=$prefix/corvid-native
Icon=internet-chat
Terminal=false
Categories=Network;InstantMessaging;Chat;
StartupWMClass=corvid-native
DESKTOP
command -v desktop-file-validate >/dev/null && desktop-file-validate "$appdir/corvid-native.desktop"
command -v update-desktop-database >/dev/null && update-desktop-database "$appdir" || true

# Some launchers (e.g. tux) only read /usr/share/applications. That needs
# root, so print the command instead of running it.
sys_entry=/usr/share/applications/corvid-native.desktop
if ! cmp -s "$appdir/corvid-native.desktop" "$sys_entry"; then
    echo "!! launchers that only read /usr/share/applications (tux) need:"
    echo "   doas install -m 644 $appdir/corvid-native.desktop $sys_entry"
fi
[[ $(ldconfig -p 2>/dev/null) == *libmpv.so.2* ]] || echo "note: libmpv not found: inline video playback needs it at runtime"
command -v yt-dlp >/dev/null || echo "note: yt-dlp not found: YouTube/Twitch/Vimeo embeds need it at runtime"
echo "== done: $(du -sh "$prefix" | cut -f1) in $prefix"
