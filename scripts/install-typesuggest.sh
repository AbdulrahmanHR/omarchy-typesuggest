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
unit_loaded=false
unit_running=false
unit_enabled=false
unit_file_state=""
target_dir="$(dirname "$target")"
had_binary=false
binary_backup_dir=""
binary_new_tmp=""
binary_rollback_armed=false
typesuggest_restarted=false
binary_restored=false
binary_restore_failed=false
installed_binary_sha=""
prev_binary_record=""
binary_record_changed=false
service_ops=()
packaged_unit="/usr/lib/systemd/user/typesuggest.service"

# Ownership records and the rule for which typesuggest.service TypeSuggest may manage,
# shared with uninstall-typesuggest.sh
# shellcheck source=scripts/typesuggest-unit-lib.sh
source "$plugin_dir/scripts/typesuggest-unit-lib.sh"
binary_replaced=false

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

# State of a systemd user unit, from `systemctl --user show` (the exit status of
# is-active/is-enabled can't tell "inactive" from "can't reach the user manager").
# Sets unit_loaded, unit_running, unit_enabled (true/false) and unit_file_state.
# Returns 1 when the manager can't be queried: the state is then unknown.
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
  unit_file_state=$ufs
  return 0
}

# A previous setup that was interrupted may have published a file it had only
# marked as pending. If the file now has exactly the recorded content it is the
# one setup staged: make the record final. If it is missing the record is
# dropped. If it has other content it belongs to the user (it is kept and the
# record dropped), and so does any file behind a pending record without a sha
# (written by an older version), which cannot be verified.
reconcile_pending_records() {
  [[ -f $owned_state_file ]] || return 0
  local line kind sha path keep=() changed=false actual
  while IFS= read -r line || [[ -n $line ]]; do
    [[ -n $line ]] || continue
    IFS=' ' read -r kind sha path <<<"$line"
    if [[ $sha == pending || $sha == pending:* ]]; then
      changed=true
      if [[ $sha == pending:* && -f $path && ! -L $path ]]; then
        actual="$(sha256sum "$path" | cut -d' ' -f1)"
        if [[ $actual == "${sha#pending:}" ]]; then
          printf '%s%s: left by an interrupted setup; recording it as created by TypeSuggest%s\n' "$dim" "$(tidy "$path")" "$reset"
          keep+=("$kind $actual $path")
        else
          printf '%s%s: differs from what an interrupted setup staged; keeping it as your file%s\n' "$dim" "$(tidy "$path")" "$reset"
        fi
      elif [[ -e $path || -L $path ]]; then
        printf '%s%s: cannot be verified as created by TypeSuggest; keeping it as your file%s\n' "$dim" "$(tidy "$path")" "$reset"
      fi
    else
      keep+=("$line")
    fi
  done <"$owned_state_file"
  if $changed; then
    write_owned_records "${keep[@]}" || fail "Could not update $(tidy "$owned_state_file"). Nothing was changed."
  fi
}

confirm() {
  if command -v gum >/dev/null 2>&1; then
    gum confirm "$1"
  else
    local answer
    read -r -p "$1 [y/N] " answer
    [[ $answer == [yY] || $answer == [yY][eE][sS] ]]
  fi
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

# Marks a file setup is about to create: kind, path, sha256 of the staged
# content. Done (and synced) before the file is published, so an interruption
# can never leave an unrecorded file.
mark_owned_pending() {
  set_owned_record "$1" "pending:$3" "$2"
}

# Succeeds if $target is the regular file this run installed (same SHA-256)
target_is_ours() {
  [[ -f $target && ! -L $target && -n $installed_binary_sha ]] || return 1
  [[ "$(sha256sum -- "$target" | cut -d' ' -f1)" == "$installed_binary_sha" ]]
}

drop_owned_record() {
  set_owned_record "$1" "" ""
}

# Puts the ownership record of the program back as it was before this run (or drops it if
# there was none), once the program itself is back
restore_binary_record() {
  local kind sha path
  $binary_record_changed || return 0
  binary_record_changed=false
  if [[ -n $prev_binary_record ]]; then
    IFS=' ' read -r kind sha path <<<"$prev_binary_record"
    set_owned_record binary "$sha" "$path"
  else
    drop_owned_record binary
  fi
}

write_qt_env() {
  local tmp_env
  if [[ -e $qt_env_file || -L $qt_env_file ]]; then
    printf '%s%s: already exists; keeping existing file%s\n' "$dim" "$(tidy "$qt_env_file")" "$reset"
    return 0
  fi
  printf '%s%s: QT_IM_MODULE=wayland%s\n' "$dim" "$(tidy "$qt_env_file")" "$reset"
  mkdir -p "$(dirname "$qt_env_file")"
  tmp_env="$(mktemp "$qt_env_file.XXXXXX")"
  cat >"$tmp_env" <<'EOF'
# Written by the TypeSuggest installer: Qt apps use the Wayland input method
# (TypeSuggest) instead of Fcitx5. uninstall-typesuggest.sh deletes this file if unchanged.
QT_IM_MODULE=wayland
EOF
  chmod 644 "$tmp_env"
  sync -- "$tmp_env"
  if ! mark_owned_pending "qt-env" "$qt_env_file" "$(sha256sum "$tmp_env" | cut -d' ' -f1)"; then
    rm -f -- "$tmp_env"
    return 1
  fi
  # ln fails if the file appeared in the meantime, so a file that is not ours is never replaced
  if ln -- "$tmp_env" "$qt_env_file" 2>/dev/null; then
    rm -f -- "$tmp_env"
  else
    rm -f -- "$tmp_env"
    drop_owned_record "qt-env"
    if [[ -e $qt_env_file || -L $qt_env_file ]]; then
      printf '%s%s: appeared meanwhile; keeping existing file%s\n' "$dim" "$(tidy "$qt_env_file")" "$reset"
      return 0
    fi
    return 1
  fi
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
  if [[ -f $owned_state_file ]]; then
    prev_binary_record="$(grep '^binary ' "$owned_state_file" || true)"
  fi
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
  installed_binary_sha="$(sha256sum -- "$binary_new_tmp" | cut -d' ' -f1)"
  # Recorded as pending before the program is published, so that uninstall removes the
  # program only if setup put it there and it is still exactly that file
  binary_record_changed=true
  if ! mark_owned_pending "binary" "$target" "$installed_binary_sha"; then
    restore_binary_record || true
    fail "Could not record the program in $(tidy "$owned_state_file"). Nothing was changed."
  fi
  binary_rollback_armed=true
  binary_replaced=true
  if ! run mv -f -- "$binary_new_tmp" "$target"; then
    binary_replaced=false # $target is untouched
    if restore_binary; then
      fail "Could not install the program; restored the previous one."
    else
      fail "Could not install the program, and restoring the previous one failed (see errors above)."
    fi
  fi
  binary_new_tmp=""
  if ! record_owned_file "binary" "$target"; then
    if restore_binary; then
      fail "Could not record the program; restored the previous one."
    else
      fail "Could not record the program, and restoring the previous one failed (see errors above)."
    fi
  fi
}

# Puts the previous program back (or removes the new one if there was none). It
# only touches $target while that is still the program this run installed (or is
# gone): anything else there was put by someone else and is left alone.
restore_binary() {
  if ! $binary_rollback_armed; then
    return 0
  fi
  binary_rollback_armed=false
  local ok=true
  if ! $binary_replaced; then
    :
  elif [[ ! -e $target && ! -L $target ]] || target_is_ours; then
    if $had_binary; then
      if [[ -e $binary_backup_dir/typesuggest || -L $binary_backup_dir/typesuggest ]]; then
        run mv -f -- "$binary_backup_dir/typesuggest" "$target" || ok=false
      else
        ok=false
      fi
    else
      run rm -f -- "$target" || ok=false
    fi
  elif $had_binary; then
    printf '%s%s was replaced during setup by something other than the program setup installed; not overwriting it.%s\n' "$red" "$target" "$reset" >&2
    ok=false
  else
    printf '%s%s was replaced during setup by something other than the program setup installed; keeping it.%s\n' "$red" "$target" "$reset" >&2
  fi
  if $ok; then
    binary_restored=true
    restore_binary_record || printf '%sCould not restore the ownership record of %s%s\n' "$red" "$target" "$reset" >&2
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

# Journal of the service operations setup is about to perform, one "unit:operation" per
# entry, written before each one runs (a command that failed may still have changed
# part of the state). Rollback only touches units that appear in it.
journal() {
  service_ops+=("$1:$2")
}

journaled() {
  local op
  for op in "${service_ops[@]}"; do
    [[ $op == "$1:$2" ]] && return 0
  done
  return 1
}

# Re-checks, right before a restoring operation, that typesuggest.service is still a
# unit setup may manage. If it is not (a custom unit or drop-in appeared), its state
# is the user's and is left alone; that is not a restoration failure. Fcitx5 is
# always restored, so the user keeps an input method.
may_manage() {
  [[ $1 == typesuggest ]] || return 0
  unit_entitlement && return 0
  local status=$?
  if ((status == 2)); then
    restore_failures+=("check $2 ($entitlement_why)")
  else
    printf '%sKeeping the state of your %s as it is (%s): it is not a unit TypeSuggest manages.%s\n' "$red" "$2" "$entitlement_why" "$reset" >&2
  fi
  return 1
}

# Undoes what the journal says was attempted on one unit, comparing with the
# snapshot taken before setup: the enabled state only if setup tried to change it,
# the running state only if setup tried to start, stop or restart it.
# $1 journal name, $2 unit, $3/$4 was enabled/active
restore_unit() {
  local name=$1 svc=$2 was_enabled=$3 was_active=$4
  local touched_enable=false touched_active=false op
  for op in enable disable; do journaled "$name" "$op" && touched_enable=true; done
  for op in start stop restart; do journaled "$name" "$op" && touched_active=true; done
  if ! query_unit "$svc"; then
    restore_failures+=("query $svc (the systemd user manager did not answer)")
    return
  fi
  local now_enabled=$unit_enabled now_active=$unit_running
  if $touched_enable && [[ $now_enabled != "$was_enabled" ]] && may_manage "$name" "$svc"; then
    if $was_enabled; then
      run systemctl --user enable "$svc" || restore_failures+=("re-enable $svc")
    else
      run systemctl --user disable "$svc" || restore_failures+=("disable $svc")
    fi
  fi
  if $touched_active && may_manage "$name" "$svc"; then
    if $was_active; then
      # After a restored program the running one must be restarted to pick it up
      if ! $now_active || { [[ $name == typesuggest ]] && $typesuggest_restarted && $binary_restored; }; then
        if [[ $name == typesuggest ]]; then
          run systemctl --user restart "$svc" || restore_failures+=("restart preexisting $svc")
        else
          run systemctl --user start "$svc" || restore_failures+=("start $svc")
        fi
      fi
    elif $now_active; then
      run systemctl --user stop "$svc" || restore_failures+=("stop $svc")
    fi
  fi
}

restore_services() {
  if ! $rollback_armed; then
    return 0
  fi
  rollback_armed=false

  restore_failures=()
  # Newest operation first: units in reverse order of first being touched. This
  # releases the input method seat (typesuggest) before Fcitx5 is started again.
  local i unit units=()
  for ((i = ${#service_ops[@]} - 1; i >= 0; i--)); do
    unit=${service_ops[i]%%:*}
    [[ " ${units[*]:-} " == *" $unit "* ]] || units+=("$unit")
  done
  for unit in "${units[@]:-}"; do
    case $unit in
      typesuggest)
        restore_unit typesuggest typesuggest.service "$typesuggest_was_enabled" "$typesuggest_was_active"
        remove_created_unit
        ;;
      fcitx5)
        restore_unit fcitx5 omarchy-fcitx5.service "$fcitx5_was_enabled" "$fcitx5_was_active"
        ;;
    esac
  done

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

# A unit file the program created during this run is removed only if it is provably
# ours: recorded in owned-files with the SHA-256 it still has. Anything else is the
# user's and stays.
remove_created_unit() {
  $had_service_file && return 0
  if [[ -f $service_file && ! -L $service_file ]]; then
    if owned_file_is_ours "systemd-unit" "$service_file"; then
      if run rm -f -- "$service_file"; then
        drop_owned_record "systemd-unit" || restore_failures+=("drop the ownership record of $service_file")
      else
        restore_failures+=("remove created $service_file")
      fi
      run systemctl --user daemon-reload || restore_failures+=("systemctl --user daemon-reload")
    else
      printf '%sKeeping %s: it is not the unit TypeSuggest setup created.%s\n' "$red" "$service_file" "$reset" >&2
      drop_owned_record "systemd-unit" || restore_failures+=("drop the stale ownership record of $service_file")
    fi
  elif [[ ! -e $service_file && ! -L $service_file ]]; then
    drop_owned_record "systemd-unit" || restore_failures+=("drop the pending ownership record of $service_file")
  fi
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

# The state everything is restored to on failure. If the user manager can't be
# queried the state is unknown, and setup stops before changing anything.
reconcile_pending_records
[[ -e $service_file || -L $service_file ]] && had_service_file=true
query_unit typesuggest.service ||
  fail "Cannot query the systemd user manager (typesuggest.service). Nothing was changed."
typesuggest_was_enabled=$unit_enabled
typesuggest_was_active=$unit_running
query_unit omarchy-fcitx5.service ||
  fail "Cannot query the systemd user manager (omarchy-fcitx5.service). Nothing was changed."
fcitx5_was_enabled=$unit_enabled
fcitx5_was_active=$unit_running

# Before any change: stop if the unit cannot be managed
check_unit_entitlement() {
  local status=0
  unit_entitlement || status=$?
  case $status in
    0) ;;
    2) fail "Cannot check typesuggest.service ($entitlement_why). Nothing was changed." ;;
    *) fail "A custom typesuggest.service exists ($entitlement_why). TypeSuggest setup will not manage it. Remove or rename it (and any typesuggest.service.d drop-ins), or set TypeSuggest up with your own unit yourself, then run this again. Nothing was changed." ;;
  esac
}
check_unit_entitlement

step "1/4 Downloading TypeSuggest $version"
tmp="$(mktemp -d)"
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP
# The download is bounded in time and size before anything is hashed: connecting, the
# whole transfer, a stall (under 10 KB/s for 30 s) and the size each have a limit, and
# the file-size limit of the curl process stops a transfer whose size is not announced.
# The program is about 13 MB; the cap leaves room to grow.
max_download_bytes=67108864
download_program() {
  (
    ulimit -f $((max_download_bytes / 1024 + 1)) || exit 1
    exec curl -fL --proto '=https' --proto-redir '=https' --tlsv1.2 \
      --connect-timeout 20 --max-time 300 --speed-limit 10240 --speed-time 30 \
      --max-filesize "$max_download_bytes" -o "$tmp/typesuggest" "$url"
  )
}
run download_program ||
  fail "The download failed or exceeded its time or size limit. Nothing was changed."
downloaded_bytes="$(stat -c %s -- "$tmp/typesuggest" 2>/dev/null || echo 0)"
if ((downloaded_bytes == 0 || downloaded_bytes > max_download_bytes)); then
  rm -f -- "$tmp/typesuggest"
  fail "The download is empty or larger than $max_download_bytes bytes. Nothing was changed."
fi
actual_sha="$(sha256sum "$tmp/typesuggest" | cut -d' ' -f1)"
[[ $actual_sha == "$expected_sha" ]] ||
  fail "Checksum mismatch (got $actual_sha). Refusing to install; nothing was changed."
echo "Checksum OK."
install_binary

step "2/4 Turning off Fcitx5"
rollback_armed=true
fcitx5_stop_ok=true
if $fcitx5_was_enabled && $fcitx5_was_active; then
  journal fcitx5 disable
  journal fcitx5 stop
  run systemctl --user disable --now omarchy-fcitx5.service || fcitx5_stop_ok=false
elif $fcitx5_was_enabled; then
  journal fcitx5 disable
  run systemctl --user disable omarchy-fcitx5.service || fcitx5_stop_ok=false
elif $fcitx5_was_active; then
  journal fcitx5 stop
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
# If there is no unit, the program creates one and records it (pending, then final)
# in owned-files itself. This script holds the setup lock; tell the program so it
# does not wait on it. The unit is checked again before each operation: it can have
# changed since the first check (during the download, or by the program's
# daemon-reload). Nothing is journaled or done once it is not ours to manage.
start_ok=true
unit_entitlement || start_ok=false
if $start_ok; then
  journal typesuggest enable
  TYPESUGGEST_SETUP_LOCK_HELD=1 run "$target" --enable-autostart || start_ok=false
fi
if $start_ok; then unit_entitlement || start_ok=false; fi
if $start_ok; then
  typesuggest_restarted=true
  journal typesuggest restart
  run systemctl --user restart typesuggest || start_ok=false
fi
if $start_ok; then
  { sleep 2 && query_unit typesuggest.service && $unit_running && $unit_enabled; } || start_ok=false
fi
if ! $start_ok; then
  printf '%sTypeSuggest is not running and enabled.%s See: journalctl --user -u typesuggest\n' "$red" "$reset"
  echo "If it says \"Input method unavailable\", another input method is still running."
  echo "TypeSuggest must also be enabled for the next login; otherwise no input method would start."
  [[ -z $entitlement_why ]] || printf '%stypesuggest.service is not a unit TypeSuggest may manage (%s); it was left as it is.%s\n' "$red" "$entitlement_why" "$reset"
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
