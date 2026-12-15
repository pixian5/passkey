use std::{env, fs, net::TcpListener, process::Command};
use uuid::Uuid;

// 运行实际可执行文件。占住目标端口，旧程序即使误入启动流程也会退出，不会挂住测试。
fn run_cli(args: &[&str], missing_users: bool) -> std::process::Output {
    let dir = env::temp_dir().join(format!("pass-web-cli-{}", Uuid::new_v4()));
    fs::create_dir(&dir).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_pass-web"));
    command.args(args).current_dir(&dir);
    // 隔离开发机和运行服务的环境变量，避免意外接触已有数据。
    for (key, _) in env::vars_os() {
        if key.to_string_lossy().starts_with("PASS_WEB_") {
            command.env_remove(key);
        }
    }
    command.env("PASS_WEB_HOST", "127.0.0.1");
    command.env(
        "PASS_WEB_PORT",
        listener.local_addr().unwrap().port().to_string(),
    );
    if missing_users {
        command.env("PASS_WEB_USERS_FILE", dir.join("missing.json"));
        command.env("PASS_WEB_DATA_DIR", dir.join("custom-data"));
    }
    let output = command.output().unwrap();
    let empty = fs::read_dir(&dir).unwrap().next().is_none();
    fs::remove_dir_all(&dir).unwrap();
    assert!(empty, "参数 {args:?} 意外创建了文件或目录");
    output
}

#[test]
fn version_exits_before_server_initialization() {
    let expected = format!("pass-web {}\n", env!("CARGO_PKG_VERSION"));
    for flag in ["--version", "-V"] {
        for missing_users in [false, true] {
            let output = run_cli(&[flag], missing_users);
            assert!(output.status.success(), "{output:?}");
            assert_eq!(output.stdout, expected.as_bytes());
            assert!(output.stderr.is_empty());
        }
    }
}

#[test]
fn invalid_arguments_never_start_the_server() {
    for args in [
        &["--versoin"][..],
        &["--version", "extra"],
        &["--add-user", "users.json"],
        &["unexpected"],
    ] {
        let output = run_cli(args, false);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("用法"));
    }
}
