use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::cuda::{self, CUDA_RELEASE, CUDA_RUNTIME_DLLS};

const CLOUD_BINARY: &str = "target/x86_64-pc-windows-msvc/cloud/fi-whisper.exe";

pub fn build(root: &Path, args: &[String]) -> Result<i32, String> {
    let code = cuda::run_cargo(root, "build", args)?;
    if code != 0 || !args.iter().any(|a| a == "--release") || args.iter().any(|a| a.contains("inspection")) {
        return Ok(code);
    }
    let status = Command::new("cargo")
        .current_dir(root)
        .env(
            "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS",
            "-C target-feature=+crt-static",
        )
        .args([
            "build",
            "--locked",
            "--no-default-features",
            "--profile",
            "cloud",
            "--target",
            "x86_64-pc-windows-msvc",
        ])
        .status()
        .map_err(|e| format!("Build Cloud Only gagal: {e}"))?;
    Ok(status.code().unwrap_or(1))
}

pub fn run(root: &Path) -> Result<(), String> {
    let code = build(root, &["--locked".into(), "--release".into()])?;
    if code != 0 {
        return Err(format!("Build gagal dengan kode {code}."));
    }
    package(root, "fi-whisper", "target/release/fi-whisper.exe", true)?;
    package(root, "fi-whisper-cloud", CLOUD_BINARY, false)
}

fn package(root: &Path, name: &str, binary: &str, local: bool) -> Result<(), String> {
    let dist = root.join("dist").join(name);
    let licenses = dist.join("licenses");
    fs::create_dir_all(&licenses).map_err(|e| format!("gagal membuat {}: {e}", licenses.display()))?;

    copy_file(&root.join(binary), &dist.join(format!("{name}.exe")))?;
    copy_file(&root.join("assets/logo.ico"), &dist.join("logo.ico"))?;
    if local {
        let cuda = cuda::cuda_dir(root, CUDA_RELEASE);
        let cuda_bin = cuda.join("bin/x64");
        for &dll in CUDA_RUNTIME_DLLS {
            copy_file(&cuda_bin.join(dll), &dist.join(dll))?;
        }
        copy_file(&cuda.join("LICENSE"), &licenses.join("NVIDIA-CUDA-EULA.txt"))?;
    }
    copy_file(
        &root.join("assets/icons/OCTICONS-LICENSE.txt"),
        &licenses.join("OCTICONS-LICENSE.txt"),
    )?;
    copy_file(&root.join("LICENSE"), &licenses.join("fi-whisper-MIT.txt"))?;
    copy_file(
        &root.join("assets").join("LICENSE-5mdt.txt"),
        &licenses.join("LICENSE-5mdt.txt"),
    )?;

    let fonts_dir = root.join("fonts");
    for entry in fs::read_dir(&fonts_dir).map_err(|e| format!("gagal membaca {}: {e}", fonts_dir.display()))? {
        let entry = entry.map_err(|e| format!("gagal membaca entri fonts: {e}"))?;
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("txt"))
            && let Some(name) = path.file_name()
        {
            copy_file(&path, &licenses.join(name))?;
        }
    }

    copy_file(&root.join("README.md"), &dist.join("README.md"))?;
    copy_file(&root.join("docs").join("CREDITS.md"), &dist.join("CREDITS.md"))?;

    let mut files = Vec::new();
    collect_files(&dist, &dist, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    println!("{name}");
    println!("{:<40} {:>8}", "File", "MB");
    println!("{:-<40} {:-<8}", "", "");
    for (rel, len) in files {
        let mb = len as f64 / (1024.0 * 1024.0);
        println!("{:<40} {:>8.1}", rel, mb);
    }
    Ok(())
}

fn copy_file(src: &Path, dst: &Path) -> Result<(), String> {
    fs::copy(src, dst)
        .map(|_| ())
        .map_err(|e| format!("gagal menyalin {} ke {}: {e}", src.display(), dst.display()))
}

fn collect_files(base: &Path, dir: &Path, out: &mut Vec<(String, u64)>) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|e| format!("gagal membaca {}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| format!("gagal membaca entri: {e}"))?;
        let path: PathBuf = entry.path();
        if path.is_dir() {
            collect_files(base, &path, out)?;
        } else if path.is_file() {
            let rel = path.strip_prefix(base).unwrap_or(&path).to_string_lossy().into_owned();
            let len = entry
                .metadata()
                .map_err(|e| format!("gagal membaca metadata {}: {e}", path.display()))?
                .len();
            out.push((rel, len));
        }
    }
    Ok(())
}
