#!/bin/bash

# Removes what install-typesuggest.sh set up: the TypeSuggest service, its
# autostart, the program in ~/.local/bin and the app settings its step 4
# added. Asks before turning Omarchy's Fcitx5 back on and before deleting
# settings and learned phrases.
#
# typesuggest.service is stopped, disabled and removed only if it is a unit
# TypeSuggest manages (the packaged one, or the user unit setup created and
# that is unchanged, with no drop-ins). This is checked again immediately
# before every service change. A unit of your own is left exactly as it is,
# running or not; the rest of TypeSuggest is still removed.
#
# The program in ~/.local/bin is deleted only if setup recorded it and it is still
# exactly that file, and not while a typesuggest.service that is still there runs it.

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
plugin_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
packaged_unit="/usr/lib/systemd/user/typesuggest.service"

red=$'\033[31m'
failures=()

# The rule for which typesuggest.service TypeSuggest may manage, shared with the installer
# shellcheck source=scripts/typesuggest-unit-lib.sh
source "$plugin_dir/scripts/typesuggest-unit-lib.sh"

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

# Whether typesuggest.service is still a unit TypeSuggest manages. Run right before
# every change to its service state or its file. Sets unit_kept (and says why, once)
# when it is not: its state and file are then left alone. A check that could not be
# made counts as a failure to finish (the rerun does the rest).
unit_kept=false
may_change_unit() {
  $unit_kept && return 1
  local status=0
  unit_entitlement || status=$?
  ((status == 0)) && return 0
  unit_kept=true
  if ((status == 2)); then
    printf '%sCannot check typesuggest.service (%s). Leaving its state and file as they are.%s\n' "$red" "$entitlement_why" "$reset" >&2
    failures+=("check typesuggest.service ($entitlement_why)")
  else
    printf '%sKeeping your typesuggest.service (%s): TypeSuggest does not manage it. It is not stopped, disabled or removed.%s\n' "$red" "$entitlement_why" "$reset"
  fi
  return 1
}

# Stop it first. If that fails, or the service can't be confirmed stopped, change
# nothing else: a half-removed setup (service running or enabled without its
# program) is worse than the original. A unit that is not ours is not touched at all.
abort_unstopped() {
  printf '\n%s%s Nothing else was removed.%s\n' "$red" "$1" "$reset" >&2
  read -r -p "Press Enter to close. " _ || true
  exit 1
}
query_unit typesuggest.service || abort_unstopped "Cannot query the systemd user manager."
if $unit_enabled || $unit_running; then
  if may_change_unit; then
    run systemctl --user disable --now typesuggest.service ||
      abort_unstopped "Could not stop and disable typesuggest.service."
    query_unit typesuggest.service || abort_unstopped "Cannot confirm that typesuggest.service stopped."
    if $unit_running || $unit_enabled; then
      abort_unstopped "typesuggest.service is still running or enabled."
    fi
  fi
else
  may_change_unit || true # nothing to stop; this only says early if the unit is not ours
fi
resolved_owned=()
unit_removed=false
if may_change_unit; then
  remove_owned_file "systemd-unit" "$service_file"
  unit_status=$?
  ((unit_status == 2)) || resolved_owned+=("systemd-unit $service_file")
  ((unit_status != 0)) || unit_removed=true
elif owned_file_is_ours "systemd-unit" "$service_file"; then
  # Our file, but a drop-in or another unit now decides what runs: keep the file and its
  # record so that a rerun removes it once that is gone
  printf 'Keeping %s (a typesuggest.service TypeSuggest does not manage is in effect).\n' "$service_file"
else
  # Not ours (or changed since setup): kept, and the record it had is done with
  remove_owned_file "systemd-unit" "$service_file"
  unit_status=$?
  ((unit_status == 2)) || resolved_owned+=("systemd-unit $service_file")
fi

# Whether a typesuggest.service that is still there runs the program at $target. Fails
# closed: 0 = it does, 1 = positively established that no retained unit runs it (there
# is none, or its effective commands are known and none is the program), 2 = cannot tell
# (systemd does not report the effective command, or it goes through a wrapper or an
# interpreter this cannot follow). Sets unit_check_why for 2.
unit_check_why=""
unit_program_check() {
  local out line key val load="" frag="" dropins="" exec_line="" have_file=false present=true
  local want have path args base file exec execs=()
  unit_check_why=""
  want="$(readlink -f -- "$target" 2>/dev/null || printf '%s' "$target")"
  [[ -e $service_file || -L $service_file ]] && have_file=true
  out="$(systemctl --user show -p LoadState -p FragmentPath -p DropInPaths -p ExecStart -- typesuggest.service 2>/dev/null)" || {
    unit_check_why="systemd did not answer"
    return 2
  }
  while IFS= read -r line; do
    key=${line%%=*}
    val=${line#*=}
    case $key in
      LoadState) load=$val ;;
      FragmentPath) frag=$val ;;
      DropInPaths) dropins=$val ;;
      ExecStart) exec_line+="$val " ;;
    esac
  done <<<"$out"
  if [[ -z $load ]]; then
    unit_check_why="systemd did not report the unit's state"
    return 2
  fi
  # No unit file, no drop-in and systemd does not know the unit: nothing is retained
  if ! $unit_kept && ! $have_file && [[ -z $dropins && -z $frag ]] && [[ $load == not-found || $load == masked ]]; then
    present=false
  fi
  $present || return 1

  # The commands systemd would run: each "path=..." entry and the arguments after argv[0]
  while IFS= read -r path; do
    [[ -n $path ]] && execs+=("$path")
  done < <(grep -o 'path=[^ ;]*' <<<"$exec_line" | sed 's/^path=//')
  if ((${#execs[@]} == 0)); then
    unit_check_why="systemd reports no ExecStart for the unit"
    return 2
  fi
  for path in "${execs[@]}"; do
    if [[ $path != /* ]]; then
      unit_check_why="its ExecStart ($path) is not an absolute path"
      return 2
    fi
    [[ $path == "$target" ]] && return 0
    have="$(readlink -f -- "$path" 2>/dev/null || printf '%s' "$path")"
    [[ $have == "$want" ]] && return 0
    base="${have##*/}"
    case $base in
      sh | bash | dash | zsh | fish | ksh | env | python* | perl* | ruby* | node | busybox | systemd-run | flatpak | nice | ionice | setsid | exec | timeout | stdbuf)
        unit_check_why="its ExecStart runs $path, which may start the program indirectly"
        return 2
        ;;
    esac
    # A script: it may start the program, so it is read for it
    if [[ -f $have && -r $have ]] && [[ "$(head -c 2 -- "$have" 2>/dev/null)" == '#!' ]]; then
      if grep -qiF -e typesuggest -- "$have" 2>/dev/null; then
        unit_check_why="its ExecStart runs the script $path, which mentions typesuggest"
        return 2
      fi
    fi
  done
  # Arguments after the first word (argv[0]) that name the program: a wrapper
  args="$(grep -o 'argv\[\]=[^;]*' <<<"$exec_line" | sed 's/^argv\[\]=//; s/^[^ ]* *//')"
  if [[ -n $args ]] && grep -qiF -e typesuggest <<<"$args"; then
    unit_check_why="its ExecStart passes typesuggest as an argument to another program"
    return 2
  fi

  # The unit file's own ExecStart lines (the effective command above already covers
  # drop-ins): a path this cannot resolve is not assumed to be something else
  for file in "$frag" "$service_file"; do
    [[ -n $file && -f $file ]] || continue
    while IFS== read -r key val; do
      [[ $key == ExecStart ]] || continue
      while [[ $val == [-@+!:]* || $val == [[:space:]]* ]]; do val=${val:1}; done # modifiers such as - or @
      val="${val//%h/$HOME}"
      val="${val//\$HOME/$HOME}"
      exec="${val%%[[:space:]]*}"
      exec="${exec//\"/}"
      [[ -n $exec ]] || continue
      if [[ $exec == *[%\$]* ]]; then
        unit_check_why="the ExecStart in $file uses a variable this cannot resolve ($exec)"
        return 2
      fi
      [[ $exec == "$target" ]] && return 0
      have="$(readlink -f -- "$exec" 2>/dev/null || printf '%s' "$exec")"
      [[ $have == "$want" ]] && return 0
    done <"$file"
  done
  return 1
}

# The program goes only if setup installed it (recorded, and still exactly that file),
# and only when it is positively established that no typesuggest.service that is still
# there runs it. If that cannot be established, the program and its record are kept.
unit_check_status=1
if [[ -e $target || -L $target ]]; then
  unit_program_check
  unit_check_status=$?
fi
case $unit_check_status in
  0)
    printf 'Keeping %s (typesuggest.service still runs it).\n' "$target"
    ;;
  2)
    printf '%sKeeping %s: cannot tell whether typesuggest.service still runs it (%s).%s\n' "$red" "$target" "$unit_check_why" "$reset"
    printf 'Once you know it is not needed, remove it yourself: rm %s\n' "$target"
    failures+=("check whether typesuggest.service runs $target")
    ;;
  *)
    remove_owned_file "binary" "$target"
    program_status=$?
    ((program_status == 2)) || resolved_owned+=("binary $target")
    if ((program_status == 1)) && [[ -e $target || -L $target ]]; then
      printf 'If you installed it yourself, remove it yourself when you no longer need it: rm %s\n' "$target"
    fi
    ;;
esac
if $unit_kept; then
  printf 'Your own typesuggest.service is untouched.\n'
fi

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

# Only our own unit file was removed above; there is nothing to reload for a unit we kept.
# systemd still names the file we just deleted until it reloads, so this check is not
# unit_entitlement: no drop-ins, and no unit file other than ours or the packaged one.
may_reload_after_removal() {
  local out key val dropins="" frag="" load=""
  out="$(systemctl --user show -p FragmentPath -p DropInPaths -p LoadState -- typesuggest.service 2>/dev/null)" || return 1
  while IFS== read -r key val; do
    case $key in
      LoadState) load=$val ;;
      FragmentPath) frag=$val ;;
      DropInPaths) dropins=$val ;;
    esac
  done <<<"$out"
  [[ -n $load && -z $dropins ]] || return 1
  [[ -z $frag || $frag == "$service_file" || $frag == "$packaged_unit" ]]
}
if $unit_removed; then
  if may_reload_after_removal; then
    run systemctl --user daemon-reload
  else
    printf '%sNot reloading systemd: typesuggest.service now has drop-ins or another unit file that is not ours.%s\n' "$red" "$reset"
  fi
fi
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
elif $unit_kept; then
  printf 'Not turning Fcitx5 back on: your own typesuggest.service still decides what runs.\n'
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
