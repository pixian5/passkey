//! 每个保险库目录只允许一个桌面进程持有写入锁，崩溃后由内核释放。

use fs2::FileExt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;

pub struct InstanceGuard {
    _file: File,
}

impl InstanceGuard {
    pub fn acquire(dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let path = dir.join("pass-desktop-instance.lock");
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("打开单实例锁失败: {e}"))?;
        file.try_lock_exclusive()
            .map_err(|_| "此保险库已在另一桌面进程中打开，请切换到原窗口")?;
        file.set_len(0).map_err(|e| e.to_string())?;
        writeln!(file, "pid={}", std::process::id()).map_err(|e| e.to_string())?;
        Ok(Self { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    #[test]
    fn second_instance_is_rejected_and_stale_file_can_be_reopened() {
        let dir = std::env::temp_dir().join(format!("pass-desktop-guard-{}", uuid::Uuid::new_v4()));
        let first = InstanceGuard::acquire(&dir).unwrap();
        assert!(InstanceGuard::acquire(&dir).is_err());
        drop(first);
        drop(InstanceGuard::acquire(&dir).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn child_holds_guard_for_crash_probe() {
        let Some(dir) = std::env::var_os("PASS_TEST_INSTANCE_GUARD_DIR") else {
            return;
        };
        let _guard = InstanceGuard::acquire(Path::new(&dir)).unwrap();
        println!("PASS_INSTANCE_GUARD_READY");
        std::io::stdout().flush().unwrap();
        // 父测试终止进程，验证真实崩溃时内核自动释放锁。
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }

    #[test]
    fn independent_process_is_rejected_and_killed_owner_releases_guard() {
        let dir = std::env::temp_dir().join(format!("pass-desktop-crash-{}", uuid::Uuid::new_v4()));
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "instance_guard::tests::child_holds_guard_for_crash_probe",
                "--nocapture",
            ])
            .env("PASS_TEST_INSTANCE_GUARD_DIR", &dir)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let reader = BufReader::new(child.stdout.take().unwrap());
        let ready = reader
            .lines()
            .any(|line| line.unwrap().contains("PASS_INSTANCE_GUARD_READY"));
        let rejected = ready && InstanceGuard::acquire(&dir).is_err();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(ready);
        assert!(rejected);
        drop(InstanceGuard::acquire(&dir).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }
}
