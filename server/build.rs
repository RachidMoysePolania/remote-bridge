use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

fn find_rc_exe(target_arch: &str) -> Option<PathBuf> {
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }

    let arch_dir = match target_arch {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "x86",
        _ => "x64",
    };

    let kit_roots = [
        Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin"),
        Path::new(r"C:\Program Files\Windows Kits\10\bin"),
    ];

    let mut candidates = Vec::new();
    for root in kit_roots {
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                let candidate = entry.path().join(arch_dir).join("rc.exe");
                if candidate.is_file() {
                    candidates.push(candidate);
                }
            }
        }
    }
    candidates.sort();
    candidates.pop()
}

fn main() {
    println!("cargo:rerun-if-changed=../assets/icon.ico");
    println!("cargo:rerun-if-changed=build.rs");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let icon_path = manifest_dir.join("..").join("assets").join("icon.ico");
    let icon_abs = fs::canonicalize(&icon_path).unwrap_or(icon_path);
    let icon_clean = icon_abs
        .to_string_lossy()
        .strip_prefix(r"\\?\")
        .unwrap_or(&icon_abs.to_string_lossy())
        .replace('\\', "\\\\");

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let rc_file = out_dir.join("app_icon.rc");
    let res_file = out_dir.join("app_icon.res");

    // Resource ID 1 is used by Windows Explorer and GPUI's LoadImageW(PCWSTR(1))
    let rc_content = format!("1 ICON \"{}\"\n", icon_clean);
    fs::write(&rc_file, rc_content).expect("failed to write app_icon.rc");

    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_else(|_| "x86_64".to_string());
    let Some(rc_exe) = find_rc_exe(&target_arch) else {
        println!("cargo:warning=Windows SDK rc.exe not found; skipping icon embedding");
        return;
    };

    let status = Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_file)
        .arg(&rc_file)
        .status()
        .expect("failed to invoke rc.exe");

    if status.success() {
        println!("cargo:rustc-link-arg-bins={}", res_file.display());
    } else {
        println!("cargo:warning=rc.exe failed with status {}; skipping icon embedding", status);
    }
}
