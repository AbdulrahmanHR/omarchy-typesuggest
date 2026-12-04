#!/bin/bash

# Sets up TypeSuggest for the TypeSuggest Omarchy plugin. The panel's
# "Install TypeSuggest" button opens this in a floating terminal through
# omarchy-launch-floating-terminal-with-presentation.
#
# Nothing changes until you confirm. Every command is printed before it runs.
# The only download is the TypeSuggest binary for this plugin version, built
# from the source in typesuggest/ by .github/workflows/release.yml. It is
# installed only if its SHA-256 matches the value committed in
# release/typesuggest-x86_64.sha256. Nothing downloaded is run by a shell.
# Step 4 (app settings) asks separately and records what it changes, so
# uninstall-typesuggest.sh can undo exactly that.

set -euo pipefail

bold=$'\033[1m'
dim=$'\033[2m'
red=$'\033[31m'
green=$'\033[32m'
reset=$'\033[0m'

plugin_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
version="$(jq -r '.version' "$plugin_dir/manifest.json")"
expected_sha="$(cut -d' ' -f1 "$plugin_dir/release/typesuggest-x86_64.sha256" 2>/dev/null || true)"
url="https://github.com/AbdulrahmanHR/omarchy-typesuggest/releases/download/v$version/typesuggest-x86_64"
target="$HOME/.local/bin/typesuggest"

config_home="${XDG_CONFIG_HOME:-$HOME/.config}"
service_file="$config_home/systemd/user/typesuggest.service"
state_file="${XDG_STATE_HOME:-$HOME/.local/state}/typesuggest/app-settings"
owned_state_file="${XDG_STATE_HOME:-$HOME/.local/state}/typesuggest/owned-files"
qt_env_file="$config_home/environment.d/90-typesuggest.conf"
ime_flag="--enable-wayland-ime"

tmp=""
had_service_file=false
typesuggest_was_enabled=false
typesuggest_was_active=false
fcitx5_was_enabled=false
fcitx5_was_active=false
rollback_armed=false
typesuggest_started=false
qt_env_written=false
target_dir="$(dirname "$target")"
had_binary=false
binary_backup_dir=""
binary_new_tmp=""
binary_rollback_armed=false
typesuggest_restarted=false
binary_restored=false
binary_restore_failed=false

run() {
  printf '%s$ %s%s\n' "$dim" "$*" "$reset"
  "$@"
}

step() {
  printf '\n%s%s%s\n' "$bold" "$*" "$reset"
}

fail() {
  printf '\n%s%s%s\n' "$red" "$*" "$reset" >&2
  read -r -p "Press Enter to close. " _ || true
  exit 1
}

# One setup or uninstall at a time: both read and change the same files and
# service state. The lock is held until this script exits, rollback included.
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
acquire_lock

confirm() {
  if command -v gum >/dev/null 2>&1; then
    gum confirm "$1"
  else
    local answer
    read -r -p "$1 [y/N] " answer
    [[ $answer == [yY] || $answer == [yY][eE][sS] ]]
  fi
}

# ~/... form of a path, for display
tidy() {
  printf '%s' "${1/#"$HOME"/\~}"
}

# Step 4: Chromium-based browsers and Electron apps only send text to an input
# method when started with --enable-wayland-ime. These are the flags files of
# the ones that are installed or already have a flags file, minus the files
# that already have the flag.
flags_files=()
want_flags_file() {
  grep -qxF -- "$ime_flag" "$1" 2>/dev/null || flags_files+=("$1")
}
for app in chromium:chromium brave:brave chrome:google-chrome-stable code:code; do
  file="$config_home/${app%%:*}-flags.conf"
  if [[ -f $file ]] || command -v "${app#*:}" >/dev/null 2>&1; then
    want_flags_file "$file"
  fi
done
# Arch's electron packages read electronNN-flags.conf, or electron-flags.conf if there is none
if [[ -f $config_home/electron-flags.conf ]] || compgen -G '/usr/bin/electron*' >/dev/null; then
  want_flags_file "$config_home/electron-flags.conf"
fi
for file in "$config_home"/electron[0-9]*-flags.conf; do
  if [[ -f $file ]]; then want_flags_file "$file"; fi
done

# Step 4: Omarchy points Qt apps at Fcitx5 (QT_IM_MODULE=fcitx). Qt uses the
# Wayland input method when QT_IM_MODULE is unset or "wayland".
qt_im_module="$(systemctl --user show-environment 2>/dev/null | sed -n 's/^QT_IM_MODULE=//p' || true)"
needs_qt_env=false
if [[ -n $qt_im_module && $qt_im_module != wayland && ! -e $qt_env_file && ! -L $qt_env_file ]]; then
  needs_qt_env=true
fi

app_settings_plan() {
  local file
  if ((${#flags_files[@]})); then
    echo "       Chromium-based browsers and Electron apps: add $ime_flag to"
    for file in "${flags_files[@]}"; do
      if [[ -e $file ]]; then echo "         $(tidy "$file")"; else echo "         $(tidy "$file") (new file)"; fi
    done
  fi
  if $needs_qt_env; then
    echo "       Qt apps: QT_IM_MODULE=wayland in"
    echo "         $(tidy "$qt_env_file") (new file)"
  fi
}

# Lets uninstall-typesuggest.sh undo exactly what step 4 changed
remember() {
  mkdir -p "$(dirname "$state_file")"
  grep -qxF -- "$1" "$state_file" 2>/dev/null || echo "$1" >>"$state_file"
}

add_ime_flag() {
  local file=$1 change=added
  [[ -e $file ]] || change=created
  printf '%s%s: add %s%s\n' "$dim" "$(tidy "$file")" "$ime_flag" "$reset"
  # Record first, so a change is never left that uninstall-typesuggest.sh doesn't know about
  remember "$change $file"
  mkdir -p "$(dirname "$file")"
  # Start on a new line if the file doesn't end with one
  if [[ -s $file && -n $(tail -c1 "$file") ]]; then echo >>"$file"; fi
  echo "$ime_flag" >>"$file"
}

# Records files created by TypeSuggest setup so uninstall only removes unmodified owned files
record_owned_file() {
  local kind=$1 path=$2 sha dir tmp_state
  sha="$(sha256sum "$path" | cut -d' ' -f1)"
  dir="$(dirname "$owned_state_file")"
  mkdir -p "$dir"
  tmp_state="$(mktemp "$dir/.owned-files.XXXXXX")"
  if [[ -f $owned_state_file ]]; then
    grep -v "^${kind} " "$owned_state_file" >"$tmp_state" || true
  fi
  printf '%s %s %s\n' "$kind" "$sha" "$path" >>"$tmp_state"
  mv -f "$tmp_state" "$owned_state_file"
}

write_qt_env() {
  if [[ -e $qt_env_file || -L $qt_env_file ]]; then
    printf '%s%s: already exists; keeping existing file%s\n' "$dim" "$(tidy "$qt_env_file")" "$reset"
    return 0
  fi
  printf '%s%s: QT_IM_MODULE=wayland%s\n' "$dim" "$(tidy "$qt_env_file")" "$reset"
  mkdir -p "$(dirname "$qt_env_file")"
  cat >"$qt_env_file" <<'EOF'
# Written by the TypeSuggest installer: Qt apps use the Wayland input method
# (TypeSuggest) instead of Fcitx5. uninstall-typesuggest.sh deletes this file if unchanged.
QT_IM_MODULE=wayland
EOF
  record_owned_file "qt-env" "$qt_env_file"
  qt_env_written=true
}

# Replaces the installed program. The previous one (if any) is copied aside first
# and rollback is armed before the new one lands, so any later failure can put
# the old program back. The new program is moved into place in one step.
install_binary() {
  if [[ -d $target && ! -L $target ]]; then
    fail "$target is a directory. Nothing was changed."
  fi
  mkdir -p "$target_dir"
  if [[ -e $target || -L $target ]]; then
    had_binary=true
    binary_backup_dir="$(mktemp -d "$target_dir/.typesuggest-backup.XXXXXX")" ||
      fail "Could not create a backup directory in $target_dir. Nothing was changed."
    run cp -a -- "$target" "$binary_backup_dir/typesuggest" ||
      fail "Could not back up the installed program. Nothing was changed."
  fi
  binary_new_tmp="$(mktemp "$target_dir/.typesuggest-new.XXXXXX")" ||
    fail "Could not create a temporary file in $target_dir. Nothing was changed."
  run install -m755 "$tmp/typesuggest" "$binary_new_tmp" ||
    fail "Could not install the program. Nothing was changed."
  binary_rollback_armed=true
  if ! run mv -f -- "$binary_new_tmp" "$target"; then
    if restore_binary; then
      fail "Could not install the program; restored the previous one."
    else
      fail "Could not install the program, and restoring the previous one failed (see errors above)."
    fi
  fi
  binary_new_tmp=""
}

# Puts the previous program back (or removes the new one if there was none)
restore_binary() {
  if ! $binary_rollback_armed; then
    return 0
  fi
  binary_rollback_armed=false
  local ok=true
  if $had_binary; then
    if [[ -e $binary_backup_dir/typesuggest || -L $binary_backup_dir/typesuggest ]]; then
      run mv -f -- "$binary_backup_dir/typesuggest" "$target" || ok=false
    else
      ok=false
    fi
  else
    run rm -f -- "$target" || ok=false
  fi
  if $ok; then
    binary_restored=true
    [[ -z $binary_backup_dir ]] || rm -rf -- "$binary_backup_dir" || true
  else
    printf '\n%sWarning: failed to restore the previous TypeSuggest program.%s\n' "$red" "$reset" >&2
    binary_restore_failed=true
    if $had_binary; then
      printf '  %sA copy is kept in %s%s\n' "$red" "$binary_backup_dir" "$reset" >&2
    fi
    return 1
  fi
  return 0
}

# Everything changed so far, undone: the program first, then the services
rollback() {
  local status=0
  restore_binary || status=1
  restore_services || status=1
  return "$status"
}

restore_services() {
  if ! $rollback_armed; then
    return 0
  fi
  rollback_armed=false

  local restore_failures=()
  local ts_now_enabled=false ts_now_active=false
  local fc_now_enabled=false fc_now_active=false

  if systemctl --user is-enabled --quiet typesuggest.service 2>/dev/null; then
    ts_now_enabled=true
  fi
  if systemctl --user is-active --quiet typesuggest.service 2>/dev/null; then
    ts_now_active=true
  fi

  # Restore typesuggest.service first so a non-previously-active unit releases the IME seat before Fcitx5 restarts.
  if ! $typesuggest_was_enabled && ! $typesuggest_was_active; then
    if $ts_now_enabled && $ts_now_active; then
      run systemctl --user disable --now typesuggest.service || restore_failures+=("disable/stop typesuggest.service")
    elif $ts_now_enabled; then
      run systemctl --user disable typesuggest.service || restore_failures+=("disable typesuggest.service")
    elif $ts_now_active; then
      run systemctl --user stop typesuggest.service || restore_failures+=("stop typesuggest.service")
    fi
    if ! $had_service_file && [[ -f $service_file && ! -L $service_file ]]; then
      run rm -f "$service_file" || restore_failures+=("remove created $service_file")
      run systemctl --user daemon-reload || restore_failures+=("systemctl --user daemon-reload")
    fi
  elif $typesuggest_was_enabled && ! $typesuggest_was_active; then
    if ! $ts_now_enabled; then
      run systemctl --user enable typesuggest.service || restore_failures+=("re-enable typesuggest.service")
    fi
    if $ts_now_active; then
      run systemctl --user stop typesuggest.service || restore_failures+=("stop typesuggest.service")
    fi
  elif ! $typesuggest_was_enabled && $typesuggest_was_active; then
    if $ts_now_enabled; then
      run systemctl --user disable typesuggest.service || restore_failures+=("disable typesuggest.service")
    fi
    if ! $ts_now_active || { $typesuggest_restarted && $binary_restored; }; then
      run systemctl --user restart typesuggest.service || restore_failures+=("restart preexisting typesuggest.service")
    fi
  else
    if ! $ts_now_enabled && ! $ts_now_active; then
      run systemctl --user enable --now typesuggest.service || restore_failures+=("re-enable and start preexisting typesuggest.service")
    else
      if ! $ts_now_enabled; then
        run systemctl --user enable typesuggest.service || restore_failures+=("re-enable preexisting typesuggest.service")
      fi
      # The new program may be running; bring the previous one back up
      if ! $ts_now_active || { $typesuggest_restarted && $binary_restored; }; then
        run systemctl --user restart typesuggest.service || restore_failures+=("restart preexisting typesuggest.service")
      fi
    fi
  fi

  if systemctl --user is-enabled --quiet omarchy-fcitx5.service 2>/dev/null; then
    fc_now_enabled=true
  fi
  if systemctl --user is-active --quiet omarchy-fcitx5.service 2>/dev/null; then
    fc_now_active=true
  fi

  if $fcitx5_was_enabled && $fcitx5_was_active; then
    if ! $fc_now_enabled && ! $fc_now_active; then
      run systemctl --user enable --now omarchy-fcitx5.service || restore_failures+=("enable and start omarchy-fcitx5.service")
    elif ! $fc_now_enabled; then
      run systemctl --user enable omarchy-fcitx5.service || restore_failures+=("enable omarchy-fcitx5.service")
    elif ! $fc_now_active; then
      run systemctl --user start omarchy-fcitx5.service || restore_failures+=("start omarchy-fcitx5.service")
    fi
  elif $fcitx5_was_enabled && ! $fcitx5_was_active; then
    if ! $fc_now_enabled; then
      run systemctl --user enable omarchy-fcitx5.service || restore_failures+=("enable omarchy-fcitx5.service")
    fi
    if $fc_now_active; then
      run systemctl --user stop omarchy-fcitx5.service || restore_failures+=("stop omarchy-fcitx5.service")
    fi
  elif ! $fcitx5_was_enabled && $fcitx5_was_active; then
    if $fc_now_enabled; then
      run systemctl --user disable omarchy-fcitx5.service || restore_failures+=("disable omarchy-fcitx5.service")
    fi
    if ! $fc_now_active; then
      run systemctl --user start omarchy-fcitx5.service || restore_failures+=("start omarchy-fcitx5.service")
    fi
  fi

  if ((${#restore_failures[@]})); then
    local item
    printf '\n%sWarning: failed to restore previous service state:%s\n' "$red" "$reset" >&2
    for item in "${restore_failures[@]}"; do
      printf '  %s- %s%s\n' "$red" "$item" "$reset" >&2
    done
    return 1
  fi
  return 0
}

cleanup() {
  if ! $typesuggest_started && { $binary_rollback_armed || $rollback_armed; }; then
    rollback || true
  fi
  if [[ -n $binary_backup_dir ]] && ! $binary_restore_failed; then
    rm -rf -- "$binary_backup_dir"
  fi
  if [[ -n $binary_new_tmp ]]; then
    rm -f -- "$binary_new_tmp"
  fi
  if [[ -n $tmp ]]; then
    rm -rf "$tmp"
  fi
}

cat <<EOF
TypeSuggest shows Windows-style word suggestions at the text cursor while
you type. This sets up version $version in four steps:

  1. Download the TypeSuggest program, check it and install it
       $url
       SHA-256 must be $expected_sha
       installed to $target

  2. Turn off Fcitx5. Only one input method can run at a time, and Omarchy
     starts Fcitx5 by default. Fcitx5 also handles Omarchy's CapsLock compose
     sequences (~/.XCompose), which stop working while it is off.
       systemctl --user disable --now omarchy-fcitx5.service

  3. Start TypeSuggest now and on every login
       typesuggest --enable-autostart
       systemctl --user restart typesuggest

EOF
if ((${#flags_files[@]})) || $needs_qt_env; then
  echo "  4. Turn on suggestions in apps that need a setting (asks again first)"
  app_settings_plan
else
  echo "  4. Apps that need a setting (Chromium, Electron, Qt) are already set up"
fi
cat <<EOF

To undo it later, run:
  $plugin_dir/scripts/uninstall-typesuggest.sh

EOF

if ! confirm "Set up TypeSuggest now?"; then
  echo "Nothing was changed."
  exit 0
fi

[[ $(uname -m) == x86_64 ]] ||
  fail "Prebuilt TypeSuggest is x86_64 only. Build it from source instead: see $plugin_dir/typesuggest/README.md"
[[ $expected_sha =~ ^[0-9a-f]{64}$ ]] ||
  fail "This plugin version has no pinned checksum (release/typesuggest-x86_64.sha256). Nothing was changed."

step "1/4 Downloading TypeSuggest $version"
tmp="$(mktemp -d)"
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP
run curl -fL --proto '=https' --tlsv1.2 -o "$tmp/typesuggest" "$url" ||
  fail "The download failed. Nothing was changed."
actual_sha="$(sha256sum "$tmp/typesuggest" | cut -d' ' -f1)"
[[ $actual_sha == "$expected_sha" ]] ||
  fail "Checksum mismatch (got $actual_sha). Refusing to install; nothing was changed."
echo "Checksum OK."
install_binary

step "2/4 Turning off Fcitx5"
[[ -e $service_file || -L $service_file ]] && had_service_file=true
if systemctl --user is-enabled --quiet typesuggest.service 2>/dev/null; then
  typesuggest_was_enabled=true
fi
if systemctl --user is-active --quiet typesuggest.service 2>/dev/null; then
  typesuggest_was_active=true
fi
if systemctl --user is-enabled --quiet omarchy-fcitx5.service 2>/dev/null; then
  fcitx5_was_enabled=true
fi
if systemctl --user is-active --quiet omarchy-fcitx5.service 2>/dev/null; then
  fcitx5_was_active=true
fi
rollback_armed=true
fcitx5_stop_ok=true
if $fcitx5_was_enabled && $fcitx5_was_active; then
  run systemctl --user disable --now omarchy-fcitx5.service || fcitx5_stop_ok=false
elif $fcitx5_was_enabled; then
  run systemctl --user disable omarchy-fcitx5.service || fcitx5_stop_ok=false
elif $fcitx5_was_active; then
  run systemctl --user stop omarchy-fcitx5.service || fcitx5_stop_ok=false
else
  echo "Fcitx5 is not running; nothing to turn off."
fi
if ! $fcitx5_stop_ok; then
  if rollback; then
    fail "Failed to turn off Fcitx5; restored previous service state."
  else
    fail "Failed to turn off Fcitx5, and restoring previous service state failed (see errors above)."
  fi
fi

step "3/4 Starting TypeSuggest"
# This script holds the setup lock; tell the program so it does not wait on it
if ! TYPESUGGEST_SETUP_LOCK_HELD=1 run "$target" --enable-autostart ||
  ! { typesuggest_restarted=true; run systemctl --user restart typesuggest; } ||
  ! { sleep 2 && systemctl --user is-active --quiet typesuggest.service; } ||
  ! systemctl --user is-enabled --quiet typesuggest.service; then
  printf '%sTypeSuggest is not running and enabled.%s See: journalctl --user -u typesuggest\n' "$red" "$reset"
  echo "If it says \"Input method unavailable\", another input method is still running."
  echo "TypeSuggest must also be enabled for the next login; otherwise no input method would start."
  if rollback; then
    fail "TypeSuggest failed to start; restored previous service state."
  else
    fail "TypeSuggest failed to start, and restoring previous service state failed (see errors above)."
  fi
fi
rollback_armed=false
binary_rollback_armed=false
typesuggest_started=true
# Success: drop the backup of the previous program
if [[ -n $binary_backup_dir ]]; then
  rm -rf -- "$binary_backup_dir" || printf '%sCould not remove the backup in %s%s\n' "$dim" "$binary_backup_dir" "$reset"
fi
printf '%sTypeSuggest is running.%s\n' "$green" "$reset"
if ! $had_service_file && [[ -f $service_file && ! -L $service_file ]]; then
  record_owned_file "systemd-unit" "$service_file"
fi

step "4/4 Suggestions in browsers, Electron and Qt apps"
if ! ((${#flags_files[@]})) && ! $needs_qt_env; then
  echo "Already set up; nothing to change."
else
  app_settings_plan
  echo
  if confirm "Change these app settings?"; then
    for file in "${flags_files[@]}"; do
      add_ime_flag "$file"
    done
    if $needs_qt_env; then
      write_qt_env
      if $qt_env_written; then
        run systemctl --user daemon-reload
        # Omarchy's autostart copies the session's QT_IM_MODULE=fcitx into systemd,
        # which outranks environment.d until systemd's user manager restarts.
        # Dropping that copy lets the next login use the new file.
        run systemctl --user unset-environment QT_IM_MODULE
      fi
    fi
    echo
    if ((${#flags_files[@]})); then
      echo "Fully close and reopen browsers and Electron apps to pick up the flag."
    fi
    if $qt_env_written; then
      echo "Log out and back in for Qt apps."
    fi
  else
    echo "Skipped. Without these settings, suggestions show up in terminals and GTK apps only."
  fi
fi

cat <<EOF

Start typing in any text field. App-by-app details, and what to do if the
bar sits off to the side of the cursor in Chromium-based apps:
  "App Compatibility" in $plugin_dir/typesuggest/README.md

EOF
read -r -p "Press Enter to close. " _ || true
