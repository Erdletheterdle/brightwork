//! Windows builds get the app icon and file details compiled in (app/assets/brightwork.rc).
//! Uses mingw's windres for the -gnu target (set WINDRES to pick a different one).

use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=assets/brightwork.rc");
    println!("cargo:rerun-if-changed=assets/brightwork.ico");
    println!("cargo:rerun-if-env-changed=WINDRES");
    let target = env::var("TARGET").unwrap_or_default();
    if !target.contains("windows") || !target.contains("gnu") {
        return;
    }
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR")).join("brightwork-res.o");
    let assets = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("manifest dir")).join("assets");
    let candidates: Vec<String> = match env::var("WINDRES") {
        Ok(w) => vec![w],
        Err(_) => vec!["x86_64-w64-mingw32-windres".into(), "windres".into()],
    };
    for w in candidates {
        let ok = Command::new(&w)
            .current_dir(&assets)
            .args(["brightwork.rc", "-O", "coff", "-o"])
            .arg(&out)
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            println!("cargo:rustc-link-arg-bins={}", out.display());
            return;
        }
    }
    println!("cargo:warning=windres not found: the exe will have no icon");
}
