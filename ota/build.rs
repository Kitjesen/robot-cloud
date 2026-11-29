use std::{path::Path, process::Command};

fn main() {
    println!("cargo:rerun-if-env-changed=DOSO_GIT_SHA");
    if Path::new("../.git/HEAD").exists() {
        println!("cargo:rerun-if-changed=../.git/HEAD");
    }
    if let Ok(sha) = std::env::var("DOSO_GIT_SHA") {
        let trimmed = sha.trim();
        if !trimmed.is_empty() {
            println!("cargo:rustc-env=DOSO_GIT_SHA={trimmed}");
            return;
        }
    }
    if let Ok(output) = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        && output.status.success()
    {
        let sha = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !sha.is_empty() {
            println!("cargo:rustc-env=DOSO_GIT_SHA={sha}");
        }
    }
}
