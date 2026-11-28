//! Cargo build script: runs before the crate is compiled and stamps the version in.
//!
//! The .NET analog is an `MSBuild` target that runs `BeforeBuild`; `env!("PLUGCTL_VERSION")` in
//! the code then reads what this wrote, the way `ThisAssembly.AssemblyInformationalVersion` reads
//! what Nerdbank.GitVersioning wrote.

use std::process::Command;

use nerdbank_gitversioning::{GitContext, GitEngine, VersionOracle};

fn main() {
    let version = nbgv_version().unwrap_or_else(|reason| {
        // Not worth failing a build over, but worth saying why `--version` reads oddly.
        println!("cargo:warning=falling back to git describe: {reason}");
        git(&["describe", "--tags", "--always", "--dirty"])
            .unwrap_or_else(|| "0.0.0-unknown".to_owned())
    });
    println!("cargo:rustc-env=PLUGCTL_VERSION={version}");

    // Ask git where these live: in a worktree `.git` is a file, so a hardcoded `.git/HEAD`
    // would never change and the stamped version would go stale after a commit.
    println!("cargo:rerun-if-changed=../../version.json");
    for path in ["HEAD", "logs/HEAD", "index"] {
        if let Some(p) = git(&["rev-parse", "--path-format=absolute", "--git-path", path]) {
            println!("cargo:rerun-if-changed={p}");
        }
    }
}

/// The version Nerdbank.GitVersioning calculates from `version.json` and git height.
fn nbgv_version() -> Result<String, String> {
    let context = GitContext::create("../..", None, GitEngine::ReadOnly)
        .map_err(|e| format!("opening the repository: {e}"))?;
    let oracle =
        VersionOracle::new(&context, None).map_err(|e| format!("calculating the version: {e}"))?;
    Ok(oracle.assembly_informational_version())
}

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}
