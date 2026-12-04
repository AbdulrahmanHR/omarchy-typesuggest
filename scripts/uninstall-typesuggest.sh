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

red=$'\033[31m'
failures=()

# Prints the command, runs it and remembers it if it failed
run() {
  printf '%s$ %s%s\n' "$dim" "$*" "$reset"
  "$@" && return 0
  local status=$?
  failures+=("$*")
  return "$status"
}

fail() {
  printf '\n%s%s%s\n' "$red" "$*" "$reset" >&2
  read -r -p "Press Enter to close. " _ || true
  exit 1
}

# One setup or uninstall at a time: both read and change the same files and
# service state. The lock is held until this script exits.
lock_file="${XDG_STATE_HOME:-$HOME/.local/state}/typesuggest/setup.lock"
acquire_lock() {
  command -v flock >/dev/null 2>&1 || fail "flock (util-linux) is required. Nothing was changed."
  mkdir -p -m 700 -- "$(dirname "$lock_file")" ||
    fail "Could not create $(dirname "$lock_file"). Nothing was changed."
  [[ ! -L $lock_file ]] || fail "$lock_file is a symlink. Nothing was changed."
  { exec {lock_fd}>>"$lock_file"; } 2>/dev/null ||
    fail "Could not open $lock_file. Nothing was changed."
  flock -n "$lock_fd" ||
    fail "Another TypeSuggest setup or uninstall is running. Nothing was changed."
}

# State of a systemd user unit, from `systemctl --user show` (the exit status of
# is-active/is-enabled can't tell "inactive" from "can't reach the user manager").
# Sets unit_loaded, unit_running and unit_enabled (true/false). Returns 1 when
# the manager can't be queried: the state is then unknown.
unit_loaded=false
unit_running=false
unit_enabled=false
query_unit() {
  local out key val load="" active="" ufs=""
  out="$(systemctl --user show -p LoadState -p ActiveState -p UnitFileState -- "$1" 2>/dev/null)" || return 1
  while IFS== read -r key val; do
    case $key in
      LoadState) load=$val ;;
      ActiveState) active=$val ;;
      UnitFileState) ufs=$val ;;
    esac
  done <<<"$out"
  [[ -n $load && -n $active ]] || return 1
  unit_loaded=false
  [[ $load == loaded ]] && unit_loaded=true
  unit_running=false
  case $active in active | reloading | activating | deactivating | refreshing) unit_running=true ;; esac
  unit_enabled=false
  case $ufs in enabled | enabled-runtime | alias) unit_enabled=true ;; esac # static units have nothing to enable or disable
  return 0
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

# Same, but Enter means yes
confirm_default_yes() {
  if command -v gum >/dev/null 2>&1; then
    gum confirm "$1" --default=Yes
  else
    local answer
    read -r -p "$1 [Y/n] " answer
    [[ -z $answer || $answer == [yY] || $answer == [yY][eE][sS] ]]
  fi
}

# Rewrites a records file so it holds exactly the given lines (none: the file is
# removed). The new content is written beside it and renamed over it, so a
# failure leaves the old records in place.
write_records() {
  local file=$1 tmp_records
  shift
  if (($# == 0)); then
    run rm -f -- "$file"
    return
  fi
  if tmp_records="$(mktemp "$file.XXXXXX")" &&
    printf '%s\n' "$@" >"$tmp_records" &&
    mv -f -- "$tmp_records" "$file"; then
    return 0
  fi
  [[ -z ${tmp_records:-} ]] || rm -f -- "$tmp_records"
  failures+=("update the records in $file")
  return 1
}

# Removes the flag line the installer added. A file the installer created is
# deleted if nothing else was added to it since. Returns 0 when the file no
# longer needs work, 1 when it still does (its record must be kept).
remove_ime_flag() {
  local change=$1 file=$2 real rest status tmp_file
  [[ -e $file || -L $file ]] || return 0
  # Edit what a symlinked flags file points to, and keep the link
  real="$(readlink -f -- "$file")" || real=$file
  [[ -f $real ]] || return 0
  grep -qxF -- "$ime_flag" "$real" 2>/dev/null || {
    # 1 means the flag is not there; anything else means it could not be read
    (($? == 1)) && return 0
    printf 'Keeping %s (could not read it).\n' "$file"
    failures+=("remove $ime_flag from $file")
    return 1
  }
  rest="$(grep -vxF -- "$ime_flag" "$real")"
  status=$?
  # grep exits 1 when no other line is left; 2 means it could not read the file
  if ((status > 1)); then
    printf 'Keeping %s (could not read it).\n' "$file"
    failures+=("remove $ime_flag from $file")
    return 1
  fi
  if [[ $change == created && -z ${rest//[[:space:]]/} ]]; then
    run rm -f -- "$file"
    return
  fi
  printf '%s%s: remove %s%s\n' "$dim" "$file" "$ime_flag" "$reset"
  # Write a copy and move it over the file so a failure never truncates it
  if tmp_file="$(mktemp "$real.XXXXXX")" && chmod --reference="$real" "$tmp_file" &&
    { if [[ -n $rest ]]; then printf '%s\n' "$rest" >"$tmp_file"; else : >"$tmp_file"; fi; } &&
    mv -f -- "$tmp_file" "$real"; then
    return 0
  fi
  [[ -z ${tmp_file:-} ]] || rm -f -- "$tmp_file"
  failures+=("remove $ime_flag from $file")
  return 1
}

# Removes a file only if setup recorded ownership and its contents are unchanged.
# Returns 0 when the file was removed or is already gone, 1 when it is kept on
# purpose (not ours, or changed since setup) and 2 when removing it failed.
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

  # "pending:<sha>" is a record saved before an interrupted setup published the file. It
  # counts only for a file with exactly that content, like a final record. A bare
  # "pending" (older versions) has no content to compare, so it never counts.
  if [[ $expected_sha == pending ]]; then
    if [[ -e $path || -L $path ]]; then
      printf 'Keeping %s (an interrupted setup recorded it without a checksum; cannot verify it is ours).\n' "$path"
    fi
    return 1
  fi
  expected_sha="${expected_sha#pending:}"

  if [[ ! -e $path && ! -L $path ]]; then
    return 0
  fi

  if [[ ! -f $path || -L $path ]]; then
    printf 'Keeping %s (modified or replaced since TypeSuggest setup).\n' "$path"
    return 1
  fi

  actual_sha="$(sha256sum "$path" | cut -d' ' -f1)"
  if [[ $actual_sha == "$expected_sha" ]]; then
    run rm -f -- "$path" || return 2
    return 0
  fi

  printf 'Keeping %s (modified since TypeSuggest setup).\n' "$path"
  return 1
}

# Drops the ownership records whose cleanup is confirmed ("kind path" in
# $resolved_owned) and keeps every other line, in one atomic rewrite
update_owned_records() {
  local line kind sha path item resolved keep=()
  if [[ -f $owned_state_file ]]; then
    while IFS= read -r line || [[ -n $line ]]; do
      [[ -n $line ]] || continue
      IFS=' ' read -r kind sha path <<<"$line"
      resolved=false
      for item in "${resolved_owned[@]}"; do
        [[ $item == "$kind $path" ]] && resolved=true
      done
      $resolved || keep+=("$line")
    done <"$owned_state_file"
    write_records "$owned_state_file" "${keep[@]}"
  fi
}

acquire_lock

# If the user manager can't be queried, nothing is known about the service: stop
# before removing anything
query_unit typesuggest.service ||
  fail "Cannot query the systemd user manager, so it is unknown whether TypeSuggest is running. Nothing was removed."

printf '%sRemove TypeSuggest%s\n\n' "$bold" "$reset"
confirm "Stop TypeSuggest and remove the program?" || { echo "Nothing was changed."; exit 0; }

# Stop it first. If that fails, or the service can't be confirmed stopped, change
# nothing else: a half-removed setup (service running or enabled without its
# program) is worse than the original.
abort_unstopped() {
  printf '\n%s%s Nothing else was removed.%s\n' "$red" "$1" "$reset" >&2
  read -r -p "Press Enter to close. " _ || true
  exit 1
}
query_unit typesuggest.service || abort_unstopped "Cannot query the systemd user manager."
if $unit_enabled || $unit_running; then
  run systemctl --user disable --now typesuggest.service ||
    abort_unstopped "Could not stop and disable typesuggest.service."
  query_unit typesuggest.service || abort_unstopped "Cannot confirm that typesuggest.service stopped."
  if $unit_running || $unit_enabled; then
    abort_unstopped "typesuggest.service is still running or enabled."
  fi
fi
resolved_owned=()
remove_owned_file "systemd-unit" "$service_file"
unit_status=$?
((unit_status == 2)) || resolved_owned+=("systemd-unit $service_file")
run rm -f -- "$target"

# Undo the installer's step 4, and only what it changed. A record stays until
# its own cleanup is confirmed, so a rerun picks up exactly what is left.
app_settings_removed=false
qt_env_removed=false
if [[ -f $state_file ]]; then
  app_settings_removed=true
  flag_records_left=()
  while IFS= read -r line <&3 || [[ -n $line ]]; do
    [[ -n $line ]] || continue
    change=${line%% *}
    file=${line#* }
    remove_ime_flag "$change" "$file" || flag_records_left+=("$line")
  done 3<"$state_file"
  write_records "$state_file" "${flag_records_left[@]}"
fi
remove_owned_file "qt-env" "$qt_env_file"
qt_status=$?
if ((qt_status == 0)); then
  qt_env_removed=true
  app_settings_removed=true
fi

run systemctl --user daemon-reload
# Drop the session's copy of QT_IM_MODULE so the next login uses Omarchy's value again
qt_post_ok=true
if $qt_env_removed; then
  run systemctl --user unset-environment QT_IM_MODULE || qt_post_ok=false
fi
# The Qt record stays if its follow-up failed (the next run does it again)
if ((qt_status != 2)) && $qt_post_ok; then
  resolved_owned+=("qt-env $qt_env_file")
fi
update_owned_records
# Not an error if the directory is not empty: it also holds the lock file
rmdir "$(dirname "$owned_state_file")" 2>/dev/null || true

# Without TypeSuggest, Fcitx5 is the only input method Omarchy has
if ! query_unit omarchy-fcitx5.service; then
  printf '%sCannot query omarchy-fcitx5.service; check that an input method is running.%s\n' "$red" "$reset" >&2
  failures+=("query omarchy-fcitx5.service")
elif $unit_loaded && { ! $unit_enabled || ! $unit_running; }; then
  if confirm_default_yes "Turn Omarchy's Fcitx5 input method back on?"; then
    run systemctl --user enable --now omarchy-fcitx5.service
  else
    printf '%sFcitx5 stays off, so no input method will run until you turn one on.%s\n' "$red" "$reset"
  fi
fi

if [[ -d $config_dir ]] && confirm "Also delete settings and learned phrases ($config_dir)?"; then
  run rm -rf "$config_dir"
fi

if ((${#failures[@]})); then
  printf '\n%sThese steps failed:%s\n' "$red" "$reset" >&2
  printf '  %s\n' "${failures[@]}" >&2
  printf 'The records for what is left were kept. Run the uninstaller again to finish.\n' >&2
  read -r -p "Press Enter to close. " _ || true
  exit 1
fi

printf '\nTypeSuggest removed.'
if $app_settings_removed; then
  printf ' Reopen browsers and Electron apps, and log out and back in\nfor Qt apps, to drop the input method settings.'
fi
printf '\nRemove the bar icon with:\n  omarchy plugin remove io.github.abdulrahmanhr.typesuggest\n'
read -r -p "Press Enter to close. " _ || true
