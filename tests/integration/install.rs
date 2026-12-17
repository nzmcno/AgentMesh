//! The script that installs a release, against a folder instead of GitHub.

use sha2::{Digest, Sha256};
use std::path::Path;
use std::process::{Command, Output};

use crate::support::script;

const INSTALL: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/install.sh");

/// Put a release into `dir` whose program only says its version.
fn release(dir: &Path, target: &str, version: &str) {
    let folder = dir.join(format!("clawmesh-{version}-{target}"));
    std::fs::create_dir_all(&folder).unwrap();
    script(&folder.join("clawmesh"), &format!("echo clawmesh {version}"));
    let name = format!("clawmesh-{target}.tar.gz");
    let mut tar = Command::new("tar");
    tar.arg("-czf").arg(dir.join(&name)).arg("-C").arg(dir).arg(folder.file_name().unwrap());
    assert!(tar.status().unwrap().success());
    let sum = Sha256::digest(std::fs::read(dir.join(&name)).unwrap());
    let hex: String = sum.iter().map(|byte| format!("{byte:02x}")).collect();
    std::fs::write(dir.join("SHA256SUMS"), format!("{}  other.tar.gz\n{hex}  {name}\n", "0".repeat(64))).unwrap();
}

fn install(root: &Path, system: &str, machine: &str) -> Output {
    let tools = root.join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    script(&tools.join("uname"), &format!("[ \"$1\" = -s ] && echo {system} || echo {machine}"));
    script(&tools.join("sysctl"), "exit 1");
    let path = format!("{}:{}", tools.display(), std::env::var("PATH").unwrap());
    Command::new("sh")
        .arg(INSTALL)
        .env("PATH", path)
        .env("HOME", root.join("home"))
        .env("CLAWMESH_DOWNLOAD_URL", format!("file://{}", root.join("release").display()))
        .env_remove("CLAWMESH_INSTALL_DIR")
        .output()
        .unwrap()
}

#[test]
fn the_installer_takes_the_program_for_this_computer() {
    for (system, machine, target) in [
        ("Darwin", "arm64", "aarch64-apple-darwin"),
        ("Darwin", "x86_64", "x86_64-apple-darwin"),
        ("Linux", "aarch64", "aarch64-unknown-linux-musl"),
        ("Linux", "x86_64", "x86_64-unknown-linux-musl"),
    ] {
        let root = tempfile::tempdir().unwrap();
        release(&root.path().join("release"), target, "1.2.3");
        let done = install(root.path(), system, machine);
        assert!(done.status.success(), "{target}: {done:?}");
        let said = String::from_utf8(done.stdout).unwrap();
        assert!(said.contains("installed clawmesh 1.2.3") && said.contains("not in your PATH"), "{said}");
    }
}

#[test]
fn the_installer_keeps_the_old_program_if_something_is_wrong() {
    let root = tempfile::tempdir().unwrap();
    let files = root.path().join("release");
    let installed = || std::fs::read_to_string(root.path().join("home/.local/bin/clawmesh")).unwrap();
    release(&files, "aarch64-unknown-linux-musl", "1.0.0");
    assert!(install(root.path(), "Linux", "aarch64").status.success());
    let old = installed();

    // Another file than the one the checksum was made for.
    let sums = std::fs::read(files.join("SHA256SUMS")).unwrap();
    release(&files, "aarch64-unknown-linux-musl", "2.0.0");
    let new_sums = std::fs::read(files.join("SHA256SUMS")).unwrap();
    for (sums, machine, why) in [
        (&sums[..], "aarch64", "the checksum of"),
        (&b""[..], "aarch64", "the checksum of"),
        (&new_sums[..], "x86_64", "cannot download"),
        (&new_sums[..], "armv7l", "64-bit"),
    ] {
        std::fs::write(files.join("SHA256SUMS"), sums).unwrap();
        let refused = install(root.path(), "Linux", machine);
        let said = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert!(!refused.status.success() && said.contains(why), "{machine}: {said}");
        assert_eq!(installed(), old);
    }

    std::fs::write(files.join("SHA256SUMS"), new_sums).unwrap();
    assert!(install(root.path(), "Linux", "aarch64").status.success());
    assert!(installed().contains("2.0.0"));
}
