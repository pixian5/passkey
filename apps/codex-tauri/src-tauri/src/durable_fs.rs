//! Filesystem durability at the native platform boundary.
//!
//! Callers flush file contents before replacing them. Unix then fsyncs the
//! parent directory; Windows uses a write-through move instead of opening a
//! directory as a regular file, which fails after an otherwise successful save.

use std::io;
use std::path::Path;

#[cfg(not(windows))]
pub fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::rename(from, to)
}

#[cfg(windows)]
pub fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    move_windows(from, to, 0x1 | 0x8)
}

#[cfg(windows)]
fn move_windows(from: &Path, to: &Path, flags: u32) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }

    fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
        let mut value: Vec<u16> = path.as_os_str().encode_wide().collect();
        if value.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path contains NUL",
            ));
        }
        value.push(0);
        Ok(value)
    }

    let from = wide_path(from)?;
    let to = wide_path(to)?;
    // SAFETY: Both arguments are live, NUL-terminated UTF-16 strings. Windows
    // only borrows these buffers for the duration of this synchronous call.
    let result = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), flags) };
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// 将完整恢复目录一次发布，系统调用保证目标存在时拒绝覆盖。
pub fn publish_new_directory(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        // 不设置 REPLACE_EXISTING，避免目标检查与发布之间的竞争覆盖。
        move_windows(from, to, 0x8)
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let from = CString::new(from.as_os_str().as_bytes())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let to = CString::new(to.as_os_str().as_bytes())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        #[cfg(target_os = "linux")]
        let result = {
            extern "C" {
                fn renameat2(
                    olddir: i32,
                    old: *const std::ffi::c_char,
                    newdir: i32,
                    new: *const std::ffi::c_char,
                    flags: u32,
                ) -> i32;
            }
            // 安全：路径均以 NUL 结尾，系统调用仅在调用期间借用；1 为 RENAME_NOREPLACE。
            unsafe { renameat2(-100, from.as_ptr(), -100, to.as_ptr(), 1) }
        };
        #[cfg(target_os = "macos")]
        let result = {
            extern "C" {
                fn renamex_np(
                    old: *const std::ffi::c_char,
                    new: *const std::ffi::c_char,
                    flags: u32,
                ) -> i32;
            }
            // 安全：同上；4 为 RENAME_EXCL，原子拒绝已有目标。
            unsafe { renamex_np(from.as_ptr(), to.as_ptr(), 4) }
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (from, to);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "当前平台不支持安全发布恢复目录",
        ))
    }
}

pub fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(path)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        // Windows replacement durability is requested by replace_file above.
        // Directory fsync is not a supported portable operation there. File
        // removal remains a native unlink; mutation-journal recovery is idempotent.
        let _ = path;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    fn test_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pass-durable-fs-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn flushed_file_can_be_created_and_replaced_in_a_unicode_directory() {
        let root = test_dir();
        let dir = root.join("保密库");
        fs::create_dir(&dir).unwrap();
        let target = dir.join("设置.json");
        let temp = dir.join("设置.tmp");
        for contents in [b"first".as_slice(), b"replacement".as_slice()] {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)
                .unwrap();
            file.write_all(contents).unwrap();
            file.sync_all().unwrap();
            drop(file);
            replace_file(&temp, &target).unwrap();
            sync_directory(&dir).unwrap();
            assert_eq!(fs::read(&target).unwrap(), contents);
            assert!(!temp.exists());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_replacement_preserves_the_existing_file() {
        let dir = test_dir();
        let target = dir.join("vault");
        fs::write(&target, b"original").unwrap();
        assert!(replace_file(&dir.join("missing"), &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"original");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recovery_directory_publish_never_overwrites_existing_targets() {
        let dir = test_dir();
        let staging = dir.join("staging");
        let target = dir.join("target");
        fs::create_dir(&staging).unwrap();
        fs::write(staging.join("value"), b"restored").unwrap();
        fs::create_dir(&target).unwrap();
        assert!(publish_new_directory(&staging, &target).is_err());
        assert!(!target.join("value").exists());
        fs::remove_dir(&target).unwrap();
        fs::write(&target, b"existing").unwrap();
        assert!(publish_new_directory(&staging, &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"existing");
        fs::remove_file(&target).unwrap();
        publish_new_directory(&staging, &target).unwrap();
        assert_eq!(fs::read(target.join("value")).unwrap(), b"restored");
        assert!(!staging.exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
