use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/app.manifest");
    println!("cargo:rerun-if-changed=assets/lumipin.rc");
    println!("cargo:rerun-if-changed=assets/lumipin.ico");

    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let manifest = manifest_dir.join("assets").join("app.manifest");
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!(
        "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
        manifest.display()
    );

    let rc_script = manifest_dir.join("assets").join("lumipin.rc");
    let ico_file = manifest_dir.join("assets").join("lumipin.ico");
    if rc_script.is_file() && ico_file.is_file() {
        if let Some(rc_exe) = find_rc_exe() {
            let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
            let res_file = out_dir.join("lumipin.res");
            let status = Command::new(&rc_exe)
                .arg("/nologo")
                .arg("/fo")
                .arg(&res_file)
                .arg(&rc_script)
                .status();
            match status {
                Ok(s) if s.success() && res_file.is_file() => {
                    println!("cargo:rustc-link-arg-bins={}", res_file.display());
                }
                _ => {
                    println!("cargo:warning=rc.exe 编译图标资源失败，跳过 PE 图标嵌入");
                }
            }
        }
    }
}

fn find_rc_exe() -> Option<PathBuf> {
    if let Some(paths) = env::var_os("PATH") {
        for dir in env::split_paths(&paths) {
            let cand = dir.join("rc.exe");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut candidates: Vec<PathBuf> = fs::read_dir(kits_bin)
        .ok()?
        .flatten()
        .map(|e| e.path().join("x64").join("rc.exe"))
        .filter(|p| p.is_file())
        .collect();
    candidates.sort();
    candidates.pop()
}
