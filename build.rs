use std::{fs, path::Path};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let git = Path::new(".git");
    let head = match fs::read_to_string(git.join("HEAD")) {
        Ok(h) => h.trim().to_string(),
        Err(_) => {
            println!("cargo:rustc-env=RUSTIFY_GIT_SHA=unknown");
            return;
        }
    };
    let sha = if let Some(ref_path) = head.strip_prefix("ref: ") {
        println!("cargo:rerun-if-changed=.git/{ref_path}");
        fs::read_to_string(git.join(ref_path))
            .unwrap_or_default()
            .trim()
            .to_string()
    } else {
        println!("cargo:rerun-if-changed=.git/HEAD");
        head
    };
    let short: String = sha.chars().take(7).collect();
    println!(
        "cargo:rustc-env=RUSTIFY_GIT_SHA={}",
        if short.is_empty() { "unknown" } else { &short }
    );
}
