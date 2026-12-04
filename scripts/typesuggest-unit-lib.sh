# Shared by install-typesuggest.sh and uninstall-typesuggest.sh (sourced, not run).
# Decides whether TypeSuggest may manage typesuggest.service, so that setup and removal
# apply the same rule before they change service state.
#
# The caller defines: plugin_dir, target, service_file, owned_state_file, packaged_unit,
# and the colour variables dim and reset.

# Ownership records (owned-files, "kind sha path"). Before setup publishes a file
# its record is "kind pending:<sha of the exact content> path"; a file is only
# ever treated as setup's if its current SHA-256 equals that sha. Records are
# replaced atomically and synced. (typesuggest writes the same records for the
# service unit it creates.)
write_owned_records() {
  local dir tmp_state
  dir="$(dirname "$owned_state_file")"
  mkdir -p "$dir"
  if (($# == 0)); then
    rm -f -- "$owned_state_file"
    return
  fi
  tmp_state="$(mktemp "$dir/.owned-files.XXXXXX")"
  if printf '%s\n' "$@" >"$tmp_state" && sync -- "$tmp_state" && mv -f -- "$tmp_state" "$owned_state_file"; then
    sync -- "$dir" 2>/dev/null || true # best effort: not every filesystem can sync a directory
    return 0
  fi
  rm -f -- "$tmp_state"
  return 1
}

# Sets the record of one kind ("kind sha path"), keeping the others; an empty sha drops it
set_owned_record() {
  local kind=$1 sha=$2 path=$3 line keep=()
  if [[ -f $owned_state_file ]]; then
    while IFS= read -r line || [[ -n $line ]]; do
      if [[ -n $line && $line != "$kind "* ]]; then keep+=("$line"); fi
    done <"$owned_state_file"
  fi
  if [[ -n $sha ]]; then keep+=("$kind $sha $path"); fi
  write_owned_records "${keep[@]}"
}

# ~/... form of a path, for display
tidy() {
  printf '%s' "${1/#"$HOME"/\~}"
}

# Makes the record final once the file is published
record_owned_file() {
  local kind=$1 path=$2
  set_owned_record "$kind" "$(sha256sum "$path" | cut -d' ' -f1)" "$path"
}

# Succeeds only if setup recorded this file (final record, or pending:<sha>) and its
# current content has exactly the recorded SHA-256. Rollback removes a file only then:
# a file that merely appeared where the snapshot found none may be the user's.
owned_file_is_ours() {
  local kind=$1 path=$2 line rec_kind rec_sha rec_path
  [[ -f $path && ! -L $path && -f $owned_state_file ]] || return 1
  while IFS= read -r line || [[ -n $line ]]; do
    IFS=' ' read -r rec_kind rec_sha rec_path <<<"$line"
    if [[ $rec_kind == "$kind" && $rec_path == "$path" ]]; then
      rec_sha=${rec_sha#pending:}
      [[ $rec_sha =~ ^[0-9a-f]{64}$ ]] || return 1
      [[ "$(sha256sum -- "$path" | cut -d' ' -f1)" == "$rec_sha" ]]
      return
    fi
  done <"$owned_state_file"
  return 1
}

# Setup manages typesuggest.service only if it is the packaged unit, the user unit
# setup created (recorded in owned-files with the SHA-256 it still has), or does not
# exist yet (the program then creates and records one). A drop-in
# (typesuggest.service.d) can change what the unit runs, so it counts as custom.
# The unit TypeSuggest generates: the bundled template (unchanged since 1.0.0; if it
# ever changes, keep the old text too so units from earlier versions stay
# recognised) with ExecStart pointing at the program.
unit_template="$plugin_dir/typesuggest/typesuggest.service"
render_unit() {
  local line exec=$1
  [[ $exec == *[[:space:]]* ]] && exec="\"$exec\""
  while IFS= read -r line || [[ -n $line ]]; do
    if [[ $line == "ExecStart=/usr/bin/typesuggest" ]]; then
      printf 'ExecStart=%s\n' "$exec"
    else
      printf '%s\n' "$line"
    fi
  done <"$unit_template"
}

# A user unit from before ownership records existed is ours if, and only if, its
# bytes equal a unit TypeSuggest generates for one of the paths it has used: the
# packaged and ~/.local/bin programs (also with systemd's %h) and this install's.
# A file equal to our own output has nothing the user wrote in it.
unit_is_generated() {
  local sha cand
  [[ -f $unit_template && -f $1 && ! -L $1 ]] || return 1
  sha="$(sha256sum -- "$1" | cut -d' ' -f1)"
  for cand in "$target" "$(readlink -f -- "$target" 2>/dev/null || true)" "$HOME/.local/bin/typesuggest" /usr/bin/typesuggest '%h/.local/bin/typesuggest'; do
    [[ -n $cand ]] || continue
    [[ "$(render_unit "$cand" | sha256sum | cut -d' ' -f1)" == "$sha" ]] && return 0
  done
  return 1
}

# Asks systemd what typesuggest.service is right now. Returns 0 if setup may manage it,
# 1 if it is a custom unit (entitlement_why says which) and 2 if that could not be
# found out. It is run again before every service operation, forward and in
# rollback, because the unit can change at any time (during the download, or by a
# daemon-reload).
entitlement_why=""
unit_entitlement() {
  local out key val load="" frag="" dropins=""
  entitlement_why=""
  out="$(systemctl --user show -p FragmentPath -p DropInPaths -p LoadState -- typesuggest.service 2>/dev/null)" ||
    { entitlement_why="the systemd user manager did not answer"; return 2; }
  while IFS== read -r key val; do
    case $key in
      LoadState) load=$val ;;
      FragmentPath) frag=$val ;;
      DropInPaths) dropins=$val ;;
    esac
  done <<<"$out"
  [[ -n $load ]] || { entitlement_why="systemctl gave no unit state"; return 2; }
  if [[ -n $dropins ]]; then
    entitlement_why="drop-ins: $dropins"
  elif [[ -e $service_file || -L $service_file ]]; then
    if [[ -n $frag && $frag != "$service_file" ]]; then
      entitlement_why="$service_file"
    elif ! owned_file_is_ours "systemd-unit" "$service_file"; then
      if unit_is_generated "$service_file"; then
        printf '%s%s: written by TypeSuggest before ownership records existed; recording it%s\n' "$dim" "$(tidy "$service_file")" "$reset"
        record_owned_file "systemd-unit" "$service_file" ||
          { entitlement_why="could not record $service_file"; return 2; }
      else
        entitlement_why="$service_file"
      fi
    fi
  elif [[ -n $frag && $frag != "$packaged_unit" ]]; then
    entitlement_why="$frag"
  fi
  [[ -z $entitlement_why ]]
}
