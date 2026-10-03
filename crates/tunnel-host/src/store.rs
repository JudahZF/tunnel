//! Persistent storage.
//!
//! [ROUTE-30] lists what a device stores; [`crate::records`] gives the
//! typed records. A [`Store`] holds one byte value per [`StoreKey`]:
//!
//! - [`FileStore`]: one file per key in a state directory. Each write is
//!   atomic ([PROF-20]): write a temporary file, flush it, rename it over
//!   the old file, flush the directory. Each file carries a check value, so
//!   a damaged file reads as [`StoreError::Corrupt`] ([PROF-24]). On Unix
//!   the directory has mode 0700 and every file mode 0600, which is the
//!   system key rule of [PROF-25] for Linux.
//! - [`MemoryStore`]: the simulation's store. Clones share the values, so a
//!   simulated device that powers off and on again finds them.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use sha2::{Digest, Sha256};

/// The stored items of [ROUTE-30].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StoreKey {
    /// A generated device ID ([DISC-08], README Identifiers).
    DeviceId,
    /// System ID, sample rate and PTP domain ([DISC-23], [PROF-22]).
    Membership,
    /// The system key, apart from the rest ([PROF-25], [PROF-27]).
    SystemKey,
    /// The clock role and `E_s` of the clock state machine ([TIME-19],
    /// [TIME-24]).
    Clock,
    /// `E_acc` ([ROUTE-08]).
    AcceptedEpoch,
    /// The committed `device-table` ([ROUTE-30], [ROUTE-31]).
    Table,
    /// The control address of the last accepted master ([DISC-13]).
    LastMaster,
    /// The configured master control addresses ([DISC-12]).
    MasterList,
}

impl StoreKey {
    /// Every key.
    pub const ALL: [Self; 8] = [
        Self::DeviceId,
        Self::Membership,
        Self::SystemKey,
        Self::Clock,
        Self::AcceptedEpoch,
        Self::Table,
        Self::LastMaster,
        Self::MasterList,
    ];

    /// The file name of the key in a state directory.
    pub const fn file_name(self) -> &'static str {
        match self {
            Self::DeviceId => "device-id",
            Self::Membership => "membership",
            Self::SystemKey => "system-key",
            Self::Clock => "clock",
            Self::AcceptedEpoch => "accepted-epoch",
            Self::Table => "table",
            Self::LastMaster => "last-master",
            Self::MasterList => "master-list",
        }
    }
}

/// A storage error.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The value fails its check, or does not decode as its record. The
    /// caller acts as if it had no value ([PROF-24]).
    #[error("stored {0:?} is damaged")]
    Corrupt(StoreKey),
    /// The platform cannot read or write the value.
    #[error("cannot access stored {key:?}: {source}")]
    Io {
        /// The key.
        key: StoreKey,
        /// Why.
        source: io::Error,
    },
}

/// The change of [`Store::update`]: the old value in, the new value (or
/// `None` to keep the old one) out.
pub type Update<'a> = dyn FnMut(Option<&[u8]>) -> Option<Vec<u8>> + 'a;

/// Persistent storage of byte values, shared by the threads of one device.
///
/// Every method is atomic for its key: after a power loss, a key holds the
/// old value or the new one, never a mix ([PROF-20]).
pub trait Store: Send + Sync {
    /// The value of `key`, or `None` when there is none.
    ///
    /// # Errors
    ///
    /// [`StoreError::Corrupt`] when the value fails its check, and
    /// [`StoreError::Io`].
    fn load(&self, key: StoreKey) -> Result<Option<Vec<u8>>, StoreError>;

    /// Replaces the value of `key`.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`].
    fn save(&self, key: StoreKey, value: &[u8]) -> Result<(), StoreError>;

    /// Reads the value of `key` and replaces it with what `change` returns,
    /// with no other write to the store in between. `change` gets `None`
    /// for no value or a damaged one, and returns `None` to keep the value.
    /// `E_acc` needs it: two threads raise it, and it must never go down.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`].
    fn update(&self, key: StoreKey, change: &mut Update<'_>) -> Result<(), StoreError>;

    /// Deletes the value of `key`. It overwrites the stored bytes with
    /// zeros first ([PROF-27]).
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`].
    fn erase(&self, key: StoreKey) -> Result<(), StoreError>;
}

/// Bytes of the check value at the end of each file.
const CHECK_LEN: usize = 8;

/// The check value of `value` under `key`: the first bytes of SHA-256 over
/// the file name and the value.
fn check_value(key: StoreKey, value: &[u8]) -> [u8; CHECK_LEN] {
    let digest = Sha256::new()
        .chain_update(key.file_name())
        .chain_update(value)
        .finalize();
    let mut check = [0; CHECK_LEN];
    check.copy_from_slice(&digest[..CHECK_LEN]);
    check
}

/// A store in a state directory: one file per key.
#[derive(Debug)]
pub struct FileStore {
    directory: PathBuf,
    /// Serialises writes, so [`Store::update`] reads and writes with no
    /// other write in between.
    writes: Mutex<()>,
}

impl FileStore {
    /// Opens the state directory, and makes it when it does not exist. On
    /// Unix only its owner may read it ([PROF-25]): a directory with group
    /// or other permissions (for example a systemd `StateDirectory`, 0755
    /// by default) gets mode 0700.
    ///
    /// # Errors
    ///
    /// The error of making the directory or of setting its mode.
    pub fn open(directory: impl Into<PathBuf>) -> io::Result<Self> {
        let directory = directory.into();
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&directory)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if fs::metadata(&directory)?.permissions().mode() & 0o077 != 0 {
                fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
            }
        }
        Ok(Self {
            directory,
            writes: Mutex::new(()),
        })
    }

    /// The state directory.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    fn path(&self, key: StoreKey) -> PathBuf {
        self.directory.join(key.file_name())
    }

    fn lock(&self) -> MutexGuard<'_, ()> {
        self.writes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn read(&self, key: StoreKey) -> Result<Option<Vec<u8>>, StoreError> {
        let mut bytes = match fs::read(self.path(key)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(StoreError::Io { key, source }),
        };
        let Some(split) = bytes.len().checked_sub(CHECK_LEN) else {
            return Err(StoreError::Corrupt(key));
        };
        let check = bytes.split_off(split);
        if check == check_value(key, &bytes) {
            Ok(Some(bytes))
        } else {
            Err(StoreError::Corrupt(key))
        }
    }

    /// The atomic write of [PROF-20]. The temporary file is always a new
    /// file with mode 0600: a file or a symlink that is already there is
    /// removed first, never written through ([PROF-25]).
    fn write(&self, key: StoreKey, value: &[u8]) -> io::Result<()> {
        let path = self.path(key);
        let temporary = path.with_extension("tmp");
        if let Err(error) = fs::remove_file(&temporary)
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(error);
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temporary)?;
        file.write_all(value)?;
        file.write_all(&check_value(key, value))?;
        file.sync_all()?;
        fs::rename(&temporary, &path)?;
        // Flush the rename. Windows cannot open a directory; there the
        // rename is already durable when it returns.
        if cfg!(unix) {
            File::open(&self.directory)?.sync_all()?;
        }
        Ok(())
    }
}

impl Store for FileStore {
    fn load(&self, key: StoreKey) -> Result<Option<Vec<u8>>, StoreError> {
        self.read(key)
    }

    fn save(&self, key: StoreKey, value: &[u8]) -> Result<(), StoreError> {
        let _guard = self.lock();
        self.write(key, value)
            .map_err(|source| StoreError::Io { key, source })
    }

    fn update(&self, key: StoreKey, change: &mut Update<'_>) -> Result<(), StoreError> {
        let _guard = self.lock();
        let old = match self.read(key) {
            Ok(value) => value,
            Err(StoreError::Corrupt(_)) => None,
            Err(error) => return Err(error),
        };
        match change(old.as_deref()) {
            Some(value) => self
                .write(key, &value)
                .map_err(|source| StoreError::Io { key, source }),
            None => Ok(()),
        }
    }

    fn erase(&self, key: StoreKey) -> Result<(), StoreError> {
        let _guard = self.lock();
        let path = self.path(key);
        let wipe = || -> io::Result<()> {
            let length = match fs::metadata(&path) {
                Ok(metadata) => metadata.len(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            };
            let mut file = OpenOptions::new().write(true).open(&path)?;
            file.write_all(&vec![0; usize::try_from(length).unwrap_or_default()])?;
            file.sync_all()?;
            fs::remove_file(&path)
        };
        wipe().map_err(|source| StoreError::Io { key, source })
    }
}

/// One value of a [`MemoryStore`].
#[derive(Clone, Debug)]
enum Entry {
    Value(Vec<u8>),
    /// A value that a test damaged ([`MemoryStore::corrupt`]).
    Corrupt,
}

/// The simulation's store. Clones share the values.
#[derive(Clone, Debug, Default)]
pub struct MemoryStore {
    entries: Arc<Mutex<BTreeMap<StoreKey, Entry>>>,
}

impl MemoryStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Damages the value of `key`, as a power cut or bad flash would, for
    /// tests of [PROF-24] (CT-PROF-04). Does nothing when there is none.
    pub fn corrupt(&self, key: StoreKey) {
        if let Some(entry) = self.lock().get_mut(&key) {
            *entry = Entry::Corrupt;
        }
    }

    /// The keys that hold a value, for tests of [PROF-27].
    pub fn keys(&self) -> Vec<StoreKey> {
        self.lock().keys().copied().collect()
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<StoreKey, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Store for MemoryStore {
    fn load(&self, key: StoreKey) -> Result<Option<Vec<u8>>, StoreError> {
        match self.lock().get(&key) {
            None => Ok(None),
            Some(Entry::Value(value)) => Ok(Some(value.clone())),
            Some(Entry::Corrupt) => Err(StoreError::Corrupt(key)),
        }
    }

    fn save(&self, key: StoreKey, value: &[u8]) -> Result<(), StoreError> {
        self.lock().insert(key, Entry::Value(value.to_vec()));
        Ok(())
    }

    fn update(&self, key: StoreKey, change: &mut Update<'_>) -> Result<(), StoreError> {
        let mut entries = self.lock();
        let old = match entries.get(&key) {
            Some(Entry::Value(value)) => Some(value.as_slice()),
            _ => None,
        };
        if let Some(value) = change(old) {
            entries.insert(key, Entry::Value(value));
        }
        Ok(())
    }

    fn erase(&self, key: StoreKey) -> Result<(), StoreError> {
        if let Some(Entry::Value(mut value)) = self.lock().remove(&key) {
            value.fill(0);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directory(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("tunnel-store-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        directory
    }

    /// [PROF-20], [PROF-24], [PROF-25], [PROF-27]: a value survives a
    /// reopen; a damaged file reads as corrupt; erase removes the file;
    /// files have mode 0600.
    #[test]
    fn file_store_round_trip_and_damage() {
        let path = directory("round-trip");
        let store = FileStore::open(&path).unwrap();
        store.save(StoreKey::SystemKey, &[7; 32]).unwrap();
        let reopened = FileStore::open(&path).unwrap();
        assert_eq!(
            reopened.load(StoreKey::SystemKey).unwrap(),
            Some(vec![7; 32])
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(path.join("system-key"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let file = path.join("membership");
        store.save(StoreKey::Membership, b"abc").unwrap();
        let mut bytes = fs::read(&file).unwrap();
        bytes[0] ^= 1;
        fs::write(&file, bytes).unwrap();
        assert!(matches!(
            store.load(StoreKey::Membership),
            Err(StoreError::Corrupt(StoreKey::Membership))
        ));

        store.erase(StoreKey::SystemKey).unwrap();
        assert_eq!(store.load(StoreKey::SystemKey).unwrap(), None);
        assert!(!path.join("system-key").exists());
        fs::remove_dir_all(path).unwrap();
    }

    /// [PROF-25]: an existing state directory that others can read gets
    /// mode 0700, and a write never follows a planted temporary file.
    #[cfg(unix)]
    #[test]
    fn file_store_keeps_the_key_private() {
        use std::os::unix::fs::PermissionsExt;
        let path = directory("private");
        fs::create_dir_all(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        let store = FileStore::open(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);

        let bait = path.join("bait");
        fs::write(&bait, b"").unwrap();
        std::os::unix::fs::symlink(&bait, path.join("system-key.tmp")).unwrap();
        store.save(StoreKey::SystemKey, &[7; 32]).unwrap();
        assert!(fs::read(&bait).unwrap().is_empty());
        let mode = fs::metadata(path.join("system-key"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        fs::remove_dir_all(path).unwrap();
    }

    /// `update` sees the stored value and can keep it.
    #[test]
    fn update_reads_then_writes() {
        let path = directory("update");
        let file = FileStore::open(&path).unwrap();
        let memory = MemoryStore::new();
        for store in [&file as &dyn Store, &memory] {
            let raise = |value: u8| {
                store
                    .update(StoreKey::AcceptedEpoch, &mut |old| {
                        (old.is_none_or(|old| old[0] < value)).then(|| vec![value])
                    })
                    .unwrap();
            };
            raise(5);
            raise(3);
            assert_eq!(store.load(StoreKey::AcceptedEpoch).unwrap(), Some(vec![5]));
        }
        memory.corrupt(StoreKey::AcceptedEpoch);
        assert!(memory.load(StoreKey::AcceptedEpoch).is_err());
        fs::remove_dir_all(path).unwrap();
    }
}
