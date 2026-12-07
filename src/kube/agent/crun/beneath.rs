//! Paths inside a volume that its containers can write to, resolved one
//! component at a time without following symlinks. A container can replace
//! any directory of a subPath with a symlink to the node's files, so the
//! agent must neither create, chmod nor mount through one (CVE-2017-1002101).

use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

use anyhow::{Context, Result, bail};

/// A file or directory opened under a volume.
pub(crate) struct Opened {
    pub fd: OwnedFd,
    pub is_dir: bool,
}

/// What opening a non-directory leaf takes: a path-only descriptor on Linux
/// (no FIFO or device is opened for real), a plain non-blocking one
/// elsewhere, where the crun runtime only runs in unit tests.
#[cfg(target_os = "linux")]
const LEAF_FLAGS: libc::c_int = libc::O_PATH;
#[cfg(not(target_os = "linux"))]
const LEAF_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_NONBLOCK;

/// The components of `rel`, a relative path inside a volume.
fn components(rel: &str) -> Result<Vec<CString>> {
    let mut out = Vec::new();
    for c in rel.split('/').filter(|c| !c.is_empty() && *c != ".") {
        if c == ".." {
            bail!("invalid subPath {rel}: \"..\" is not allowed");
        }
        out.push(CString::new(c).with_context(|| format!("invalid subPath {rel}"))?);
    }
    Ok(out)
}

fn open_dir_at(dir: &OwnedFd, name: &CString) -> std::io::Result<OwnedFd> {
    // SAFETY: valid descriptor and NUL-terminated name.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor we own.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn is_symlink_at(dir: &OwnedFd, name: &CString) -> bool {
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: valid descriptor, name and output buffer.
    let rc = unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), st.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
    // SAFETY: fstatat filled it in when it returned 0.
    rc == 0 && (unsafe { st.assume_init() }.st_mode & libc::S_IFMT) == libc::S_IFLNK
}

/// Open `rel` under `base` (a directory the agent owns). With `create`,
/// missing directories are created on the way, the last one included.
/// The result is never a symlink, and nothing on the way was one.
pub(crate) fn open(base: &Path, rel: &str, create: bool) -> Result<Opened> {
    let names = components(rel)?;
    let base_c = CString::new(base.as_os_str().as_encoded_bytes())?;
    // SAFETY: valid NUL-terminated path.
    let fd = unsafe { libc::open(base_c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("failed to open {}", base.display()));
    }
    // SAFETY: open returned a new descriptor we own.
    let mut dir = unsafe { OwnedFd::from_raw_fd(fd) };
    let symlink = || anyhow::anyhow!("subPath {rel} goes through a symlink, which is not allowed");
    for (i, name) in names.iter().enumerate() {
        let last = i + 1 == names.len();
        match open_dir_at(&dir, name) {
            Ok(next) => dir = next,
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) && create => {
                // SAFETY: valid descriptor and name.
                let rc = unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o777) };
                if rc != 0 {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() != Some(libc::EEXIST) {
                        return Err(err).with_context(|| format!("failed to create subPath {rel}"));
                    }
                }
                dir = open_dir_at(&dir, name).map_err(|e| if e.raw_os_error() == Some(libc::ELOOP) { symlink() } else { anyhow::Error::from(e) })?;
            }
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(symlink()),
            // Linux checks O_DIRECTORY before O_NOFOLLOW: a symlink fails
            // with ENOTDIR there.
            Err(_) if is_symlink_at(&dir, name) => return Err(symlink()),
            Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) && last => {
                // A file (or a symlink, which O_NOFOLLOW opens as itself).
                // SAFETY: valid descriptor and name.
                let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), LEAF_FLAGS | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
                if fd < 0 {
                    return Err(std::io::Error::last_os_error()).with_context(|| format!("failed to open subPath {rel}"));
                }
                // SAFETY: openat returned a new descriptor we own.
                let leaf = unsafe { OwnedFd::from_raw_fd(fd) };
                let file = std::fs::File::from(leaf);
                if file.metadata()?.file_type().is_symlink() {
                    return Err(symlink());
                }
                return Ok(Opened { fd: file.into(), is_dir: false });
            }
            Err(e) => return Err(e).with_context(|| format!("failed to open subPath {rel}")),
        }
    }
    Ok(Opened { fd: dir, is_dir: true })
}

/// Make the directory `opened` world-writable, as emptyDir volumes are.
pub(crate) fn chmod_world_writable(opened: &Opened) -> Result<()> {
    // SAFETY: valid descriptor of a directory opened for reading.
    let rc = unsafe { libc::fchmod(opened.fd.as_raw_fd(), 0o777) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("failed to chmod a volume directory");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_and_creates_directories_below_the_base() {
        let tmp = tempfile::tempdir().unwrap();
        let o = open(tmp.path(), "a/b/./c/", true).unwrap();
        assert!(o.is_dir);
        assert!(tmp.path().join("a/b/c").is_dir());
        assert!(open(tmp.path(), "a/missing", false).is_err());
        std::fs::write(tmp.path().join("a/file"), "x").unwrap();
        let f = open(tmp.path(), "a/file", false).unwrap();
        assert!(!f.is_dir);
        assert!(open(tmp.path(), "", false).unwrap().is_dir, "the volume itself");
    }

    #[test]
    fn refuses_parent_components_and_symlinks_anywhere() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        assert!(open(tmp.path(), "a/../b", true).is_err());
        std::fs::create_dir(tmp.path().join("a")).unwrap();
        std::os::unix::fs::symlink(outside.path(), tmp.path().join("a/link")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("f"), tmp.path().join("a/flink")).unwrap();
        std::fs::write(outside.path().join("f"), "x").unwrap();
        for rel in ["a/link", "a/link/sub", "a/flink"] {
            for create in [false, true] {
                let err = open(tmp.path(), rel, create).err().map(|e| e.to_string()).unwrap_or_default();
                assert!(err.contains("symlink"), "{rel} create={create}: {err}");
            }
        }
        assert!(!outside.path().join("sub").exists(), "nothing created through the symlink");
    }

    #[test]
    fn chmods_through_the_descriptor() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let o = open(tmp.path(), "d", true).unwrap();
        chmod_world_writable(&o).unwrap();
        assert_eq!(std::fs::metadata(tmp.path().join("d")).unwrap().permissions().mode() & 0o777, 0o777);
    }
}
