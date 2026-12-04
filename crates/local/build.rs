use std::process::Command;

const VAR: &str = "OBELISKNET_LOCAL_GIT_SHA";

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn main() {
    println!("cargo:rerun-if-env-changed={VAR}");
    // Nix builds have no .git and set the variable from the flake revision.
    if std::env::var_os(VAR).is_some() {
        return;
    }
    println!("cargo:rerun-if-changed=src");
    let Some(sha) = git(&["rev-parse", "--short=7", "HEAD"]) else {
        return;
    };
    for path in ["HEAD", "index", "packed-refs"] {
        if let Some(path) = git(&["rev-parse", "--git-path", path]) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    if let Some(head_ref) = git(&["symbolic-ref", "-q", "HEAD"])
        && let Some(path) = git(&["rev-parse", "--git-path", &head_ref])
    {
        println!("cargo:rerun-if-changed={path}");
    }
    let dirty = git(&["status", "--porcelain", "--untracked-files=no"])
        .is_some_and(|status| !status.is_empty());
    let suffix = if dirty { "-dirty" } else { "" };
    println!("cargo:rustc-env={VAR}={sha}{suffix}");
}
