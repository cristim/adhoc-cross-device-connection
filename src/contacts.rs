//! Trusted sender list for Contacts Only mode (`~/.config/ac-dc/contacts.txt`).
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

fn config_path_from_env(
    xdg_config_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Result<PathBuf> {
    let base = match xdg_config_home.map(PathBuf::from).filter(|p| p.is_absolute()) {
        Some(p) => p,
        None => home
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .context(
                "cannot determine contacts directory: neither XDG_CONFIG_HOME nor HOME is set to an absolute path",
            )?
            .join(".config"),
    };
    Ok(base.join("ac-dc/contacts.txt"))
}

pub fn default_path() -> Result<PathBuf> {
    config_path_from_env(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

pub fn normalize_identifier(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty() && trimmed.len() <= 256 && !trimmed.chars().any(char::is_control),
        "invalid contact identifier"
    );
    if trimmed.contains('@') {
        ensure!(
            !trimmed.starts_with('#'),
            "contact identifier cannot start with '#'"
        );
        Ok(trimmed.to_ascii_lowercase())
    } else {
        let digits: String = trimmed
            .chars()
            .filter(|c| c.is_ascii_digit() || *c == '+')
            .collect();
        ensure!(
            digits.chars().any(|c| c.is_ascii_digit()),
            "invalid contact identifier"
        );
        Ok(digits)
    }
}

pub fn hash_identifier(normalized: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(normalized.as_bytes());
    hasher.finalize().into()
}

#[derive(Clone, Debug, Default)]
pub struct TrustedSenders {
    entries: BTreeSet<String>,
}

impl TrustedSenders {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        let mut entries = BTreeSet::new();
        for line in raw.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Ok(norm) = normalize_identifier(line) {
                entries.insert(norm);
            }
        }
        Ok(Self { entries })
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let mut content = String::new();
        for entry in &self.entries {
            content.push_str(entry);
            content.push('\n');
        }
        crate::keystore::write_private_atomic(path, content.as_bytes())
    }

    /// Serialize load -> mutate -> save across concurrent CLI processes using
    /// an exclusive flock on a sibling `.lock` file.
    pub fn mutate_locked<R>(
        path: &Path,
        f: impl FnOnce(&mut Self) -> Result<(bool, R)>,
    ) -> Result<R> {
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        let mut lock_name = path
            .file_name()
            .map(std::ffi::OsString::from)
            .unwrap_or_else(|| std::ffi::OsString::from("contacts.txt"));
        lock_name.push(".lock");
        let lock_path = parent.join(lock_name);
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("open contacts lock {}", lock_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) };
            ensure!(
                rc == 0,
                "lock {}: {}",
                lock_path.display(),
                std::io::Error::last_os_error()
            );
        }
        let mut store = Self::load(path)?;
        let (changed, result) = f(&mut store)?;
        if changed {
            store.save(path)?;
        }
        drop(lock_file);
        Ok(result)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn list(&self) -> Vec<String> {
        self.entries.iter().cloned().collect()
    }

    pub fn add(&mut self, raw: &str) -> Result<bool> {
        let norm = normalize_identifier(raw)?;
        Ok(self.entries.insert(norm))
    }

    pub fn remove(&mut self, raw: &str) -> Result<bool> {
        let norm = normalize_identifier(raw)?;
        Ok(self.entries.remove(&norm))
    }

    #[allow(dead_code)]
    pub fn hashes(&self) -> Vec<[u8; 32]> {
        self.entries.iter().map(|e| hash_identifier(e)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_remove_and_normalize_contacts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("contacts.txt");

        let mut store = TrustedSenders::load(&path).unwrap();
        assert!(store.is_empty());

        assert!(store.add("User@iCloud.com").unwrap());
        assert!(!store.add("user@icloud.com").unwrap());
        assert!(store.add("+1 (555) 123-4567").unwrap());
        assert_eq!(store.len(), 2);
        store.save(&path).unwrap();

        let reloaded = TrustedSenders::load(&path).unwrap();
        assert_eq!(
            reloaded.list(),
            vec!["+15551234567".to_string(), "user@icloud.com".to_string()]
        );
        assert_eq!(reloaded.hashes().len(), 2);

        assert!(store.remove("USER@ICLOUD.COM").unwrap());
        assert!(!store.remove("missing@icloud.com").unwrap());
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn rejects_invalid_or_control_identifiers() {
        assert!(normalize_identifier("   ").is_err());
        assert!(normalize_identifier("bad\nuser@icloud.com").is_err());
        assert!(normalize_identifier("abc").is_err());
        assert!(normalize_identifier("+").is_err());
        assert!(normalize_identifier("+++").is_err());
        assert_eq!(
            normalize_identifier("+1 (555) 123-4567").unwrap(),
            "+15551234567"
        );
    }

    #[test]
    fn ignores_relative_xdg_config_home() {
        use std::ffi::OsStr;
        assert_eq!(
            config_path_from_env(Some(OsStr::new("config")), Some(OsStr::new("/home/alice")))
                .unwrap(),
            PathBuf::from("/home/alice/.config/ac-dc/contacts.txt")
        );
        assert_eq!(
            config_path_from_env(
                Some(OsStr::new("/etc/custom")),
                Some(OsStr::new("/home/alice"))
            )
            .unwrap(),
            PathBuf::from("/etc/custom/ac-dc/contacts.txt")
        );
    }

    #[test]
    fn refuses_a_relative_or_missing_home() {
        use std::ffi::OsStr;
        assert!(config_path_from_env(None, None).is_err());
        assert!(config_path_from_env(None, Some(OsStr::new(""))).is_err());
        assert!(config_path_from_env(Some(OsStr::new("rel")), Some(OsStr::new("home"))).is_err());
    }

    #[test]
    fn mutate_locked_blocks_a_second_writer_until_the_first_saves() {
        // Thread A holds the lock after loading and saves late; B starts while A
        // holds it. Without the lock B would load the empty list and A's later
        // save would drop B's entry (lost update).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/contacts.txt");
        let (inside_tx, inside_rx) = std::sync::mpsc::channel();
        let a_path = path.clone();
        let a = std::thread::spawn(move || {
            TrustedSenders::mutate_locked(&a_path, |s| {
                inside_tx.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(300));
                Ok((s.add("a@example.com")?, ()))
            })
            .unwrap();
        });
        inside_rx.recv().unwrap();
        TrustedSenders::mutate_locked(&path, |s| Ok((s.add("b@example.com")?, ()))).unwrap();
        a.join().unwrap();
        let store = TrustedSenders::load(&path).unwrap();
        assert_eq!(store.len(), 2, "one writer's entry was lost");
    }

    #[test]
    fn rejects_identifier_that_would_load_back_as_a_comment() {
        let mut store = TrustedSenders::default();
        assert!(store.add("#alice@example.com").is_err());
        assert!(store.add("  #alice@example.com").is_err());
        // A phone-style entry keeps only its digits, so a leading '#' stays harmless.
        assert_eq!(normalize_identifier("#123").unwrap(), "123");
    }

    #[test]
    fn save_creates_private_file_and_tightens_existing_one() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mut store = TrustedSenders::default();
        store.add("a@example.com").unwrap();

        let fresh = dir.path().join("fresh.txt");
        store.save(&fresh).unwrap();
        assert_eq!(
            std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let existing = dir.path().join("existing.txt");
        std::fs::write(&existing, "b@example.com\n").unwrap();
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o644)).unwrap();
        store.save(&existing).unwrap();
        assert_eq!(
            std::fs::metadata(&existing).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::read_to_string(&existing).unwrap(),
            "a@example.com\n"
        );
    }

    #[test]
    fn failed_save_keeps_the_original_list() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("contacts.txt");
        std::fs::write(&path, "keep@example.com\n").unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();

        let mut store = TrustedSenders::default();
        store.add("new@example.com").unwrap();
        let result = store.save(&path);

        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "keep@example.com\n"
        );
    }
}
