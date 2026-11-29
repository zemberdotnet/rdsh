use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

const FNV1A_128_OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
const FNV1A_128_PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
const ASSET_FILES: &[&str] = &["index.html", "app.js", "app.css", "frame.html", "frame.js"];

fn fnv1a_update(mut h: u128, bytes: &[u8]) -> u128 {
    for &b in bytes {
        h ^= u128::from(b);
        h = h.wrapping_mul(FNV1A_128_PRIME);
    }
    h
}

fn resolve_git_dir() -> Option<PathBuf> {
    let dot_git = Path::new(".git");
    if dot_git.is_dir() {
        return Some(dot_git.to_path_buf());
    }
    if dot_git.is_file() {
        let content = fs::read_to_string(dot_git).ok()?;
        let rest = content.trim().strip_prefix("gitdir:")?.trim();
        return Some(PathBuf::from(rest));
    }
    None
}

fn git_short_hash() -> String {
    if let Some(git_dir) = resolve_git_dir() {
        let head_path = git_dir.join("HEAD");
        if head_path.exists() {
            println!("cargo:rerun-if-changed={}", head_path.display());
            if let Ok(head) = fs::read_to_string(&head_path) {
                let head = head.trim();
                if let Some(rel) = head.strip_prefix("ref:") {
                    let rel = rel.trim();
                    let ref_path = git_dir.join(rel);
                    if ref_path.exists() {
                        println!("cargo:rerun-if-changed={}", ref_path.display());
                        if let Ok(hash) = fs::read_to_string(&ref_path) {
                            let h = hash.trim();
                            if h.len() >= 7 && h.bytes().all(|b| b.is_ascii_hexdigit()) {
                                return h[..8.min(h.len())].to_owned();
                            }
                        }
                    }
                    let packed = git_dir.join("packed-refs");
                    if packed.exists() {
                        println!("cargo:rerun-if-changed={}", packed.display());
                    }
                } else if head.len() >= 7 && head.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return head[..8.min(head.len())].to_owned();
                }
            }
        }
    }

    Command::new("git")
        .args(["rev-parse", "--short=8", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .unwrap_or_else(|| "dev".to_owned())
}

fn compute_asset_hash(dist_dir: &Path) -> String {
    let mut h = FNV1A_128_OFFSET;
    for name in ASSET_FILES {
        let path = dist_dir.join(name);
        println!("cargo:rerun-if-changed={}", path.display());
        h = fnv1a_update(h, name.as_bytes());
        h = fnv1a_update(h, &[0]);
        if let Ok(bytes) = fs::read(&path) {
            h = fnv1a_update(h, &bytes);
        }
        h = fnv1a_update(h, &[0xff]);
    }
    format!("{h:032x}")
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let pkg_version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_owned());
    let git_short = git_short_hash();
    let build_unix_secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let build_id = format!("{pkg_version}-{git_short}-{build_unix_secs}");
    let asset_hash = compute_asset_hash(Path::new("web/dist"));

    println!("cargo:rustc-env=RDSH_BUILD_ID={build_id}");
    println!("cargo:rustc-env=RDSH_ASSET_HASH={asset_hash}");
}
