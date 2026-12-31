#!/usr/bin/env bash
# Checks the .deb in /out on a machine that has nothing else (build-linux-debs.sh
# runs this in a clean image of its suite): it installs, and what it depends on,
# without what it only recommends, is every library the app links and every one
# the crates under its window load by name at run time, which dpkg-shlibdeps
# ($auto) cannot see. Both kinds have their names in the binary.
set -euxo pipefail
export DEBIAN_FRONTEND=noninteractive

apt-get update
apt-get install -y --no-install-recommends /out/*.deb
app=/usr/bin/ownplayer-desktop
ldconfig -p | awk '{ print $1 }' | sort -u > /installed
grep -aoE 'lib[A-Za-z0-9_+-]+\.so\.[0-9]+' "$app" | sort -u > /named
grep -qx libX11.so.6 /named
missing="$(comm -13 /installed /named)"
if [ -n "$missing" ]; then
    echo "the package depends on nothing that brings:" $missing >&2
    exit 1
fi
dpkg-deb --field /out/*.deb
