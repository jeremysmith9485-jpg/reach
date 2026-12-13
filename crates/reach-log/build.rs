use std::process::Command;

fn main() {
    let sha = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());

    println!("cargo:rustc-env=REACH_GIT_SHA={sha}");
    if std::path::Path::new("../../.git/HEAD").exists() {
        println!("cargo:rerun-if-changed=../../.git/HEAD");
        if let Ok(head) = std::fs::read_to_string("../../.git/HEAD") {
            if let Some(rel) = head.trim().strip_prefix("ref: ") {
                let ref_path = format!("../../.git/{}", rel.trim());
                if std::path::Path::new(&ref_path).exists() {
                    println!("cargo:rerun-if-changed={ref_path}");
                }
            }
        }
    }
}
