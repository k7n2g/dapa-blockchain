pub use sled::{Db, Tree};

use std::{
    fs,
    io,
    panic,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use log::{info, warn};

// Suffix of the last known-good copy of the wallet database
pub const BACKUP_SUFFIX: &str = ".backup";
// Marker in the name of a damaged copy kept aside after a restore
const BROKEN_MARKER: &str = ".broken-";
// How many damaged copies are kept; older ones are removed so storage cannot fill up
const BROKEN_COPIES_KEPT: usize = 3;

fn copy_dir(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else {
            fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

// Open a database as-is (used when creating a new wallet)
pub fn open(name: &str) -> anyhow::Result<Db> {
    Ok(sled::open(name)?)
}

// sled can panic on some kinds of on-disk damage instead of returning an error.
// Treat such a panic as "cannot be opened" so recovery can still run.
fn open_catching(name: &str) -> sled::Result<Db> {
    match panic::catch_unwind(|| sled::open(name)) {
        Ok(result) => result,
        Err(_) => Err(sled::Error::Io(io::Error::new(io::ErrorKind::Other, "database panicked while opening"))),
    }
}

// The database is held by another running program (sled keeps an exclusive lock on it).
// That is not damage and must never trigger a restore.
fn is_in_use(e: &sled::Error) -> bool {
    match e {
        sled::Error::Io(io) => io.kind() == io::ErrorKind::WouldBlock
            || io.to_string().contains("could not acquire lock"),
        _ => false,
    }
}

// Why an existing wallet database is not usable, or None if it is fine
fn check(db: &sled::Result<Db>, required_key: &[u8]) -> Option<String> {
    match db {
        Err(e) => Some(format!("cannot be opened: {}", e)),
        Ok(db) => match db.contains_key(required_key) {
            Ok(true) => None,
            Ok(false) => Some("opened but its wallet data is missing".to_string()),
            Err(e) => Some(format!("cannot be read: {}", e)),
        },
    }
}

// Keep only the newest damaged copies of this wallet, remove older ones
fn prune_broken_copies(name: &str, keep: usize) {
    let path = Path::new(name);
    let (Some(parent), Some(file_name)) = (path.parent(), path.file_name()) else { return };
    let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    let prefix = format!("{}{}", file_name.to_string_lossy(), BROKEN_MARKER);

    let Ok(entries) = fs::read_dir(parent) else { return };
    let mut copies: Vec<(u64, std::path::PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            n.strip_prefix(&prefix)
                .and_then(|ts| ts.parse::<u64>().ok())
                .map(|ts| (ts, e.path()))
        })
        .collect();
    copies.sort_by(|a, b| b.0.cmp(&a.0)); // newest first
    for (_, old) in copies.into_iter().skip(keep) {
        match fs::remove_dir_all(&old) {
            Ok(()) => info!("Removed old damaged wallet copy {}", old.display()),
            Err(e) => warn!("Could not remove old damaged wallet copy {}: {}", old.display(), e),
        }
    }
}

// Open an existing wallet database. If it is damaged or its data is missing
// (for example the app was killed in the middle of a write), keep the damaged
// copy aside and restore the last verified backup.
// Returns the database and whether it was restored from the backup.
pub fn open_checked(name: &str, required_key: &[u8]) -> anyhow::Result<(Db, bool)> {
    let first = open_catching(name);
    if let Err(e) = &first {
        if is_in_use(e) {
            return Err(anyhow::anyhow!(
                "The wallet {} is already open in another program. Close it and try again.", name
            ));
        }
    }
    let problem = match check(&first, required_key) {
        None => return Ok((first?, false)),
        Some(p) => p,
    };
    drop(first);

    let backup = format!("{}{}", name, BACKUP_SUFFIX);
    if !Path::new(&backup).is_dir() {
        return Err(anyhow::anyhow!(
            "The wallet database {} and no backup copy was found. Please restore your wallet from its seed phrase.", problem
        ));
    }
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let broken = format!("{}{}{}", name, BROKEN_MARKER, ts);
    warn!("Wallet database {}; keeping it as {} and restoring the last backup", problem, broken);
    if Path::new(name).exists() {
        fs::rename(name, &broken)?;
    }
    copy_dir(Path::new(&backup), Path::new(name))?;
    prune_broken_copies(name, BROKEN_COPIES_KEPT);

    let restored = open_catching(name);
    if let Some(p) = check(&restored, required_key) {
        return Err(anyhow::anyhow!(
            "The wallet backup {} too. Please restore your wallet from its seed phrase.", p
        ));
    }
    info!("Wallet database restored from backup");
    Ok((restored?, true))
}

// Make a verified backup copy of the wallet database.
// The copy is test-opened and must contain the wallet data (required_key)
// before it replaces the previous backup, so a good backup is never
// overwritten by an empty or unreadable one.
pub fn backup(db: &Db, name: &str, required_key: &[u8]) -> anyhow::Result<()> {
    db.flush()?;
    let backup = format!("{}{}", name, BACKUP_SUFFIX);
    let tmp = format!("{}.backup-tmp", name);
    let _ = fs::remove_dir_all(&tmp);
    copy_dir(Path::new(name), Path::new(&tmp))?;
    let verified = {
        let test = open_catching(&tmp);
        check(&test, required_key)
    };
    if let Some(problem) = verified {
        let _ = fs::remove_dir_all(&tmp);
        return Err(anyhow::anyhow!("backup copy {}; previous backup kept", problem));
    }
    let _ = fs::remove_dir_all(&backup);
    fs::rename(&tmp, &backup)?;
    Ok(())
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    fn temp_wallet(tag: &str) -> (std::path::PathBuf, String) {
        let dir = std::env::temp_dir().join(format!("dapa_wallet_{}_{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let name = dir.join("wallet").to_string_lossy().to_string();
        (dir, name)
    }

    fn has_broken_copy(dir: &Path) -> bool {
        fs::read_dir(dir).unwrap()
            .any(|e| e.unwrap().file_name().to_string_lossy().contains(BROKEN_MARKER))
    }

    #[test]
    fn restores_from_backup_when_data_lost() {
        let (dir, name) = temp_wallet("recovery");
        {
            let db = open(&name).unwrap();
            db.insert(b"key", b"value").unwrap();
            backup(&db, &name, b"key").unwrap();
        }
        // Simulate the database coming back empty after an interrupted write
        fs::remove_dir_all(&name).unwrap();
        fs::create_dir_all(&name).unwrap();

        let (db, restored) = open_checked(&name, b"key").unwrap();
        assert!(restored);
        assert_eq!(db.get(b"key").unwrap().unwrap().as_ref(), b"value");
        assert!(has_broken_copy(&dir), "damaged copy should be kept aside, not deleted");
        drop(db);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restores_from_backup_when_files_corrupted() {
        let (dir, name) = temp_wallet("corrupt");
        {
            let db = open(&name).unwrap();
            db.insert(b"key", b"value").unwrap();
            backup(&db, &name, b"key").unwrap();
        }
        // Overwrite every file of the live database with garbage
        for entry in fs::read_dir(&name).unwrap() {
            let p = entry.unwrap().path();
            if p.is_file() {
                fs::write(&p, vec![0xA5u8; 4096]).unwrap();
            }
        }
        let (db, restored) = open_checked(&name, b"key").unwrap();
        assert!(restored);
        assert_eq!(db.get(b"key").unwrap().unwrap().as_ref(), b"value");
        drop(db);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn healthy_wallet_opens_untouched() {
        let (dir, name) = temp_wallet("healthy");
        {
            let db = open(&name).unwrap();
            db.insert(b"key", b"value").unwrap();
            db.flush().unwrap();
        }
        let (db, restored) = open_checked(&name, b"key").unwrap();
        assert!(!restored);
        assert_eq!(db.get(b"key").unwrap().unwrap().as_ref(), b"value");
        assert!(!has_broken_copy(&dir), "a healthy wallet must not be touched");
        drop(db);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wallet_already_open_is_not_treated_as_damaged() {
        let (dir, name) = temp_wallet("inuse");
        let first = open(&name).unwrap();
        first.insert(b"key", b"value").unwrap();
        first.flush().unwrap();
        backup(&first, &name, b"key").unwrap();

        // A second program tries to open the same wallet while the first holds it
        let err = open_checked(&name, b"key").unwrap_err().to_string();
        assert!(err.contains("already open"), "expected an 'already open' error, got: {}", err);
        assert!(!has_broken_copy(&dir), "an in-use wallet must never be moved aside");
        assert_eq!(first.get(b"key").unwrap().unwrap().as_ref(), b"value");
        drop(first);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_database_never_replaces_good_backup() {
        let (dir, name) = temp_wallet("badbackup");
        {
            let db = open(&name).unwrap();
            db.insert(b"key", b"value").unwrap();
            backup(&db, &name, b"key").unwrap();
            // Wallet data disappears, then a backup is attempted
            db.remove(b"key").unwrap();
            assert!(backup(&db, &name, b"key").is_err());
        }
        // The earlier good backup must still be there and intact
        let good = sled::open(format!("{}{}", name, BACKUP_SUFFIX)).unwrap();
        assert_eq!(good.get(b"key").unwrap().unwrap().as_ref(), b"value");
        drop(good);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_damaged_copies_are_pruned() {
        let (dir, name) = temp_wallet("prune");
        for ts in [100u64, 200, 300, 400, 500] {
            fs::create_dir_all(format!("{}{}{}", name, BROKEN_MARKER, ts)).unwrap();
        }
        prune_broken_copies(&name, 3);
        let mut left: Vec<String> = fs::read_dir(&dir).unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(BROKEN_MARKER))
            .collect();
        left.sort();
        assert_eq!(left, vec!["wallet.broken-300", "wallet.broken-400", "wallet.broken-500"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_error_without_backup() {
        let (dir, name) = temp_wallet("nobackup");
        fs::create_dir_all(&name).unwrap();
        let err = open_checked(&name, b"key").unwrap_err().to_string();
        assert!(err.contains("seed phrase"), "error should tell the user to restore from seed: {}", err);
        let _ = fs::remove_dir_all(&dir);
    }
}
