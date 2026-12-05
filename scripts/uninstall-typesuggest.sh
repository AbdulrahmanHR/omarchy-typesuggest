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

scan_tmp="" # private directory for the unit scan, removed on exit
acquire_lock
trap '[[ -z $scan_tmp ]] || rm -rf -- "$scan_tmp"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP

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

# Fail-closed checks of whether a command still needs the program at $target. Each
# returns 0 = it needs it, 1 = positively does not, 2 = cannot tell (and sets
# unit_check_why). Any command property counts, not only ExecStart: ExecStartPre,
# ExecStartPost, ExecCondition, ExecReload, ExecStop, ExecStopPost and the Ex variants.
unit_check_why=""
target_resolved=""
# Whether a command that runs an interpreter or wrapper counts as "cannot tell". It does
# for typesuggest.service; for other units only a mention of the program does.
wrapper_uncertain=true
# command_needs_program <path> <argument text after argv[0]> <where>
command_needs_program() {
  local path=$1 args=$2 where=$3 have base
  if [[ $path != /* ]]; then
    # A bare name is looked up in the unit's ExecSearchPath or PATH, so one named like the program may be it
    if $wrapper_uncertain || [[ $path == "${target##*/}" ]] || grep -qiF -e "$target" <<<"$path $args"; then
      unit_check_why="$where runs $path, which is not an absolute path"
      return 2
    fi
    return 1
  fi
  [[ $path == "$target" ]] && return 0
  have="$(readlink -f -- "$path" 2>/dev/null || printf '%s' "$path")"
  [[ $have == "$target_resolved" ]] && return 0
  base="${have##*/}"
  $wrapper_uncertain && case $base in
    sh | bash | dash | zsh | fish | ksh | env | python* | perl* | ruby* | node | busybox | systemd-run | flatpak | nice | ionice | setsid | exec | timeout | stdbuf | xargs | flock | sudo | doas | runuser | su | script)
      unit_check_why="$where runs $path, which may start the program indirectly"
      return 2
      ;;
  esac
  if [[ -f $have ]]; then
    if [[ -r $have ]]; then
      if [[ "$(head -c 2 -- "$have")" == '#!' ]] && grep -qiF -e typesuggest -- "$have"; then
        unit_check_why="$where runs the script $path, which mentions typesuggest"
        return 2
      fi
    elif $wrapper_uncertain; then
      unit_check_why="cannot read $path, which $where runs"
      return 2
    fi
  fi
  # typesuggest.service: any mention. Other units: only a reference to this program
  if [[ -n $args ]] && { { $wrapper_uncertain && grep -qiF -e typesuggest <<<"$args"; } || grep -qF -e "$target_resolved" <<<"$args" || grep -qF -e "$target" <<<"$args"; }; then
    unit_check_why="$where passes typesuggest as an argument to $path"
    return 2
  fi
  return 1
}

# The Exec* properties systemd reports (effective: drop-ins and overrides included)
# in $1, the full `systemctl show` output. Every command property is parsed.
effective_commands_need_program() {
  local line key val path argv args status i paths argvs
  while IFS= read -r line; do
    key=${line%%=*}
    val=${line#*=}
    [[ $key == Exec* && $key != ExecMain* && -n $val ]] || continue
    if ! grep -q 'path=' <<<"$val"; then
      unit_check_why="systemd reports $key in a form this cannot read"
      return 2
    fi
    # Each entry has one "path=..." and one "argv[]=..." (an argument may hold braces, so
    # the entries are read by those markers, not split on braces)
    mapfile -t paths < <(grep -o 'path=[^;]*' <<<"$val" | sed 's/^path=//; s/[[:space:]]*$//')
    mapfile -t argvs < <(grep -o 'argv\[\]=[^;]*' <<<"$val" | sed 's/^argv\[\]=//; s/[[:space:]]*$//')
    if ((${#paths[@]} == 0)); then
      unit_check_why="systemd reports a $key entry without a program"
      return 2
    fi
    for i in "${!paths[@]}"; do
      path=${paths[i]}
      argv=${argvs[i]:-}
      args="${argv#* }"
      [[ $args == "$argv" ]] && args=""
      status=0
      command_needs_program "$path" "$args" "$key" || status=$?
      ((status == 1)) || return "$status"
    done
  done <<<"$1"
  return 1
}

# Reads a unit file the way systemd does into the array unit_lines (logical lines): CRLF
# is stripped, leading whitespace dropped, "#" and ";" comment lines skipped (also inside a
# continuation), and a line ending in a backslash joined with the next one. Returns 2 (and
# sets unit_check_why) for what it cannot fully understand: an unreadable file, a
# continuation that runs into the end of the file, or a legacy ".include" directive.
unit_lines=()
read_unit_lines() {
  local file=$1 raw trimmed cur="" cont=false
  unit_lines=()
  if [[ ! -r $file ]]; then
    unit_check_why="cannot read $file"
    return 2
  fi
  while IFS= read -r raw || [[ -n $raw ]]; do
    raw=${raw%$'\r'}
    trimmed=${raw#"${raw%%[![:space:]]*}"}
    [[ $trimmed == [\#\;]* ]] && continue
    if [[ $trimmed == .include* ]]; then
      unit_check_why="$file uses the legacy .include directive"
      return 2
    fi
    if $cont; then cur+=" "; else
      cur=""
      [[ -n $trimmed ]] || continue
    fi
    if [[ $trimmed == *\\ ]]; then
      cur+=${trimmed%\\}
      cont=true
      continue
    fi
    cur+=$trimmed
    unit_lines+=("$cur")
    cont=false
  done <"$file" || {
    unit_check_why="cannot read $file"
    return 2
  }
  if $cont; then
    unit_check_why="$file ends in the middle of a line continuation"
    return 2
  fi
  return 0
}

# One tokenizer for Exec* values, following systemd.service(5) and systemd.syntax(7):
# words are split on unquoted whitespace; '...' and "..." group (an unclosed quote is an
# error); backslash escapes (\a \b \f \n \r \t \v \s \\ \" \' \xNN \NNN \uNNNN \UNNNNNNNN)
# work inside and outside quotes; a standalone unquoted ";" word separates commands; the
# prefix characters @ - : + ! (and !!) before a command's program are dropped; %h and %%
# are expanded and any other specifier flags the word. Sets exec_words (commands are
# separated by the word $'\001'), exec_unknown (1 for a word with an unknown specifier or
# variable) and exec_at (1 if a command started with @). Returns 2 (with unit_check_why)
# for what it cannot fully tokenize.
exec_words=()
exec_unknown=()
tokenize_exec() {
  local str=$1 i=0 n ch next word="" have=false literal=true unknown=0 q="" cmd_start=true hex oct esc
  n=${#str}
  exec_words=()
  exec_unknown=()
  flush_word() {
    local w=$word
    if $have; then
      if $literal && [[ $w == ';' ]]; then
        exec_words+=($'\001')
        exec_unknown+=(0)
        cmd_start=true
      else
        # specifiers: %h and %% only; $HOME is what the program would see
        local out="" j ch2
        for ((j = 0; j < ${#w}; j++)); do
          ch2=${w:j:1}
          if [[ $ch2 == % ]]; then
            case ${w:j+1:1} in
              h) out+=$HOME ;;
              %) out+=% ;;
              *) unknown=1; out+="%${w:j+1:1}" ;;
            esac
            ((j++))
          else
            out+=$ch2
          fi
        done
        out="${out//\$\{HOME\}/$HOME}"
        out="${out//\$HOME/$HOME}"
        [[ $out == *\$* ]] && unknown=1
        exec_words+=("$out")
        exec_unknown+=("$unknown")
        cmd_start=false
      fi
    fi
    word=""
    have=false
    literal=true
    unknown=0
  }
  while ((i < n)); do
    if $cmd_start && ! $have; then
      # leading whitespace and the prefix characters of a command
      while ((i < n)) && [[ ${str:i:1} == [[:space:]] ]]; do ((i++)); done
      while ((i < n)) && [[ ${str:i:1} == [-@:+!] ]]; do
        [[ ${str:i:1} == @ ]] && exec_at=1
        ((i++))
      done
      ((i < n)) || break
      cmd_start=false
    fi
    ch=${str:i:1}
    if [[ $ch == '\' ]]; then
      next=${str:i+1:1}
      literal=false
      have=true
      case $next in
        '') unit_check_why="a command ends in a backslash"; return 2 ;;
        a) word+=$'\a'; ((i += 2)) ;;
        b) word+=$'\b'; ((i += 2)) ;;
        f) word+=$'\f'; ((i += 2)) ;;
        n) word+=$'\n'; ((i += 2)) ;;
        r) word+=$'\r'; ((i += 2)) ;;
        t) word+=$'\t'; ((i += 2)) ;;
        v) word+=$'\v'; ((i += 2)) ;;
        s) word+=' '; ((i += 2)) ;;
        '\' | '"' | "'" | ';') word+=$next; ((i += 2)) ;;
        x)
          hex=${str:i+2:2}
          [[ $hex =~ ^[0-9a-fA-F]{2}$ ]] || { unit_check_why="a command has a bad \\x escape"; return 2; }
          printf -v esc "\\x$hex"
          word+=$esc
          ((i += 4))
          ;;
        [0-7])
          oct=${str:i+1:3}
          [[ $oct =~ ^[0-7]{3}$ ]] || { unit_check_why="a command has a bad octal escape"; return 2; }
          printf -v esc "\\$oct"
          word+=$esc
          ((i += 4))
          ;;
        u)
          hex=${str:i+2:4}
          [[ $hex =~ ^[0-9a-fA-F]{4}$ ]] || { unit_check_why="a command has a bad \\u escape"; return 2; }
          printf -v esc "\\u$hex"
          word+=$esc
          ((i += 6))
          ;;
        U)
          hex=${str:i+2:8}
          [[ $hex =~ ^[0-9a-fA-F]{8}$ ]] || { unit_check_why="a command has a bad \\U escape"; return 2; }
          printf -v esc "\\U$hex"
          word+=$esc
          ((i += 10))
          ;;
        *) unit_check_why="a command has an escape this cannot read (\\$next)"; return 2 ;;
      esac
      continue
    fi
    if [[ -n $q ]]; then
      if [[ $ch == "$q" ]]; then q=""; else word+=$ch; fi
      ((i++))
      continue
    fi
    if [[ $ch == '"' || $ch == "'" ]]; then
      q=$ch
      have=true
      literal=false
      ((i++))
      continue
    fi
    if [[ $ch == [[:space:]] ]]; then
      flush_word
      ((i++))
      continue
    fi
    word+=$ch
    have=true
    ((i++))
  done
  if [[ -n $q ]]; then
    unit_check_why="a command has an unclosed quote"
    return 2
  fi
  flush_word
  return 0
}

# Checks one Exec* value (all its commands) for the program at $target. 0 = it needs it,
# 1 = no, 2 = cannot tell. Every word is checked, not only the program: a reference to the
# program in an argument counts (the tokenizer has already removed quotes and escapes).
exec_value_needs_program() {
  local key=$1 file=$2 val=$3 i path="" args="" first=true w status
  exec_at=0
  tokenize_exec "$val" || return 2
  for i in "${!exec_words[@]}"; do
    w=${exec_words[i]}
    if [[ $w == $'\001' ]]; then
      first=true
      continue
    fi
    if $first; then
      first=false
      if ((exec_unknown[i])); then
        unit_check_why="the $key in $file runs $w, which this cannot resolve"
        return 2
      fi
      path=$w
      args=""
      # the rest of this command
      local j
      for ((j = i + 1; j < ${#exec_words[@]}; j++)); do
        [[ ${exec_words[j]} == $'\001' ]] && break
        if $wrapper_uncertain && ((exec_unknown[j])); then
          unit_check_why="the $key in $file has an argument this cannot resolve (${exec_words[j]})"
          return 2
        fi
        args+="${exec_words[j]} "
      done
      status=0
      command_needs_program "$path" "$args" "the $key in $file" || status=$?
      ((status == 1)) || return "$status"
    fi
  done
  return 1
}

# The Exec* lines of one unit file or drop-in. A command this cannot fully understand
# is not assumed to be harmless.
file_commands_need_program() {
  local file=$1 line key val status
  [[ -f $file ]] || return 1
  read_unit_lines "$file" || return 2
  for line in "${unit_lines[@]}"; do
    [[ $line == *=* ]] || continue
    key=${line%%=*}
    key=${key%"${key##*[![:space:]]}"}
    [[ $key == Exec* ]] || continue
    val=${line#*=}
    val=${val#"${val%%[![:space:]]*}"}
    [[ -n $val ]] || continue
    status=0
    exec_value_needs_program "$key" "$file" "$val" || status=$?
    ((status == 1)) || return "$status"
  done
  return 1
}

# Whether a typesuggest.service that is still there needs the program at $target, or any
# other unit file in the user unit directories runs it. 0 = needs it, 1 = positively
# established that nothing does, 2 = cannot tell.
unit_program_check() {
  local out line key val load="" frag="" dropins="" have_file=false file status dir
  unit_check_why=""
  wrapper_uncertain=true
  target_resolved="$(readlink -f -- "$target" 2>/dev/null || printf '%s' "$target")"
  [[ -e $service_file || -L $service_file ]] && have_file=true
  out="$(systemctl --user show -- typesuggest.service 2>/dev/null)" || {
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
    esac
  done <<<"$out"
  if [[ -z $load ]]; then
    unit_check_why="systemd did not report the unit's state"
    return 2
  fi
  # A unit that is there (file, drop-in, kept, or known to systemd): every command property
  if $unit_kept || $have_file || [[ -n $dropins || -n $frag ]] || [[ $load != not-found && $load != masked ]]; then
    status=0
    effective_commands_need_program "$out" || status=$?
    ((status == 1)) || return "$status"
    # The unit file and its drop-ins as files too, in case systemd reports them differently
    # DropInPaths is one space-separated string; a path with a space in it cannot be split
    # reliably, so any entry that is not a file makes the check incomplete
    for file in $dropins; do
      if [[ ! -f $file ]]; then
        unit_check_why="cannot resolve the drop-in path list ($dropins)"
        return 2
      fi
    done
    for file in $dropins "$frag" "$service_file" "$service_file".d/*.conf /etc/systemd/user/typesuggest.service.d/*.conf; do
      [[ -n $file && -f $file ]] || continue
      status=0
      file_commands_need_program "$file" || status=$?
      ((status == 1)) || return "$status"
    done
    if ! grep -q '^Exec[A-Za-z]*=.\+' <<<"$out" && [[ $load == loaded ]]; then
      unit_check_why="systemd reports no command for the unit"
      return 2
    fi
  fi
  # Every other unit: the ones the user manager has loaded or knows, and every unit file and
  # drop-in in every directory it loads units from
  wrapper_uncertain=false
  other_units_need_program
}

# The directories the user manager loads units from, one per line: what
# `systemd-analyze --user unit-paths` reports, plus the documented search path (systemd.unit(5))
# in case it leaves one out. A failed or empty answer is an incomplete check. Nothing in
# the environment narrows this list (XDG_* and HOME only name more directories).
unit_search_dirs() {
  local out dir runtime="${XDG_RUNTIME_DIR:-/run/user/$UID}" d list=()
  out="$(systemd-analyze --user unit-paths 2>&1)" || {
    unit_check_why="systemd-analyze did not list the unit search path"
    return 2
  }
  [[ -n $out ]] || {
    unit_check_why="systemd-analyze reported an empty unit search path"
    return 2
  }
  list+=("$config_home/systemd/user.control" "$runtime/systemd/user.control" "$runtime/systemd/transient"
    "$runtime/systemd/generator.early" "$config_home/systemd/user" /etc/systemd/user "$runtime/systemd/user"
    /run/systemd/user "$runtime/systemd/generator" "$HOME/.local/share/systemd/user")
  IFS=: read -r -a d <<<"${XDG_CONFIG_DIRS:-/etc/xdg}"
  for dir in "${d[@]}"; do [[ -z $dir ]] || list+=("$dir/systemd/user"); done
  IFS=: read -r -a d <<<"${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
  for dir in "${d[@]}"; do [[ -z $dir ]] || list+=("$dir/systemd/user"); done
  list+=(/usr/local/lib/systemd/user /usr/lib/systemd/user "$runtime/systemd/generator.late")
  printf '%s\n' "$out"
  for dir in "${list[@]}"; do
    printf '%s\n' "$dir"
  done
}

# Scans the unit files and drop-ins in one directory. 0 = one uses the program,
# 1 = none does, 2 = incomplete (a directory or file could not be read).
scan_unit_dir() {
  local dir=$1 file status find_status
  [[ -e $dir || -L $dir ]] || return 1
  if [[ ! -d $dir || ! -r $dir || ! -x $dir ]]; then
    unit_check_why="cannot read the unit directory $dir"
    return 2
  fi
  # One private directory holds the file list and the error output (created exclusively)
  if [[ -z $scan_tmp ]]; then
    scan_tmp="$(mktemp -d)" || {
      unit_check_why="cannot create a temporary directory"
      return 2
    }
  fi
  find_status=0
  find -L "$dir" -type f \( -name '*.service' -o -name '*.socket' -o -name '*.timer' -o -name '*.mount' -o -name '*.automount' -o -name '*.swap' -o -name '*.path' -o -name '*.target' -o -name '*.slice' -o -name '*.scope' -o -name '*.conf' \) -print >"$scan_tmp/files" 2>"$scan_tmp/errors" || find_status=$?
  if ((find_status != 0)) || [[ -s $scan_tmp/errors ]]; then
    unit_check_why="could not read everything under $dir ($(head -n1 "$scan_tmp/errors"))"
    return 2
  fi
  while IFS= read -r file; do
    case ${file#"$dir"/} in typesuggest.service | */typesuggest.service | typesuggest.service.d/*) continue ;; esac
    status=0
    file_commands_need_program "$file" || status=$?
    ((status == 1)) || return "$status"
  done <"$scan_tmp/files"
  return 1
}

# Commands of every unit the user manager has loaded or knows (runtime, transient and
# generated ones included), from `systemctl --user show`, in batches
loaded_units_need_program() {
  local list out unit units=() batch status i n
  list="$(systemctl --user list-units --all --full --plain --no-legend 2>&1)" || {
    unit_check_why="systemctl list-units failed"
    return 2
  }
  out="$(systemctl --user list-unit-files --full --plain --no-legend 2>&1)" || {
    unit_check_why="systemctl list-unit-files failed"
    return 2
  }
  while read -r unit _; do
    # Templates (foo@.service) cannot be shown; their files are read in the directory scan
    [[ $unit == *.* && $unit != *@.* && $unit != typesuggest.service ]] && units+=("$unit")
  done < <(printf '%s\n%s\n' "$list" "$out" | sed 's/^[^[:alnum:]_.@\\-]*//' | sort -u)
  for ((i = 0; i < ${#units[@]}; i += 40)); do
    batch=("${units[@]:i:40}")
    out="$(systemctl --user show -- "${batch[@]}" 2>&1)" || {
      unit_check_why="systemctl show failed for loaded units"
      return 2
    }
    n="$(grep -c '^Id=' <<<"$out")"
    if ((n != ${#batch[@]})); then
      unit_check_why="systemctl show reported $n of ${#batch[@]} units (truncated output)"
      return 2
    fi
    status=0
    effective_commands_need_program "$out" || status=$?
    ((status == 1)) || return "$status"
  done
  return 1
}

other_units_need_program() {
  local dirs dir status
  dirs="$(unit_search_dirs)" || {
    unit_check_why="${unit_check_why:-systemd-analyze did not list the unit search path}"
    return 2
  }
  while IFS= read -r dir; do
    [[ -n $dir ]] || continue
    status=0
    scan_unit_dir "$dir" || status=$?
    ((status == 1)) || return "$status"
  done < <(printf '%s\n' "$dirs" | awk '!seen[$0]++')
  loaded_units_need_program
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
    printf 'Keeping %s (a systemd user unit still runs it).\n' "$target"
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
