use std::path::PathBuf;

/// `bundle.externalBin` makes tauri-build require `binaries/pipishrimp-<triple>`
/// to exist, even for `cargo check` / `tauri dev`. In debug builds we create it
/// ourselves: a copy of an already-built `target/debug/pipishrimp` when there is
/// one (tauri-build copies the sidecar over that very path, so it must not
/// downgrade it), otherwise an empty placeholder. The runtime ignores empty
/// binaries and falls back to the cargo path. Release builds must run
/// `tools/build-cli-sidecar.sh` first.
fn ensure_dev_sidecar() {
    if std::env::var("PROFILE").as_deref() != Ok("debug") {
        return;
    }
    let (Ok(manifest), Ok(target)) = (std::env::var("CARGO_MANIFEST_DIR"), std::env::var("TARGET")) else {
        return;
    };
    let manifest = PathBuf::from(manifest);
    let ext = if target.contains("windows") { ".exe" } else { "" };
    let dir = manifest.join("binaries");
    let stub = dir.join(format!("pipishrimp-{target}{ext}"));
    let built = manifest.join("target").join("debug").join(format!("pipishrimp{ext}"));
    let _ = std::fs::create_dir_all(&dir);
    let real_len = std::fs::metadata(&built).map(|m| m.len()).unwrap_or(0);
    if real_len > 0 {
        let _ = std::fs::remove_file(&stub);
        let _ = std::fs::copy(&built, &stub);
    } else if !stub.exists() {
        let _ = std::fs::write(&stub, b"");
    }
}

fn main() {
    ensure_dev_sidecar();
    tauri_build::build()
}
