//! Explicit upgrades and a best-effort, metadata-only startup check.

use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use emeraldian_agent::http;
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};

const CURRENT: &str = env!("CARGO_PKG_VERSION");
const LATEST: &str = "https://api.github.com/repos/iamrohithrnair/emeraldian/releases/latest";

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    digest: Option<String>,
}

fn latest(timeout: Duration) -> Result<Release> {
    Ok(http::agent()
        .get(LATEST)
        .config()
        .https_only(true)
        .timeout_global(Some(timeout))
        .build()
        .call()?
        .body_mut()
        .read_json()?)
}

fn newer(tag: &str) -> Result<Option<Version>> {
    let version = Version::parse(tag.strip_prefix('v').context("unexpected release tag")?)?;
    ensure!(
        version.pre.is_empty() && version.build.is_empty(),
        "expected a stable release"
    );
    Ok((version > Version::parse(CURRENT)?).then_some(version))
}

fn cached_tag(path: &Path) -> Option<String> {
    let age = path.metadata().ok()?.modified().ok()?.elapsed().ok()?;
    if age >= Duration::from_secs(86400) {
        return None;
    }
    fs::read_to_string(path).ok()
}

pub fn notice() -> Option<String> {
    let dir = dirs::cache_dir()?.join("emeraldian");
    let path = dir.join("latest-release");
    let tag = cached_tag(&path).or_else(|| {
        // Keep DNS, TLS and HTTP buffers out of the long-lived TUI process.
        let output = Command::new(env::current_exe().ok()?)
            .args(["update", "--check"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let tag = String::from_utf8(output.stdout).ok()?.trim().to_owned();
        if fs::create_dir_all(&dir).is_ok()
            && let Ok(tmp) = tempfile::NamedTempFile::new_in(&dir)
            && fs::write(tmp.path(), &tag).is_ok()
        {
            let _ = tmp.persist(&path);
        }
        Some(tag)
    })?;
    newer(&tag).ok()?.map(|v| format!("↑ {v} available "))
}

fn cargo_managed(root: &Path) -> Result<bool> {
    #[derive(Deserialize)]
    struct Manifest {
        v1: std::collections::BTreeMap<String, Vec<String>>,
    }

    // Standalone binaries can share ~/.local/bin with unrelated Cargo installs.
    let path = root.join(".crates.toml");
    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err).with_context(|| format!("cannot read {}", path.display())),
    };
    let manifest: Manifest =
        toml::from_str(&contents).with_context(|| format!("invalid {}", path.display()))?;
    let binary = format!("emeraldian{}", env::consts::EXE_SUFFIX);
    Ok(manifest.v1.iter().any(|(package, binaries)| {
        package.starts_with("emeraldian ") && binaries.contains(&binary)
    }))
}

pub fn run(check_only: bool) -> Result<()> {
    let timeout = if check_only { 4 } else { 15 };
    let release =
        latest(Duration::from_secs(timeout)).context("could not check GitHub for updates")?;
    let available = newer(&release.tag_name)?;
    if check_only {
        println!("{}", release.tag_name);
        return Ok(());
    }
    let Some(version) = available else {
        println!("emeraldian {CURRENT} is up to date.");
        return Ok(());
    };
    let exe = env::current_exe()?.canonicalize()?;
    let bin = exe.parent().context("missing executable directory")?;
    let root = bin.parent().context("missing installation root")?;
    println!("Updating emeraldian {CURRENT} to {version}…");
    if root
        .parent()
        .is_some_and(|p| p.ends_with("Cellar/emeraldian"))
    {
        let status = Command::new("brew")
            .args(["upgrade", "iamrohithrnair/tap/emeraldian"])
            .status()?;
        ensure!(status.success(), "Homebrew upgrade failed");
    } else if bin.ends_with("bin") && cargo_managed(root)? {
        let status = Command::new("cargo")
            .args(["install", "--locked", "--root"])
            .arg(root)
            .args(["emeraldian", "--version", &format!("={version}")])
            .status()?;
        ensure!(status.success(), "Cargo install failed");
    } else {
        install(&release, &exe)?;
    }
    Ok(())
}

fn target() -> Result<&'static str> {
    match (env::consts::ARCH, env::consts::OS) {
        ("aarch64", "macos") => Ok("aarch64-apple-darwin"),
        ("aarch64", "linux") => Ok("aarch64-unknown-linux-gnu"),
        ("x86_64", "linux") => Ok("x86_64-unknown-linux-gnu"),
        ("x86_64", "windows") => Ok("x86_64-pc-windows-msvc"),
        _ => anyhow::bail!("no prebuilt binary for this system; use cargo install emeraldian"),
    }
}

fn verify(bytes: &[u8], digest: &str) -> Result<()> {
    ensure!(
        format!("sha256:{:x}", Sha256::digest(bytes)) == digest,
        "download checksum mismatch"
    );
    Ok(())
}

fn install(release: &Release, exe: &Path) -> Result<()> {
    let folder = format!("emeraldian-{}", target()?);
    let ext = if cfg!(windows) { "zip" } else { "tar.gz" };
    let name = format!("{folder}.{ext}");
    let digest = release
        .assets
        .iter()
        .find(|a| a.name == name)
        .and_then(|a| a.digest.as_deref())
        .context("no verified build for this platform")?;
    let url = format!(
        "https://github.com/iamrohithrnair/emeraldian/releases/download/{}/{name}",
        release.tag_name
    );
    let mut response = http::agent()
        .get(url)
        .config()
        .https_only(true)
        .timeout_global(Some(Duration::from_secs(120)))
        .build()
        .call()?;
    let bytes = response
        .body_mut()
        .with_config()
        .limit(64 * 1024 * 1024)
        .read_to_vec()?;
    verify(&bytes, digest)?;

    // Stage beside the executable so the final rename stays on one filesystem.
    let temp = tempfile::tempdir_in(exe.parent().context("missing install directory")?)
        .context("cannot write to the installation directory")?;
    let archive = temp.path().join(&name);
    fs::write(&archive, bytes)?;
    let member = format!("{folder}/emeraldian{}", env::consts::EXE_SUFFIX);
    #[cfg(windows)]
    let tar = std::path::PathBuf::from(env::var_os("SystemRoot").context("missing SystemRoot")?)
        .join("System32/tar.exe");
    #[cfg(not(windows))]
    let tar = "/usr/bin/tar";
    let status = Command::new(tar)
        .current_dir(temp.path())
        .env_remove("TAR_OPTIONS")
        .args(["-xf", &name, &member])
        .status()
        .context("could not run tar")?;
    ensure!(status.success(), "could not extract the update");
    let new = temp.path().join(member);
    ensure!(
        new.symlink_metadata()?.is_file() && new.metadata()?.len() > 0,
        "invalid executable"
    );
    let version = Command::new(&new).arg("--version").output()?;
    ensure!(
        version.status.success()
            && String::from_utf8_lossy(&version.stdout).trim()
                == format!("emeraldian {}", &release.tag_name[1..]),
        "downloaded executable has the wrong version"
    );
    #[cfg(windows)]
    self_replace::self_replace(new)?;
    #[cfg(not(windows))]
    fs::rename(new, exe)?;
    println!("Installed emeraldian {}.", release.tag_name);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_bin_directory_does_not_imply_cargo_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join(".crates.toml");
        assert!(!cargo_managed(root).unwrap());
        fs::write(
            &path,
            r#"[v1]
"otui 0.2.0 (path+file:///tmp/otui)" = ["obsidian-tui"]
"#,
        )
        .unwrap();
        assert!(!cargo_managed(root).unwrap());
        fs::write(
            &path,
            format!(
                r#"[v1]
"emeraldian 0.10.4 (registry+https://example.org)" = ["emeraldian{}"]
"#,
                env::consts::EXE_SUFFIX
            ),
        )
        .unwrap();
        assert!(cargo_managed(root).unwrap());
        fs::write(&path, "[").unwrap();
        assert!(cargo_managed(root).is_err());
    }

    #[test]
    fn wrong_or_missing_digest_rejects_the_download() {
        let digest = format!("sha256:{:x}", Sha256::digest(b"archive"));
        assert!(verify(b"archive", &digest).is_ok());
        assert!(verify(b"corrupt", &digest).is_err());
        assert!(verify(b"archive", "").is_err());
    }

    #[test]
    fn only_new_stable_releases_are_offered() {
        assert!(newer("v0.1.0").unwrap().is_none());
        assert!(newer(&format!("v{CURRENT}")).unwrap().is_none());
        assert!(newer("v99.10.1").unwrap().is_some());
        assert!(newer("v99.0.0-beta.1").is_err());
        assert!(newer("v1/../../file").is_err());
    }
}
