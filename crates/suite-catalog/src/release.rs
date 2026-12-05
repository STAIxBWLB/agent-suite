use crate::{
    Result,
    catalog::{Kind, Tool},
    store::{PreparedInstall, StagedPackage, Store, compare_digest, file_digest},
};
use flate2::read::GzDecoder;
use semver::Version;
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Component, Path},
    process::Command,
};

pub fn latest(source: &str) -> Result<Version> {
    let url = format!("https://github.com/{source}/releases/latest");
    let output = curl()
        .args([
            "--head",
            "--output",
            "/dev/null",
            "--write-out",
            "%{http_code}\n%{url_effective}",
            &url,
        ])
        .output()?;
    // Only the numeric status and known curl exit codes are safe to report.
    // Stderr and the effective URL can contain credentials.
    let (status, resolved) = std::str::from_utf8(&output.stdout)
        .unwrap_or_default()
        .split_once('\n')
        .unwrap_or_default();
    if !output.status.success() {
        let reason = match output.status.code() {
            Some(5) => "could not resolve the proxy".into(),
            Some(6) => "could not resolve the release host".into(),
            Some(7) => "could not connect to the release host".into(),
            Some(22) => match status.parse::<u16>() {
                Ok(code) if (400..600).contains(&code) => {
                    format!("release lookup returned HTTP {code}")
                }
                _ => "release lookup returned an HTTP error".into(),
            },
            Some(28) => "release lookup timed out".into(),
            Some(35 | 60) => "TLS verification or connection failed".into(),
            Some(code) => format!("curl release lookup failed (exit {code})"),
            None => "curl release lookup was interrupted".into(),
        };
        return Err(reason.into());
    }
    let prefix = format!("https://github.com/{source}/releases/tag/v");
    let version = resolved
        .trim()
        .strip_prefix(&prefix)
        .ok_or("no versioned latest release was returned")?;
    Version::parse(version).map_err(|_| "latest release tag is not a semantic version".into())
}

pub fn prepare<'a>(
    store: &'a Store,
    tool: &'a Tool,
    version: &'a Version,
) -> Result<PreparedInstall<'a>> {
    if tool.kind != Kind::Release {
        return Err(format!("{} is not a release tool", tool.id).into());
    }
    store.prepare_install(tool, version, |directory| {
        let assets = tempfile::tempdir_in(directory.parent().ok_or("missing staging parent")?)?;
        let archive_stem = format!("{}-v{version}-{}", tool.id, target()?);
        let archive_name = format!("{archive_stem}.tar.gz");
        let archive = assets.path().join(&archive_name);
        let checksum = assets.path().join(format!("{archive_stem}.sha256"));
        let base = format!(
            "https://github.com/{}/releases/download/v{version}",
            tool.source
        );
        download(&format!("{base}/{archive_name}"), &archive)?;
        download(&format!("{base}/{archive_stem}.sha256"), &checksum)?;
        let digest = read_checksum(&checksum, &archive_name)?;
        stage(directory, tool, &archive, &digest)
    })
}

fn target() -> Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("aarch64-apple-darwin"),
        ("macos", "x86_64") => Ok("x86_64-apple-darwin"),
        ("linux", "aarch64") => Ok("aarch64-unknown-linux-gnu"),
        ("linux", "x86_64") => Ok("x86_64-unknown-linux-gnu"),
        (os, architecture) => Err(format!("unsupported release target {os}/{architecture}").into()),
    }
}

fn curl() -> Command {
    let mut command = Command::new("curl");
    command.args([
        "--disable",
        "--fail",
        "--silent",
        "--show-error",
        "--location",
        "--max-time",
        "120",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
    ]);
    command
}

fn download(url: &str, path: &Path) -> Result<()> {
    let output = curl().arg("--output").arg(path).arg(url).output()?;
    if !output.status.success() {
        return Err(format!(
            "download {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    Ok(())
}

fn read_checksum(path: &Path, archive_name: &str) -> Result<String> {
    let input = fs::read_to_string(path)?;
    let (digest, name) = input
        .trim()
        .split_once(char::is_whitespace)
        .ok_or("missing archive name in checksum")?;
    if digest.len() != 64
        || !digest.as_bytes().iter().all(u8::is_ascii_hexdigit)
        || name.trim().trim_start_matches('*') != archive_name
    {
        return Err(format!("invalid SHA-256 file for {archive_name}").into());
    }
    Ok(digest.to_owned())
}

#[cfg(test)]
fn install_archive(
    store: &Store,
    tool: &Tool,
    version: &Version,
    archive: &Path,
    expected_sha256: &str,
) -> Result<crate::store::InstallReceipt> {
    if tool.kind != Kind::Release {
        return Err(format!("{} is not a release tool", tool.id).into());
    }
    store.install_staged(tool, version, |directory| {
        stage(directory, tool, archive, expected_sha256)
    })
}

fn stage(root: &Path, tool: &Tool, archive: &Path, expected_sha256: &str) -> Result<StagedPackage> {
    let actual = file_digest(archive)?;
    compare_digest("archive", expected_sha256, &actual)?;
    let file = File::open(archive)?;
    let mut archive = tar::Archive::new(GzDecoder::new(file));
    let mut paths = BTreeSet::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        if path
            .components()
            .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
        {
            return Err(format!("unsafe archive path: {}", path.display()).into());
        }
        let destination = root.join(&path);
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            fs::create_dir_all(&destination)?;
            continue;
        }
        if !kind.is_file() || destination == root || !paths.insert(destination.clone()) {
            return Err(
                format!("unsupported or duplicate archive entry: {}", path.display()).into(),
            );
        }
        fs::create_dir_all(destination.parent().ok_or("missing archive entry parent")?)?;
        let mode = entry.header().mode()? & 0o777;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&destination)?;
        io::copy(&mut entry, &mut file)?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
    }

    let binaries = tool
        .binaries
        .iter()
        .map(|name| {
            let mut candidates = paths
                .iter()
                .filter(|path| path.file_name().is_some_and(|part| part == name.as_str()));
            let path = candidates
                .next()
                .ok_or_else(|| format!("archive has no binary {name}"))?;
            if candidates.next().is_some() {
                return Err(format!("archive contains duplicate binary {name}").into());
            }
            Ok((name.clone(), path.strip_prefix(root)?.to_owned()))
        })
        .collect::<Result<_>>()?;
    Ok(StagedPackage {
        archive_sha256: Some(actual),
        binaries,
        ..StagedPackage::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        catalog::Catalog,
        store::{Store, verify_tree},
    };
    use flate2::{Compression, write::GzEncoder};

    #[test]
    fn archive_checksum_mismatch_leaves_no_version() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("fixture.tar.gz");
        let out = GzEncoder::new(File::create(&archive).unwrap(), Compression::default());
        let mut tar = tar::Builder::new(out);
        let script = b"#!/bin/sh\nexit 0\n";
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o755);
        header.set_size(script.len() as u64);
        tar.append_data(&mut header, "fixture-v1/fixture", script.as_slice())
            .unwrap();
        tar.into_inner().unwrap().finish().unwrap();

        let catalog = Catalog::parse(
            r#"version = 1
[[tools]]
id = "fixture"
kind = "release"
source = "example/fixture"
binaries = ["fixture"]
"#,
        )
        .unwrap();
        let tool = catalog.get("fixture").unwrap();
        let store = Store::new(dir.path().join("store"));
        let version = Version::new(1, 0, 0);
        let actual = file_digest(&archive).unwrap();
        let expected = "0".repeat(64);
        let failure = match install_archive(&store, tool, &version, &archive, &expected) {
            Err(error) => error.to_string(),
            Ok(_) => panic!("accepted wrong SHA-256"),
        };
        assert!(failure.contains(&format!("expected {expected}, actual {actual}")));
        assert!(!store.version_dir(&tool.id, &version).exists());
        assert_eq!(
            fs::read_dir(store.package_dir(&tool.id)).unwrap().count(),
            0
        );

        let receipt = install_archive(&store, tool, &version, &archive, &actual).unwrap();
        assert_eq!(receipt.archive_sha256.as_deref(), Some(actual.as_str()));
        verify_tree(&store.version_dir(&tool.id, &version), &receipt).unwrap();
    }
}
