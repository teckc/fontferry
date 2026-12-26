#!/usr/bin/env bash
# Run only on a fresh hosted runner. Use the system package managers, not
# archive extraction, to test dependencies, version ordering and removal.
set -euo pipefail
[[ ${RUNNER_ENVIRONMENT:-} == github-hosted && ${RUNNER_OS:-} == Linux ]]
bundles=$(realpath "$1")
tmp=$(mktemp -d)
base=https://github.com/teckc/fontferry/releases/download/v0.2.0-alpha.8
case "$2" in
  deb)
    deb=("$bundles"/deb/*.deb)
    [[ ${#deb[@]} == 1 && -s ${deb[0]} ]]
    curl -fsSL --retry 3 "$base/FontFerry_0.2.0-alpha.8_amd64.deb" -o "$tmp/old.deb"
    echo "66dfa7c98bd0127d3248c2c4314f40201117c67abc56e53fc87bd0595729e215  $tmp/old.deb" | sha256sum -c -
    version=$(dpkg-deb -f "${deb[0]}" Version)
    dpkg --compare-versions "$version" gt "$(dpkg-deb -f "$tmp/old.deb" Version)"
    dpkg --compare-versions "$version" gt 0.2.0-rc.3
    export XDG_DATA_HOME="$tmp/data" XDG_CONFIG_HOME="$tmp/config" XDG_CACHE_HOME="$tmp/cache"
    sudo dpkg -i "$tmp/old.deb"
    /usr/bin/fontferry doctor
    sudo dpkg -i "${deb[0]}"
    test "$(dpkg-query -W -f='${Version}' font-ferry)" = "$version"
    /usr/bin/fontferry doctor
    sudo dpkg -r font-ferry
    test ! -e /usr/bin/fontferry
    test -f "$tmp/data/fontferry/fontferry.db"
    echo "PASS Ubuntu: alpha.8 -> $version, uninstalled with ledger retained"
    ;;
  rpm)
    rpm=("$bundles"/rpm/*.rpm)
    [[ ${#rpm[@]} == 1 && -s ${rpm[0]} ]]
    curl -fsSL --retry 3 "$base/FontFerry-0.2.0-alpha.8-1.x86_64.rpm" -o "$tmp/old.rpm"
    echo "f25d2b62c6e1127b78a73c33b743951771514734cb9c160144110fdb9142acb6  $tmp/old.rpm" | sha256sum -c -
    cp "${rpm[0]}" "$tmp/new.rpm"
    docker run --rm -i -v "$tmp:/bundles:ro" fedora:44 bash -eu -o pipefail <<'FEDORA'
export XDG_DATA_HOME=/tmp/data
dnf -y --setopt=install_weak_deps=False install /bundles/old.rpm
/usr/bin/fontferry doctor
dnf -y upgrade /bundles/new.rpm
test "$(rpm -q font-ferry)" = "$(rpm -qp /bundles/new.rpm)"
/usr/bin/fontferry doctor
rpm -e font-ferry
test ! -e /usr/bin/fontferry
test -f /tmp/data/fontferry/fontferry.db
echo "PASS Fedora: alpha.8 upgraded, uninstalled with ledger retained"
FEDORA
    ;;
  *) exit 2 ;;
esac
