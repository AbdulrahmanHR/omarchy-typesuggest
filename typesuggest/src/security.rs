use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HyprlandWindow {
    pub pid: u32,
    pub class: String,
    pub title: String,
}

/// Extract a u32 value for a given key from simple JSON (e.g. `"pid": 12345`)
pub fn extract_json_u32(json: &str, key: &str) -> Option<u32> {
    let needle = format!("\"{}\":", key);
    let idx = json.find(&needle)?;
    let rest = json[idx + needle.len()..].trim_start();
    let num_str: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    num_str.parse().ok()
}

/// Extract a string value for a given key from simple JSON (e.g. `"class": "org.omarchy.agent"`)
pub fn extract_json_str(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{}\":", key);
    let idx = json.find(&needle)?;
    let rest = json[idx + needle.len()..].trim_start();
    if let Some(after_quote) = rest.strip_prefix('"') {
        let end_idx = after_quote.find('"')?;
        Some(after_quote[..end_idx].to_string())
    } else {
        None
    }
}

/// Find Hyprland IPC socket path
fn get_hyprland_socket_path() -> Option<PathBuf> {
    let xdg_runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| {
        let uid = rustix::process::getuid().as_raw();
        format!("/run/user/{}", uid)
    });

    if let Ok(his) = std::env::var("HYPRLAND_INSTANCE_SIGNATURE") {
        let candidate = PathBuf::from(&xdg_runtime)
            .join("hypr")
            .join(&his)
            .join(".socket.sock");
        if candidate.exists() {
            return Some(candidate);
        }
    }

    // Fallback: the newest instance in $XDG_RUNTIME_DIR/hypr/*/ that still accepts connections
    // (directories of earlier sessions are left behind)
    let hypr_dir = PathBuf::from(&xdg_runtime).join("hypr");
    let mut sockets: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(hypr_dir)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let sock = entry.path().join(".socket.sock");
            let modified = fs::metadata(&sock).ok()?.modified().ok()?;
            Some((modified, sock))
        })
        .collect();
    sockets.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    sockets
        .into_iter()
        .map(|(_, sock)| sock)
        .find(|sock| UnixStream::connect(sock).is_ok())
}

/// Hyprland's event socket (socket2), next to its request socket
pub fn get_hyprland_event_socket_path() -> Option<PathBuf> {
    Some(get_hyprland_socket_path()?.with_file_name(".socket2.sock"))
}

/// Send one request to Hyprland's IPC socket and return the reply
fn hyprland_request(request: &[u8]) -> Option<String> {
    // Generous cap: "pid" comes after the (possibly long) window title
    send_request(request, Duration::from_millis(15), 65536, false)
}

/// Send one request to Hyprland's IPC socket and return the whole reply, or its first `max_len`
/// bytes, waiting up to `timeout` for each read and write. None unless Hyprland finished its
/// reply in time: an empty reply that timed out must not read as an empty answer.
pub fn hyprland_request_within(
    request: &[u8],
    timeout: Duration,
    max_len: usize,
) -> Option<String> {
    send_request(request, timeout, max_len, true)
}

/// See `hyprland_request_within`. With `complete_only` false, whatever arrived before a timeout
/// is returned as the reply.
fn send_request(
    request: &[u8],
    timeout: Duration,
    max_len: usize,
    complete_only: bool,
) -> Option<String> {
    let sock_path = get_hyprland_socket_path()?;
    let mut stream = UnixStream::connect(&sock_path).ok()?;
    stream.set_read_timeout(Some(timeout)).ok()?;
    stream.set_write_timeout(Some(timeout)).ok()?;

    stream.write_all(request).ok()?;

    let mut response = Vec::with_capacity(2048);
    let mut buf = [0u8; 1024];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                response.extend_from_slice(&buf[..n]);
                if response.len() >= max_len {
                    break;
                }
            }
            Err(_) if complete_only => return None,
            Err(_) => break,
        }
    }

    String::from_utf8(response).ok()
}

/// Query Hyprland for currently focused window via Unix socket IPC
pub fn get_hyprland_active_window() -> Option<HyprlandWindow> {
    let text = hyprland_request(b"j/activewindow")?;
    let pid = extract_json_u32(&text, "pid")?;
    let class = extract_json_str(&text, "class").unwrap_or_default();
    let title = extract_json_str(&text, "title").unwrap_or_default();

    Some(HyprlandWindow { pid, class, title })
}

/// Outcome of checking Hyprland's `j/monitors` reply for an active session lock
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionLockState {
    Locked,
    Unlocked,
    Unknown,
}

/// Check whether the session is locked, unlocked, or uncertain (e.g. IPC error, timeout, or
/// missing/unrecognized `solitaryBlockedBy` data)
pub fn session_lock_state() -> SessionLockState {
    match hyprland_request_within(b"j/monitors", Duration::from_millis(15), 65536) {
        Some(text) => parse_monitors_lock_state(&text),
        None => SessionLockState::Unknown,
    }
}

/// Whether the session is locked (an ext-session-lock is held, as by Omarchy's lock screen).
/// Lock screens have no window, so the active window still names whatever was focused before.
pub fn is_session_locked() -> bool {
    session_lock_state() == SessionLockState::Locked
}

/// See [`session_lock_state`]; `text` is Hyprland's `j/monitors` reply. Hyprland reports no lock
/// state directly, but a held session lock is one of the reasons it lists in a monitor's
/// `solitaryBlockedBy`: "LOCK".
pub fn parse_monitors_lock_state(text: &str) -> SessionLockState {
    let trimmed = text.trim();
    if !(trimmed.starts_with('[') && trimmed.ends_with(']')) {
        return SessionLockState::Unknown;
    }

    let needle = "\"solitaryBlockedBy\":";
    let mut saw_valid = false;
    for (i, _) in trimmed.match_indices(needle) {
        let rest = trimmed[i + needle.len()..].trim_start();
        if let Some(after_null) = rest.strip_prefix("null") {
            if after_null
                .chars()
                .next()
                .is_some_and(|c| c != ',' && c != '}' && c != ']' && !c.is_whitespace())
            {
                return SessionLockState::Unknown;
            }
            saw_valid = true;
        } else if let Some(after_bracket) = rest.strip_prefix('[') {
            let Some(end) = after_bracket.find(']') else {
                return SessionLockState::Unknown;
            };
            let inner = after_bracket[..end].trim();
            if !inner.is_empty() {
                for elem in inner.split(',') {
                    let elem = elem.trim();
                    if elem.len() < 2 || !elem.starts_with('"') || !elem.ends_with('"') {
                        return SessionLockState::Unknown;
                    }
                    if elem == "\"LOCK\"" {
                        return SessionLockState::Locked;
                    }
                }
            }
            saw_valid = true;
        } else {
            return SessionLockState::Unknown;
        }
    }

    if saw_valid {
        SessionLockState::Unlocked
    } else {
        SessionLockState::Unknown
    }
}

/// See [`is_session_locked`]; `text` is Hyprland's `j/monitors` reply.
pub fn monitors_show_lock(text: &str) -> bool {
    parse_monitors_lock_state(text) == SessionLockState::Locked
}

/// The tallest logical monitor height (rotation taken into account), from Hyprland's monitor list
pub fn get_hyprland_max_monitor_extent() -> Option<u32> {
    max_monitor_extent(&hyprland_request(b"j/monitors")?)
}

/// See [`get_hyprland_max_monitor_extent`]; `text` is Hyprland's `j/monitors` reply. Each monitor
/// object holds every one of these keys once, so the n-th values belong to the n-th monitor.
pub fn max_monitor_extent(text: &str) -> Option<u32> {
    let numbers = |key: &str| -> Vec<f64> {
        let needle = format!("\"{}\":", key);
        text.match_indices(&needle)
            .filter_map(|(i, _)| {
                let rest = text[i + needle.len()..].trim_start();
                let end = rest
                    .find(|c: char| !(c.is_ascii_digit() || c == '.'))
                    .unwrap_or(rest.len());
                rest[..end].parse::<f64>().ok()
            })
            .collect()
    };
    let (widths, heights) = (numbers("width"), numbers("height"));
    let (scales, transforms) = (numbers("scale"), numbers("transform"));
    let tallest = (0..heights.len())
        .filter_map(|i| {
            // Odd transforms rotate by 90 or 270 degrees, swapping width and height
            let rotated = transforms.get(i).is_some_and(|t| *t as u32 % 2 == 1);
            let pixels = if rotated { *widths.get(i)? } else { heights[i] };
            let scale = scales.get(i).copied().filter(|s| *s > 0.0).unwrap_or(1.0);
            Some(pixels / scale)
        })
        .fold(0.0f64, f64::max);
    (tallest > 0.0).then(|| tallest.ceil() as u32)
}

/// Check if a process comm name indicates a password, credential, or authentication prompt
pub fn is_sensitive_comm(comm: &str) -> bool {
    let c = comm.trim();
    matches!(
        c,
        "sudo"
            | "su"
            | "doas"
            | "passwd"
            | "pkexec"
            | "ssh"
            | "login"
            | "cryptsetup"
            | "op"
            | "bw"
            | "vault"
            | "pass"
            | "openconnect"
            | "openvpn"
            | "keepassxc-cli"
    ) || c.starts_with("pinentry")
}

/// Upper bound on processes inspected per check, so a huge process tree stays cheap
const MAX_TREE_PROCESSES: usize = 128;

/// Terminal multiplexer client process names and the server whose panes they display. The
/// server is not a descendant of the terminal window, so its panes are inspected separately.
const MULTIPLEXERS: &[(&str, &str)] = &[
    ("tmux: client", "tmux: server"),
    ("screen", "screen"),
    ("zellij", "zellij"),
];

/// Inspect /proc to check whether `root_pid` or any of its descendants is a sensitive command,
/// or a terminal under it is reading a password (see [`tty_reads_password`]). Panes of terminal
/// multiplexers attached from this window are checked too.
pub fn has_sensitive_descendant(root_pid: u32) -> bool {
    if root_pid == 0 {
        return false;
    }

    let tree = process_tree(root_pid);
    let mut seen_ttys = HashSet::new();
    if tree_is_sensitive(&tree, &mut seen_ttys) {
        return true;
    }

    for &(client, server) in MULTIPLEXERS {
        if tree.iter().any(|&pid| comm(pid).as_deref() == Some(client)) {
            for server_pid in own_processes_named(server) {
                if !tree.contains(&server_pid)
                    && tree_is_sensitive(&process_tree(server_pid), &mut seen_ttys)
                {
                    return true;
                }
            }
        }
    }

    false
}

/// What a terminal window is running in the foreground, which decides whether the start of the
/// text typed there is the start of a sentence
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TerminalForeground {
    /// No process of the window owns a terminal in the foreground: not a terminal, or one
    /// whose shell is not below the window's process (a server mode)
    #[default]
    NotTerminal,
    /// A shell (or a multiplexer, whose panes cannot be told apart): the first word typed is
    /// a command
    Shell,
    /// Another program owns the terminal (Claude Code, an editor): the first word is text
    Program,
}

/// Process names that read a command line: shells, and multiplexers that may hold one
fn is_shell_comm(comm: &str) -> bool {
    matches!(
        comm.trim().trim_start_matches('-'),
        "bash"
            | "zsh"
            | "fish"
            | "sh"
            | "dash"
            | "nu"
            | "ash"
            | "ksh"
            | "tcsh"
            | "csh"
            | "elvish"
            | "xonsh"
            | "tmux: client"
            | "screen"
            | "zellij"
    )
}

/// What the names of the processes in the foreground of a window's terminals add up to. Any
/// shell wins: with several tabs, which one has the focus is not known, and a command left
/// lowercase is a smaller fault than a capital typed into a shell.
pub fn classify_foreground(comms: &[String]) -> TerminalForeground {
    if comms.is_empty() {
        TerminalForeground::NotTerminal
    } else if comms.iter().any(|c| is_shell_comm(c)) {
        TerminalForeground::Shell
    } else {
        TerminalForeground::Program
    }
}

/// Whether a /proc/PID/stat line is of the job in its terminal's foreground: the leader of the
/// terminal's foreground process group. Only the leader counts, so a helper a program starts
/// in its own group ("sh -c" for a plugin) does not make it look like a shell.
fn is_tty_foreground(stat: &str) -> bool {
    // The name in parentheses may hold spaces and parentheses; the fields after the last ")"
    // are state, ppid, pgrp, session, tty_nr, tpgid
    let pid = stat.split_whitespace().next();
    let Some(rest) = stat.rfind(')').map(|i| &stat[i + 1..]) else {
        return false;
    };
    let fields: Vec<&str> = rest.split_whitespace().collect();
    match (pid, fields.get(2), fields.get(4), fields.get(5)) {
        (Some(pid), Some(pgrp), Some(tty), Some(tpgid)) => {
            *tty != "0" && *tpgid != "-1" && *tpgid != "0" && pgrp == tpgid && pid == *pgrp
        }
        _ => false,
    }
}

/// What the terminal window of `root_pid` has in the foreground, from /proc: the descendants
/// whose process group is the foreground group of their terminal. Not reliable for a window
/// whose shell is not one of its descendants (footclient), which reads as `NotTerminal`.
pub fn terminal_foreground(root_pid: u32) -> TerminalForeground {
    if root_pid == 0 {
        return TerminalForeground::NotTerminal;
    }
    let comms: Vec<String> = process_tree(root_pid)
        .into_iter()
        .filter(|&pid| pid != root_pid)
        .filter(|pid| {
            fs::read_to_string(format!("/proc/{}/stat", pid)).is_ok_and(|s| is_tty_foreground(&s))
        })
        .filter_map(comm)
        .collect();
    classify_foreground(&comms)
}

/// `root_pid` and its descendants (children of every thread, since terminals may start the
/// shell from a worker thread), up to MAX_TREE_PROCESSES
fn process_tree(root_pid: u32) -> Vec<u32> {
    let mut tree = Vec::new();
    let mut stack = vec![root_pid];
    let mut visited = HashSet::new();

    while let Some(pid) = stack.pop() {
        if tree.len() >= MAX_TREE_PROCESSES {
            break;
        }
        if !visited.insert(pid) {
            continue;
        }
        tree.push(pid);

        let Ok(tasks) = fs::read_dir(format!("/proc/{}/task", pid)) else {
            continue;
        };
        for task in tasks.flatten() {
            if let Ok(content) = fs::read_to_string(task.path().join("children")) {
                stack.extend(
                    content
                        .split_whitespace()
                        .filter_map(|t| t.parse::<u32>().ok()),
                );
            }
        }
    }

    tree
}

fn tree_is_sensitive(tree: &[u32], seen_ttys: &mut HashSet<PathBuf>) -> bool {
    tree.iter().any(|&pid| {
        comm(pid).is_some_and(|c| is_sensitive_comm(&c)) || tty_reads_password(pid, seen_ttys)
    })
}

fn comm(pid: u32) -> Option<String> {
    fs::read_to_string(format!("/proc/{}/comm", pid))
        .ok()
        .map(|c| c.trim().to_string())
}

/// Processes of the current user whose name is exactly `name`
fn own_processes_named(name: &str) -> Vec<u32> {
    use std::os::unix::fs::MetadataExt;
    let uid = rustix::process::getuid().as_raw();
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|&pid| {
            fs::metadata(format!("/proc/{}", pid)).is_ok_and(|m| m.uid() == uid)
                && comm(pid).as_deref() == Some(name)
        })
        .collect()
}

/// Whether the pseudo-terminal on `pid`'s stdin is reading a password: echo is off while input
/// is still line-buffered (canonical mode). That is what sudo, ssh, passwd, `read -s`, getpass()
/// and pinentry-tty set. Shell line editors (readline, zle, fish) also turn echo off, but they
/// leave canonical mode too, so a normal prompt does not count. Each terminal is checked once.
fn tty_reads_password(pid: u32, seen_ttys: &mut HashSet<PathBuf>) -> bool {
    use rustix::fs::{Mode, OFlags};
    use rustix::termios::LocalModes;

    let stdin = format!("/proc/{}/fd/0", pid);
    let Ok(target) = fs::read_link(&stdin) else {
        return false;
    };
    if !target.starts_with("/dev/pts/") || !seen_ttys.insert(target) {
        return false;
    }
    // Opening the terminal read-only with NOCTTY has no effect on it or on our session
    let Ok(fd) = rustix::fs::open(
        stdin.as_str(),
        OFlags::RDONLY | OFlags::NOCTTY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) else {
        return false;
    };
    rustix::termios::tcgetattr(&fd).is_ok_and(|t| {
        !t.local_modes.contains(LocalModes::ECHO) && t.local_modes.contains(LocalModes::ICANON)
    })
}

/// Check if window title or class indicates an authentication or password dialog
pub fn is_sensitive_window(title: &str, class: &str) -> bool {
    let t = title.to_lowercase();
    let c = class.to_lowercase();

    // Check title patterns
    if t.contains("[sudo]")
        || t.contains("password:")
        || t.contains("password for")
        || t.contains("enter passphrase")
        || t.contains("authentication required")
        || t.contains("pinentry")
    {
        return true;
    }

    // Check class patterns
    if c.contains("polkit")
        || c.contains("pinentry")
        || c.contains("lxpolkit")
        || c.contains("gcr-prompter")
        || c.contains("hyprpolkitagent")
    {
        return true;
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_monitors_show_lock() {
        // Trimmed from real `hyprctl -j monitors` replies, unlocked and locked
        let unlocked = r#"[{"id": 0, "name": "eDP-1", "description": "LOCK display",
            "solitaryBlockedBy": ["WINDOWED", "CANDIDATE"], "activelyTearing": false}]"#;
        let locked = r#"[{"id": 0, "name": "eDP-1", "solitaryBlockedBy": ["WINDOWED"]},
            {"id": 1, "name": "HDMI-A-1", "solitaryBlockedBy": [ "LOCK", "CANDIDATE" ]}]"#;
        assert!(!monitors_show_lock(unlocked));
        assert!(monitors_show_lock(locked));
        assert!(!monitors_show_lock(r#"[{"solitaryBlockedBy": "LOCK"}]"#));
        assert!(!monitors_show_lock(""));
    }

    #[test]
    fn test_parse_monitors_lock_state() {
        let unlocked = r#"[{"id": 0, "name": "eDP-1", "description": "LOCK display",
            "solitaryBlockedBy": ["WINDOWED", "CANDIDATE"], "activelyTearing": false}]"#;
        let locked = r#"[{"id": 0, "name": "eDP-1", "solitaryBlockedBy": ["WINDOWED"]},
            {"id": 1, "name": "HDMI-A-1", "solitaryBlockedBy": [ "LOCK", "CANDIDATE" ]}]"#;

        assert_eq!(
            parse_monitors_lock_state(unlocked),
            SessionLockState::Unlocked
        );
        assert_eq!(parse_monitors_lock_state(locked), SessionLockState::Locked);
        assert_eq!(
            parse_monitors_lock_state(r#"[{"id": 0, "solitaryBlockedBy": null}]"#),
            SessionLockState::Unlocked
        );
        assert_eq!(
            parse_monitors_lock_state(r#"[{"id": 0, "solitaryBlockedBy": []}]"#),
            SessionLockState::Unlocked
        );
        assert_eq!(
            parse_monitors_lock_state(r#"[{"id": 0, "name": "eDP-1"}]"#),
            SessionLockState::Unknown
        );
        assert_eq!(parse_monitors_lock_state(""), SessionLockState::Unknown);
        assert_eq!(parse_monitors_lock_state("[]"), SessionLockState::Unknown);
        assert_eq!(
            parse_monitors_lock_state(r#"[{"id": 0, "solitaryBlockedBy": ["WINDOWED""#),
            SessionLockState::Unknown
        );
        assert_eq!(
            parse_monitors_lock_state(r#"[{"solitaryBlockedBy": "LOCK"}]"#),
            SessionLockState::Unknown
        );
        assert_eq!(
            parse_monitors_lock_state(r#"[{"solitaryBlockedBy": [LOCK]}]"#),
            SessionLockState::Unknown
        );
        assert_eq!(
            parse_monitors_lock_state(r#"[{"solitaryBlockedBy": ["WINDOWED", 123]}]"#),
            SessionLockState::Unknown
        );
        assert_eq!(
            parse_monitors_lock_state(r#"[{"solitaryBlockedBy": ["WINDOWED", ]}]"#),
            SessionLockState::Unknown
        );
        assert_eq!(
            parse_monitors_lock_state(r#"[{"solitaryBlockedBy": nullfoo}]"#),
            SessionLockState::Unknown
        );
        assert_eq!(
            parse_monitors_lock_state(
                r#"[{"solitaryBlockedBy": null}, {"solitaryBlockedBy": "LOCK"}]"#
            ),
            SessionLockState::Unknown
        );
    }

    #[test]
    fn test_max_monitor_extent() {
        // Trimmed from a real `hyprctl -j monitors` reply
        let one = r#"[{"id": 0, "name": "eDP-1", "width": 1920, "height": 1080, "refreshRate": 60.01,
            "x": 0, "y": 0, "activeWorkspace": {"id": 1, "name": "1"}, "reserved": [0, 0, 0, 0],
            "scale": 1.25, "transform": 0, "availableModes": ["1920x1080@60.01Hz"]}]"#;
        assert_eq!(max_monitor_extent(one), Some(864));

        // A second, portrait monitor at scale 1 is the tallest
        let two = format!(
            "{},{}",
            &one[..one.len() - 1],
            r#"{"id": 1, "width": 2560, "height": 1440, "scale": 1.00, "transform": 1}]"#
        );
        assert_eq!(max_monitor_extent(&two), Some(2560));
        assert_eq!(max_monitor_extent("[]"), None);
    }

    #[test]
    fn test_extract_json_u32() {
        let json = r#"{"address": "0x123", "pid": 545948, "class": "foot"}"#;
        assert_eq!(extract_json_u32(json, "pid"), Some(545948));
        assert_eq!(extract_json_u32(json, "missing"), None);
    }

    #[test]
    fn test_extract_json_str() {
        let json = r#"{"pid": 545948, "class": "org.omarchy.agent", "title": "foot terminal"}"#;
        assert_eq!(
            extract_json_str(json, "class"),
            Some("org.omarchy.agent".to_string())
        );
        assert_eq!(
            extract_json_str(json, "title"),
            Some("foot terminal".to_string())
        );
        assert_eq!(extract_json_str(json, "missing"), None);
    }

    #[test]
    fn test_is_sensitive_comm() {
        assert!(is_sensitive_comm("sudo"));
        assert!(is_sensitive_comm("su"));
        assert!(is_sensitive_comm("doas"));
        assert!(is_sensitive_comm("passwd"));
        assert!(is_sensitive_comm("pkexec"));
        assert!(is_sensitive_comm("pinentry"));
        assert!(is_sensitive_comm("pinentry-curses"));
        assert!(is_sensitive_comm("pinentry-qt"));
        assert!(is_sensitive_comm("ssh"));
        assert!(is_sensitive_comm("cryptsetup"));
        assert!(is_sensitive_comm("op"));
        assert!(is_sensitive_comm("bw"));

        assert!(!is_sensitive_comm("bash"));
        assert!(!is_sensitive_comm("foot"));
        assert!(!is_sensitive_comm("alacritty"));
        assert!(!is_sensitive_comm("cargo"));
        assert!(!is_sensitive_comm("firefox"));
    }

    #[test]
    fn test_is_sensitive_window() {
        assert!(is_sensitive_window("[sudo] password for user:", "foot"));
        assert!(is_sensitive_window(
            "Authentication Required",
            "org.kde.polkit-kde-authentication-agent-1"
        ));
        assert!(is_sensitive_window("Terminal", "lxpolkit"));
        assert!(is_sensitive_window("Pinentry", "pinentry-gtk"));
        assert!(!is_sensitive_window(
            "Editing main.rs - Helix",
            "org.omarchy.agent"
        ));
        assert!(!is_sensitive_window("Google Chrome", "google-chrome"));
    }
}

#[cfg(test)]
mod foreground_tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn test_foreground_is_classified_by_its_process_names() {
        assert_eq!(classify_foreground(&[]), TerminalForeground::NotTerminal);
        for shell in [
            "bash",
            "zsh",
            "fish",
            "sh",
            "dash",
            "nu",
            "-bash",
            "tmux: client",
        ] {
            assert_eq!(
                classify_foreground(&names(&[shell])),
                TerminalForeground::Shell,
                "{shell}"
            );
        }
        for program in ["node", "claude", "nvim", "python3"] {
            assert_eq!(
                classify_foreground(&names(&[program])),
                TerminalForeground::Program,
                "{program}"
            );
        }
        // One tab at a shell prompt is enough to keep commands lowercase
        assert_eq!(
            classify_foreground(&names(&["node", "zsh"])),
            TerminalForeground::Shell
        );
    }

    #[test]
    fn test_tty_foreground_is_read_from_the_stat_line() {
        // pgrp 500 is the foreground group (tpgid 500) of terminal 34816
        assert!(is_tty_foreground(
            "500 (bash) S 400 500 500 34816 500 4194304 1"
        ));
        // A background job: its group is not the foreground one
        assert!(!is_tty_foreground(
            "502 (sleep) S 501 600 500 34816 500 4194304 1"
        ));
        // No controlling terminal
        assert!(!is_tty_foreground("503 (node) S 1 503 503 0 -1 4194304 1"));
        // A name with spaces and parentheses
        assert!(is_tty_foreground("504 (a) b) S 400 504 504 34816 504 0 1"));
        // A helper in the foreground job's group, but not its leader
        assert!(!is_tty_foreground("505 (sh) S 500 500 500 34816 500 0 1"));
        assert!(!is_tty_foreground("garbage"));
    }
}
