//! Command line of the built program. Every run uses a home, config and state directory of its
//! own and a `systemctl` that logs what it is asked and changes nothing, so the machine is
//! never touched.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};

struct Sandbox {
    dir: PathBuf,
}

impl Sandbox {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("typesuggest-cli-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        // A manager with no user unit: every `show` answers loaded with no file; calls are logged
        let stub = dir.join("bin/systemctl");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\necho \"$@\" >>'{}'\nif [ \"$2\" = show ]; then echo LoadState=loaded; \
                 echo FragmentPath=/etc/systemd/user/typesuggest.service; echo DropInPaths=; fi\nexit 0\n",
                dir.join("calls.log").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        Sandbox { dir }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_typesuggest"))
            .args(args)
            .env("HOME", self.dir.join("home"))
            .env("XDG_CONFIG_HOME", self.dir.join("config"))
            .env("XDG_STATE_HOME", self.dir.join("state"))
            .env("PATH", self.dir.join("bin"))
            .env_remove("WAYLAND_DISPLAY")
            .output()
            .unwrap()
    }

    fn calls(&self) -> String {
        std::fs::read_to_string(self.dir.join("calls.log")).unwrap_or_default()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn an_unknown_option_exits_instead_of_starting_a_daemon() {
    let sandbox = Sandbox::new("unknown");
    for args in [
        &["--no-such-option"][..],
        &["--learn", "--no-such-option"],
        &["--service-restart"],
        &["stray-word"],
    ] {
        let out = sandbox.run(args);
        assert_eq!(out.status.code(), Some(2), "{:?}", args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("unknown option"), "{:?}: {}", args, stderr);
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("Starting typesuggest"),
            "{:?} started the daemon",
            args
        );
    }
}

#[test]
fn known_options_with_values_are_not_taken_for_unknown_ones() {
    let sandbox = Sandbox::new("known");
    let out = sandbox.run(&["--min-prefix", "2", "--bar-position=above", "--version"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("typesuggest v"));
}

#[test]
fn service_start_and_stop_refuse_a_unit_that_is_not_ours() {
    let sandbox = Sandbox::new("service");
    // The stub reports typesuggest.service loaded from /etc: not the packaged unit
    for option in ["--service-start", "--service-stop"] {
        let out = sandbox.run(&[option]);
        assert_eq!(out.status.code(), Some(1), "{}", option);
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("custom typesuggest.service"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let calls = sandbox.calls();
    assert!(
        !calls.contains("--user start") && !calls.contains("--user stop"),
        "{}",
        calls
    );
}
