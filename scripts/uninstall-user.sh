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
  if [[ -f "$unit_dir/tuff-xwin.target" ]] || systemctl --user is-active --quiet tuff-xwin.target 2>/dev/null; then
    if ! systemctl --user stop tuff-xwin.target; then
      echo "failed to stop tuff-xwin.target; aborting uninstall" >&2
      exit 1
    fi
    if systemctl --user is-enabled --quiet tuff-xwin.target 2>/dev/null; then
      if ! systemctl --user disable tuff-xwin.target; then
        echo "failed to disable tuff-xwin.target; aborting uninstall" >&2
        exit 1
      fi
    fi
  fi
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

for unit in \
  tuff-xwin.target \
  tuff-xwin-displayd.service \
  tuff-xwin-lockd.service \
  tuff-xwin-sessiond.service \
  tuff-xwin-watchdog.service \
  tuff-xwin-waylandd.service; do
  rm -f "$unit_dir/$unit"
done

if [[ "$purge_config" -eq 1 ]]; then
  rm -f "$config_dir/session.env"
  rmdir "$config_dir" 2>/dev/null || true
fi

if [[ "$skip_systemd" -eq 0 ]] && command -v systemctl >/dev/null 2>&1; then
  if ! systemctl --user daemon-reload; then
    echo "warning: systemctl --user daemon-reload failed after removing units" >&2
    exit 1
  fi
fi

echo "Uninstalled TUFF-Xwin from $prefix"
if [[ "$purge_config" -eq 1 ]]; then
  echo "Removed session configuration: $config_dir/session.env"
else
  echo "Preserved configuration directory: $config_dir (pass --purge-config to remove session.env)"
fi
