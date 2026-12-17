#[cfg(any(target_os = "macos", target_os = "windows"))]
use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::process::Command;
#[cfg(target_os = "macos")]
use std::time::SystemTime;
#[cfg(target_os = "windows")]
use std::{env, path::Path};

#[cfg(target_os = "windows")]
fn prefer_windres_toolchain_path() {
    let Some(path_value) = env::var_os("PATH") else {
        return;
    };
    let paths: Vec<PathBuf> = env::split_paths(&path_value).collect();
    let Some(toolchain_bin) = paths
        .iter()
        .find(|directory| {
            directory.join("windres.exe").is_file()
                && directory.join("gcc.exe").is_file()
                && directory.join("..\\lib\\gcc").is_dir()
        })
        .cloned()
    else {
        return;
    };

    // GNU windres（Windows 资源编译器）会继续启动同目录的 gcc/cc1。
    // 将匹配的 MinGW bin（GNU 工具链目录）置前，避免 PATH 中其他 DLL 覆盖它们。
    let mut ordered = Vec::with_capacity(paths.len());
    ordered.push(toolchain_bin.clone());
    ordered.extend(
        paths
            .into_iter()
            .filter(|directory| directory != &toolchain_bin),
    );
    if let Ok(updated_path) = env::join_paths(ordered) {
        env::set_var("PATH", updated_path);
        println!(
            "cargo:warning=已将 MinGW 工具链置于 PATH 首位：{}",
            Path::new(&toolchain_bin).display()
        );
    }
}

fn main() {
    #[cfg(target_os = "windows")]
    prefer_windres_toolchain_path();
    println!("cargo:rerun-if-changed=resources/pass_biometric_helper.swift");
    #[cfg(target_os = "macos")]
    {
        let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
        let source = manifest.join("resources/pass_biometric_helper.swift");
        let output = manifest.join("resources/pass-biometric-helper");
        let needs_build = match (source.metadata(), output.metadata()) {
            (Ok(src), Ok(out)) => {
                let src_mtime = src.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                let out_mtime = out.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                src_mtime > out_mtime || out.len() == 0
            }
            (Ok(_), Err(_)) => true,
            _ => true,
        };
        if needs_build {
            let status = Command::new("swiftc")
                .args(["-O", "-o"])
                .arg(&output)
                .arg(&source)
                .status()
                .expect("编译 macOS 生物识别助手失败：找不到 swiftc");
            assert!(status.success(), "编译 macOS 生物识别助手失败");
        }
    }
    tauri_build::build()
}
