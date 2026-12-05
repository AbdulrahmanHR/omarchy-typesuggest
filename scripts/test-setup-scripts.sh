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

# Stand-ins first on PATH
bin="$work/stubs"
mkdir -p "$bin"
cat >"$bin/systemctl" <<'EOF'
#!/bin/bash
# $STUB_DIR/show.<unit> holds the properties `show` prints; fail_exec makes any
# query that asks for ExecStart fail; other commands are logged and succeed
args="$*"
echo "$args" >>"$STUB_DIR/systemctl.log"
if [[ $2 == show ]]; then
  unit="${*: -1}"
  [[ $args == *ExecStart* && -e $STUB_DIR/fail_exec ]] && exit 1
  [[ -e $STUB_DIR/fail_show ]] && exit 1
  want=" $* "
  while IFS= read -r line; do
    key=${line%%=*}
    [[ $want == *" -p $key "* ]] && printf '%s\n' "$line"
  done <"$STUB_DIR/show.$unit"
  exit 0
fi
exit 0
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
chmod +x "$bin/systemctl" "$bin/gum" "$bin/curl" "$bin/jq"

# Fresh home with the stand-ins wired up. Sets $h (home) and $STUB_DIR.
new_home() {
  h="$(mktemp -d "$work/home.XXXXXX")"
  export STUB_DIR="$h/.stub"
  mkdir -p "$STUB_DIR" "$h/.local/bin" "$h/.config/systemd/user" "$h/.local/state/typesuggest" "$h/tmp"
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
}

run_uninstall() {
  out="$(env -u XDG_CONFIG_HOME -u XDG_STATE_HOME HOME="$h" PATH="$bin:$PATH" STUB_DIR="$STUB_DIR" bash "$root/scripts/uninstall-typesuggest.sh" </dev/null 2>&1)"
  status=$?
}
run_install() {
  out="$(env -u XDG_CONFIG_HOME -u XDG_STATE_HOME HOME="$h" TMPDIR="$h/tmp" PATH="$bin:$PATH" STUB_DIR="$STUB_DIR" bash "$root/scripts/install-typesuggest.sh" </dev/null 2>&1)"
  status=$?
}

exec_line() { # path argv...
  printf '{ path=%s ; argv[]=%s ; ignore_errors=no ; start_time=[n/a] ; stop_time=[n/a] ; pid=0 ; code=(null) ; status=0/0 }' "$1" "${*:2}"
}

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
