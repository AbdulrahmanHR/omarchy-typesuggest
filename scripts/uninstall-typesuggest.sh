#!/bin/bash

# Removes what install-typesuggest.sh set up: the TypeSuggest service, its
# autostart, the program in ~/.local/bin and the app settings its step 4
# added. Asks before turning Omarchy's Fcitx5 back on and before deleting
# settings and learned phrases.

set -uo pipefail

bold=$'\033[1m'
dim=$'\033[2m'
reset=$'\033[0m'

config_home="${XDG_CONFIG_HOME:-$HOME/.config}"
target="$HOME/.local/bin/typesuggest"
config_dir="$config_home/typesuggest"
service_file="$config_home/systemd/user/typesuggest.service"
state_file="${XDG_STATE_HOME:-$HOME/.local/state}/typesuggest/app-settings"
owned_state_file="${XDG_STATE_HOME:-$HOME/.local/state}/typesuggest/owned-files"
qt_env_file="$config_home/environment.d/90-typesuggest.conf"
ime_flag="--enable-wayland-ime"

run() {
  printf '%s$ %s%s\n' "$dim" "$*" "$reset"
  "$@"
}

confirm() {
  if command -v gum >/dev/null 2>&1; then
    gum confirm "$1" --default=No
  else
    local answer
    read -r -p "$1 [y/N] " answer
    [[ $answer == [yY] || $answer == [yY][eE][sS] ]]
  fi
}

# Removes the flag line the installer added. A file the installer created is
# deleted if nothing else was added to it since.
remove_ime_flag() {
  local change=$1 file=$2 rest
  [[ -f $file ]] || return 0
  rest="$(grep -vxF -- "$ime_flag" "$file")"
  if [[ $change == created && -z ${rest//[[:space:]]/} ]]; then
    run rm -f "$file"
  else
    printf '%s%s: remove %s%s\n' "$dim" "$file" "$ime_flag" "$reset"
    if [[ -n $rest ]]; then printf '%s\n' "$rest" >"$file"; else : >"$file"; fi
  fi
}

# Removes a file only if setup recorded ownership and its contents are unchanged.
remove_owned_file() {
  local kind=$1 path=$2
  local rec_kind rec_sha rec_path expected_sha="" actual_sha
  if [[ -f $owned_state_file ]]; then
    while IFS=' ' read -r rec_kind rec_sha rec_path; do
      if [[ $rec_kind == "$kind" && $rec_path == "$path" ]]; then
        expected_sha="$rec_sha"
        break
      fi
    done <"$owned_state_file"
  fi

  if [[ -z $expected_sha ]]; then
    if [[ -e $path || -L $path ]]; then
      printf 'Keeping %s (not created by TypeSuggest setup).\n' "$path"
    fi
    return 1
  fi

  if [[ ! -f $path || -L $path ]]; then
    if [[ -e $path || -L $path ]]; then
      printf 'Keeping %s (modified or replaced since TypeSuggest setup).\n' "$path"
    fi
    return 1
  fi

  actual_sha="$(sha256sum "$path" | cut -d' ' -f1)"
  if [[ $actual_sha == "$expected_sha" ]]; then
    run rm -f "$path"
    return 0
  fi

  printf 'Keeping %s (modified since TypeSuggest setup).\n' "$path"
  return 1
}

printf '%sRemove TypeSuggest%s\n\n' "$bold" "$reset"
confirm "Stop TypeSuggest and remove the program?" || { echo "Nothing was changed."; exit 0; }

run systemctl --user disable --now typesuggest.service
remove_owned_file "systemd-unit" "$service_file" || true
run rm -f "$target"

# Undo the installer's step 4, and only what it changed
app_settings_removed=false
qt_env_removed=false
if [[ -f $state_file ]]; then
  app_settings_removed=true
  while read -r change file; do
    remove_ime_flag "$change" "$file"
  done <"$state_file"
  run rm -f "$state_file"
  rmdir "$(dirname "$state_file")" 2>/dev/null || true
fi
if remove_owned_file "qt-env" "$qt_env_file"; then
  qt_env_removed=true
  app_settings_removed=true
fi
if [[ -f $owned_state_file ]]; then
  run rm -f "$owned_state_file"
  rmdir "$(dirname "$owned_state_file")" 2>/dev/null || true
fi

run systemctl --user daemon-reload
# Drop the session's copy of QT_IM_MODULE so the next login uses Omarchy's value again
$qt_env_removed && run systemctl --user unset-environment QT_IM_MODULE

if systemctl --user cat omarchy-fcitx5.service >/dev/null 2>&1 &&
  ! systemctl --user is-enabled --quiet omarchy-fcitx5.service &&
  confirm "Turn Omarchy's Fcitx5 input method back on?"; then
  run systemctl --user enable --now omarchy-fcitx5.service
fi

if [[ -d $config_dir ]] && confirm "Also delete settings and learned phrases ($config_dir)?"; then
  run rm -rf "$config_dir"
fi

printf '\nTypeSuggest removed.'
if $app_settings_removed; then
  printf ' Reopen browsers and Electron apps, and log out and back in\nfor Qt apps, to drop the input method settings.'
fi
printf '\nRemove the bar icon with:\n  omarchy plugin remove io.github.abdulrahmanhr.typesuggest\n'
read -r -p "Press Enter to close. " _ || true
