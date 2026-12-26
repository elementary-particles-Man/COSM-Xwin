#!/usr/bin/env bash
set -euo pipefail

purge_config=0
skip_systemd=0
for arg in "$@"; do
  case "$arg" in
    --purge-config) purge_config=1 ;;
    --skip-systemd) skip_systemd=1 ;;
    -h|--help)
      echo "usage: uninstall-user.sh [--purge-config] [--skip-systemd]"
      exit 0
      ;;
    *)
      echo "unknown option: $arg" >&2
      exit 1
      ;;
  esac
done

prefix="${TUFF_XWIN_PREFIX:-$HOME/.local/share/tuff-xwin}"
bin_dir="$prefix/bin"
user_bin_dir="$HOME/.local/bin"
config_dir="$HOME/.config/tuff-xwin"
unit_dir="$HOME/.config/systemd/user"

if [[ "$skip_systemd" -eq 0 ]] && command -v systemctl >/dev/null 2>&1; then
  systemctl --user stop tuff-xwin.target 2>/dev/null || true
  systemctl --user disable tuff-xwin.target 2>/dev/null || true
fi

for bin in compd displayd lockd sessiond watchdog waylandd x11bridge xwin-screenshot; do
  rm -f "$bin_dir/$bin"
done
rmdir "$bin_dir" 2>/dev/null || true
rmdir "$prefix" 2>/dev/null || true

for helper in \
  tuff-xwin-start \
  tuff-xwin-stop \
  tuff-xwin-recover \
  tuff-xwin-autostart \
  tuff-xwin-login-session \
  tuff-xwin-select-profile \
  tuff-xwin-current-session \
  tuff-xwin-distro-socket; do
  rm -f "$user_bin_dir/$helper"
done

rm -f "$unit_dir/tuff-xwin.target"
rm -f "$unit_dir"/tuff-xwin-*.service

if [[ "$purge_config" -eq 1 ]]; then
  rm -f "$config_dir/session.env"
  rmdir "$config_dir" 2>/dev/null || true
fi

if [[ "$skip_systemd" -eq 0 ]] && command -v systemctl >/dev/null 2>&1; then
  systemctl --user daemon-reload 2>/dev/null || true
fi

echo "Uninstalled TUFF-Xwin from $prefix"
if [[ "$purge_config" -eq 1 ]]; then
  echo "Removed session configuration: $config_dir/session.env"
else
  echo "Preserved configuration directory: $config_dir (pass --purge-config to remove session.env)"
fi
