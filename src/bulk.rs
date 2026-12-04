use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rayon::prelude::*;

use crate::fsutil::{FileBlocks, Tally, Usage};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Other,
}

/// One entry of a directory, with what sizing and judging it needs.
#[derive(Debug, Clone)]
pub struct Entry {
    pub name: std::ffi::OsString,
    pub kind: Kind,
    pub dev: u64,
    pub ino: u64,
    pub links: u32,
    /// Allocated on disk, shared blocks included. Zero for anything but a file.
    pub bytes: u64,
    pub clone_id: u64,
    pub may_share: bool,
    /// An evicted iCloud file: a placeholder with no data here.
    pub dataless: bool,
    /// Another volume is mounted here.
    pub mount_point: bool,
    pub modified: SystemTime,
}

/// A directory's entries. Entries macOS refused to describe are left out and
/// flagged in `denied`, so a partial listing is never taken for a full one.
pub struct Listing {
    pub dev: u64,
    pub entries: Vec<Entry>,
    pub denied: bool,
}

#[cfg(target_os = "macos")]
pub use darwin::list;

/// Listing with `getattrlistbulk`: a batch of entries per call, names, types,
/// sizes and clone ids included, where `readdir` plus a `getattrlist` per entry
/// costs a call and a path lookup from the root for every file.
#[cfg(target_os = "macos")]
mod darwin {
    use std::cell::RefCell;
    use std::ffi::{CStr, CString, OsStr};
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Component, Path};
    use std::time::{Duration, SystemTime};

    use super::{Entry, Kind, Listing};
    use crate::fsutil::AttrReader;

    /// `sys/vnode.h` object types.
    const VREG: u32 = 1;
    const VDIR: u32 = 2;
    const VLNK: u32 = 5;
    /// `sys/stat.h`: the file may share blocks with another file.
    const EF_MAY_SHARE_BLOCKS: u64 = 0x1;
    /// `sys/stat.h`: an evicted iCloud file.
    const SF_DATALESS: u32 = 0x4000_0000;
    /// `sys/attr.h`: why an entry couldn't be described. Missing from `libc`.
    const ATTR_CMN_ERROR: u32 = 0x2000_0000;

    thread_local! {
        static BUF: RefCell<Vec<u8>> = RefCell::new(vec![0; 128 * 1024]);
    }

    /// Opening a folder the sandbox refuses inside an app container takes
    /// microseconds on its own and five seconds when several refusals arrive
    /// at once, so folders there are opened one at a time. Listing them stays
    /// parallel.
    static CONTAINERS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn in_containers(dir: &Path) -> bool {
        let mut parts = dir.components().map(Component::as_os_str);
        parts.any(|p| p == "Library") && parts.next().is_some_and(|p| p == "Containers")
    }

    enum Parsed {
        Entry(Entry),
        /// macOS refused to describe it.
        Denied,
        /// Described with an error other than a refusal.
        Skipped,
    }

    /// # Errors
    /// When `dir` can't be opened as a folder. One that opens but refuses to
    /// be listed is `Ok`, with `denied` set.
    pub fn list(dir: &Path) -> io::Result<Listing> {
        let c_dir = CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let one_at_a_time = in_containers(dir).then(|| CONTAINERS.lock());
        // SAFETY: a valid NUL-terminated path.
        let raw = unsafe {
            libc::open(
                c_dir.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        drop(one_at_a_time);
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` was just opened and nothing else owns it.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        read_all(&fd)
    }

    fn read_all(fd: &OwnedFd) -> io::Result<Listing> {
        // SAFETY: `stat` is plain data, so all zeroes is a valid value.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is open and `st` is valid for writes.
        if unsafe { libc::fstat(fd.as_raw_fd(), &raw mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut listing = Listing {
            // `dev_t` is signed here, but the same id is read back unsigned
            // for each entry: keep the bits, not the value.
            dev: u32::from_ne_bytes(st.st_dev.to_ne_bytes()).into(),
            entries: Vec::new(),
            denied: false,
        };
        let mut request = libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: libc::ATTR_CMN_RETURNED_ATTRS
                | libc::ATTR_CMN_NAME
                | libc::ATTR_CMN_DEVID
                | libc::ATTR_CMN_OBJTYPE
                | libc::ATTR_CMN_MODTIME
                | libc::ATTR_CMN_FLAGS
                | libc::ATTR_CMN_FILEID
                | ATTR_CMN_ERROR,
            volattr: 0,
            dirattr: libc::ATTR_DIR_MOUNTSTATUS,
            fileattr: libc::ATTR_FILE_LINKCOUNT | libc::ATTR_FILE_ALLOCSIZE,
            forkattr: libc::ATTR_CMNEXT_CLONEID | libc::ATTR_CMNEXT_EXT_FLAGS,
        };
        BUF.with_borrow_mut(|buf| loop {
            // SAFETY: `request` and `buf` outlive the call and the length
            // passed is the buffer's, so the kernel never writes past it.
            let count = unsafe {
                libc::getattrlistbulk(
                    fd.as_raw_fd(),
                    (&raw mut request).cast(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    0,
                )
            };
            if count < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::PermissionDenied {
                    listing.denied = true;
                    return Ok(listing);
                }
                return Err(e);
            }
            if count == 0 {
                return Ok(listing);
            }
            let mut at = 0;
            for _ in 0..count {
                let Some(len) = AttrReader::new(buf, at)
                    .u32()
                    .and_then(|len| usize::try_from(len).ok())
                else {
                    break;
                };
                match buf.get(at..at + len).and_then(parse) {
                    Some(Parsed::Entry(entry)) => listing.entries.push(entry),
                    Some(Parsed::Denied) => listing.denied = true,
                    Some(Parsed::Skipped) | None => {}
                }
                at += len;
            }
        })
    }

    /// One packed entry, its attributes in the order of their bits within
    /// each group. `None` for a record too short for what it claims.
    fn parse(record: &[u8]) -> Option<Parsed> {
        let mut r = AttrReader::new(record, 4);
        let common = r.u32()?;
        let _volume = r.u32()?;
        let dir = r.u32()?;
        let file = r.u32()?;
        let extended = r.u32()?;

        let name_at = r.at();
        let name = if common & libc::ATTR_CMN_NAME != 0 {
            let offset = isize::try_from(r.i32()?).ok()?;
            let len = usize::try_from(r.u32()?).ok()?;
            let start = name_at.checked_add_signed(offset)?;
            let raw =
                CStr::from_bytes_until_nul(record.get(start..start.checked_add(len)?)?).ok()?;
            Some(OsStr::from_bytes(raw.to_bytes()).to_os_string())
        } else {
            None
        };
        let dev = read(&mut r, common, libc::ATTR_CMN_DEVID, AttrReader::u32)?;
        let objtype = read(&mut r, common, libc::ATTR_CMN_OBJTYPE, AttrReader::u32)?;
        let secs = read(&mut r, common, libc::ATTR_CMN_MODTIME, AttrReader::i64)?;
        let nanos = read(&mut r, common, libc::ATTR_CMN_MODTIME, AttrReader::i64)?;
        let flags = read(&mut r, common, libc::ATTR_CMN_FLAGS, AttrReader::u32)?;
        let ino = read(&mut r, common, libc::ATTR_CMN_FILEID, AttrReader::u64)?;
        let error = read(&mut r, common, ATTR_CMN_ERROR, AttrReader::i32)?;
        let mount = read(&mut r, dir, libc::ATTR_DIR_MOUNTSTATUS, AttrReader::u32)?;
        let links = read(&mut r, file, libc::ATTR_FILE_LINKCOUNT, AttrReader::u32)?;
        let bytes = read(&mut r, file, libc::ATTR_FILE_ALLOCSIZE, AttrReader::u64)?;
        let clone_id = read(&mut r, extended, libc::ATTR_CMNEXT_CLONEID, AttrReader::u64)?;
        let ext_flags = read(
            &mut r,
            extended,
            libc::ATTR_CMNEXT_EXT_FLAGS,
            AttrReader::u64,
        )?;

        let name = name?;
        if error != 0 {
            return Some(if error == libc::EACCES || error == libc::EPERM {
                Parsed::Denied
            } else {
                Parsed::Skipped
            });
        }
        let kind = match objtype {
            VREG => Kind::File,
            VDIR => Kind::Dir,
            VLNK => Kind::Symlink,
            _ => Kind::Other,
        };
        let modified = Duration::new(
            u64::try_from(secs).unwrap_or(0),
            u32::try_from(nanos).unwrap_or(0),
        );
        Some(Parsed::Entry(Entry {
            name,
            kind,
            dev: dev.into(),
            ino,
            links: links.max(1),
            bytes: if kind == Kind::File { bytes } else { 0 },
            clone_id,
            may_share: ext_flags & EF_MAY_SHARE_BLOCKS != 0,
            dataless: flags & SF_DATALESS != 0,
            mount_point: mount & libc::DIR_MNTSTATUS_MNTPOINT != 0,
            modified: SystemTime::UNIX_EPOCH + modified,
        }))
    }

    /// An attribute that is only in the record when its bit was returned;
    /// zero when it wasn't.
    fn read<'a, T: Default>(
        r: &mut AttrReader<'a>,
        returned: u32,
        bit: u32,
        take: fn(&mut AttrReader<'a>) -> Option<T>,
    ) -> Option<T> {
        if returned & bit != 0 {
            take(r)
        } else {
            Some(T::default())
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub fn list(dir: &Path) -> io::Result<Listing> {
    use std::os::unix::fs::MetadataExt;
    let dev = std::fs::metadata(dir)?.dev();
    let mut listing = Listing {
        dev,
        entries: Vec::new(),
        denied: false,
    };
    for entry in std::fs::read_dir(dir)?.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        let kind = if meta.is_symlink() {
            Kind::Symlink
        } else if meta.is_file() {
            Kind::File
        } else if meta.is_dir() {
            Kind::Dir
        } else {
            Kind::Other
        };
        listing.entries.push(Entry {
            name: entry.file_name(),
            kind,
            dev: meta.dev(),
            ino: meta.ino(),
            links: meta.nlink() as u32,
            bytes: if kind == Kind::File {
                meta.blocks() * 512
            } else {
                0
            },
            clone_id: 0,
            may_share: false,
            dataless: false,
            mount_point: kind == Kind::Dir && meta.dev() != dev,
            modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        });
    }
    Ok(listing)
}

/// What a subtree adds up to. A file with one link and no shared blocks is
/// simply added; one with several links, or one that may share blocks, is
/// kept until the whole tree is walked, since its other names or its clone
/// family may sit in another branch.
#[derive(Default)]
struct Walked {
    bytes: u64,
    linked: Vec<FileBlocks>,
    may_share: Vec<(FileBlocks, u64, PathBuf)>,
    unreadable: bool,
}

impl Walked {
    fn merge(mut self, other: Walked) -> Walked {
        self.bytes += other.bytes;
        self.linked.extend(other.linked);
        self.may_share.extend(other.may_share);
        self.unreadable |= other.unreadable;
        self
    }

    fn refused(e: &io::Error) -> Walked {
        Walked {
            unreadable: e.kind() == io::ErrorKind::PermissionDenied,
            ..Walked::default()
        }
    }
}

/// On-disk size of everything under `path`, directories listed in parallel.
/// Regular files only, never into another volume, a file with several links
/// once, and the blocks an APFS clone family shares once.
#[must_use]
pub fn usage(path: &Path) -> Usage {
    let walked = match list(path) {
        Ok(listing) => walk(path, listing.dev, listing),
        Err(e) => Walked::refused(&e),
    };
    let mut families: HashMap<(u64, u64), usize> = HashMap::new();
    for (file, clone_id, _) in &walked.may_share {
        *families.entry((file.dev, *clone_id)).or_default() += 1;
    }
    // Working out a private size walks the file's extents; only a file whose
    // clone family has another member here can share anything with it.
    let may_share: Vec<FileBlocks> = walked
        .may_share
        .into_par_iter()
        .map(|(file, clone_id, path)| {
            if families[&(file.dev, clone_id)] < 2 {
                return file;
            }
            match private_size(&path).filter(|p| *p < file.bytes) {
                Some(private) => file.sharing(clone_id, file.bytes - private),
                None => file,
            }
        })
        .collect();
    let mut tally = Tally::default();
    for file in walked.linked.into_iter().chain(may_share) {
        tally.add(file);
    }
    Usage {
        bytes: walked.bytes + tally.bytes(),
        unreadable: walked.unreadable,
    }
}

fn walk(dir: &Path, dev: u64, listing: Listing) -> Walked {
    let mut walked = Walked {
        unreadable: listing.denied,
        ..Walked::default()
    };
    let mut subdirs = Vec::new();
    for entry in listing.entries {
        match entry.kind {
            Kind::File => {
                let file = FileBlocks::new(entry.dev, entry.ino, entry.bytes);
                if entry.may_share {
                    walked
                        .may_share
                        .push((file, entry.clone_id, dir.join(&entry.name)));
                } else if entry.links > 1 {
                    walked.linked.push(file);
                } else {
                    walked.bytes += entry.bytes;
                }
            }
            // Never into another volume: a network share there could hang the
            // walk, and its contents aren't this folder's weight.
            Kind::Dir if !entry.mount_point => subdirs.push(dir.join(&entry.name)),
            Kind::Dir | Kind::Symlink | Kind::Other => {}
        }
    }
    subdirs
        .into_par_iter()
        .map(|sub| match list(&sub) {
            Ok(listing) if listing.dev == dev => walk(&sub, dev, listing),
            Ok(_) => Walked::default(),
            Err(e) => Walked::refused(&e),
        })
        .reduce(Walked::default, Walked::merge)
        .merge(walked)
}

#[cfg(target_os = "macos")]
use crate::fsutil::private_size;

#[cfg(not(target_os = "macos"))]
fn private_size(_: &Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn allocated(path: &Path) -> u64 {
        fs::metadata(path).unwrap().blocks() * 512
    }

    #[test]
    fn lists_names_kinds_and_sizes() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.bin"), vec![1u8; 100_000]).unwrap();
        fs::create_dir(root.path().join("sub")).unwrap();
        std::os::unix::fs::symlink("a.bin", root.path().join("link")).unwrap();

        let mut entries = list(root.path()).unwrap().entries;
        entries.sort_by(|a, b| a.name.cmp(&b.name));

        let found: Vec<_> = entries
            .iter()
            .map(|e| (e.name.to_str().unwrap(), e.kind))
            .collect();
        assert_eq!(
            found,
            [
                ("a.bin", Kind::File),
                ("link", Kind::Symlink),
                ("sub", Kind::Dir)
            ]
        );
        assert_eq!(entries[0].bytes, allocated(&root.path().join("a.bin")));
        assert_eq!(
            entries[0].ino,
            fs::metadata(root.path().join("a.bin")).unwrap().ino()
        );
        assert!(entries[0].modified > SystemTime::UNIX_EPOCH);
        assert_eq!(entries[1].bytes, 0);
        assert_eq!(entries[2].bytes, 0);
    }

    #[test]
    fn many_entries_span_several_batches() {
        let root = tempfile::tempdir().unwrap();
        let name = "x".repeat(200);
        for i in 0..2_000 {
            fs::write(root.path().join(format!("{name}{i}")), b"").unwrap();
        }

        assert_eq!(list(root.path()).unwrap().entries.len(), 2_000);
    }

    #[test]
    fn usage_matches_the_allocated_size_of_every_file() {
        let root = tempfile::tempdir().unwrap();
        let deep = root.path().join("a/b/c");
        fs::create_dir_all(&deep).unwrap();
        let files = [
            root.path().join("top.bin"),
            root.path().join("a/mid.bin"),
            deep.join("low.bin"),
        ];
        for (i, f) in files.iter().enumerate() {
            fs::write(f, vec![7u8; 50_000 * (i + 1)]).unwrap();
        }

        let usage = usage(root.path());

        assert_eq!(usage.bytes, files.iter().map(|f| allocated(f)).sum::<u64>());
        assert!(!usage.unreadable);
    }

    #[test]
    fn a_file_with_several_names_counts_once() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("other")).unwrap();
        let file = root.path().join("a.bin");
        fs::write(&file, vec![7u8; 200_000]).unwrap();
        fs::hard_link(&file, root.path().join("b.bin")).unwrap();
        fs::hard_link(&file, root.path().join("other/c.bin")).unwrap();

        assert_eq!(usage(root.path()).bytes, allocated(&file));
    }

    #[test]
    fn a_clone_shares_its_blocks_with_its_source() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("a.bin");
        fs::write(&file, vec![7u8; 2_000_000]).unwrap();
        let cloned = std::process::Command::new("cp")
            .arg("-c")
            .arg(&file)
            .arg(root.path().join("b.bin"))
            .status()
            .is_ok_and(|s| s.success());
        if !cloned {
            return;
        }

        assert_eq!(usage(root.path()).bytes, allocated(&file));
    }

    #[test]
    fn a_refused_folder_marks_the_total_as_partial() {
        let root = tempfile::tempdir().unwrap();
        let locked = root.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("a.bin"), vec![7u8; 100_000]).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        let usage = usage(root.path());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(usage.unreadable);
        assert_eq!(usage.bytes, 0);
    }
}
