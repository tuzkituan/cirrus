#!/usr/bin/env bash
# Installs Cirrus for the current user, building it first when run from the
# repo: binary, launcher entry and icon. Needs rclone (sudo pacman -S rclone).
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
bin=${PREFIX:-$HOME/.local}/bin
share=${XDG_DATA_HOME:-$HOME/.local/share}
app_id=io.github.tuzkituan.cirrus

# From a release tarball the binary is prebuilt; from the repo, build it.
if [ -x "$root/bin/cirrus" ]; then
  built=$root/bin
else
  cargo build --release --manifest-path "$root/Cargo.toml" -p cirrus
  built=$root/target/release
fi
install -Dm755 "$built/cirrus" "$bin/cirrus"
install -Dm644 "$root/assets/$app_id.svg" "$share/icons/hicolor/scalable/apps/$app_id.svg"
# GTK only rescans a theme when its top folder changes.
touch "$share/icons/hicolor"
sed "s|^Exec=cirrus|Exec=$bin/cirrus|" "$root/packaging/$app_id.desktop" |
  install -Dm644 /dev/stdin "$share/applications/$app_id.desktop"

echo "installed cirrus to $bin"
