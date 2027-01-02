#!/usr/bin/env bash
# Builds the Arch package from this checkout in an `archlinux:base-devel` container, the way
# `makepkg` builds a release: dependencies from Arch's repositories, the tests in `check()`,
# `namcap` over the result, then the package installed and a session run with it.
#
#   packaging/arch/test.sh                           # needs podman or docker
#   CONTAINER_ENGINE=docker packaging/arch/test.sh
#
# The package and the logs are left in target/arch/.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(git -C "$here" rev-parse --show-toplevel)"
out="$root/target/arch"
image="${ISKRA_ARCH_IMAGE:-docker.io/library/archlinux:base-devel}"

engine="${CONTAINER_ENGINE:-}"
if [ -z "$engine" ]; then
  for candidate in podman docker; do
    if command -v "$candidate" >/dev/null; then
      engine="$candidate"
      break
    fi
  done
fi
if [ -z "$engine" ]; then
  echo "packaging/arch/test.sh: needs podman or docker" >&2
  exit 1
fi

# A release bumps both. A package named after another version than the one it holds would only
# show at the tag.
pkgver="$(sed -n 's/^pkgver=//p' "$here/PKGBUILD")"
version="$(sed -n '/^\[workspace\.package\]/,/^$/s/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml")"
if [ -z "$pkgver" ] || [ "$pkgver" != "$version" ]; then
  echo "packaging/arch/PKGBUILD has pkgver=$pkgver, Cargo.toml has version $version" >&2
  exit 1
fi

work="$(mktemp -d)"
container=""
cleanup() {
  if [ -n "$container" ]; then
    "$engine" rm -f "$container" >/dev/null
  fi
  rm -rf "$work"
}
trap cleanup EXIT

# The checkout as it is, with what is not committed yet, under the name `makepkg` takes in place
# of the download. A second index keeps the real one as it was.
tree="$(
  cd "$root"
  export GIT_INDEX_FILE="$work/index"
  git read-tree HEAD
  git add -A
  git write-tree
)"
git -C "$root" archive --format=tar.gz --prefix="iskra-$pkgver/" \
  -o "$work/iskra-$pkgver.tar.gz" "$tree"

# Files are copied in and out: a directory mounted from here would be written by the container's
# users, which a rootless engine maps to ids that cannot be removed from outside.
container="$("$engine" run -d --stop-signal SIGKILL "$image" sleep infinity)"
"$engine" exec "$container" mkdir /build
"$engine" cp "$here/PKGBUILD" "$container:/build/PKGBUILD"
"$engine" cp "$here/container-build.sh" "$container:/build/container-build.sh"
"$engine" cp "$work/iskra-$pkgver.tar.gz" "$container:/build/iskra-$pkgver.tar.gz"

mkdir -p "$out"
rm -f "$out"/*.pkg.tar.zst
status=0
"$engine" exec "$container" bash /build/container-build.sh 2>&1 | tee "$out/build.log" || status=$?
"$engine" cp "$container:/build/out/." "$out/" 2>/dev/null || true

if [ "$status" -ne 0 ]; then
  echo "packaging/arch/test.sh: failed, see $out/build.log" >&2
  exit "$status"
fi
echo "packaging/arch/test.sh: the package is in $out"
