use std::ffi::{CStr, CString};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};
use std::ptr::NonNull;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Mount {
    device: libc::dev_t,
    id: u64,
}

pub(super) struct Metadata {
    pub mount: Mount,
    pub inode: u64,
    pub bytes: u64,
    pub modified: u64,
    pub dir: bool,
    pub linked: bool,
}

fn open(parent: RawFd, name: &CStr, access: libc::c_int) -> io::Result<OwnedFd> {
    let flags = access | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::openat(parent, name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub(super) fn open_root(path: &Path) -> io::Result<OwnedFd> {
    #[cfg(target_os = "linux")]
    const SEARCH: libc::c_int = libc::O_PATH;
    #[cfg(target_os = "macos")]
    const SEARCH: libc::c_int = libc::O_SEARCH;

    // O_NOFOLLOW only protects the last component of each openat.
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "expected canonical root");
    let mut parts = path.components().peekable();
    if parts.next() != Some(Component::RootDir) {
        return Err(invalid());
    }
    let access = |last| if last { libc::O_RDONLY } else { SEARCH };
    let mut fd = open(libc::AT_FDCWD, c"/", access(parts.peek().is_none()))?;
    while let Some(part) = parts.next() {
        let Component::Normal(component) = part else {
            return Err(invalid());
        };
        let name = CString::new(component.as_bytes())?;
        fd = open(fd.as_raw_fd(), &name, access(parts.peek().is_none()))?;
    }
    Ok(fd)
}

fn disk_bytes(blocks: impl Into<u64>, size: impl Into<u64>) -> u64 {
    blocks.into().saturating_mul(size.into())
}

pub(super) fn space(fd: &OwnedFd) -> io::Result<(u64, u64)> {
    let mut stats = MaybeUninit::uninit();
    if unsafe { libc::fstatvfs(fd.as_raw_fd(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let stats = unsafe { stats.assume_init() };
    let size = if stats.f_frsize == 0 {
        stats.f_bsize
    } else {
        stats.f_frsize
    };
    Ok((
        disk_bytes(stats.f_blocks, size),
        disk_bytes(stats.f_bavail, size),
    ))
}

pub(super) fn metadata(fd: &OwnedFd) -> io::Result<Metadata> {
    stat(fd.as_raw_fd(), c"")
}

#[derive(Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(crate) struct Stamp {
    device: libc::dev_t,
    inode: u64,
    pub(super) kind: libc::mode_t,
    pub(super) created: (i64, i64),
}

impl Stamp {
    pub fn is_dir(&self) -> bool {
        self.kind == libc::S_IFDIR
    }
}

pub(super) struct Inspection {
    pub meta: Metadata,
    pub stamp: Stamp,
    pub owner: libc::uid_t,
    pub modified: (i64, i64),
    pub changed: (i64, i64),
}

pub(super) fn stamp(root: &OwnedFd, mount: Mount, relative: &[u8]) -> io::Result<Stamp> {
    let changed = || io::Error::new(io::ErrorKind::InvalidInput, "item moved outside the scan");
    if relative.is_empty() {
        return inspect::<true>(root.as_raw_fd(), c"").map(|s| s.stamp);
    }
    let mut parent = None;
    let mut names = relative.split(|c| *c == b'/').peekable();
    while let Some(bytes) = names.next() {
        if bytes.is_empty() || bytes == b"." || bytes == b".." {
            return Err(changed());
        }
        let name = CString::new(bytes)?;
        let fd = parent.as_ref().unwrap_or(root).as_raw_fd();
        if names.peek().is_none() {
            let s = inspect::<true>(fd, &name)?;
            return (s.meta.mount == mount)
                .then_some(s.stamp)
                .ok_or_else(changed);
        }
        let child = open(fd, &name, libc::O_RDONLY)?;
        if metadata(&child)?.mount != mount {
            return Err(changed());
        }
        parent = Some(child);
    }
    Err(changed())
}

pub(super) fn stat(fd: RawFd, name: &CStr) -> io::Result<Metadata> {
    inspect::<false>(fd, name).map(|s| s.meta)
}

pub(super) fn inspect<const BIRTH: bool>(fd: RawFd, name: &CStr) -> io::Result<Inspection> {
    #[cfg(target_os = "linux")]
    {
        // Unlike st_dev, the mount ID also distinguishes bind mounts.
        let mut data = MaybeUninit::<libc::statx>::uninit();
        let flags = libc::AT_NO_AUTOMOUNT | libc::AT_SYMLINK_NOFOLLOW | libc::AT_EMPTY_PATH;
        let rc = unsafe {
            libc::syscall(
                libc::SYS_statx,
                fd,
                name.as_ptr(),
                flags,
                libc::STATX_BASIC_STATS
                    | libc::STATX_MNT_ID
                    | if BIRTH { libc::STATX_BTIME } else { 0 },
                data.as_mut_ptr(),
            )
        };
        if rc == 0 {
            let s = unsafe { data.assume_init() };
            let meta = Metadata {
                mount: Mount {
                    device: libc::makedev(s.stx_dev_major, s.stx_dev_minor),
                    id: if s.stx_mask & libc::STATX_MNT_ID != 0 {
                        s.stx_mnt_id
                    } else {
                        0
                    },
                },
                inode: s.stx_ino,
                bytes: s.stx_blocks.saturating_mul(512),
                modified: s.stx_mtime.tv_sec.max(0) as u64,
                dir: s.stx_mode as libc::mode_t & libc::S_IFMT == libc::S_IFDIR,
                linked: s.stx_nlink > 1,
            };
            let created = if s.stx_mask & libc::STATX_BTIME != 0 {
                s.stx_btime
            } else {
                s.stx_ctime
            };
            let stamp = Stamp {
                device: meta.mount.device,
                inode: meta.inode,
                kind: s.stx_mode as libc::mode_t & libc::S_IFMT,
                created: (created.tv_sec, i64::from(created.tv_nsec)),
            };
            return Ok(Inspection {
                meta,
                stamp,
                owner: s.stx_uid,
                modified: (s.stx_mtime.tv_sec, i64::from(s.stx_mtime.tv_nsec)),
                changed: (s.stx_ctime.tv_sec, i64::from(s.stx_ctime.tv_nsec)),
            });
        }
        let error = io::Error::last_os_error();
        if !matches!(error.raw_os_error(), Some(libc::ENOSYS | libc::EPERM)) {
            return Err(error);
        }
    }
    let mut data = MaybeUninit::uninit();
    let rc = unsafe {
        if name.is_empty() {
            libc::fstat(fd, data.as_mut_ptr())
        } else {
            libc::fstatat(
                fd,
                name.as_ptr(),
                data.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        }
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    let s = unsafe { data.assume_init() };
    let meta = Metadata {
        mount: Mount {
            device: s.st_dev,
            id: 0,
        },
        inode: s.st_ino,
        bytes: (s.st_blocks.max(0) as u64).saturating_mul(512),
        modified: s.st_mtime.max(0) as u64,
        dir: s.st_mode & libc::S_IFMT == libc::S_IFDIR,
        linked: s.st_nlink > 1,
    };
    let stamp = Stamp {
        device: meta.mount.device,
        inode: meta.inode,
        kind: s.st_mode & libc::S_IFMT,
        #[cfg(target_os = "linux")]
        created: (s.st_ctime, s.st_ctime_nsec),
        #[cfg(target_os = "macos")]
        created: (s.st_birthtime, s.st_birthtime_nsec),
    };
    Ok(Inspection {
        meta,
        stamp,
        owner: s.st_uid,
        modified: (s.st_mtime, s.st_mtime_nsec),
        changed: (s.st_ctime, s.st_ctime_nsec),
    })
}

pub(super) fn child(
    parent: &OwnedFd,
    name: &CStr,
    mount: Mount,
    inode: u64,
) -> io::Result<OwnedFd> {
    let fd = open(parent.as_raw_fd(), name, libc::O_RDONLY)?;
    let meta = metadata(&fd)?;
    if meta.mount != mount || meta.inode != inode {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "directory replaced",
        ));
    }
    Ok(fd)
}

/// Read-only folders, such as Go's module cache, refuse to give up their contents.
pub(super) fn make_writable(fd: &OwnedFd) -> io::Result<()> {
    let access = libc::W_OK | libc::X_OK;
    if unsafe { libc::faccessat(fd.as_raw_fd(), c".".as_ptr(), access, 0) } == 0 {
        return Ok(());
    }
    let mut stat = MaybeUninit::uninit();
    if unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mode = unsafe { stat.assume_init() }.st_mode & 0o7777;
    if unsafe { libc::fchmod(fd.as_raw_fd(), mode | libc::S_IWUSR | libc::S_IXUSR) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) struct Directory(NonNull<libc::DIR>);

impl Directory {
    pub fn from_fd(fd: OwnedFd) -> io::Result<Self> {
        let stream = unsafe { libc::fdopendir(fd.as_raw_fd()) };
        let stream = NonNull::new(stream).ok_or_else(io::Error::last_os_error)?;
        // On success the descriptor belongs to closedir.
        let _ = fd.into_raw_fd();
        Ok(Self(stream))
    }

    pub fn fd(&self) -> RawFd {
        unsafe { libc::dirfd(self.0.as_ptr()) }
    }

    pub fn pin(&self) -> io::Result<OwnedFd> {
        unsafe { BorrowedFd::borrow_raw(self.fd()) }.try_clone_to_owned()
    }

    pub fn next(&mut self) -> io::Result<Option<&CStr>> {
        // readdir returns null for both EOF and failures. The returned name is
        // borrowed until the next call on this stream, enforced by &mut self.
        unsafe {
            #[cfg(target_os = "linux")]
            let errno = libc::__errno_location();
            #[cfg(target_os = "macos")]
            let errno = libc::__error();
            *errno = 0;
            let entry = libc::readdir(self.0.as_ptr());
            if entry.is_null() {
                return if *errno == 0 {
                    Ok(None)
                } else {
                    Err(io::Error::from_raw_os_error(*errno))
                };
            }
            Ok(Some(CStr::from_ptr(
                std::ptr::addr_of!((*entry).d_name).cast(),
            )))
        }
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        unsafe { libc::closedir(self.0.as_ptr()) };
    }
}
