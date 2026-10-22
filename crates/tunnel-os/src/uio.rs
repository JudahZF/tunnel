//! Linux UIO devices: find one by its sysfs name, map its register maps
//! and wait for its interrupt. The PL MAC, its frame port and the MDIO
//! master are UIO devices on Qubit 2 (`tunnel_host::mac`).
//!
//! The process never uses `/dev/mem` and never guesses an address: the
//! device tree names each device, and each map has its size in sysfs.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::path::PathBuf;
use std::ptr::NonNull;
use std::time::Duration;

/// Where UIO devices are: `/sys/class/uio` and `/dev` on the board, a
/// temporary tree in tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UioPaths {
    /// The UIO class directory.
    pub class: PathBuf,
    /// The directory of the device nodes.
    pub dev: PathBuf,
}

impl Default for UioPaths {
    fn default() -> Self {
        Self {
            class: "/sys/class/uio".into(),
            dev: "/dev".into(),
        }
    }
}

/// One open UIO device.
#[derive(Debug)]
pub struct Device {
    file: File,
    sysfs: PathBuf,
}

impl Device {
    /// Opens the one UIO device whose sysfs `name` is `name`.
    ///
    /// # Errors
    ///
    /// `NotFound` when there is none, `InvalidData` when two have the name,
    /// or the OS error.
    pub fn open(paths: &UioPaths, name: &str) -> io::Result<Self> {
        let mut found = None;
        for entry in fs::read_dir(&paths.class)? {
            let entry = entry?;
            let device = entry.file_name();
            let is_uio = device.to_str().is_some_and(|d| d.starts_with("uio"));
            if is_uio && fs::read_to_string(entry.path().join("name"))?.trim_end() == name {
                if found.is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("two UIO devices are named {name}"),
                    ));
                }
                found = Some((entry.path(), paths.dev.join(device)));
            }
        }
        let (sysfs, node) = found.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("no UIO device named {name}"),
            )
        })?;
        let file = OpenOptions::new().read(true).write(true).open(node)?;
        Ok(Self { file, sysfs })
    }

    /// Maps map `index`; it must be at least `min_len` bytes.
    ///
    /// # Errors
    ///
    /// `InvalidData` for a map that is too small or not page-aligned, or
    /// the OS error.
    pub fn map(&self, index: usize, min_len: usize) -> io::Result<Map> {
        let dir = self.sysfs.join(format!("maps/map{index}"));
        let read_hex = |file: &str| -> io::Result<usize> {
            let text = fs::read_to_string(dir.join(file))?;
            usize::from_str_radix(text.trim().trim_start_matches("0x"), 16)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
        };
        let len = read_hex("size")?;
        // Kernels without the offset file map from page offset 0.
        let offset = if dir.join("offset").exists() {
            read_hex("offset")?
        } else {
            0
        };
        if len < min_len || offset != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "UIO map{index}: {len:#x} bytes at page offset {offset:#x}, need {min_len:#x} at 0"
                ),
            ));
        }
        let page = page_size()?;
        let file_offset = libc::off_t::try_from(index * page).map_err(io::Error::other)?;
        // SAFETY: a new shared mapping of an open descriptor, at an address
        // the kernel chooses; the result is checked before use. UIO selects
        // map `index` by the page offset.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                self.file.as_raw_fd(),
                file_offset,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let base = NonNull::new(base.cast::<u32>()).ok_or_else(io::Error::last_os_error)?;
        Ok(Map { base, len })
    }

    /// Enables (unmasks) the interrupt.
    ///
    /// # Errors
    ///
    /// The OS error.
    pub fn enable_interrupt(&self) -> io::Result<()> {
        (&self.file).write_all(&1_u32.to_ne_bytes())
    }

    /// Takes a pending interrupt: true when there was one. Call it when
    /// the descriptor is readable ([`wait_readable`]).
    ///
    /// # Errors
    ///
    /// The OS error.
    pub fn take_interrupt(&self) -> io::Result<bool> {
        let mut count = [0; 4];
        match (&self.file).read(&mut count) {
            Ok(4) => Ok(true),
            Ok(_) => Ok(false),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
            Err(error) => Err(error),
        }
    }
}

impl AsFd for Device {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

/// One mapped register aperture. Accesses are volatile, 32-bit and
/// aligned; an access outside the map panics.
#[derive(Debug)]
pub struct Map {
    base: NonNull<u32>,
    len: usize,
}

// SAFETY: the map is plain device memory with no thread affinity; `Map` is
// not `Sync`, so one thread at a time uses it.
unsafe impl Send for Map {}

impl Map {
    fn word(&self, offset: usize) -> *mut u32 {
        assert!(
            offset.is_multiple_of(4) && offset + 4 <= self.len,
            "register offset {offset:#x} outside the {:#x}-byte map",
            self.len
        );
        // In bounds by the assertion; `base` is page-aligned.
        self.base.as_ptr().wrapping_add(offset / 4)
    }

    /// Reads the register at byte `offset`.
    pub fn read32(&self, offset: usize) -> u32 {
        let word = self.word(offset);
        // SAFETY: an aligned word inside the live mapping.
        unsafe { word.read_volatile() }
    }

    /// Writes the register at byte `offset`.
    pub fn write32(&self, offset: usize, value: u32) {
        let word = self.word(offset);
        // SAFETY: an aligned word inside the live mapping.
        unsafe { word.write_volatile(value) }
    }

    /// The map length in bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Always false: a map has at least one page.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        // SAFETY: the mapping that `Device::map` created, unmapped once.
        unsafe {
            libc::munmap(self.base.as_ptr().cast(), self.len);
        }
    }
}

fn page_size() -> io::Result<usize> {
    // SAFETY: sysconf has no memory arguments.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    usize::try_from(page).map_err(|_| io::Error::last_os_error())
}

/// Waits until one of `fds` is readable or `timeout` passes. Bit n of the
/// result is set when `fds[n]` is readable (at most 32 descriptors).
///
/// # Errors
///
/// The OS error; an interrupted wait returns 0.
pub fn wait_readable(fds: &[BorrowedFd<'_>], timeout: Duration) -> io::Result<u32> {
    let mut polls = [libc::pollfd {
        fd: -1,
        events: 0,
        revents: 0,
    }; 32];
    let polls = polls
        .get_mut(..fds.len())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "more than 32 descriptors"))?;
    for (poll, fd) in polls.iter_mut().zip(fds) {
        poll.fd = fd.as_raw_fd();
        poll.events = libc::POLLIN;
    }
    let count = libc::nfds_t::try_from(polls.len()).map_err(io::Error::other)?;
    let millis = libc::c_int::try_from(timeout.as_millis()).unwrap_or(libc::c_int::MAX);
    // SAFETY: `polls` is a live array of `count` pollfd entries.
    let ready = unsafe { libc::poll(polls.as_mut_ptr(), count, millis) };
    if ready < 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::Interrupted {
            Ok(0)
        } else {
            Err(error)
        };
    }
    Ok(polls
        .iter()
        .enumerate()
        .filter(|(_, poll)| poll.revents & libc::POLLIN != 0)
        .fold(0, |bits, (n, _)| bits | (1 << n)))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    /// A device and its sysfs files under `root`; each map at most a page.
    fn fake_device(root: &Path, device: &str, name: &str, maps: &[usize]) -> io::Result<UioPaths> {
        let class = root.join("class");
        let dev = root.join("dev");
        fs::create_dir_all(class.join(device))?;
        fs::create_dir_all(&dev)?;
        fs::write(class.join(device).join("name"), format!("{name}\n"))?;
        let page = page_size()?;
        for (index, size) in maps.iter().enumerate() {
            let dir = class.join(device).join(format!("maps/map{index}"));
            fs::create_dir_all(&dir)?;
            fs::write(dir.join("size"), format!("{size:#x}\n"))?;
            fs::write(dir.join("offset"), "0x0\n")?;
        }
        let file = File::create(dev.join(device))?;
        file.set_len(u64::try_from(maps.len() * page).map_err(io::Error::other)?)?;
        Ok(UioPaths { class, dev })
    }

    fn root(test: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("tunnel-os-uio-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        root
    }

    /// A register write lands in the device file at its offset, map 1 is
    /// one page further, and a read sees it.
    #[test]
    fn maps_by_name_and_page() {
        let root = root("maps");
        let paths = fake_device(&root, "uio4", "tunnel-mac-a", &[0x1000, 0x1000]).unwrap();
        fake_device(&root, "uio5", "tunnel-mdio", &[0x1000]).unwrap();
        let device = Device::open(&paths, "tunnel-mac-a").unwrap();
        let map0 = device.map(0, 0x1000).unwrap();
        let map1 = device.map(1, 0x1000).unwrap();
        map0.write32(0x10, 0x1234_5678);
        map1.write32(0x0, 0xdead_beef);
        assert_eq!(map0.read32(0x10), 0x1234_5678);
        drop((map0, map1));
        let bytes = fs::read(paths.dev.join("uio4")).unwrap();
        assert_eq!(bytes[0x10..0x14], 0x1234_5678_u32.to_ne_bytes());
        let page = page_size().unwrap();
        assert_eq!(bytes[page..page + 4], 0xdead_beef_u32.to_ne_bytes());
        fs::remove_dir_all(root).unwrap();
    }

    /// Refusals before any mapping: no device, two devices with the name, a
    /// map that is too small.
    #[test]
    fn refuses_wrong_devices() {
        let root = root("refuse");
        let paths = fake_device(&root, "uio0", "tunnel-mac-a", &[0x1000]).unwrap();
        assert_eq!(
            Device::open(&paths, "tunnel-mac-b").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let device = Device::open(&paths, "tunnel-mac-a").unwrap();
        assert_eq!(
            device.map(0, 0x2000).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        fake_device(&root, "uio1", "tunnel-mac-a", &[0x1000]).unwrap();
        assert_eq!(
            Device::open(&paths, "tunnel-mac-a").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[should_panic(expected = "outside")]
    fn access_outside_the_map_panics() {
        let root = root("bounds");
        let paths = fake_device(&root, "uio0", "x", &[0x1000]).unwrap();
        let map = Device::open(&paths, "x").unwrap().map(0, 0x1000).unwrap();
        let _ = fs::remove_dir_all(&root);
        map.read32(0x1000);
    }
}
