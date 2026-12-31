//! Lease entries are immediate children of an already-open directory. macOS
//! `/dev/fd/N` is not a traversable directory like Linux `/proc/self/fd/N`.
//! Use *at operations on both systems so that even rollback after a rename
//! stays inside the directory we opened. Windows keeps its path-based behavior.

use std::{fs, io, path::Path};

#[cfg(unix)]
use rustix::fs::{self as at, AtFlags, Mode, OFlags};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};

use super::{FileIdentity, metadata_identity};

pub(super) struct EntryInfo {
    pub identity: FileIdentity,
    pub permissions: fs::Permissions,
    pub is_dir: bool,
    pub is_file: bool,
    pub multiple_links: bool,
    pub len: u64,
}

impl From<&fs::Metadata> for EntryInfo {
    fn from(metadata: &fs::Metadata) -> Self {
        Self {
            identity: metadata_identity(metadata),
            permissions: metadata.permissions(),
            is_dir: metadata.is_dir(),
            is_file: metadata.is_file(),
            #[cfg(unix)]
            multiple_links: metadata.nlink() > 1,
            #[cfg(not(unix))]
            multiple_links: false,
            len: metadata.len(),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct LeaseEntry<'a> {
    #[cfg(unix)]
    parent: &'a fs::File,
    pub label: &'a Path,
}

impl<'a> LeaseEntry<'a> {
    pub fn new(parent: &'a Option<fs::File>, label: &'a Path) -> Self {
        #[cfg(not(unix))]
        let _ = parent;
        Self {
            #[cfg(unix)]
            parent: parent.as_ref().expect("pinned lease parent"),
            label,
        }
    }

    #[cfg(unix)]
    fn name(self) -> &'a std::ffi::OsStr {
        self.label.file_name().expect("lease entry name")
    }

    #[cfg(unix)]
    pub fn metadata(self) -> io::Result<EntryInfo> {
        let stat = at::statat(self.parent, self.name(), AtFlags::SYMLINK_NOFOLLOW)?;
        let kind = at::FileType::from_raw_mode(stat.st_mode);
        Ok(EntryInfo {
            identity: FileIdentity {
                dev: stat.st_dev as u64,
                ino: stat.st_ino as u64,
            },
            permissions: fs::Permissions::from_mode(stat.st_mode as u32),
            is_dir: kind == at::FileType::Directory,
            is_file: kind == at::FileType::RegularFile,
            multiple_links: stat.st_nlink > 1,
            len: stat.st_size as u64,
        })
    }

    #[cfg(windows)]
    pub fn metadata(self) -> io::Result<EntryInfo> {
        let mut info = EntryInfo::from(&fs::symlink_metadata(self.label)?);
        if info.is_file {
            info.multiple_links =
                crate::platform::windows_file_info(self.label)?.nNumberOfLinks != 1;
        }
        Ok(info)
    }

    #[cfg(not(any(unix, windows)))]
    pub fn metadata(self) -> io::Result<EntryInfo> {
        Ok(EntryInfo::from(&fs::symlink_metadata(self.label)?))
    }

    #[cfg(unix)]
    fn open(self, flags: OFlags) -> io::Result<fs::File> {
        Ok(at::openat(
            self.parent,
            self.name(),
            flags | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::RUSR | Mode::WUSR,
        )?
        .into())
    }

    #[cfg(unix)]
    pub fn open_dir(self) -> io::Result<fs::File> {
        self.open(OFlags::RDONLY | OFlags::DIRECTORY)
    }

    pub fn open_read(self) -> io::Result<fs::File> {
        #[cfg(unix)]
        return self.open(OFlags::RDONLY);
        #[cfg(not(unix))]
        fs::File::open(self.label)
    }

    pub fn open_rw(self) -> io::Result<fs::File> {
        #[cfg(unix)]
        return self.open(OFlags::RDWR);
        #[cfg(not(unix))]
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.label)
    }

    pub fn create_file(self) -> io::Result<fs::File> {
        #[cfg(unix)]
        return self.open(OFlags::RDWR | OFlags::CREATE | OFlags::EXCL);
        #[cfg(not(unix))]
        fs::File::create_new(self.label)
    }

    pub fn create_dir(self) -> io::Result<()> {
        #[cfg(unix)]
        return Ok(at::mkdirat(self.parent, self.name(), Mode::RWXU)?);
        #[cfg(not(unix))]
        fs::create_dir(self.label)
    }

    pub fn remove_file(self) -> io::Result<()> {
        #[cfg(unix)]
        return Ok(at::unlinkat(self.parent, self.name(), AtFlags::empty())?);
        #[cfg(not(unix))]
        fs::remove_file(self.label)
    }

    pub fn remove_dir(self) -> io::Result<()> {
        #[cfg(unix)]
        return Ok(at::unlinkat(self.parent, self.name(), AtFlags::REMOVEDIR)?);
        #[cfg(not(unix))]
        fs::remove_dir(self.label)
    }

    pub fn rename_to(self, other: Self) -> io::Result<()> {
        #[cfg(unix)]
        return Ok(at::renameat(
            self.parent,
            self.name(),
            other.parent,
            other.name(),
        )?);
        #[cfg(not(unix))]
        fs::rename(self.label, other.label)
    }

    // For files we cannot yet open for reading (e.g. mode 000) and early
    // rollback. Normal changes go directly through the opened file handle.
    pub fn set_permissions(self, permissions: fs::Permissions) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            // rustix's Linux chmodat lacks AT_SYMLINK_NOFOLLOW. Pin the leaf
            // without following it, and chmod that descriptor's inode.
            let file = self.open(OFlags::PATH)?;
            fs::set_permissions(format!("/proc/self/fd/{}", file.as_raw_fd()), permissions)
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            Ok(at::chmodat(
                self.parent,
                self.name(),
                Mode::from_raw_mode(permissions.mode() as _),
                AtFlags::SYMLINK_NOFOLLOW,
            )?)
        }
        #[cfg(not(unix))]
        fs::set_permissions(self.label, permissions)
    }
}
