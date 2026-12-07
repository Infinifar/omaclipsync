#!/usr/bin/env bash
set -euo pipefail

assets=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../assets" && pwd)
icon_id=io.github.infinifar.omaclipsync
data_dir=${XDG_DATA_HOME:-"$HOME/.local/share"}
config_dir="$HOME/.config/omarchy"
icons_dir="$data_dir/icons/hicolor"
legacy_icon="$icons_dir/scalable/apps/$icon_id.svg"

install_if_missing() {
  local source=$1 destination=$2
  if [[ -e $destination || -L $destination ]]; then
    if ! cmp -s -- "$source" "$destination"; then
      printf 'Keeping existing file: %s\n' "$destination"
    fi
    return
  fi
  install -Dm644 -- "$source" "$destination"
}

# Use a different icon size directory so Omarchy can own the scalable link.
install_if_missing "$assets/omaclipsync-icon-256.png" "$icons_dir/256x256/apps/$icon_id.png"
install_if_missing "$assets/$icon_id.desktop" "$data_dir/applications/$icon_id.desktop"
for set_name in papercraft arcade; do
  template="$icon_id.svg.tpl"
  install_if_missing "$assets/omarchy-icons/$set_name/$template" "$config_dir/icons/$set_name/$template"
done

if command -v omarchy-theme-set-icons >/dev/null 2>&1; then
  # The old installation instructions put this exact SVG where the link goes.
  if [[ -f $legacy_icon && ! -L $legacy_icon ]] && cmp -s -- "$assets/omaclipsync-icon.svg" "$legacy_icon"; then
    mv --backup=numbered -- "$legacy_icon" "$legacy_icon.omaclipsync-backup"
  fi
  OMARCHY_PATH="${OMARCHY_PATH:-/usr/share/omarchy}" omarchy-theme-set-icons
fi

printf 'Omaclipsync desktop launcher and icon templates are installed.\n'
