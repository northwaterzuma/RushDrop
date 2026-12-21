use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn find_rc_exe() -> Option<PathBuf> {
    if let Ok(out) = Command::new("rc.exe").arg("/?").output()
        && out.status.code().is_some()
    {
        return Some(PathBuf::from("rc.exe"));
    }
    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let entries = fs::read_dir(kits_bin).ok()?;
    let mut versions: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    versions.sort();
    versions.reverse();
    for ver in versions {
        for arch in ["x64", "arm64", "x86"] {
            let candidate = ver.join(arch).join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn main() {
    println!("cargo:rerun-if-changed=../../assets/icons/app.ico");
    println!("cargo:rerun-if-changed=../../assets/icons/icon-256.png");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os != "windows" || target_env != "msvc" {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let ico_path = manifest_dir
        .join("..")
        .join("..")
        .join("assets")
        .join("icons")
        .join("app.ico");
    let ico_abs = fs::canonicalize(&ico_path).unwrap_or(ico_path);
    let ico_clean = ico_abs
        .to_string_lossy()
        .strip_prefix(r"\\?\")
        .map(str::to_string)
        .unwrap_or_else(|| ico_abs.to_string_lossy().to_string())
        .replace('\\', "/");

    let rc_file = out_dir.join("rushdrop_icon.rc");
    let res_file = out_dir.join("rushdrop_icon.res");
    let rc_body = format!("1 ICON \"{}\"\n", ico_clean);
    fs::write(&rc_file, rc_body).expect("write rushdrop_icon.rc");

    let rc_exe = find_rc_exe().expect("Windows SDK rc.exe not found for MSVC icon embedding");
    let status = Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_file)
        .arg(&rc_file)
        .status()
        .expect("spawn rc.exe");
    assert!(
        status.success(),
        "rc.exe failed with status {:?} compiling {}",
        status.code(),
        rc_file.display()
    );
    assert!(
        res_file.is_file(),
        "expected compiled resource file {}",
        res_file.display()
    );
    println!("cargo:rustc-link-arg-bin=rushdrop={}", res_file.display());
}
