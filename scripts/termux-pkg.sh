#!/data/data/com.termux/files/usr/bin/sh
# Installs Termux packages ROTATING mirrors until one works.
#
#   sh scripts/termux-pkg.sh package1 package2 ...
#
# Why it exists: `pkg` picks a RANDOM mirror and mirrors fall out of
# sync often — two real failure modes seen in CI:
#   a) "File has unexpected size ... Mirror sync in progress?" (index
#      and .deb from different versions)  → apt update exits 100
#   b) "ncurses-ui-libs : Depends: ncurses (= X) but Y is to be
#      installed" → the main mirror itself, HALFWAY through a sync,
#      publishes an inconsistent index and the install blows up
# Same cure in both cases: try ANOTHER mirror (each one syncs at
# different times, there's always a consistent one).
set -u

PREFIX="${PREFIX:-/data/data/com.termux/files/usr}"

# Official mirrors (termux-tools list), in order: primary, Cloudflare
# CDN, and independent mirrors in different regions (the more spread
# out, the less likely that ALL of them are mid-sync).
MIRRORS="
https://packages.termux.dev/apt/termux-main
https://packages-cf.termux.dev/apt/termux-main
https://grimler.se/termux/termux-main
https://mirror.mwt.me/termux/main
https://ftp.fau.de/termux/termux-main
https://plug-mirror.rcac.purdue.edu/termux/termux-main
https://mirror.csclub.uwaterloo.ca/termux/termux-main
https://mirrors.tuna.tsinghua.edu.cn/termux/apt/termux-main
"

# Without chosen_mirrors `pkg`/apt honour sources.list as is (with it,
# pkg re-draws a random mirror every few hours and overwrites ours).
rm -f "$PREFIX/etc/termux/chosen_mirrors" 2>/dev/null || true

for m in $MIRRORS; do
    echo "==> trying mirror: $m"
    if ! echo "deb $m stable main" > "$PREFIX/etc/apt/sources.list" 2>/dev/null; then
        # No write permission (rare): at least try the current one.
        echo "    (can't write sources.list; using the mirror already configured)"
    fi
    if ! apt-get update -y; then
        echo "==> apt update failed with $m — next mirror"
        continue
    fi
    if apt-get install -y -o Dpkg::Options::=--force-confnew "$@"; then
        echo "==> OK: packages installed from $m"
        exit 0
    fi
    echo "==> install failed with $m (inconsistent index?) — next mirror"
done

echo "No Termux mirror worked right now. Retry in a few minutes" >&2
echo "or pick a mirror by hand with 'termux-change-repo'." >&2
exit 1
