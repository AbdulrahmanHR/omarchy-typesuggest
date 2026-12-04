//! The ownership records setup keeps in `$XDG_STATE_HOME/typesuggest/owned-files`, in the
//! format scripts/install-typesuggest.sh and scripts/uninstall-typesuggest.sh read and write:
//! one `kind sha path` line per kind. Before a file is published its record is
//! `kind pending:<sha of the exact content> path`; once it is published it is `kind <sha> path`.
//! Recovery only ever acts on a file whose current SHA-256 equals the recorded one.

use std::io::Write;
use std::path::{Path, PathBuf};

/// SHA-256 of `data` as lowercase hex
pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};

    Sha256::digest(data)
        .iter()
        .map(|byte| format!("{:02x}", byte))
        .collect()
}

/// `$XDG_STATE_HOME/typesuggest/owned-files` (`~/.local/state` when unset)
pub fn owned_files_path() -> Option<PathBuf> {
    let state_home = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    let path = state_home.join("typesuggest").join("owned-files");
    assert_test_path_is_temporary(&path);
    Some(path)
}

/// Safety net for the unit tests: they must never reach the real state directory. Under
/// `cfg(test)` a lock or records path outside the temp dir panics, so a test that resolves
/// `$XDG_STATE_HOME` or HOME fails loudly instead of leaving files there.
#[cfg(test)]
pub fn assert_test_path_is_temporary(path: &Path) {
    assert!(
        path.starts_with(std::env::temp_dir()),
        "a test reached {:?}, outside the temp dir {:?}: pass it a path of its own",
        path,
        std::env::temp_dir()
    );
}

#[cfg(not(test))]
pub fn assert_test_path_is_temporary(_path: &Path) {}

/// Replace the record of `kind` with `entry` (`sha` or `pending:<sha>`, and the file's path),
/// or drop it with `None`; the records of other kinds are kept. The new records are written
/// beside the file, synced and renamed over it, so a failure leaves the old ones in place.
/// The caller holds the setup lock.
pub fn set_owned_record(
    owned_file: &Path,
    kind: &str,
    entry: Option<(&str, &Path)>,
) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    assert_test_path_is_temporary(owned_file);
    let prefix = format!("{} ", kind);
    let mut lines: Vec<String> = match std::fs::read_to_string(owned_file) {
        Ok(content) => content
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with(&prefix))
            .map(str::to_owned)
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    if let Some((sha, path)) = entry {
        lines.push(format!("{} {} {}", kind, sha, path.display()));
    }
    if lines.is_empty() {
        return match std::fs::remove_file(owned_file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }

    let dir = owned_file.parent().unwrap_or(Path::new("."));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let temp = dir.join(format!(".owned-files.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&temp);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)
        .and_then(|mut file| {
            file.write_all((lines.join("\n") + "\n").as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temp, owned_file));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(e);
    }
    // Best effort: not every filesystem can sync a directory
    if let Ok(dir_file) = std::fs::File::open(dir) {
        let _ = dir_file.sync_all();
    }
    Ok(())
}

/// Whether `owned_file` has a record of `kind` for `path` (final `<sha>` or `pending:<sha>`) and
/// `path` is a regular file (not a symlink) whose current SHA-256 equals that sha. Only such a
/// file is known to be the one TypeSuggest wrote.
pub fn file_matches_record(owned_file: &Path, kind: &str, path: &Path) -> bool {
    let is_regular = path
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_file());
    if !is_regular {
        return false;
    }
    let Ok(records) = std::fs::read_to_string(owned_file) else {
        return false;
    };
    let path_text = path.display().to_string();
    for line in records.lines() {
        let mut fields = line.splitn(3, ' ');
        let (Some(k), Some(sha), Some(p)) = (fields.next(), fields.next(), fields.next()) else {
            continue;
        };
        if k == kind && p == path_text {
            let sha = sha.strip_prefix("pending:").unwrap_or(sha);
            return std::fs::read(path).is_ok_and(|content| sha256_hex(&content) == sha);
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let unique_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("typesuggest_{}_{}", name, unique_id))
    }

    #[test]
    fn sha256_hex_matches_the_standard_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // 56 bytes: the padding spills into a second block
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let million_a = vec![b'a'; 1_000_000];
        assert_eq!(
            sha256_hex(&million_a),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn records_are_replaced_per_kind_and_dropped() {
        let dir = temp_dir("owned");
        let owned = dir.join("state").join("owned-files");
        let unit = Path::new("/home/me/.config/systemd/user/typesuggest.service");
        let qt = Path::new("/home/me/.config/environment.d/90-typesuggest.conf");

        set_owned_record(&owned, "qt-env", Some(("abc", qt))).unwrap();
        set_owned_record(&owned, "systemd-unit", Some(("pending:def", unit))).unwrap();
        assert_eq!(
            std::fs::read_to_string(&owned).unwrap(),
            format!(
                "qt-env abc {}\nsystemd-unit pending:def {}\n",
                qt.display(),
                unit.display()
            )
        );
        // Finalizing replaces the line of that kind only
        set_owned_record(&owned, "systemd-unit", Some(("def", unit))).unwrap();
        assert_eq!(
            std::fs::read_to_string(&owned).unwrap(),
            format!(
                "qt-env abc {}\nsystemd-unit def {}\n",
                qt.display(),
                unit.display()
            )
        );
        set_owned_record(&owned, "systemd-unit", None).unwrap();
        assert_eq!(
            std::fs::read_to_string(&owned).unwrap(),
            format!("qt-env abc {}\n", qt.display())
        );
        // Dropping the last record removes the file; no temp file is left behind
        set_owned_record(&owned, "qt-env", None).unwrap();
        assert!(!owned.exists());
        assert_eq!(
            std::fs::read_dir(owned.parent().unwrap()).unwrap().count(),
            0
        );
        set_owned_record(&owned, "qt-env", None).unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }
}
