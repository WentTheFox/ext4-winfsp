//! Locate the WinFsp SDK and link the driver the same way winfsp-sys would,
//! minus the bindgen step.
//!
//! `winfsp-sys` normally runs clang at build time.  We enable its `docsrs`
//! feature, which makes it use its committed bindings, and supply the link
//! arguments here.  The SDK is found in this order:
//!
//! 1. `WINFSP_INSTALL_DIR`;
//! 2. the `InstallDir` value WinFsp's installer writes to
//!    `HKLM\SOFTWARE\WOW6432Node\WinFsp`;
//! 3. `Program Files (x86)\WinFsp`.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=WINFSP_INSTALL_DIR");

    let sdk = find_sdk().expect(
        "WinFsp SDK not found. Install WinFsp with the Developer component, or set \
         WINFSP_INSTALL_DIR to a directory containing inc/ and lib/ (see \
         .cargo/config.toml.example).",
    );
    let lib = sdk.join("lib");
    let lib_file = lib.join("winfsp-x64.lib");
    if !lib_file.exists() {
        panic!(
            "{} does not exist; is WINFSP_INSTALL_DIR pointing at a WinFsp SDK?",
            lib_file.display()
        );
    }
    println!("cargo:rustc-link-search=native={}", lib.display());
    println!("cargo:rustc-link-lib=dylib=winfsp-x64");
    println!("cargo:rustc-link-lib=dylib=delayimp");
    println!("cargo:rustc-link-arg=/DELAYLOAD:winfsp-x64.dll");

    // Put the WinFsp DLL next to the binary.  The import is delay-loaded and
    // WinFsp's bin directory is not necessarily on PATH, so without this the
    // mount process dies at the first WinFsp call.  The extracted-MSI SDK has
    // it under SxS\DYNAMIC\bin, an installed WinFsp under bin.
    for dll in [
        sdk.join("SxS")
            .join("DYNAMIC")
            .join("bin")
            .join("winfsp-x64.dll"),
        sdk.join("bin").join("winfsp-x64.dll"),
    ] {
        if dll.exists() {
            if let Ok(out_dir) = env::var("OUT_DIR") {
                let profile = env::var("PROFILE").unwrap_or_else(|_| "debug".into());
                let profile_dir = PathBuf::from(out_dir)
                    .ancestors()
                    .find(|p| p.file_name().is_some_and(|n| n == profile.as_str()))
                    .map(Path::to_path_buf);
                if let Some(profile_dir) = profile_dir {
                    let _ = std::fs::copy(&dll, profile_dir.join("winfsp-x64.dll"));
                }
            }
            break;
        }
    }
}

fn find_sdk() -> Option<PathBuf> {
    if let Some(dir) = env::var_os("WINFSP_INSTALL_DIR") {
        let p = PathBuf::from(dir);
        if p.join("lib").join("winfsp-x64.lib").exists() {
            return Some(p);
        }
    }
    if let Some(p) = from_registry() {
        if p.join("lib").join("winfsp-x64.lib").exists() {
            return Some(p);
        }
    }
    if let Some(pf) = env::var_os("ProgramFiles(x86)") {
        let p = PathBuf::from(pf).join("WinFsp");
        if p.join("lib").join("winfsp-x64.lib").exists() {
            return Some(p);
        }
    }
    None
}

fn from_registry() -> Option<PathBuf> {
    let out = Command::new("reg")
        .args([
            "query",
            r"HKLM\SOFTWARE\WOW6432Node\WinFsp",
            "/v",
            "InstallDir",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text
        .lines()
        .find(|l| l.contains("InstallDir") && l.contains("REG_SZ"))?;
    let value = line.split("REG_SZ").nth(1)?.trim();
    if value.is_empty() {
        None
    } else {
        Some(PathBuf::from(value))
    }
}
