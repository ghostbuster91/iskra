#!/usr/bin/env bash
# The part of `test.sh` that runs as root in the Arch container, with the PKGBUILD and the source
# tarball in /build. What it leaves in /build/out is copied out of the container.
set -euo pipefail

cd /build
mkdir out

pacman -Syu --noconfirm --needed namcap desktop-file-utils

# `makepkg` refuses to run as root, and installs the dependencies through sudo.
useradd --create-home builder
echo 'builder ALL=(ALL) NOPASSWD: ALL' >/etc/sudoers.d/builder
chown -R builder /build

sudo -u builder makepkg --syncdeps --noconfirm

# Not the `iskra-debug` package built next to it.
pkg="$(echo iskra-[0-9]*.pkg.tar.zst)"
cp "$pkg" out/

# A dependency the binaries link but the PKGBUILD does not name, or one it names for nothing.
namcap PKGBUILD "$pkg" | tee out/namcap.log
if grep -q ' E: ' out/namcap.log; then
  echo "namcap reports errors" >&2
  exit 1
fi

pacman -U --noconfirm "$pkg"
desktop-file-validate /usr/share/applications/iskra.desktop

# The installed binaries, with only what the package depends on: a daemon, a session in it, and
# what its program printed read back from the screen. No window starts the daemon here.
sudo -u builder bash -euo pipefail <<'EOF'
export XDG_RUNTIME_DIR="$(mktemp -d)"
cd "$HOME"
iskra --version
iskra-server --version
iskra-gui --version
iskra-server 2>server.log &
daemon=$!
trap 'kill "$daemon"; cat server.log' EXIT
for _ in $(seq 100); do
  if iskra list-sessions >/dev/null 2>&1; then
    break
  fi
  sleep 0.1
done
iskra new-session smoke --size 80x24 --hidden -- sh -c 'echo "arch says $((6 * 7))"; sleep 60'
iskra wait smoke:1 --screen-contains 'arch says 42' --timeout 30
iskra kill-session smoke
EOF
