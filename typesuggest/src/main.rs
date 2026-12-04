use std::os::fd::{FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use typesuggest::clicks::{self, EventSocket, HyprEvent};
use typesuggest::config::{
    BarPosition, CliOverrides, Config, ConfigSource, config_line, parse_bar_scale, with_setting,
};
use typesuggest::dict::{Dictionary, is_learnable_word};
use typesuggest::engine::Engine;
use wayland_client::Connection;

mod owned;

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Exit status when another input method holds the seat (see RestartPreventExitStatus in the unit)
const EXIT_IME_UNAVAILABLE: i32 = 3;
const DEFAULT_SERVICE_UNIT: &str = include_str!("../typesuggest.service");

/// Where distribution packages (e.g. the AUR package) install the unit
const PACKAGED_SERVICE_UNIT: &str = "/usr/lib/systemd/user/typesuggest.service";

/// The unit for this binary: the packaged one points at /usr/bin; a manual install (e.g. into
/// ~/.local/bin) gets ExecStart pointed at wherever this executable actually is
fn service_unit_for(exe: &Path) -> String {
    render_unit(DEFAULT_SERVICE_UNIT, exe)
}

fn render_unit(template: &str, exe: &Path) -> String {
    let exe = exe.to_string_lossy();
    let exec = if exe.contains(char::is_whitespace) {
        format!("\"{}\"", exe)
    } else {
        exe.into_owned()
    };
    template.replace(
        "ExecStart=/usr/bin/typesuggest",
        &format!("ExecStart={}", exec),
    )
}

/// Every unit template TypeSuggest has generated a user unit from. The bundled one has not changed
/// since 1.0.0 (checked in git history); if it ever does, keep the old text here so units written
/// by earlier versions are still recognised.
const UNIT_TEMPLATES: [&str; 1] = [DEFAULT_SERVICE_UNIT];

/// The ExecStart targets a TypeSuggest-written user unit can have: the packaged path, the
/// ~/.local/bin install (absolute, and with systemd's %h specifier, as written by earlier
/// development builds), and this very executable
fn unit_exec_candidates() -> Vec<PathBuf> {
    let mut candidates = vec![
        PathBuf::from("/usr/bin/typesuggest"),
        PathBuf::from("%h/.local/bin/typesuggest"),
    ];
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(PathBuf::from(home).join(".local/bin/typesuggest"));
    }
    if let Ok(exe) = std::env::current_exe().and_then(|p| p.canonicalize()) {
        candidates.push(exe);
    }
    candidates
}

/// Whether `content` is, byte for byte, a unit TypeSuggest itself generates (or has generated).
/// A file equal to our own output has nothing the user wrote in it, so treating it as ours can
/// never lose or misattribute anything of theirs.
fn is_generated_unit(content: &[u8], candidates: &[PathBuf]) -> bool {
    UNIT_TEMPLATES.iter().any(|template| {
        candidates
            .iter()
            .any(|exe| render_unit(template, exe).as_bytes() == content)
    })
}

/// Make sure a `typesuggest.service` exists: the packaged one, or else a user unit in
/// ~/.config/systemd/user (an existing user unit or symlink is never overwritten).
///
/// A unit created here is recorded in `owned_file` so uninstall-typesuggest.sh can remove it:
/// the unit is staged and hashed, a `pending:<sha>` record is saved, the unit is linked into
/// place, and the record is finalized to `<sha>`. After an interruption only a file whose
/// SHA-256 equals the recorded one is ever treated as ours.
fn ensure_systemd_service(config_dir: &Path, owned_file: &Path) -> std::io::Result<PathBuf> {
    use std::io::Write;

    let service_dir = config_dir.join("systemd").join("user");
    let service_file = service_dir.join("typesuggest.service");
    if service_file.symlink_metadata().is_ok() {
        return Ok(service_file);
    }
    if Path::new(PACKAGED_SERVICE_UNIT).exists() {
        return Ok(PathBuf::from(PACKAGED_SERVICE_UNIT));
    }
    std::fs::create_dir_all(&service_dir)?;
    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .unwrap_or_else(|_| PathBuf::from("/usr/bin/typesuggest"));
    let unit = service_unit_for(&exe);
    let sha = owned::sha256_hex(unit.as_bytes());
    // Write the whole unit beside the final name, then link it into place: the unit
    // appears complete or not at all, and an existing file is never replaced
    let temp = service_dir.join(format!(".typesuggest.service.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&temp);
    let staged = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .and_then(|mut file| {
            file.write_all(unit.as_bytes())?;
            file.sync_all()
        });
    let published = staged
        .and_then(|()| {
            owned::set_owned_record(
                owned_file,
                "systemd-unit",
                Some((&format!("pending:{}", sha), &service_file)),
            )
        })
        .and_then(|()| std::fs::hard_link(&temp, &service_file));
    let _ = std::fs::remove_file(&temp);
    match published {
        Ok(()) => {
            owned::set_owned_record(owned_file, "systemd-unit", Some((&sha, &service_file)))?;
            Ok(service_file)
        }
        // Someone created a unit meanwhile; theirs stays and is not ours
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            owned::set_owned_record(owned_file, "systemd-unit", None)?;
            Ok(service_file)
        }
        Err(e) => {
            let _ = owned::set_owned_record(owned_file, "systemd-unit", None);
            Err(e)
        }
    }
}

/// Atomically store `key = value` in config.toml (validated; other lines are kept)
fn set_config_value(path: &Path, key: &str, value: &str) -> Result<String, String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let line = config_line(key, value)?;
    let content = std::fs::read_to_string(path)
        .unwrap_or_else(|_| Config::default_config_file_content().to_string());
    let updated = with_setting(&content, key, &line);

    let temp = path.with_extension("toml.tmp");
    let _ = std::fs::remove_file(&temp);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&temp)
        .and_then(|mut file| {
            file.write_all(updated.as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temp, path));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("cannot write {:?}: {}", path, e));
    }
    Ok(line)
}

/// Run `<program> --user <args...>` (normally systemctl) and fail unless it exits 0
fn user_systemctl(program: &str, args: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
    let status = std::process::Command::new(program)
        .arg("--user")
        .args(args)
        .status()
        .map_err(|e| format!("cannot run {} --user {}: {}", program, args.join(" "), e))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{} --user {} failed ({})", program, args.join(" "), status).into())
    }
}

/// Where systemd loads typesuggest.service from: (FragmentPath, DropInPaths). Both are empty
/// when there is no such unit. A manager that cannot be queried is an error, not "no unit".
fn query_unit_source(systemctl: &str) -> Result<(String, String), Box<dyn std::error::Error>> {
    let out = std::process::Command::new(systemctl)
        .args([
            "--user",
            "show",
            "-p",
            "FragmentPath",
            "-p",
            "DropInPaths",
            "-p",
            "LoadState",
            "--",
            "typesuggest.service",
        ])
        .output()
        .map_err(|e| format!("cannot run {}: {}", systemctl, e))?;
    if !out.status.success() {
        return Err(
            "cannot query typesuggest.service: the systemd user manager did not answer".into(),
        );
    }
    let (mut load, mut fragment, mut drop_ins) = (None, String::new(), String::new());
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        match line.split_once('=') {
            Some(("LoadState", v)) => load = Some(v.to_string()),
            Some(("FragmentPath", v)) => fragment = v.trim().to_string(),
            Some(("DropInPaths", v)) => drop_ins = v.trim().to_string(),
            _ => {}
        }
    }
    if load.is_none() {
        return Err("cannot query typesuggest.service: systemctl gave no unit state".into());
    }
    Ok((fragment, drop_ins))
}

/// TypeSuggest may manage typesuggest.service (enable, start, stop, restart, disable) only if
/// it is (a) the packaged unit, (b) the user unit TypeSuggest created, recorded in owned-files
/// with the SHA-256 it still has, or (c) not there yet, so that one is created. Any other
/// unit, or any drop-in (which can change what the unit runs), belongs to the user: refuse.
fn check_unit_entitlement(
    systemctl: &str,
    config_dir: &Path,
    owned_file: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let (fragment, drop_ins) = query_unit_source(systemctl)?;
    let user_unit = config_dir
        .join("systemd")
        .join("user")
        .join("typesuggest.service");
    let custom = |what: String| -> Result<(), Box<dyn std::error::Error>> {
        Err(format!(
            "a custom typesuggest.service exists ({}); TypeSuggest will not manage it. \
             Remove or rename it (and any typesuggest.service.d drop-ins) to let TypeSuggest set up its own",
            what
        )
        .into())
    };
    if !drop_ins.is_empty() {
        return custom(format!("drop-ins: {}", drop_ins));
    }
    if user_unit.symlink_metadata().is_ok() {
        let loaded_elsewhere = !fragment.is_empty() && Path::new(&fragment) != user_unit;
        if loaded_elsewhere {
            return custom(user_unit.display().to_string());
        }
        if !owned::file_matches_record(owned_file, "systemd-unit", &user_unit) {
            // A unit written before ownership records existed: ours if, and only if, it is
            // exactly what TypeSuggest generates. Record it so later steps know it is ours.
            let regular = user_unit
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_file());
            let content = if regular {
                std::fs::read(&user_unit).ok()
            } else {
                None
            };
            match content {
                Some(content) if is_generated_unit(&content, &unit_exec_candidates()) => {
                    owned::set_owned_record(
                        owned_file,
                        "systemd-unit",
                        Some((&owned::sha256_hex(&content), &user_unit)),
                    )?;
                }
                _ => return custom(user_unit.display().to_string()),
            }
        }
    } else if !fragment.is_empty() && fragment != PACKAGED_SERVICE_UNIT {
        return custom(fragment);
    }
    Ok(())
}

fn enable_autostart_with(
    systemctl: &str,
    config_dir: &Path,
    owned_file: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    check_unit_entitlement(systemctl, config_dir, owned_file)?;
    let _service_file = ensure_systemd_service(config_dir, owned_file)?;
    user_systemctl(systemctl, &["daemon-reload"])?;
    // The reload can bring in a unit or drop-in that was not loaded before: look again
    check_unit_entitlement(systemctl, config_dir, owned_file)?;
    user_systemctl(systemctl, &["enable", "typesuggest.service"])?;
    println!("Autostart enabled: typesuggest will start automatically on login.");
    Ok(())
}

/// `$XDG_STATE_HOME/typesuggest/setup.lock`: the lock scripts/install-typesuggest.sh and
/// scripts/uninstall-typesuggest.sh hold while they change files and service state
fn setup_lock_path() -> Option<PathBuf> {
    let state_home = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    let path = state_home.join("typesuggest").join("setup.lock");
    owned::assert_test_path_is_temporary(&path);
    Some(path)
}

/// Take the exclusive lock at `path` without waiting. The lock lasts as long as the returned file.
fn try_lock_setup(path: &Path) -> Result<std::fs::File, String> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    owned::assert_test_path_is_temporary(path);
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| format!("cannot create {:?}: {}", dir, e))?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(path)
        .map_err(|e| format!("cannot open {:?}: {}", path, e))?;
    match rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(file),
        Err(e) if e == rustix::io::Errno::WOULDBLOCK => Err(
            "another TypeSuggest setup or uninstall is running; try again when it has finished"
                .to_string(),
        ),
        Err(e) => Err(format!("cannot lock {:?}: {}", path, e)),
    }
}

/// Serialize with the installer and uninstaller before changing the service. The installer
/// holds the lock itself while it runs this program, and says so in the environment.
fn lock_setup() -> Result<Option<std::fs::File>, Box<dyn std::error::Error>> {
    if std::env::var_os("TYPESUGGEST_SETUP_LOCK_HELD").is_some_and(|v| v == "1") {
        return Ok(None);
    }
    let path = setup_lock_path().ok_or("Cannot locate the state directory: HOME is not set")?;
    lock_setup_at(&path)
}

/// Same, with the lock file given (tests pass a path of their own)
fn lock_setup_at(path: &Path) -> Result<Option<std::fs::File>, Box<dyn std::error::Error>> {
    if std::env::var_os("TYPESUGGEST_SETUP_LOCK_HELD").is_some_and(|v| v == "1") {
        return Ok(None);
    }
    Ok(Some(try_lock_setup(path)?))
}

fn enable_autostart(config_dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let _lock = lock_setup()?;
    let owned_file =
        owned::owned_files_path().ok_or("Cannot locate the state directory: HOME is not set")?;
    enable_autostart_with("systemctl", config_dir, &owned_file)
}

fn disable_autostart(config_dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let _lock = lock_setup()?;
    let owned_file =
        owned::owned_files_path().ok_or("Cannot locate the state directory: HOME is not set")?;
    disable_autostart_with("systemctl", config_dir, &owned_file)
}

fn disable_autostart_with(
    systemctl: &str,
    config_dir: &Path,
    owned_file: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    check_unit_entitlement(systemctl, config_dir, owned_file)?;
    user_systemctl(systemctl, &["disable", "typesuggest.service"])?;
    println!("Autostart disabled: typesuggest will not start automatically on login.");
    Ok(())
}

fn print_autostart_status() {
    let is_enabled = std::process::Command::new("systemctl")
        .args(["--user", "is-enabled", "typesuggest.service"])
        .output();
    let enabled_str = match &is_enabled {
        Ok(out) => {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if s.is_empty() {
                String::from_utf8_lossy(&out.stderr).trim().to_string()
            } else {
                s
            }
        }
        Err(e) => format!("unknown ({})", e),
    };

    let is_active = std::process::Command::new("systemctl")
        .args(["--user", "is-active", "typesuggest.service"])
        .output();
    let active_str = match &is_active {
        Ok(out) => {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if s.is_empty() {
                String::from_utf8_lossy(&out.stderr).trim().to_string()
            } else {
                s
            }
        }
        Err(e) => format!("unknown ({})", e),
    };

    println!("TypeSuggest Service Status:");
    println!("  Autostart: {}", enabled_str);
    println!("  Service:   {}", active_str);
}

/// Whether typesuggest.service is running, from the state `systemctl is-active` prints. An
/// empty or unknown answer (the user manager cannot be reached) is an error, not "stopped".
fn service_is_running(systemctl: &str) -> Result<bool, Box<dyn std::error::Error>> {
    let out = std::process::Command::new(systemctl)
        .args(["--user", "is-active", "typesuggest.service"])
        .output()
        .map_err(|e| format!("cannot run {}: {}", systemctl, e))?;
    match String::from_utf8_lossy(&out.stdout).trim() {
        "active" | "reloading" | "activating" | "deactivating" => Ok(true),
        "inactive" | "failed" => Ok(false),
        other => Err(format!(
            "cannot tell whether typesuggest.service is running (systemctl said {:?})",
            other
        )
        .into()),
    }
}

fn toggle_service(config_dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let _lock = lock_setup()?;
    let owned_file =
        owned::owned_files_path().ok_or("Cannot locate the state directory: HOME is not set")?;
    toggle_service_with("systemctl", config_dir, &owned_file)
}

fn toggle_service_with(
    systemctl: &str,
    config_dir: &Path,
    owned_file: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    check_unit_entitlement(systemctl, config_dir, owned_file)?;
    if service_is_running(systemctl)? {
        user_systemctl(systemctl, &["stop", "typesuggest.service"])?;
        println!("typesuggest service stopped.");
    } else {
        ensure_systemd_service(config_dir, owned_file)?;
        user_systemctl(systemctl, &["daemon-reload"])?;
        check_unit_entitlement(systemctl, config_dir, owned_file)?;
        user_systemctl(systemctl, &["start", "typesuggest.service"])?;
        println!("typesuggest service started.");
    }
    Ok(())
}

/// Restart typesuggest.service after the learned phrases were cleared, so the running program
/// forgets them. Only if it is a unit TypeSuggest manages: for a custom unit the phrases stay
/// cleared on disk and the user is told to restart their own service. Returns a note for the
/// user when the service was not restarted.
fn restart_after_clearing(systemctl: &str, config_dir: &Path, owned_file: &Path) -> Option<String> {
    match setup_lock_path() {
        Some(lock_path) => {
            restart_after_clearing_with(systemctl, config_dir, owned_file, &lock_path)
        }
        None => Some(
            "typesuggest.service was not restarted (cannot locate the state directory). If \
             typesuggest is running, restart it yourself to make it forget them."
                .to_string(),
        ),
    }
}

fn restart_after_clearing_with(
    systemctl: &str,
    config_dir: &Path,
    owned_file: &Path,
    lock_path: &Path,
) -> Option<String> {
    let restart = || -> Result<(), Box<dyn std::error::Error>> {
        let _lock = lock_setup_at(lock_path)?;
        check_unit_entitlement(systemctl, config_dir, owned_file)?;
        user_systemctl(systemctl, &["try-restart", "typesuggest.service"])
    };
    match restart() {
        Ok(()) => None,
        Err(e) => Some(format!(
            "typesuggest.service was not restarted ({}). If typesuggest is running, restart it \
             yourself to make it forget them.",
            e
        )),
    }
}

fn print_help() {
    println!(
        "typesuggest v{} - Native Windows-style hardware text suggestions for Wayland",
        VERSION
    );
    println!();
    println!("USAGE:");
    println!("    typesuggest [OPTIONS]");
    println!();
    println!("OPTIONS:");
    println!("    -h, --help               Print this help message");
    println!("    -v, --version            Print version information");
    println!("    --enable-autostart       Enable systemd user autostart on login");
    println!("    --disable-autostart      Disable systemd user autostart");
    println!("    --status, --autostart-status Check autostart and running status");
    println!("    --toggle                 Toggle service on/off (start/stop)");
    println!("    --learn                  Enable dynamic user phrase learning (default)");
    println!("    --no-learn               Disable dynamic user phrase learning");
    println!("    --config-json            Print the settings in config.toml as JSON, then exit");
    println!(
        "    --set <key> <value>      Change one setting in config.toml (validated), then exit"
    );
    println!("    --show-learned           Display learned phrases and bigrams, then exit");
    println!("    --clear-learned          Clear all learned user phrases, then exit");
    println!(
        "    --min-prefix <N>         Minimum characters typed before suggestions appear (default: 1)"
    );
    println!(
        "    --max-candidates <N>     Maximum candidates displayed in popup (1-5, default: 3)"
    );
    println!("    --bar-scale <X>          Suggestion bar size multiplier (0.5-3.0, default: 1.0)");
    println!(
        "    --bar-position <POS>     Show the bar \"below\" (default) or \"above\" the caret"
    );
    println!("    --no-typo-correction     Do not suggest similar words for typos");
    println!();
    println!("AUTOSTART & SERVICE:");
    println!("    typesuggest --enable-autostart   # Enable automatic startup on login");
    println!("    typesuggest --disable-autostart  # Disable automatic startup");
    println!("    typesuggest --status             # Check autostart and active status");
    println!("    typesuggest --toggle             # Quickly toggle suggestions on/off");
    println!();
    println!("CONFIGURATION:");
    println!("    Config file:     ~/.config/typesuggest/config.toml");
    println!("    Custom words:    ~/.config/typesuggest/words.txt");
    println!("    Learned phrases: ~/.config/typesuggest/user_bigrams.tsv");
    println!("    Systemd service: ~/.config/systemd/user/typesuggest.service");
    println!("    Theme colors:    $XDG_STATE_HOME/omarchy/current/theme/colors.toml (Omarchy)");
    println!();
    println!("    Edits to config.toml apply the next time a text field is focused (no restart),");
    println!(
        "    and so do Omarchy theme switches. Command-line options keep overriding the file."
    );
    println!();
    println!("CONFIG FILE SETTINGS (defaults in parentheses):");
    println!("    learn, min_prefix_length, max_candidates, bar_scale   Same as the options above");
    println!(
        "    theme = omarchy | default        Follow Omarchy's theme or use built-in colors (omarchy)"
    );
    println!("    color_background, color_border, color_pill, color_pill_border, color_text,");
    println!("    color_accent, color_accent_text  \"#rrggbb\" / \"#rrggbbaa\" overrides (unset)");
    println!("    select_key = up | down           Arrow key that moves into the suggestions (up)");
    println!(
        "    accept_keys = enter, space, tab  Keys that commit the highlighted word (all three)"
    );
    println!(
        "    tab_accepts_first = true | false Tab takes the first word without the select key"
    );
    println!("                                     (false)");
    println!("    number_select = off | alt | ctrl Modifier + 1 to 5 takes that suggestion (off)");
    println!("                    | plain          ...or the number key alone");
    println!("    trailing_space = true | false    Add a space after the committed word (true)");
    println!("    predict_next_word = true | false Suggest the next word after a space, before");
    println!("                                     typing any of it (false)");
    println!(
        "    capitalize_sentences = true | false Capitalize suggestions at a sentence start (true)"
    );
    println!(
        "    hover_highlight = true | false   Highlight the suggestion under the mouse (true)"
    );
    println!("    mouse_hides_bar = true | false   Above the caret: hide the bar when the mouse");
    println!("                                     moves over the area above it (false)");
    println!(
        "    disabled_apps = code, steam*     Window classes where typesuggest stays off (none)"
    );
    println!("    typo_correction = true | false   Suggest similar words for typos (true)");
    println!("    show_corrections = true | false  Show a likely correction beside the others");
    println!("                                     (true)");
    println!("    filter_offensive = true | false  Never suggest profanity or slurs (true)");
    println!(
        "    font = \"Inter\"                   Font family or .ttf/.otf path (\"\": built-in)"
    );
    println!();
    println!("BEHAVIOR:");
    println!(
        "    - Displays a compact suggestion bar above/at the text caret starting from 1st letter"
    );
    println!("    - Press Up arrow (or Down, with select_key = down) to navigate into suggestions");
    println!("    - Press Left / Right arrow to cycle between suggestions");
    println!("    - Press the select arrow again to close the bar and pass the key to the app");
    println!(
        "    - Press the other arrow (Down, or Up with select_key = down) or Escape to cancel"
    );
    println!(
        "    - Press an accept key (Enter, Space, or Tab by default) to commit the selected word"
    );
    println!("      (swallowing the key); any other key leaves navigation and reaches the app");
    println!("    - With tab_accepts_first, Tab takes the first suggestion without the arrow key");
    println!("    - With number_select, Alt or Ctrl (or nothing, with plain) and the number shown");
    println!("      on a suggestion takes it");
    println!("    - Or click a suggestion with the left mouse button to commit it straight away;");
    println!("      the one under the mouse is highlighted (hover_highlight)");
}

fn main() {
    // One plain line on stderr (the panel shows the last line of it) and exit status 1
    if let Err(e) = run() {
        eprintln!("typesuggest: {}", e);
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let config_dir =
        dirs_config_dir().ok_or("Cannot locate the config directory: HOME is not set")?;
    let app_config_dir = config_dir.join("typesuggest");
    let config_file_path = app_config_dir.join("config.toml");

    // 1. Ensure ~/.config/typesuggest exists with restricted permissions and has default config.toml if missing
    let _ = std::fs::create_dir_all(&app_config_dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&app_config_dir, std::fs::Permissions::from_mode(0o700));
    }
    if !config_file_path.exists() {
        let _ = std::fs::write(&config_file_path, Config::default_config_file_content());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(&config_file_path, std::fs::Permissions::from_mode(0o600));
        }
    }

    // 2. Parse CLI overrides
    let mut overrides = CliOverrides::default();
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--version" | "-v" => {
                println!("typesuggest v{}", VERSION);
                return Ok(());
            }
            "--help" | "-h" => {
                print_help();
                return Ok(());
            }
            "--enable-autostart" | "--autostart-enable" => {
                enable_autostart(&config_dir)?;
                return Ok(());
            }
            "--disable-autostart" | "--autostart-disable" => {
                disable_autostart(&config_dir)?;
                return Ok(());
            }
            "--status" | "--autostart-status" | "status" => {
                print_autostart_status();
                return Ok(());
            }
            "--toggle" | "toggle" => {
                toggle_service(&config_dir)?;
                return Ok(());
            }
            "--autostart" | "autostart" => {
                if i + 1 < args.len() {
                    i += 1;
                    match args[i].as_str() {
                        "enable" => {
                            enable_autostart(&config_dir)?;
                            return Ok(());
                        }
                        "disable" => {
                            disable_autostart(&config_dir)?;
                            return Ok(());
                        }
                        "status" => {
                            print_autostart_status();
                            return Ok(());
                        }
                        sub => {
                            eprintln!(
                                "Unknown autostart subcommand: '{}'. Use 'enable', 'disable', or 'status'.",
                                sub
                            );
                            return Ok(());
                        }
                    }
                } else {
                    eprintln!("Missing autostart action. Use 'enable', 'disable', or 'status'.");
                    return Ok(());
                }
            }
            arg if arg.starts_with("--autostart=") => {
                match arg.trim_start_matches("--autostart=") {
                    "enable" => {
                        enable_autostart(&config_dir)?;
                        return Ok(());
                    }
                    "disable" => {
                        disable_autostart(&config_dir)?;
                        return Ok(());
                    }
                    "status" => {
                        print_autostart_status();
                        return Ok(());
                    }
                    sub => {
                        eprintln!(
                            "Unknown autostart subcommand: '{}'. Use 'enable', 'disable', or 'status'.",
                            sub
                        );
                        return Ok(());
                    }
                }
            }
            "--config-json" => {
                println!("{}", Config::load_from_file(&config_file_path).to_json());
                return Ok(());
            }
            "--set" => {
                let (Some(key), Some(value)) = (args.get(i + 1), args.get(i + 2)) else {
                    eprintln!("Usage: typesuggest --set <key> <value>");
                    std::process::exit(2);
                };
                match set_config_value(&config_file_path, key, value) {
                    Ok(line) => {
                        println!("{} (applies the next time a text field is focused)", line);
                        return Ok(());
                    }
                    Err(e) => {
                        eprintln!("typesuggest: {}", e);
                        std::process::exit(2);
                    }
                }
            }
            "--show-learned" => {
                let user_bigrams_path = app_config_dir.join("user_bigrams.tsv");
                println!("Learned user phrases (stored in {:?}):", user_bigrams_path);
                if user_bigrams_path.exists() {
                    match std::fs::read_to_string(&user_bigrams_path) {
                        Ok(content) if !content.trim().is_empty() => {
                            let mut count = 0;
                            for line in content.lines() {
                                let parts: Vec<&str> = line.split('\t').collect();
                                // Same validation as loading, so a tampered file cannot print
                                // terminal escape sequences
                                if parts.len() >= 3
                                    && is_learnable_word(parts[0].trim())
                                    && is_learnable_word(parts[1].trim())
                                    && let Ok(times) = parts[2].trim().parse::<u32>()
                                {
                                    println!(
                                        "  \"{}\" -> \"{}\" (typed {} time(s))",
                                        parts[0].trim(),
                                        parts[1].trim(),
                                        times
                                    );
                                    count += 1;
                                }
                            }
                            if count == 0 {
                                println!("  (No learned phrases recorded yet)");
                            }
                        }
                        _ => println!("  (No learned phrases recorded yet)"),
                    }
                } else {
                    println!("  (No learned phrases recorded yet)");
                }
                return Ok(());
            }
            "--clear-learned" => {
                let user_bigrams_path = app_config_dir.join("user_bigrams.tsv");
                let _ = std::fs::remove_file(user_bigrams_path.with_extension("tsv.tmp"));
                if user_bigrams_path.exists() {
                    std::fs::remove_file(&user_bigrams_path)
                        .map_err(|e| format!("cannot remove {:?}: {}", user_bigrams_path, e))?;
                    println!(
                        "Successfully cleared learned user phrases ({:?}).",
                        user_bigrams_path
                    );
                } else {
                    println!("No learned phrases file found at {:?}.", user_bigrams_path);
                }
                // A running daemon still holds the phrases in memory and would write them back
                // on the next accepted suggestion
                let owned_file = owned::owned_files_path()
                    .ok_or("Cannot locate the state directory: HOME is not set")?;
                if let Some(note) = restart_after_clearing("systemctl", &config_dir, &owned_file) {
                    println!("{}", note);
                }
                return Ok(());
            }
            "--learn" => {
                overrides.learn = Some(true);
            }
            "--no-learn" => {
                overrides.learn = Some(false);
            }
            "--no-typo-correction" => {
                overrides.typo_correction = Some(false);
            }
            "--min-prefix" => {
                if i + 1 < args.len() {
                    i += 1;
                    if let Ok(n) = args[i].parse::<usize>() {
                        overrides.min_prefix_length = Some(n.clamp(1, 10));
                    }
                }
            }
            "--max-candidates" => {
                if i + 1 < args.len() {
                    i += 1;
                    if let Ok(n) = args[i].parse::<usize>() {
                        overrides.max_candidates = Some(n.clamp(1, 5));
                    }
                }
            }
            arg if arg.starts_with("--min-prefix=") => {
                if let Ok(n) = arg.trim_start_matches("--min-prefix=").parse::<usize>() {
                    overrides.min_prefix_length = Some(n.clamp(1, 10));
                }
            }
            arg if arg.starts_with("--max-candidates=") => {
                if let Ok(n) = arg.trim_start_matches("--max-candidates=").parse::<usize>() {
                    overrides.max_candidates = Some(n.clamp(1, 5));
                }
            }
            "--bar-scale" => {
                if i + 1 < args.len() {
                    i += 1;
                    if let Some(scale) = parse_bar_scale(&args[i]) {
                        overrides.bar_scale = Some(scale);
                    }
                }
            }
            arg if arg.starts_with("--bar-scale=") => {
                if let Some(scale) = parse_bar_scale(arg.trim_start_matches("--bar-scale=")) {
                    overrides.bar_scale = Some(scale);
                }
            }
            "--bar-position" => {
                if i + 1 < args.len() {
                    i += 1;
                    overrides.bar_position = BarPosition::parse(&args[i]);
                }
            }
            arg if arg.starts_with("--bar-position=") => {
                overrides.bar_position =
                    BarPosition::parse(arg.trim_start_matches("--bar-position="));
            }
            _ => {}
        }
        i += 1;
    }

    // 3. Load config from file; the CLI overrides keep winning when it is reloaded live
    let mut config_source = ConfigSource::new(config_file_path, overrides);
    let config = config_source.load();

    // Every keystroke passes through this process: keep it out of core dumps
    let _ = rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable);

    println!("Starting typesuggest v{}...", VERSION);
    println!("Configuration:");
    println!(
        "  - Dynamic phrase learning: {}",
        if config.learn { "enabled" } else { "disabled" }
    );
    println!(
        "  - Min prefix length: {} letter(s)",
        config.min_prefix_length
    );
    println!("  - Max candidates: {}", config.max_candidates);
    println!("  - Bar size: {}x", config.bar_scale);
    println!("  - Bar position: {}", config.bar_position.name());
    println!("  - Theme: {}", config.theme.name());
    println!("  - Select key: {}", config.select_key.name());
    println!("  - Accept keys: {}", config.accept_keys.names().join(", "));
    println!(
        "  - Tab accepts first: {}",
        if config.tab_accepts_first {
            "on"
        } else {
            "off"
        }
    );
    println!("  - Number select: {}", config.number_select.name());
    println!(
        "  - Trailing space: {}",
        if config.trailing_space { "on" } else { "off" }
    );
    println!(
        "  - Predict next word: {}",
        if config.predict_next_word {
            "on"
        } else {
            "off"
        }
    );
    println!(
        "  - Capitalize sentences: {}",
        if config.capitalize_sentences {
            "on"
        } else {
            "off"
        }
    );
    println!(
        "  - Hover highlight: {}",
        if config.hover_highlight { "on" } else { "off" }
    );
    println!(
        "  - Mouse hides bar (above): {}",
        if config.mouse_hides_bar { "on" } else { "off" }
    );
    println!(
        "  - Typo correction: {}",
        if config.typo_correction {
            "enabled"
        } else {
            "disabled"
        }
    );
    println!(
        "  - Show likely corrections: {}",
        if config.show_corrections { "on" } else { "off" }
    );
    println!(
        "  - Offensive word filter: {}",
        if config.filter_offensive { "on" } else { "off" }
    );
    if !config.disabled_apps.is_empty() {
        println!("  - Disabled apps: {}", config.disabled_apps.join(", "));
    }
    if !config.font.is_empty() {
        println!("  - Font: {}", config.font);
    }

    // 4. Load the embedded English vocabulary, n-gram language model and names
    let start_time = std::time::Instant::now();
    let mut dict = Dictionary::embedded();

    // 5. Load user custom words from ~/.config/typesuggest/words.txt if it exists
    let user_words_path = app_config_dir.join("words.txt");
    if user_words_path.exists()
        && let Ok(content) = std::fs::read_to_string(&user_words_path)
    {
        let mut user_word_count = 0;
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.len() >= 2
                && trimmed.len() <= 64
                && !trimmed.starts_with('#')
                && trimmed.chars().all(|c| c.is_alphabetic() || c == '\'')
            {
                dict.insert(&trimmed.to_lowercase(), 50_000_000); // High frequency for custom words
                // Listed on purpose, so the offensive word filter lets it through
                dict.allow_word(trimmed);
                // A name listed with capitals is suggested with them
                dict.set_spelling(trimmed);
                user_word_count += 1;
            }
        }
        if user_word_count > 0 {
            dict.rebuild_caches();
            println!(
                "Loaded {} user custom words from {:?}",
                user_word_count, user_words_path
            );
        }
    }

    println!(
        "Dictionary and language model initialized in {:?}",
        start_time.elapsed()
    );

    // 6. Connect to Wayland
    let conn = Connection::connect_to_env().map_err(|e| {
        format!(
            "Failed to connect to Wayland display: {}. Is WAYLAND_DISPLAY set?",
            e
        )
    })?;
    let display = conn.display();
    let mut event_queue = conn.new_event_queue();
    let qh = event_queue.handle();

    let mut engine = Engine::new(dict)?;
    // Learned phrases are loaded by apply_config when learning is enabled (now or after a reload)
    engine.user_bigrams_path = Some(app_config_dir.join("user_bigrams.tsv"));
    engine.apply_config(config);
    engine.config_source = Some(config_source);

    let _registry = display.get_registry(&qh, ());

    // Initial roundtrip to discover globals
    event_queue.roundtrip(&mut engine)?;

    // Verify required Wayland globals
    let seat = engine
        .seat
        .clone()
        .ok_or("Compositor does not advertise wl_seat")?;
    let compositor = engine
        .compositor
        .clone()
        .ok_or("Compositor does not advertise wl_compositor")?;
    let im_manager = engine
        .im_manager
        .clone()
        .ok_or("Compositor does not advertise zwp_input_method_manager_v2")?;
    let vk_manager = engine
        .vk_manager
        .clone()
        .ok_or("Compositor does not advertise zwp_virtual_keyboard_manager_v1")?;
    let _shm = engine
        .shm
        .clone()
        .ok_or("Compositor does not advertise wl_shm")?;

    // 7. Bind InputMethod, VirtualKeyboard, and InputPopupSurface
    println!("Binding Wayland input method and virtual keyboard...");
    let im = im_manager.get_input_method(&seat, &qh, ());
    let vk = vk_manager.create_virtual_keyboard(&seat, &qh, ());
    let grab = im.grab_keyboard(&qh, ());

    let surface = compositor.create_surface(&qh, ());
    let popup = im.get_input_popup_surface(&surface, &qh, ());

    engine.im = Some(im);
    engine.vk = Some(vk);
    engine.grab = Some(grab);
    engine.popup_surface = Some(surface);
    engine.popup = Some(popup);

    // Second roundtrip to complete bindings
    event_queue.roundtrip(&mut engine)?;

    // Another input method holds the seat: leave before touching anything of the one running,
    // such as its click binds
    if engine.unavailable {
        std::process::exit(EXIT_IME_UNAVAILABLE);
    }

    println!("typesuggest is running and listening for text input.");

    let stop_pipe = stop_signal_pipe();
    let mut hyprland_events = start_click_events();
    let mut hyprland_events_ready = false;

    // 8. Main event loop: wait for Wayland events, Hyprland events or a stop signal, or until a
    // held key starts repeating in the app (Engine::on_repeat_deadline)
    loop {
        event_queue.dispatch_pending(&mut engine)?;
        if engine.unavailable {
            if hyprland_events.is_some() {
                clicks::unregister();
            }
            // The unit's RestartPreventExitStatus keeps systemd from retrying in a loop
            std::process::exit(EXIT_IME_UNAVAILABLE);
        }
        // After the Wayland events read with them: Hyprland posts a click just before the popup's
        // own button event, and the pointer's enter and leave on the popup decide what it means
        if std::mem::take(&mut hyprland_events_ready) {
            handle_hyprland_events(&mut hyprland_events, &mut engine);
        }
        event_queue.flush()?;

        let Some(guard) = event_queue.prepare_read() else {
            continue;
        };
        let timeout = engine.repeat_deadline.map(|deadline| {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            rustix::event::Timespec {
                tv_sec: left.as_secs() as i64,
                tv_nsec: i64::from(left.subsec_nanos()),
            }
        });
        let (ready, wayland_in, hyprland_in, stop) = {
            use rustix::event::{PollFd, PollFlags};
            let fd = guard.connection_fd();
            let mut fds = vec![PollFd::new(&fd, PollFlags::IN)];
            let mut hyprland_at = None;
            if let Some(socket) = &hyprland_events {
                fds.push(PollFd::new(socket, PollFlags::IN));
                hyprland_at = Some(fds.len() - 1);
            }
            let mut stop_at = None;
            if let Some(pipe) = &stop_pipe {
                fds.push(PollFd::new(pipe, PollFlags::IN));
                stop_at = Some(fds.len() - 1);
            }
            let ready = rustix::event::poll(&mut fds, timeout.as_ref());
            let readable = |at: Option<usize>| at.is_some_and(|i| !fds[i].revents().is_empty());
            (
                ready,
                readable(Some(0)),
                readable(hyprland_at),
                readable(stop_at),
            )
        };
        if stop {
            drop(guard);
            if hyprland_events.is_some() {
                clicks::unregister();
            }
            println!("typesuggest stopped.");
            return Ok(());
        }
        hyprland_events_ready = hyprland_in;
        match ready {
            Ok(0) => {
                drop(guard);
                engine.on_repeat_deadline();
            }
            Ok(_) if wayland_in => match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            },
            Ok(_) => drop(guard),
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// Write end of the pipe that wakes the main loop when a stop signal arrives
static STOP_PIPE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_stop_signal(_: libc::c_int) {
    let fd = STOP_PIPE.load(Ordering::Relaxed);
    if fd >= 0 {
        // write(2) is async-signal-safe; a full pipe already wakes the loop
        unsafe { libc::write(fd, [1u8].as_ptr().cast(), 1) };
    }
}

/// A pipe that turns readable when SIGTERM, SIGINT or SIGHUP arrives, so that the main loop can
/// take its click binds out of Hyprland before the daemon exits
fn stop_signal_pipe() -> Option<OwnedFd> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return None;
    }
    // The write end stays open for the life of the process, for the handler
    let read_end = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    STOP_PIPE.store(fds[1], Ordering::Relaxed);
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_stop_signal as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            action.sa_flags = libc::SA_RESTART;
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
    Some(read_end)
}

/// Listen on Hyprland's event socket and add the click binds (see `clicks`). The socket is opened
/// first, so a config reload in between is not missed, and kept even when the binds cannot be
/// added yet (a config with errors), so that the next reload tries again. Until they are added,
/// the bar closes on clicks only where the app reports a moved caret. None without Hyprland.
fn start_click_events() -> Option<EventSocket> {
    let socket = EventSocket::connect()?;
    register_click_binds("");
    Some(socket)
}

/// Add the click binds, saying in the log whether that worked; `when` qualifies the warning
fn register_click_binds(when: &str) {
    match clicks::register() {
        Ok(()) => println!("Clicks outside the suggestion bar close it"),
        Err(e) => eprintln!(
            "[typesuggest] Warning: cannot watch mouse clicks through Hyprland{} ({}); clicks in terminals will not close the bar",
            when, e
        ),
    }
}

/// Act on what Hyprland posted: close the bar on a click, and add the binds again after a config
/// reload dropped them
fn handle_hyprland_events(events: &mut Option<EventSocket>, engine: &mut Engine) {
    let Some(socket) = events else {
        return;
    };
    match socket.read_events() {
        Ok(list) => {
            for event in list {
                match event {
                    HyprEvent::Click => engine.on_button_anywhere(),
                    HyprEvent::ConfigReloaded => register_click_binds(" after the config reload"),
                }
            }
        }
        // Hyprland closed the socket: start over
        Err(_) => *events = start_click_events(),
    }
}

/// $XDG_CONFIG_HOME, or ~/.config. Relative paths are ignored, as the XDG spec requires, so the
/// config never lands in whatever directory the program was started from.
fn dirs_config_dir() -> Option<PathBuf> {
    let absolute = |p: PathBuf| p.is_absolute().then_some(p);
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .and_then(absolute)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .and_then(absolute)
                .map(|h| h.join(".config"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ensure_systemd_service() {
        let unique_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("typesuggest_unit_{}", unique_id));
        let service_file =
            ensure_systemd_service(&temp_dir, &temp_dir.join("state").join("owned-files")).unwrap();
        assert!(service_file.exists());
        let content = std::fs::read_to_string(&service_file).unwrap();
        assert!(content.contains("WantedBy=graphical-session.target"));
        if !Path::new(PACKAGED_SERVICE_UNIT).exists() {
            // A manual install points the user unit at this very executable
            let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
            assert!(content.contains(&format!("ExecStart={}", exe.display())));
        }
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_service_unit_for() {
        let unit = service_unit_for(Path::new("/home/me/.local/bin/typesuggest"));
        assert!(unit.contains("\nExecStart=/home/me/.local/bin/typesuggest\n"));
        assert!(unit.contains("RestartPreventExitStatus=3"));
        let spaced = service_unit_for(Path::new("/opt/my apps/typesuggest"));
        assert!(spaced.contains("ExecStart=\"/opt/my apps/typesuggest\""));
        assert!(DEFAULT_SERVICE_UNIT.contains("\nExecStart=/usr/bin/typesuggest\n"));
    }

    #[test]
    fn test_ensure_systemd_service_preserves_existing_file_and_symlink() {
        let unique_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("typesuggest_preserve_{}", unique_id));
        let service_dir = temp_dir.join("systemd").join("user");
        std::fs::create_dir_all(&service_dir).unwrap();
        let service_file = service_dir.join("typesuggest.service");

        // Preexisting empty file must remain untouched
        std::fs::write(&service_file, "").unwrap();
        let resolved =
            ensure_systemd_service(&temp_dir, &temp_dir.join("state").join("owned-files")).unwrap();
        assert_eq!(resolved, service_file);
        assert_eq!(std::fs::read_to_string(&service_file).unwrap(), "");

        // Preexisting custom file must remain untouched
        let custom = "[Unit]\nDescription=Custom unit\n";
        std::fs::write(&service_file, custom).unwrap();
        let resolved =
            ensure_systemd_service(&temp_dir, &temp_dir.join("state").join("owned-files")).unwrap();
        assert_eq!(resolved, service_file);
        assert_eq!(std::fs::read_to_string(&service_file).unwrap(), custom);

        // Preexisting broken symlink must remain untouched
        std::fs::remove_file(&service_file).unwrap();
        let missing_target = temp_dir.join("nonexistent-unit");
        std::os::unix::fs::symlink(&missing_target, &service_file).unwrap();
        let resolved =
            ensure_systemd_service(&temp_dir, &temp_dir.join("state").join("owned-files")).unwrap();
        assert_eq!(resolved, service_file);
        assert!(
            service_file
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!missing_target.exists());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    /// Write an executable stand-in for systemctl that exits with `code`
    fn fake_systemctl(dir: &Path, name: &str, script: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A fork in a parallel test can briefly hold the script open for writing, which makes
        // exec fail with "text file busy"; wait until it can be run
        for _ in 0..200 {
            match std::process::Command::new(&path).arg("--probe").status() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                _ => break,
            }
        }
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn test_enable_autostart_fails_when_enable_fails() {
        let unique_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("typesuggest_enable_{}", unique_id));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let log = temp_dir.join("calls.log");
        let ok = fake_systemctl(
            &temp_dir,
            "ok",
            &format!(
                "#!/bin/sh\necho \"$@\" >>'{}'\n[ \"$2\" = show ] && echo LoadState=not-found\nexit 0\n",
                log.display()
            ),
        );
        // Fails only for `enable`; daemon-reload succeeds
        let enable_fails = fake_systemctl(
            &temp_dir,
            "enable-fails",
            &format!(
                "#!/bin/sh\necho \"$@\" >>'{}'\n[ \"$2\" = show ] && echo LoadState=not-found\n[ \"$2\" = enable ] && exit 1\nexit 0\n",
                log.display()
            ),
        );
        let daemon_reload_fails = fake_systemctl(
            &temp_dir,
            "reload-fails",
            "#!/bin/sh\n[ \"$2\" = show ] && { echo LoadState=not-found; exit 0; }\nexit 1\n",
        );
        let missing = temp_dir
            .join("no-such-systemctl")
            .to_string_lossy()
            .into_owned();

        assert!(
            enable_autostart_with(&ok, &temp_dir, &temp_dir.join("state").join("owned-files"))
                .is_ok()
        );
        let calls = std::fs::read_to_string(&log).unwrap();
        assert!(calls.contains("--user daemon-reload"));
        assert!(calls.contains("--user enable typesuggest.service"));

        std::fs::remove_file(&log).unwrap();
        let err = enable_autostart_with(
            &enable_fails,
            &temp_dir,
            &temp_dir.join("state").join("owned-files"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("enable typesuggest.service"));
        assert!(
            std::fs::read_to_string(&log)
                .unwrap()
                .contains("--user enable typesuggest.service")
        );

        assert!(
            enable_autostart_with(
                &daemon_reload_fails,
                &temp_dir,
                &temp_dir.join("state").join("owned-files")
            )
            .is_err()
        );
        assert!(
            enable_autostart_with(
                &missing,
                &temp_dir,
                &temp_dir.join("state").join("owned-files")
            )
            .is_err()
        );
        assert!(user_systemctl(&enable_fails, &["stop", "x"]).is_ok());
        assert!(user_systemctl(&enable_fails, &["enable", "x"]).is_err());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_setup_lock_is_exclusive_and_released_on_drop() {
        let unique_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("typesuggest_lock_{}", unique_id));
        let path = temp_dir
            .join("state")
            .join("typesuggest")
            .join("setup.lock");

        let first = try_lock_setup(&path).unwrap();
        let err = try_lock_setup(&path).unwrap_err();
        assert!(err.contains("another TypeSuggest setup or uninstall is running"));
        drop(first);
        // A child forked by a parallel test can hold a copy of the descriptor until it
        // execs, so the release may take a moment to show
        let mut relocked = try_lock_setup(&path);
        for _ in 0..200 {
            if relocked.is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            relocked = try_lock_setup(&path);
        }
        assert!(relocked.is_ok());
        drop(relocked);

        // A symlinked lock file is refused
        let link = temp_dir.join("link.lock");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(try_lock_setup(&link).is_err());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_service_is_running_distinguishes_unknown_from_inactive() {
        let unique_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("typesuggest_state_{}", unique_id));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let active = fake_systemctl(&temp_dir, "active", "#!/bin/sh\necho active\n");
        let inactive = fake_systemctl(&temp_dir, "inactive", "#!/bin/sh\necho inactive\nexit 3\n");
        let no_bus = fake_systemctl(
            &temp_dir,
            "nobus",
            "#!/bin/sh\necho 'Failed to connect to bus' >&2\nexit 1\n",
        );
        assert!(service_is_running(&active).unwrap());
        assert!(!service_is_running(&inactive).unwrap());
        assert!(service_is_running(&no_bus).is_err());
        assert!(service_is_running(&temp_dir.join("missing").to_string_lossy()).is_err());
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_ensure_systemd_service_leaves_no_temp_file() {
        let unique_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("typesuggest_atomic_{}", unique_id));
        let service_file =
            ensure_systemd_service(&temp_dir, &temp_dir.join("state").join("owned-files")).unwrap();
        if service_file.starts_with(&temp_dir) {
            let names: Vec<_> = std::fs::read_dir(service_file.parent().unwrap())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(names, vec!["typesuggest.service".to_string()]);
        }
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_created_unit_is_recorded_with_its_content_hash() {
        let unique_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("typesuggest_record_{}", unique_id));
        let owned_file = temp_dir.join("state").join("owned-files");
        let service_file = ensure_systemd_service(&temp_dir, &owned_file).unwrap();
        if service_file.starts_with(&temp_dir) {
            let content = std::fs::read(&service_file).unwrap();
            assert_eq!(
                std::fs::read_to_string(&owned_file).unwrap(),
                format!(
                    "systemd-unit {} {}\n",
                    owned::sha256_hex(&content),
                    service_file.display()
                )
            );
            // Nothing else is left in the state directory
            assert_eq!(
                std::fs::read_dir(owned_file.parent().unwrap())
                    .unwrap()
                    .count(),
                1
            );
            // A second call finds the unit and leaves the record alone
            let before = std::fs::read_to_string(&owned_file).unwrap();
            ensure_systemd_service(&temp_dir, &owned_file).unwrap();
            assert_eq!(std::fs::read_to_string(&owned_file).unwrap(), before);
        } else {
            // The packaged unit is in use: nothing is created or recorded
            assert!(!owned_file.exists());
        }
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_existing_unit_is_never_recorded_as_ours() {
        let unique_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("typesuggest_norecord_{}", unique_id));
        let owned_file = temp_dir.join("state").join("owned-files");
        let service_dir = temp_dir.join("systemd").join("user");
        std::fs::create_dir_all(&service_dir).unwrap();
        std::fs::write(service_dir.join("typesuggest.service"), "[Unit]\n").unwrap();
        ensure_systemd_service(&temp_dir, &owned_file).unwrap();
        assert!(!owned_file.exists());
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    /// A stand-in for systemctl that reports typesuggest.service as loaded from `fragment`
    /// (empty: no such unit) with `drop_ins`, and logs every call to `log`
    fn fake_manager(dir: &Path, name: &str, fragment: &str, drop_ins: &str, log: &Path) -> String {
        fake_systemctl(
            dir,
            name,
            &format!(
                "#!/bin/sh\necho \"$@\" >>'{}'\nif [ \"$2\" = show ]; then\n\
                 echo LoadState=loaded\necho FragmentPath={}\necho DropInPaths={}\nexit 0\nfi\n\
                 [ \"$2\" = is-active ] && {{ echo inactive; exit 3; }}\nexit 0\n",
                log.display(),
                fragment,
                drop_ins
            ),
        )
    }

    fn mutating_calls(log: &Path) -> Vec<String> {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .filter(|l| {
                [
                    "enable",
                    "disable",
                    "start",
                    "stop",
                    "restart",
                    "daemon-reload",
                ]
                .iter()
                .any(|verb| l.starts_with(&format!("--user {}", verb)))
            })
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn test_custom_unit_is_never_managed() {
        let unique_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("typesuggest_custom_{}", unique_id));
        let config = dir.join("config");
        let owned_file = dir.join("state").join("owned-files");
        let service_dir = config.join("systemd").join("user");
        let unit = service_dir.join("typesuggest.service");
        std::fs::create_dir_all(&service_dir).unwrap();
        let log = dir.join("calls.log");
        let user_loaded = fake_manager(&dir, "user", &unit.to_string_lossy(), "", &log);

        // A user unit nobody recorded (a custom one): enable, disable and toggle all refuse
        std::fs::write(&unit, "[Service]\nExecStart=/bin/true\n").unwrap();
        for result in [
            enable_autostart_with(&user_loaded, &config, &owned_file),
            disable_autostart_with(&user_loaded, &config, &owned_file),
            toggle_service_with(&user_loaded, &config, &owned_file),
        ] {
            let err = result.unwrap_err().to_string();
            assert!(err.contains("custom typesuggest.service"), "{}", err);
        }
        assert!(
            mutating_calls(&log).is_empty(),
            "{:?}",
            mutating_calls(&log)
        );
        assert_eq!(
            std::fs::read_to_string(&unit).unwrap(),
            "[Service]\nExecStart=/bin/true\n"
        );

        // A recorded unit whose content changed since is the user's now
        let content = "[Unit]\nDescription=ours\n";
        std::fs::write(&unit, content).unwrap();
        owned::set_owned_record(
            &owned_file,
            "systemd-unit",
            Some((&owned::sha256_hex(content.as_bytes()), &unit)),
        )
        .unwrap();
        assert!(enable_autostart_with(&user_loaded, &config, &owned_file).is_ok());
        assert!(!mutating_calls(&log).is_empty());
        std::fs::write(&unit, "[Unit]\nDescription=edited\n").unwrap();
        std::fs::remove_file(&log).unwrap();
        assert!(enable_autostart_with(&user_loaded, &config, &owned_file).is_err());
        assert!(mutating_calls(&log).is_empty());

        // The recorded unit is also refused if systemd loads typesuggest.service from elsewhere
        std::fs::write(&unit, content).unwrap();
        let elsewhere = fake_manager(
            &dir,
            "else",
            "/etc/systemd/user/typesuggest.service",
            "",
            &log,
        );
        assert!(enable_autostart_with(&elsewhere, &config, &owned_file).is_err());

        // A drop-in can change what the unit runs: refused, even for our own unit
        let drop_in = "/home/me/.config/systemd/user/typesuggest.service.d/override.conf";
        let with_drop_in = fake_manager(&dir, "dropin", &unit.to_string_lossy(), drop_in, &log);
        let err = enable_autostart_with(&with_drop_in, &config, &owned_file).unwrap_err();
        assert!(err.to_string().contains("drop-ins"));

        // Nothing created by an unmanaged unit: no record appears for a refused user unit
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_packaged_or_missing_unit_is_managed() {
        let unique_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("typesuggest_managed_{}", unique_id));
        let config = dir.join("config");
        let owned_file = dir.join("state").join("owned-files");
        std::fs::create_dir_all(&config).unwrap();
        let log = dir.join("calls.log");

        let packaged = fake_manager(&dir, "packaged", PACKAGED_SERVICE_UNIT, "", &log);
        assert!(check_unit_entitlement(&packaged, &config, &owned_file).is_ok());

        let none = fake_manager(&dir, "none", "", "", &log);
        assert!(toggle_service_with(&none, &config, &owned_file).is_ok());
        assert!(
            mutating_calls(&log)
                .iter()
                .any(|c| c == "--user start typesuggest.service")
        );
        assert!(check_unit_entitlement(&none, &config, &owned_file).is_ok());

        // A unit from another location (e.g. /etc) is custom
        let etc = fake_manager(
            &dir,
            "etc",
            "/etc/systemd/user/typesuggest.service",
            "",
            &log,
        );
        assert!(check_unit_entitlement(&etc, &config, &owned_file).is_err());

        // An unanswered query is an error, never "no unit"
        let broken = fake_systemctl(&dir, "broken", "#!/bin/sh\nexit 1\n");
        assert!(check_unit_entitlement(&broken, &config, &owned_file).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_unit_written_before_ownership_records_is_adopted_only_if_ours() {
        let unique_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("typesuggest_legacy_{}", unique_id));
        let config = dir.join("config");
        let owned_file = dir.join("state").join("owned-files");
        let service_dir = config.join("systemd").join("user");
        let unit = service_dir.join("typesuggest.service");
        std::fs::create_dir_all(&service_dir).unwrap();
        let log = dir.join("calls.log");
        let manager = fake_manager(&dir, "user", &unit.to_string_lossy(), "", &log);

        // A real unit from an installation that predates ownership records (%h ExecStart)
        let legacy = include_str!("../tests/fixtures/legacy-home-relative.service");
        let renderings = [
            legacy.to_string(),
            service_unit_for(Path::new("/usr/bin/typesuggest")),
            service_unit_for(Path::new("/home/me/.local/bin/typesuggest")),
            service_unit_for(&std::env::current_exe().unwrap().canonicalize().unwrap()),
        ];
        for (i, content) in renderings.iter().enumerate() {
            let content = if i == 2 {
                // The ~/.local/bin form is recognised for this user's HOME
                let home = std::env::var("HOME").unwrap();
                service_unit_for(&Path::new(&home).join(".local/bin/typesuggest"))
            } else {
                content.clone()
            };
            std::fs::write(&unit, &content).unwrap();
            let _ = std::fs::remove_file(&owned_file);
            let _ = std::fs::remove_file(&log);
            check_unit_entitlement(&manager, &config, &owned_file)
                .unwrap_or_else(|e| panic!("rendering {} refused: {}", i, e));
            assert_eq!(
                std::fs::read_to_string(&owned_file).unwrap(),
                format!(
                    "systemd-unit {} {}\n",
                    owned::sha256_hex(content.as_bytes()),
                    unit.display()
                )
            );
            // Now it is an ordinary recorded unit: the commands work
            assert!(toggle_service_with(&manager, &config, &owned_file).is_ok());
            assert!(!mutating_calls(&log).is_empty());
        }

        // One byte different, a line added, or a trailing newline lost: the user's, refused
        for tampered in [
            legacy.replacen("Restart=always", "Restart=on-failure", 1),
            format!("{}# mine\n", legacy),
            legacy.trim_end().to_string(),
            legacy.replace("%h/.local/bin/typesuggest", "/opt/other/typesuggest"),
        ] {
            std::fs::write(&unit, &tampered).unwrap();
            let _ = std::fs::remove_file(&owned_file);
            let _ = std::fs::remove_file(&log);
            let err = enable_autostart_with(&manager, &config, &owned_file).unwrap_err();
            assert!(err.to_string().contains("custom typesuggest.service"));
            assert!(mutating_calls(&log).is_empty());
            assert!(
                !owned_file.exists(),
                "nothing is recorded for a refused unit"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_clear_learned_restarts_only_a_unit_we_manage() {
        let unique_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("typesuggest_clear_{}", unique_id));
        let config = dir.join("config");
        let owned_file = dir.join("state").join("owned-files");
        let service_dir = config.join("systemd").join("user");
        let unit = service_dir.join("typesuggest.service");
        std::fs::create_dir_all(&service_dir).unwrap();
        let log = dir.join("calls.log");
        let manager = fake_manager(&dir, "user", &unit.to_string_lossy(), "", &log);
        let restarts = |log: &Path| {
            std::fs::read_to_string(log)
                .unwrap_or_default()
                .lines()
                .filter(|l| l.contains("try-restart"))
                .count()
        };

        // A custom unit: no restart, a note that says what to do
        std::fs::write(&unit, "[Service]\nExecStart=/bin/true\n").unwrap();
        let note = restart_after_clearing_with(
            &manager,
            &config,
            &owned_file,
            &dir.join("state").join("setup.lock"),
        )
        .unwrap();
        assert!(note.contains("custom typesuggest.service"), "{}", note);
        assert!(note.contains("restart it yourself"), "{}", note);
        assert_eq!(restarts(&log), 0);

        // Our own recorded unit: restarted, nothing to say
        let content = service_unit_for(Path::new("/usr/bin/typesuggest"));
        std::fs::write(&unit, &content).unwrap();
        owned::set_owned_record(
            &owned_file,
            "systemd-unit",
            Some((&owned::sha256_hex(content.as_bytes()), &unit)),
        )
        .unwrap();
        assert!(
            restart_after_clearing_with(
                &manager,
                &config,
                &owned_file,
                &dir.join("state").join("setup.lock")
            )
            .is_none()
        );
        assert_eq!(restarts(&log), 1);

        // A drop-in appearing: refused again
        let with_drop_in = fake_manager(&dir, "dropin", &unit.to_string_lossy(), "/x/o.conf", &log);
        assert!(
            restart_after_clearing_with(
                &with_drop_in,
                &config,
                &owned_file,
                &dir.join("state").join("setup.lock")
            )
            .is_some()
        );
        assert_eq!(restarts(&log), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_unit_checked_again_after_daemon_reload() {
        let unique_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("typesuggest_reload_{}", unique_id));
        let config = dir.join("config");
        let owned_file = dir.join("state").join("owned-files");
        std::fs::create_dir_all(&config).unwrap();
        let log = dir.join("calls.log");
        let user_unit = config.join("systemd/user/typesuggest.service");
        // Reports a clean unit until daemon-reload has run, then a drop-in
        let script = format!(
            "#!/bin/sh\necho \"$@\" >>'{log}'\nif [ \"$2\" = show ]; then\n\
             echo LoadState=loaded\n\
             if grep -q daemon-reload '{log}'; then echo FragmentPath={frag}; echo DropInPaths=/x/override.conf; \
             else echo FragmentPath=; echo DropInPaths=; fi\n\
             exit 0\nfi\n[ \"$2\" = is-active ] && {{ echo inactive; exit 3; }}\nexit 0\n",
            log = log.display(),
            frag = user_unit.display()
        );
        let manager = fake_systemctl(&dir, "reload", &script);
        let err = enable_autostart_with(&manager, &config, &owned_file).unwrap_err();
        assert!(
            err.to_string().contains("drop-ins: /x/override.conf"),
            "{}",
            err
        );
        let calls = mutating_calls(&log);
        assert_eq!(
            calls,
            vec!["--user daemon-reload".to_string()],
            "{:?}",
            calls
        );
        std::fs::remove_file(&log).unwrap();
        let err = toggle_service_with(&manager, &config, &owned_file).unwrap_err();
        assert!(
            err.to_string().contains("drop-ins: /x/override.conf"),
            "{}",
            err
        );
        let calls = mutating_calls(&log);
        assert_eq!(
            calls,
            vec!["--user daemon-reload".to_string()],
            "{:?}",
            calls
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[should_panic(expected = "outside the temp dir")]
    fn test_guard_rejects_the_real_state_directory() {
        // What a leaking test would do: resolve a path in the real state dir
        let _ = try_lock_setup(Path::new(
            "/home/someone/.local/state/typesuggest/setup.lock",
        ));
    }

    #[test]
    #[should_panic(expected = "outside the temp dir")]
    fn test_guard_rejects_real_ownership_records() {
        let unit = Path::new("/home/someone/.config/systemd/user/typesuggest.service");
        let _ = owned::set_owned_record(
            Path::new("/home/someone/.local/state/typesuggest/owned-files"),
            "systemd-unit",
            Some(("abc", unit)),
        );
    }
}
