#!/bin/bash

# Runs install-typesuggest.sh and uninstall-typesuggest.sh in a throwaway HOME with
# stand-ins for systemctl, curl and gum, so nothing real is read, changed or
# downloaded. Covers the parts of the two scripts that decide what is kept and what is
# fetched:
#   - the uninstaller keeps the program (and its record) unless it is positively
#     established that no retained typesuggest.service runs it
#   - the installer's download has time, stall and size limits, and a download that is
#     empty or too large is refused before anything is changed
#
#   scripts/test-setup-scripts.sh

set -uo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

pass=0
failed=0
ok() {
  pass=$((pass + 1))
}
bad() {
  failed=$((failed + 1))
  printf 'FAILED: %s\n' "$1"
  [[ -z ${2:-} ]] || printf '%s\n' "$2" | sed 's/^/    /'
}
# check "name" <condition command...>
check() {
  local name=$1
  shift
  if "$@"; then ok; else bad "$name" "${out:-}"; fi
}

# The uninstaller scans the system's unit directories. So that the tests do not depend on what
# the machine has there, they run a copy of the scripts in which those few absolute roots are
# moved under a scratch directory; everything else is the shipped code, byte for byte.
sysroot="$work/sysroot"
mkdir -p "$work/plugin/scripts" "$work/plugin/typesuggest" "$sysroot/etc/systemd/user" "$sysroot/usr/lib/systemd/user"
for f in uninstall-typesuggest.sh typesuggest-unit-lib.sh; do
  sed "s#/etc/systemd/user#$sysroot/etc/systemd/user#g; s#/usr/local/lib/systemd/user#$sysroot/usr/local/lib/systemd/user#g; s#/usr/lib/systemd/user#$sysroot/usr/lib/systemd/user#g; s#/run/systemd/user#$sysroot/run/systemd/user#g" "$root/scripts/$f" >"$work/plugin/scripts/$f"
done
cp "$root/typesuggest/typesuggest.service" "$work/plugin/typesuggest/"
uninstaller="$work/plugin/scripts/uninstall-typesuggest.sh"

# Stand-ins first on PATH
bin="$work/stubs"
mkdir -p "$bin"
cat >"$bin/systemctl" <<'EOF'
#!/bin/bash
# $STUB_DIR/show.<unit> holds the properties `show` prints (all of them when no -p is
# given); fail_exec makes the full query of typesuggest.service fail; list_units and
# list_unit_files hold what the listings print; fail_list / fail_batch make those fail;
# truncate_batch drops the last unit of a batch; other commands are logged and succeed
args="$*"
echo "$args" >>"$STUB_DIR/systemctl.log"
case $2 in
  list-units)
    [[ -e $STUB_DIR/fail_list ]] && exit 1
    cat "$STUB_DIR/list_units" 2>/dev/null
    exit 0
    ;;
  show-environment)
    [[ -e $STUB_DIR/fail_env ]] && exit 1
    cat "$STUB_DIR/environment" 2>/dev/null
    exit 0
    ;;
  list-unit-files)
    [[ -e $STUB_DIR/fail_list ]] && exit 1
    cat "$STUB_DIR/list_unit_files" 2>/dev/null
    exit 0
    ;;
  show)
    [[ -e $STUB_DIR/fail_show ]] && exit 1
    units=()
    seen=false
    for a in "${@:3}"; do
      if $seen; then units+=("$a"); fi
      [[ $a == -- ]] && seen=true
    done
    if ((${#units[@]} > 1)) || [[ ${units[0]} != typesuggest.service ]]; then
      [[ -e $STUB_DIR/fail_batch ]] && exit 1
      [[ -e $STUB_DIR/truncate_batch ]] && unset 'units[-1]'
      for u in "${units[@]}"; do
        if [[ -f $STUB_DIR/show.$u ]]; then cat "$STUB_DIR/show.$u"; else printf 'Id=%s\nLoadState=not-found\n' "$u"; fi
        echo
      done
      exit 0
    fi
    unit="${units[0]}"
    [[ $args != *" -p "* && -e $STUB_DIR/fail_exec ]] && exit 1
    if [[ $args != *" -p "* ]]; then
      cat "$STUB_DIR/show.$unit"
      exit 0
    fi
    want=" $* "
    while IFS= read -r line; do
      key=${line%%=*}
      [[ $want == *" -p $key "* ]] && printf '%s\n' "$line"
    done <"$STUB_DIR/show.$unit"
    exit 0
    ;;
esac
exit 0
EOF
cat >"$bin/systemd-analyze" <<'EOF'
#!/bin/bash
# `--user unit-paths`: the directories listed in $STUB_DIR/analyze_paths
[[ -e $STUB_DIR/fail_analyze ]] && exit 1
cat "$STUB_DIR/analyze_paths"
EOF
cat >"$bin/mktemp" <<'EOF'
#!/bin/bash
# With STUB_FIXED_MKTEMP set, a plain `mktemp` returns that (created) path every time, so a
# test can plant things at names derived from it; any other call is the real mktemp
if [[ -n ${STUB_FIXED_MKTEMP:-} && $# -eq 0 ]]; then
  : >>"$STUB_FIXED_MKTEMP"
  echo "$STUB_FIXED_MKTEMP"
  exit 0
fi
exec /usr/bin/mktemp "$@"
EOF
cat >"$bin/gum" <<'EOF'
#!/bin/bash
# Says yes to everything except deleting settings
[[ "$*" == *"delete settings"* ]] && exit 1
exit 0
EOF
cat >"$bin/curl" <<'EOF'
#!/bin/bash
# Logs its arguments, then behaves as $STUB_DIR/curl_mode says
echo "$*" >>"$STUB_DIR/curl.log"
out=""
while (($#)); do
  [[ $1 == -o ]] && out=$2
  shift
done
mode="$(cat "$STUB_DIR/curl_mode")"
case $mode in
  big) truncate -s "$(cat "$STUB_DIR/curl_size")" "$out" ;;
  empty) : >"$out" ;;
  timeout) exit 28 ;;
esac
exit 0
EOF
# The installer reads the version with `jq -r .version manifest.json`; CI has no jq
cat >"$bin/jq" <<'EOF'
#!/bin/bash
sed -n 's/^ *"version": *"\([^"]*\)".*/\1/p' "${@: -1}" | head -n1
EOF
chmod +x "$bin/mktemp" "$bin/systemctl" "$bin/systemd-analyze" "$bin/gum" "$bin/curl" "$bin/jq"

# Fresh home with the stand-ins wired up. Sets $h (home) and $STUB_DIR.
new_home() {
  h="$(mktemp -d "$work/${HOME_NAME:-home}.XXXXXX")"
  export STUB_DIR="$h/.stub"
  mkdir -p "$STUB_DIR" "$h/run/systemd" "$h/.local/bin" "$h/.config/systemd/user" "$h/.local/state/typesuggest" "$h/tmp"
  printf '%s\n' "$h/.config/systemd/user" >"$STUB_DIR/analyze_paths"
  printf 'LoadState=not-found\nActiveState=inactive\nUnitFileState=\nFragmentPath=\nDropInPaths=\nExecStart=\n' >"$STUB_DIR/show.typesuggest.service"
  printf 'LoadState=loaded\nActiveState=active\nUnitFileState=enabled\nFragmentPath=\nDropInPaths=\n' >"$STUB_DIR/show.omarchy-fcitx5.service"
}

# A program setup installed (recorded) at ~/.local/bin/typesuggest
install_recorded_program() {
  printf 'program-%s\n' "$RANDOM" >"$h/.local/bin/typesuggest"
  chmod +x "$h/.local/bin/typesuggest"
  printf 'binary %s %s\n' "$(sha256sum "$h/.local/bin/typesuggest" | cut -d' ' -f1)" "$h/.local/bin/typesuggest" >"$h/.local/state/typesuggest/owned-files"
}

# A unit of the user's own, as systemd would report it
custom_unit() {
  local exec_line=$1 frag="$h/.config/systemd/user/typesuggest.service"
  printf '[Service]\nExecStart=/opt/custom/run\n' >"$frag"
  printf 'LoadState=loaded\nActiveState=inactive\nUnitFileState=disabled\nFragmentPath=%s\nDropInPaths=\nExecStart=%s\n' "$frag" "$exec_line" >"$STUB_DIR/show.typesuggest.service"
  # Further lines systemd reports (other command properties), e.g. "ExecReload=..."
  [[ -z ${2:-} ]] || printf '%s\n' "$2" >>"$STUB_DIR/show.typesuggest.service"
}

run_uninstall() {
  out="$(env -u XDG_CONFIG_HOME -u XDG_STATE_HOME "${uenv[@]}" TMPDIR="$h/tmp" HOME="$h" XDG_RUNTIME_DIR="$h/run" XDG_CONFIG_DIRS="$h/xdgc" XDG_DATA_DIRS="$h/xdgd" PATH="$bin:$PATH" STUB_DIR="$STUB_DIR" bash "$uninstaller" ${uargs[@]+"${uargs[@]}"} </dev/null 2>&1)"
  status=$?
}
run_install() {
  out="$(env -u XDG_CONFIG_HOME -u XDG_STATE_HOME HOME="$h" TMPDIR="$h/tmp" PATH="$bin:$PATH" STUB_DIR="$STUB_DIR" bash "$root/scripts/install-typesuggest.sh" </dev/null 2>&1)"
  status=$?
}

exec_line() { # path argv...
  printf '{ path=%s ; argv[]=%s ; ignore_errors=no ; start_time=[n/a] ; stop_time=[n/a] ; pid=0 ; code=(null) ; status=0/0 }' "$1" "${*:2}"
}

uenv=(A_UNUSED=1)
uargs=()
program_kept() { [[ -f $h/.local/bin/typesuggest ]]; }
record_kept() { grep -q '^binary ' "$h/.local/state/typesuggest/owned-files" 2>/dev/null; }

echo "uninstall-typesuggest.sh"

# systemd cannot report the effective command of a retained unit: keep program and record
new_home
install_recorded_program
custom_unit "$(exec_line /opt/custom/run /opt/custom/run)"
touch "$STUB_DIR/fail_exec"
run_uninstall
check "unit command unavailable: program kept" program_kept
check "unit command unavailable: record kept" record_kept
check "unit command unavailable: says so and prints the rm line" grep -q "rm $h/.local/bin/typesuggest" <<<"$out"
check "unit command unavailable: not a clean exit" test "$status" -ne 0
check "unit command unavailable: unit file untouched" test -f "$h/.config/systemd/user/typesuggest.service"

# systemd reports an empty command
new_home
install_recorded_program
custom_unit ""
run_uninstall
check "empty ExecStart: program kept" program_kept
check "empty ExecStart: record kept" record_kept

# systemd reports a relative or unparseable command
new_home
install_recorded_program
custom_unit "{ path=typesuggest ; argv[]=typesuggest }"
run_uninstall
check "relative ExecStart: program kept" program_kept

# The command goes through a wrapper or an interpreter
new_home
install_recorded_program
custom_unit "$(exec_line /usr/bin/env /usr/bin/env typesuggest)"
run_uninstall
check "env wrapper: program kept" program_kept
check "env wrapper: record kept" record_kept
new_home
install_recorded_program
custom_unit "$(exec_line /bin/sh /bin/sh -c "$h/.local/bin/typesuggest")"
run_uninstall
check "sh -c wrapper: program kept" program_kept

# A wrapper script of the user's that mentions typesuggest
new_home
install_recorded_program
printf '#!/bin/sh\nexec typesuggest "$@"\n' >"$h/wrap"
chmod +x "$h/wrap"
custom_unit "$(exec_line "$h/wrap" "$h/wrap")"
run_uninstall
check "wrapper script: program kept" program_kept

# The unit runs the program directly: kept, as before
new_home
install_recorded_program
custom_unit "$(exec_line "$h/.local/bin/typesuggest" "$h/.local/bin/typesuggest")"
run_uninstall
check "unit runs the program: program kept" program_kept
check "unit runs the program: record kept" record_kept

# Positively established that the retained unit runs something else: program removed
new_home
install_recorded_program
printf '#!/bin/sh\necho hi\n' >"$h/other"
chmod +x "$h/other"
custom_unit "$(exec_line "$h/other" "$h/other")"
run_uninstall
check "unit runs something else: program removed" test ! -e "$h/.local/bin/typesuggest"
check "unit runs something else: record dropped" test ! -e "$h/.local/state/typesuggest/owned-files"
check "unit runs something else: unit file kept" test -f "$h/.config/systemd/user/typesuggest.service"

# Any lifecycle command that uses the program keeps it, not only ExecStart
mine="$(exec_line /opt/custom/run /opt/custom/run)"
for prop in ExecStartPre ExecStartPost ExecCondition ExecReload ExecStop ExecStopPost ExecStartEx ExecStartPreEx ExecReloadEx ExecStopEx; do
  new_home
  install_recorded_program
  prog="$h/.local/bin/typesuggest"
  custom_unit "$mine" "$prop=$(exec_line "$prog" "$prog" --flag)"
  run_uninstall
  check "$prop uses the program: program kept" program_kept
  check "$prop uses the program: record kept" record_kept
  check "$prop uses the program: says so" grep -q "still runs it" <<<"$out"
done
# ... through a symlink, or only as an argument, or in a form this cannot read
new_home
install_recorded_program
ln -s "$h/.local/bin/typesuggest" "$h/link"
custom_unit "$mine" "ExecReload=$(exec_line "$h/link" "$h/link")"
run_uninstall
check "ExecReload through a symlink: program kept" program_kept
new_home
install_recorded_program
custom_unit "$mine" "ExecStartPre=$(exec_line /opt/custom/pre /opt/custom/pre --use typesuggest)"
run_uninstall
check "ExecStartPre naming typesuggest in an argument: program kept" program_kept
new_home
install_recorded_program
custom_unit "$mine" "ExecStop=garbage that is not a command"
run_uninstall
check "unreadable ExecStop: program kept" program_kept
check "unreadable ExecStop: record kept" record_kept
new_home
install_recorded_program
custom_unit "$mine" "ExecStopPost=$(exec_line /usr/bin/env /usr/bin/env true)"
run_uninstall
check "ExecStopPost through env: program kept" program_kept
# Lifecycle commands that use something else do not keep it
new_home
install_recorded_program
custom_unit "$mine" "ExecStartPre=$(exec_line /usr/bin/true /usr/bin/true)
ExecReload=$(exec_line /usr/bin/true /usr/bin/true -x)
ExecMainPID=0"
run_uninstall
check "lifecycle commands of something else: program removed" test ! -e "$h/.local/bin/typesuggest"

# A drop-in that adds ExecStartPre, read from the file (effective output does not show it)
new_home
install_recorded_program
custom_unit "$mine"
mkdir -p "$h/.config/systemd/user/typesuggest.service.d"
printf '[Service]\nExecStartPre=%%h/.local/bin/typesuggest --check\n' >"$h/.config/systemd/user/typesuggest.service.d/pre.conf"
run_uninstall
check "drop-in adds ExecStartPre: program kept" program_kept
check "drop-in adds ExecStartPre: record kept" record_kept
# The same drop-in as systemd reports it
new_home
install_recorded_program
custom_unit "$mine" "ExecStartPre=$(exec_line "$h/.local/bin/typesuggest" "$h/.local/bin/typesuggest" --check)"
mkdir -p "$h/.config/systemd/user/typesuggest.service.d"
printf '[Service]\nExecStartPre=/opt/x/other\n' >"$h/.config/systemd/user/typesuggest.service.d/pre.conf"
run_uninstall
check "effective ExecStartPre with a drop-in: program kept" program_kept
# A drop-in with a variable this cannot resolve
new_home
install_recorded_program
custom_unit "$mine"
mkdir -p "$h/.config/systemd/user/typesuggest.service.d"
printf '[Service]\nExecReload=${PROG} reload\n' >"$h/.config/systemd/user/typesuggest.service.d/r.conf"
run_uninstall
check "drop-in with an unresolvable ExecReload: program kept" program_kept

# Another unit that uses the program, with or without a typesuggest.service of its own
new_home
install_recorded_program
printf '[Service]\nExecStart=%%h/.local/bin/typesuggest --daemon\n' >"$h/.config/systemd/user/other.service"
run_uninstall
check "another unit runs the program: program kept" program_kept
check "another unit runs the program: record kept" record_kept
new_home
install_recorded_program
printf '[Service]\nExecStartPost=/opt/x/notify\nExecStop=/usr/bin/true\n' >"$h/.config/systemd/user/other.service"
run_uninstall
check "another unit that does not use the program: program removed" test ! -e "$h/.local/bin/typesuggest"

# Units outside the usual directories and units only the manager knows
new_home
install_recorded_program
prog="$h/.local/bin/typesuggest"
mkdir -p "$h/run/systemd/generator"
printf '[Service]\nExecStart=%s run\n' "$prog" >"$h/run/systemd/generator/gen.service"
run_uninstall
check "unit only in the generator dir: program kept" program_kept
check "unit only in the generator dir: record kept" record_kept
new_home
install_recorded_program
mkdir -p "$h/run/systemd/transient"
printf '[Service]\nExecStart=%%h/.local/bin/typesuggest\n' >"$h/run/systemd/transient/run-u1.service"
run_uninstall
check "transient unit: program kept" program_kept
new_home
install_recorded_program
mkdir -p "$h/extra"
printf '%s\n%s\n' "$h/.config/systemd/user" "$h/extra" >"$STUB_DIR/analyze_paths"
printf '[Service]\nExecStopPost=%%h/.local/bin/typesuggest --cleanup\n' >"$h/extra/x.service"
run_uninstall
check "unit in a directory systemd-analyze reports: program kept" program_kept
new_home
install_recorded_program
echo "loaded.service loaded active running A loaded unit" >"$STUB_DIR/list_units"
printf 'Id=loaded.service\nExecStart=%s\n' "$(exec_line "$h/.local/bin/typesuggest" "$h/.local/bin/typesuggest")" >"$STUB_DIR/show.loaded.service"
run_uninstall
check "loaded unit known only to systemctl: program kept" program_kept
check "loaded unit known only to systemctl: record kept" record_kept
new_home
install_recorded_program
echo "foo.socket enabled enabled" >"$STUB_DIR/list_unit_files"
printf 'Id=foo.socket\nExecStartPre=%s\n' "$(exec_line "$h/.local/bin/typesuggest" "$h/.local/bin/typesuggest" --pre)" >"$STUB_DIR/show.foo.socket"
run_uninstall
check "socket unit with ExecStartPre reported by systemctl: program kept" program_kept
new_home
install_recorded_program
printf '[Socket]\nListenStream=/run/x\nExecStartPre=%%h/.local/bin/typesuggest --pre\n' >"$h/.config/systemd/user/foo.socket"
run_uninstall
check "socket unit file with ExecStartPre: program kept" program_kept
# File permissions do not stop root (CI runs as root), so these run only as a normal user
if ((EUID != 0)); then
new_home
install_recorded_program
printf '[Service]\nExecStart=/opt/x/run\n' >"$h/.config/systemd/user/unreadable.service"
chmod 000 "$h/.config/systemd/user/unreadable.service"
run_uninstall
check "unreadable unit file: program kept" program_kept
check "unreadable unit file: says so and prints the rm line" grep -q "cannot read" <<<"$out"
chmod 600 "$h/.config/systemd/user/unreadable.service"
new_home
install_recorded_program
mkdir -p "$h/extra/sub"
printf '%s\n%s\n' "$h/.config/systemd/user" "$h/extra" >"$STUB_DIR/analyze_paths"
chmod 000 "$h/extra/sub"
run_uninstall
check "unreadable subdirectory: program kept" program_kept
chmod 700 "$h/extra/sub"
new_home
install_recorded_program
mkdir -p "$h/extra"
printf '%s\n' "$h/extra" >"$STUB_DIR/analyze_paths"
chmod 000 "$h/extra"
run_uninstall
check "unreadable unit directory: program kept" program_kept
chmod 700 "$h/extra"
fi
for f in fail_analyze fail_list fail_batch truncate_batch; do
  new_home
  install_recorded_program
  echo "a.service loaded active running A" >"$STUB_DIR/list_units"
  printf 'Id=a.service\nExecStart=%s\n' "$(exec_line /usr/bin/true /usr/bin/true)" >"$STUB_DIR/show.a.service"
  touch "$STUB_DIR/$f"
  run_uninstall
  check "$f: program kept" program_kept
  check "$f: record kept" record_kept
  check "$f: prints the rm line" grep -q "rm $h/.local/bin/typesuggest" <<<"$out"
done
: >"$work/empty"
new_home
install_recorded_program
: >"$STUB_DIR/analyze_paths"
run_uninstall
check "empty unit search path: program kept" program_kept
# Everything the manager has loaded is known and none of it uses the program
new_home
install_recorded_program
printf 'a.service loaded active running A\nb.socket loaded active listening B\n' >"$STUB_DIR/list_units"
printf 'Id=a.service\nExecStart=%s\nExecReload=%s\n' "$(exec_line /usr/bin/true /usr/bin/true)" "$(exec_line /usr/bin/true /usr/bin/true -r)" >"$STUB_DIR/show.a.service"
printf 'Id=b.socket\nExecStartPre=%s\n' "$(exec_line /usr/bin/true /usr/bin/true)" >"$STUB_DIR/show.b.socket"
run_uninstall
check "loaded units that do not use the program: program removed" test ! -e "$h/.local/bin/typesuggest"

# Unit files as systemd reads them: continuations, comments, CRLF, legacy directives
unit_case() { # name, file text (printf format); expects the program kept unless $3 = removed
  new_home
  install_recorded_program
  # shellcheck disable=SC2059
  printf "$2" >"$h/.config/systemd/user/tpl@.service"
  run_uninstall
  if [[ ${3:-kept} == removed ]]; then
    check "$1: program removed" test ! -e "$h/.local/bin/typesuggest"
  else
    check "$1: program kept" program_kept
    check "$1: record kept" record_kept
  fi
}
unit_case "unloaded template, command on a continuation line" '[Service]\nExecStart=\\\n  %%h/.local/bin/typesuggest --inst %%i\n'
unit_case "continuation with an interleaved comment" '[Service]\nExecStart=\\\n# a comment inside the continuation\n  %%h/.local/bin/typesuggest\n'
unit_case "continuation with an interleaved semicolon comment" '[Service]\nExecStartPre=/usr/bin/true \\\n; note\n  %%h/.local/bin/typesuggest\n'
unit_case "backslash at the end of the file" '[Service]\nExecStart=/opt/x/run \\'
unit_case "CRLF line endings" '[Service]\r\nExecStart=%%h/.local/bin/typesuggest\r\n'
unit_case "CRLF with a continuation" '[Service]\r\nExecStart=\\\r\n%%h/.local/bin/typesuggest\r\n'
unit_case "legacy .include directive" '.include /opt/x/other.service\n[Service]\nExecStart=/opt/x/run\n'
unit_case "unclosed quote" '[Service]\nExecStart=/opt/x/run "unterminated\n'
unit_case "unknown specifier in the program" '[Service]\nExecStart=/opt/x/%%z/run\n'
unit_case "indented key" '[Service]\n   ExecStop = %%h/.local/bin/typesuggest stop\n'
unit_case "multi-line command of something else" '[Service]\nExecStart=/usr/bin/true \\\n  --flag \\\n  --other\n' removed

# Command lines as systemd tokenizes them: quotes, escapes, prefixes, several commands.
# @H@ stands for the test home; "$h/my bin/ts link" is a symlink to the program.
unit_case2() { # name, file text with @H@, [removed]
  new_home
  install_recorded_program
  mkdir -p "$h/my bin"
  ln -s "$h/.local/bin/typesuggest" "$h/my bin/ts link"
  printf '#!/bin/sh\necho other\n' >"$h/my bin/other tool"
  chmod +x "$h/my bin/other tool"
  # shellcheck disable=SC2059
  printf "${2//@H@/$h}" >"$h/.config/systemd/user/tpl@.service"
  run_uninstall
  if [[ ${3:-kept} == removed ]]; then
    check "$1: program removed" test ! -e "$h/.local/bin/typesuggest"
  else
    check "$1: program kept" program_kept
    check "$1: record kept" record_kept
  fi
}
unit_case2 "double-quoted program path with spaces" '[Service]\nExecStart="@H@/my bin/ts link" --x\n'
unit_case2 "single-quoted program path with spaces" "[Service]\nExecStart='@H@/my bin/ts link' --x\n"
unit_case2 "program path with \\s escapes" '[Service]\nExecStart=@H@/my\\sbin/ts\\slink\n'
unit_case2 "program path with \\x20 escapes" '[Service]\nExecStart=@H@/my\\x20bin/ts\\x20link\n'
unit_case2 "@ prefix with an argv0 override" '[Service]\nExecStart=@"@H@/my bin/ts link" argv0 --x\n'
unit_case2 "stacked prefixes" '[Service]\nExecStart=-:!!"@H@/my bin/ts link"\n'
unit_case2 "quoted piece joined to the rest of the word" '[Service]\nExecStart=@H@/"my bin"/ts" link"\n'
unit_case2 "second command after a semicolon" '[Service]\nExecStart=/usr/bin/true ; "@H@/my bin/ts link"\n'
unit_case2 "quoted argument naming the program" '[Service]\nExecStart=/usr/bin/true "--bin=@H@/.local/bin/typesuggest"\n'
unit_case2 "escaped argument naming the program" '[Service]\nExecStart=/usr/bin/true @H@/.local/bin/typesugg\\x65st\n'
unit_case2 "bad escape" '[Service]\nExecStart=/usr/bin/true "a\\qb"\n'
unit_case2 "bad hex escape" '[Service]\nExecStart=/usr/bin/true \\x2\n'
unit_case2 "unclosed quote in a program path with spaces" '[Service]\nExecStart="@H@/my bin/ts link\n'
unit_case2 "bare name that may resolve through ExecSearchPath" '[Service]\nExecSearchPath=@H@/.local/bin\nExecStart=typesuggest\n'
unit_case2 "quoted path of something else" '[Service]\nExecStart="@H@/my bin/other tool" --x\n' removed
unit_case2 "escaped semicolon is an argument" '[Service]\nExecStart=/usr/bin/true \; "@H@/my bin/other tool"\n' removed
HOME_NAME="home with space" unit_case "home with a space and %h" '[Service]\nExecStart=%%h/.local/bin/typesuggest\n'
HOME_NAME="home with space" unit_case "home with a space, unrelated command" '[Service]\nExecStart=/usr/bin/true\n' removed
new_home
install_recorded_program
custom_unit "$mine"
sed -i 's|^DropInPaths=.*|DropInPaths=/nonexistent dir/with space/x.conf|' "$STUB_DIR/show.typesuggest.service"
run_uninstall
check "drop-in path list this cannot split: program kept" program_kept

# What systemd would expand before running a command: specifiers, $VARIABLES, environment files
unit_case3() { # name, unit file name, text with @H@ (printf), [removed]; ENVTXT = contents of @H@/env
  new_home
  install_recorded_program
  if [[ -n ${ENVTXT:-} ]]; then printf '%s\n' "$ENVTXT" | sed "s#@H@#$h#g" >"$h/env"; fi
  # shellcheck disable=SC2059
  printf "${3//@H@/$h}" >"$h/.config/systemd/user/$2"
  run_uninstall
  if [[ ${4:-kept} == removed ]]; then
    check "$1: program removed" test ! -e "$h/.local/bin/typesuggest"
  else
    check "$1: program kept" program_kept
    check "$1: record kept" record_kept
  fi
}
unit_case3 "argument that expands to the program through %S/.." wrap.service '[Service]\nExecStart=/opt/wrap %%S/../bin/typesuggest\n'
unit_case3 "argument %h/.local/bin/typesuggest" wrap.service '[Service]\nExecStart=/opt/wrap %%h/.local/bin/typesuggest\n'
unit_case3 "argument \$TOOL from Environment=" wrap.service '[Service]\nEnvironment=TOOL=@H@/.local/bin/typesuggest\nExecStart=/opt/wrap $TOOL\n'
unit_case3 "argument \${TOOL} from Environment= in a drop-in-less unit with quotes" wrap.service '[Service]\nEnvironment="TOOL=@H@/.local/bin/typesuggest" OTHER=x\nExecStart=/opt/wrap --bin ${TOOL}\n'
ENVTXT='# comment
TOOL=@H@/.local/bin/typesuggest' unit_case3 "argument \$TOOL from EnvironmentFile=" wrap.service '[Service]\nEnvironmentFile=@H@/env\nExecStart=/opt/wrap $TOOL\n'
ENVTXT="TOOL='@H@/.local/bin/typesuggest'" unit_case3 "quoted value in an EnvironmentFile" wrap.service '[Service]\nEnvironmentFile=-@H@/env\nExecStart=/opt/wrap $TOOL\n'
unit_case3 "variable set by nothing visible" wrap.service '[Service]\nExecStart=/opt/wrap $NOWHERE\n'
unit_case3 "missing EnvironmentFile" wrap.service '[Service]\nEnvironmentFile=@H@/missing\nExecStart=/opt/wrap --x\n'
unit_case3 "missing optional EnvironmentFile and a variable from it" wrap.service '[Service]\nEnvironmentFile=-@H@/missing\nExecStart=/opt/wrap $TOOL\n'
ENVTXT='A=b \' unit_case3 "EnvironmentFile line continuation" wrap.service '[Service]\nEnvironmentFile=@H@/env\nExecStart=/opt/wrap $A\n'
unit_case3 "unloaded template with %i in an argument" wrap@.service '[Service]\nExecStart=/usr/bin/true --x=%%i\n'
unit_case3 "unloaded template with %f in an argument" wrap@.service '[Service]\nExecStart=/usr/bin/true %%f\n'
unit_case3 "unknown specifier in an argument" wrap.service '[Service]\nExecStart=/usr/bin/true %%z\n'
# Things that resolve and are not the program
unit_case3 "resolvable specifiers and runtime variables" wrap.service '[Service]\nExecStart=/usr/bin/true %%n %%N %%p %%i %%t %%u %%h/x\nExecReload=/bin/kill -HUP $MAINPID\nExecStop=/bin/echo ${EXIT_STATUS} $HOME\n' removed
ENVTXT='TOOL=/opt/other/tool' unit_case3 "variables from an EnvironmentFile that are not the program" wrap.service '[Service]\nEnvironmentFile=@H@/env\nExecStart=/opt/wrap $TOOL\n' removed

# Loaded units: systemd's own expanded commands, with their environment
new_home
install_recorded_program
echo "tpl@x.service loaded active running" >"$STUB_DIR/list_units"
printf 'Id=tpl@x.service\nExecStart=%s\n' "$(exec_line /opt/wrap /opt/wrap "$h/.local/bin/typesuggest")" >"$STUB_DIR/show.tpl@x.service"
run_uninstall
check "loaded template instance, program in its expanded argv: program kept" program_kept
new_home
install_recorded_program
echo "tpl@x.service loaded active running" >"$STUB_DIR/list_units"
printf 'Id=tpl@x.service\nExecStart=%s\n' "$(exec_line /opt/wrap /opt/wrap --x=x)" >"$STUB_DIR/show.tpl@x.service"
run_uninstall
check "loaded template instance, nothing to do with the program: program removed" test ! -e "$h/.local/bin/typesuggest"
new_home
install_recorded_program
echo "w.service loaded active running" >"$STUB_DIR/list_units"
printf 'Id=w.service\nEnvironment=TOOL=%s\nExecStart=%s\n' "$h/.local/bin/typesuggest" "$(exec_line /opt/wrap /opt/wrap '$TOOL')" >"$STUB_DIR/show.w.service"
run_uninstall
check "loaded unit, \$TOOL from its Environment: program kept" program_kept
new_home
install_recorded_program
printf 'TOOL=%s\n' "$h/.local/bin/typesuggest" >"$h/env"
echo "w.service loaded active running" >"$STUB_DIR/list_units"
printf 'Id=w.service\nEnvironmentFiles=%s (ignore_errors=no)\nExecStart=%s\n' "$h/env" "$(exec_line /opt/wrap /opt/wrap '${TOOL}')" >"$STUB_DIR/show.w.service"
run_uninstall
check "loaded unit, \$TOOL from its EnvironmentFiles: program kept" program_kept
new_home
install_recorded_program
echo "w.service loaded active running" >"$STUB_DIR/list_units"
printf 'Id=w.service\nEnvironmentFiles=%s (ignore_errors=no)\nExecStart=%s\n' "$h/missing" "$(exec_line /opt/wrap /opt/wrap --x)" >"$STUB_DIR/show.w.service"
run_uninstall
check "loaded unit, missing EnvironmentFile: program kept" program_kept
new_home
install_recorded_program
echo "w.service loaded active running" >"$STUB_DIR/list_units"
printf 'Id=w.service\nExecStart=%s\n' "$(exec_line /opt/wrap /opt/wrap '$UNSET_VAR')" >"$STUB_DIR/show.w.service"
run_uninstall
check "loaded unit, variable set by nothing visible: program kept" program_kept
new_home
install_recorded_program
echo "w.service loaded active running" >"$STUB_DIR/list_units"
printf 'Id=w.service\nExecStart=%s\n' "$(exec_line /opt/wrap /opt/wrap '$FROM_MANAGER')" >"$STUB_DIR/show.w.service"
echo "FROM_MANAGER=/opt/other" >"$STUB_DIR/environment"
run_uninstall
check "variable from the manager's environment: program removed" test ! -e "$h/.local/bin/typesuggest"
new_home
install_recorded_program
echo "w.service loaded active running" >"$STUB_DIR/list_units"
printf 'Id=w.service\nExecStart=%s\n' "$(exec_line /opt/wrap /opt/wrap '$FROM_MANAGER')" >"$STUB_DIR/show.w.service"
printf 'FROM_MANAGER=%s\n' "$h/.local/bin/typesuggest" >"$STUB_DIR/environment"
run_uninstall
check "variable from the manager's environment naming the program: program kept" program_kept
new_home
install_recorded_program
touch "$STUB_DIR/fail_env"
run_uninstall
check "show-environment failing: program kept" program_kept

# --remove-program-anyway
new_home
install_recorded_program
printf '[Service]\nExecStart=/usr/bin/true --x=%%i\n' >"$h/.config/systemd/user/wrap@.service"
run_uninstall
check "unresolvable template without the option: program kept" program_kept
check "unresolvable template: the unit and the option are named" bash -c "grep -q 'wrap@.service' <<<\"\$1\" && grep -q -- '--remove-program-anyway' <<<\"\$1\"" _ "$out"
check "unresolvable template: not a clean exit" test "$status" -ne 0
uargs=(--remove-program-anyway)
run_uninstall
check "unresolvable template with --remove-program-anyway: program removed" test ! -e "$h/.local/bin/typesuggest"
check "unresolvable template with --remove-program-anyway: record dropped" test ! -e "$h/.local/state/typesuggest/owned-files"
# the override never removes a program the main unit references
new_home
install_recorded_program
printf '[Service]\nExecStart=/usr/bin/true --x=%%i\n' >"$h/.config/systemd/user/wrap@.service"
custom_unit "$(exec_line "$h/.local/bin/typesuggest" "$h/.local/bin/typesuggest")"
run_uninstall
check "main unit uses the program, with the option: program kept" program_kept
new_home
install_recorded_program
printf '[Service]\nExecStart=%%h/.local/bin/typesuggest\n' >"$h/.config/systemd/user/direct.service"
printf '[Service]\nExecStart=/usr/bin/true --x=%%i\n' >"$h/.config/systemd/user/wrap@.service"
run_uninstall
check "another unit runs the program directly, with the option: program kept" program_kept
# only the recorded file
new_home
install_recorded_program
printf 'changed\n' >>"$h/.local/bin/typesuggest"
printf '[Service]\nExecStart=/usr/bin/true --x=%%i\n' >"$h/.config/systemd/user/wrap@.service"
run_uninstall
check "option with a program that is not the recorded file: program kept" program_kept
# a failed tool is not overridable
new_home
install_recorded_program
touch "$STUB_DIR/fail_analyze"
run_uninstall
check "systemd-analyze failing, with the option: program kept" program_kept
uargs=()
# the option is a flag, never an environment variable; unknown options are refused
new_home
install_recorded_program
printf '[Service]\nExecStart=/usr/bin/true --x=%%i\n' >"$h/.config/systemd/user/wrap@.service"
uenv=(TYPESUGGEST_REMOVE_PROGRAM_ANYWAY=1 REMOVE_PROGRAM_ANYWAY=1)
run_uninstall
check "environment variables do not override: program kept" program_kept
uenv=(A_UNUSED=1)
uargs=(--bogus)
run_uninstall
check "unknown option: refused" test "$status" -eq 2
check "unknown option: nothing removed" program_kept
uargs=()

# Temporary names: nothing is derived from another temporary path, and nothing is followed
new_home
install_recorded_program
printf 'victim\n' >"$h/victim"
want="$(sha256sum "$h/victim" | cut -d' ' -f1)"
export STUB_FIXED_MKTEMP="$h/tmp/fixed"
ln -s "$h/victim" "$h/tmp/fixed.status"
printf '[Service]\nExecStart=/opt/x/run\n' >"$h/.config/systemd/user/o.service"
run_uninstall
check "planted link at a suffixed temp name: not followed" test "$(sha256sum "$h/victim" | cut -d' ' -f1)" == "$want"
check "planted link at a suffixed temp name: scan still completes" test ! -e "$h/.local/bin/typesuggest"
unset STUB_FIXED_MKTEMP
check "no temporary files left behind" test -z "$(find "$h/tmp" -mindepth 1 ! -name fixed ! -name fixed.status)"

# An isolation switch in the environment does not narrow the scan
new_home
install_recorded_program
mkdir -p "$work/outside"
printf '%s\n' "$work/outside" >"$STUB_DIR/analyze_paths"
printf '[Service]\nExecStart=%s\n' "$h/.local/bin/typesuggest" >"$work/outside/x.service"
uenv=(TYPESUGGEST_TEST_ISOLATED=1 TYPESUGGEST_TEST_ISOLATE=1)
run_uninstall
check "isolation variables are ignored: unit outside HOME still counts" program_kept
uenv=(A_UNUSED=1)
rm -rf "$work/outside"
check "the shipped scripts contain no test switch" bash -c "! grep -n 'TYPESUGGEST_TEST' '$root/scripts/uninstall-typesuggest.sh' '$root/scripts/install-typesuggest.sh' '$root/scripts/typesuggest-unit-lib.sh'"

# No unit at all: program removed
new_home
install_recorded_program
run_uninstall
check "no unit: program removed" test ! -e "$h/.local/bin/typesuggest"
check "no unit: clean exit" test "$status" -eq 0

# A unit that cannot be queried at all: nothing removed
new_home
install_recorded_program
touch "$STUB_DIR/fail_show"
run_uninstall
check "systemd unreachable: program kept" program_kept

echo "install-typesuggest.sh (download)"

cap=67108864
for mode in big empty timeout; do
  new_home
  echo "$mode" >"$STUB_DIR/curl_mode"
  echo $((cap + 1)) >"$STUB_DIR/curl_size"
  run_install
  check "download $mode: setup fails" test "$status" -ne 0
  check "download $mode: no program installed" test ! -e "$h/.local/bin/typesuggest"
  check "download $mode: no ownership record" test ! -e "$h/.local/state/typesuggest/owned-files"
  check "download $mode: nothing left in the temp dir" test -z "$(ls -A "$h/tmp")"
  check "download $mode: no systemctl change" bash -c "! grep -qE 'disable|enable|stop|start|daemon-reload' '$STUB_DIR/systemctl.log'"
done
new_home
echo big >"$STUB_DIR/curl_mode"
echo $((cap + 1)) >"$STUB_DIR/curl_size"
run_install
check "oversized download: says so" grep -q "larger than" <<<"$out"
for flag in --connect-timeout --max-time --speed-limit --speed-time --max-filesize "--proto =https"; do
  check "curl is run with $flag" grep -q -- "$flag" "$STUB_DIR/curl.log"
done
check "curl has a byte cap of $cap" grep -q -- "--max-filesize $cap" "$STUB_DIR/curl.log"

printf '\n%d passed, %d failed\n' "$pass" "$failed"
((failed == 0))
