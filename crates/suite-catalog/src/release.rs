use crate::{
    Result,
    catalog::{Kind, Tool},
    store::{PreparedInstall, StagedPackage, Store, compare_digest, file_digest},
};
use flate2::read::GzDecoder;
use semver::Version;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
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
        return Err(curl_failure("release lookup", output.status.code(), status, &[]).into());
    }
    let prefix = format!("https://github.com/{source}/releases/tag/v");
    let version = resolved
        .trim()
        .strip_prefix(&prefix)
        .ok_or("no versioned latest release was returned")?;
    Version::parse(version).map_err(|_| "latest release tag is not a semantic version".into())
}

fn curl_failure(operation: &str, exit: Option<i32>, status: &str, stderr: &[u8]) -> String {
    if let Some(code) = http_error_status(exit, status) {
        return format!("{operation} returned HTTP {code}");
    }
    match exit {
        Some(5) => "could not resolve the proxy".into(),
        Some(6) => "could not resolve the release host".into(),
        Some(7) => "could not connect to the release host".into(),
        Some(22) => format!("{operation} returned an HTTP error"),
        Some(28) => format!("{operation} timed out"),
        Some(35 | 60) => "TLS verification or connection failed".into(),
        Some(code) => {
            let mut reason = format!("curl {operation} failed (exit {code})");
            let detail = String::from_utf8_lossy(stderr);
            if !detail.trim().is_empty() {
                reason.push_str(": ");
                reason.push_str(detail.trim());
            }
            reason
        }
        None => format!("curl {operation} was interrupted"),
    }
}

/// The 4xx/5xx status of a failed curl transfer. With `--fail`, curl exits 22
/// on an HTTP error, but some builds exit 56 when the error arrives over HTTP/2.
fn http_error_status(exit: Option<i32>, status: &str) -> Option<u16> {
    match exit {
        Some(22 | 56) => status
            .parse::<u16>()
            .ok()
            .filter(|code| (400..600).contains(code)),
        _ => None,
    }
}

pub(crate) enum DownloadError {
    NotFound,
    Access(String),
    Write,
    Failed(String),
}

pub fn prepare<'a>(
    store: &'a Store,
    tool: &'a Tool,
    version: &'a Version,
) -> Result<PreparedInstall<'a>> {
    if tool.kind != Kind::Release {
        return Err(format!("{} is not a release tool", tool.id).into());
    }
    prepare_for_target(store, tool, version, target()?, download)
}

fn prepare_for_target<'a>(
    store: &'a Store,
    tool: &'a Tool,
    version: &'a Version,
    target: &str,
    fetch: impl Fn(&str, &Path) -> std::result::Result<(), DownloadError>,
) -> Result<PreparedInstall<'a>> {
    store.prepare_install(tool, version, |directory| {
        let assets = tempfile::tempdir_in(directory.parent().ok_or("missing staging parent")?)?;
        match fetch_assets(&tool.id, &tool.source, version, target, assets.path(), fetch)? {
            Assets::Found { archive, sha256 } => stage(directory, tool, &archive, &sha256),
            Assets::Missing(name) => Err(format!(
                "{} {version} release asset unavailable for {target} ({name}, HTTP 404). Check the release version and published targets.", tool.id
            )
            .into()),
        }
    })
}

pub(crate) enum Assets {
    Found {
        archive: PathBuf,
        sha256: String,
    },
    /// The named asset returned HTTP 404.
    Missing(String),
}

/// Downloads a release archive and its checksum file into `assets`.
pub(crate) fn fetch_assets(
    id: &str,
    source: &str,
    version: &Version,
    target: &str,
    assets: &Path,
    fetch: impl Fn(&str, &Path) -> std::result::Result<(), DownloadError>,
) -> Result<Assets> {
    let (archive_name, checksum_name) = asset_names(id, version, target);
    let archive = assets.join(&archive_name);
    let checksum = assets.join(&checksum_name);
    let base = format!("https://github.com/{source}/releases/download/v{version}");
    for (name, path) in [(&archive_name, &archive), (&checksum_name, &checksum)] {
        let failure = match fetch(&format!("{base}/{name}"), path) {
            Ok(()) => continue,
            Err(DownloadError::NotFound) => return Ok(Assets::Missing(name.clone())),
            Err(DownloadError::Access(status)) => format!(
                "{id} {version} download failed for {target} ({name}, HTTP {status}). The release host refused or rate-limited the request. Wait and retry later."
            ),
            Err(DownloadError::Write) => format!(
                "{id} {version} download failed for {target}. Could not write {name}. Check disk space and permissions, then retry."
            ),
            Err(DownloadError::Failed(reason)) => format!(
                "{id} {version} download failed for {target} ({name}, {reason}). Check connectivity and retry."
            ),
        };
        return Err(failure.into());
    }
    let sha256 = read_checksum(&checksum, &archive_name).map_err(|error| {
        format!(
            "{id} {version} release asset for {target} ({checksum_name}): {error}. The release asset is broken or changed after publishing. Report it at https://github.com/{source}/issues. The version in use stays active; install the other tools by naming them."
        )
    })?;
    Ok(Assets::Found { archive, sha256 })
}

pub(crate) fn target() -> Result<&'static str> {
    target_for(std::env::consts::OS, std::env::consts::ARCH)
}

/// Release target triple for an OS and architecture pair.
fn target_for(os: &str, arch: &str) -> Result<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Ok("aarch64-apple-darwin"),
        ("macos", "x86_64") => Ok("x86_64-apple-darwin"),
        ("linux", "aarch64") => Ok("aarch64-unknown-linux-gnu"),
        ("linux", "x86_64") => Ok("x86_64-unknown-linux-gnu"),
        (os, architecture) => Err(format!("unsupported release target {os}/{architecture}").into()),
    }
}

/// Archive and checksum asset names for a tool release on a target.
fn asset_names(id: &str, version: &Version, target: &str) -> (String, String) {
    let stem = format!("{id}-v{version}-{target}");
    (format!("{stem}.tar.gz"), format!("{stem}.sha256"))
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

pub(crate) fn download(url: &str, path: &Path) -> std::result::Result<(), DownloadError> {
    let output = curl()
        .args(["--write-out", "%{http_code}", "--output"])
        .arg(path)
        .arg(url)
        .output()
        .map_err(|e| DownloadError::Failed(format!("could not run curl ({e})")))?;
    if output.status.success() {
        return Ok(());
    }
    let status = std::str::from_utf8(&output.stdout)
        .unwrap_or_default()
        .trim();
    Err(download_error(output.status.code(), status, &output.stderr))
}

/// Classifies a failed download by curl's exit code and the HTTP status it wrote.
fn download_error(exit: Option<i32>, status: &str, stderr: &[u8]) -> DownloadError {
    match (exit, http_error_status(exit, status)) {
        (_, Some(404)) => DownloadError::NotFound,
        (_, Some(401 | 403 | 429)) => DownloadError::Access(status.to_owned()),
        (Some(23), _) => DownloadError::Write,
        _ => DownloadError::Failed(curl_failure("download", exit, status, stderr)),
    }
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
    let (actual, paths) = extract(root, archive, expected_sha256)?;
    Ok(StagedPackage {
        archive_sha256: Some(actual),
        binaries: locate(root, &paths, &tool.binaries)?,
        ..StagedPackage::default()
    })
}

/// Checks the archive digest, then extracts regular files below `into`.
/// Returns the digest and the extracted file paths.
pub(crate) fn extract(
    into: &Path,
    archive: &Path,
    expected_sha256: &str,
) -> Result<(String, BTreeSet<PathBuf>)> {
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
        let destination = into.join(&path);
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            fs::create_dir_all(&destination)?;
            continue;
        }
        if !kind.is_file() || destination == into || !paths.insert(destination.clone()) {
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
    Ok((actual, paths))
}

/// Maps each name to the one extracted file with that file name, relative to `root`.
pub(crate) fn locate(
    root: &Path,
    paths: &BTreeSet<PathBuf>,
    names: &[String],
) -> Result<BTreeMap<String, PathBuf>> {
    names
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
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        catalog::Catalog,
        store::{Store, verify_tree},
    };
    use flate2::{Compression, write::GzEncoder};

    const SUPPORTED: [(&str, &str); 4] = [
        ("macos", "aarch64"),
        ("macos", "x86_64"),
        ("linux", "aarch64"),
        ("linux", "x86_64"),
    ];

    #[test]
    fn alean_release_assets_match_the_published_checksums() {
        let fixtures =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/agent-lean-v0.5.0");
        let version = Version::new(0, 5, 0);
        for (os, arch) in [
            ("macos", "aarch64"),
            ("linux", "aarch64"),
            ("linux", "x86_64"),
        ] {
            let target = target_for(os, arch).unwrap();
            let (archive, checksum) = asset_names("alean", &version, target);
            read_checksum(&fixtures.join(checksum), &archive).unwrap();
        }
    }

    fn check_release_assets(id: &str, producer: &str, version: Version) {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../contracts/{producer}-v{version}"));
        for (os, arch) in SUPPORTED {
            let target = target_for(os, arch).unwrap();
            let (archive, checksum) = asset_names(id, &version, target);
            read_checksum(&fixtures.join(checksum), &archive).unwrap();
        }
    }

    #[test]
    fn achan_release_assets_match_the_published_checksums() {
        check_release_assets("achan", "agent-channels", Version::new(0, 1, 0));
        check_release_assets("achan", "agent-channels", Version::new(0, 1, 1));
        check_release_assets("achan", "agent-channels", Version::new(0, 1, 5));
    }

    #[test]
    fn ajob_release_assets_match_the_published_checksums() {
        check_release_assets("ajob", "agent-jobs", Version::new(0, 1, 0));
        check_release_assets("ajob", "agent-jobs", Version::new(0, 4, 0));
        check_release_assets("ajob", "agent-jobs", Version::new(0, 5, 0));
    }

    #[test]
    fn abot_release_assets_match_the_published_checksums() {
        check_release_assets("abot", "agent-bots", Version::new(0, 2, 0));
    }

    #[test]
    fn atask_release_assets_match_the_published_checksums() {
        check_release_assets("atask", "agent-tasks", Version::new(0, 2, 0));
    }

    #[test]
    fn unavailable_alean_target_does_not_fall_back() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("suite"));
        let catalog = Catalog::parse(
            r#"version = 1
[[tools]]
id = "alean"
source = "STAIxBWLB/agent-lean"
kind = "release"
binaries = ["alean"]
"#,
        )
        .unwrap();
        let version = Version::new(0, 5, 0);
        let tool = catalog.get("alean").unwrap();
        let target = target_for("macos", "x86_64").unwrap();
        let failed = prepare_for_target(&store, tool, &version, target, |url, _| {
            assert_eq!(url, "https://github.com/STAIxBWLB/agent-lean/releases/download/v0.5.0/alean-v0.5.0-x86_64-apple-darwin.tar.gz");
            Err(DownloadError::NotFound)
        }).err().unwrap().to_string();
        assert!(failed.contains("alean 0.5.0 release asset unavailable for x86_64-apple-darwin"));
        assert!(!store.version_dir("alean", &version).exists());
    }

    #[test]
    fn curl_http_errors_are_classified_for_exit_22_and_56() {
        // macOS system curl exits 56 instead of 22 for an HTTP/2 error status.
        for exit in [22, 56] {
            assert!(matches!(
                download_error(Some(exit), "404", b""),
                DownloadError::NotFound
            ));
        }
        assert!(matches!(
            download_error(Some(56), "403", b""),
            DownloadError::Access(status) if status == "403"
        ));
        assert!(matches!(
            download_error(Some(56), "500", b""),
            DownloadError::Failed(reason) if reason == "download returned HTTP 500"
        ));
        for status in ["200", "000", ""] {
            assert!(matches!(
                download_error(Some(56), status, b"recv failure"),
                DownloadError::Failed(reason) if reason.contains("exit 56")
            ));
        }
        for status in ["404", "200", ""] {
            assert!(matches!(
                download_error(Some(23), status, b""),
                DownloadError::Write
            ));
        }
        assert_eq!(
            curl_failure("release lookup", Some(56), "404", b""),
            "release lookup returned HTTP 404"
        );
    }

    #[test]
    fn asset_names_for_sixteen_tool_target_pairs() {
        let version = Version::new(0, 1, 0);
        let expected_targets = [
            "aarch64-apple-darwin",
            "x86_64-apple-darwin",
            "aarch64-unknown-linux-gnu",
            "x86_64-unknown-linux-gnu",
        ];
        let mut seen = BTreeSet::new();
        for id in ["ajob", "achan", "atask", "abot"] {
            for ((os, arch), expected) in SUPPORTED.into_iter().zip(expected_targets) {
                let target = target_for(os, arch).unwrap();
                assert_eq!(target, expected, "{os}/{arch}");
                let (archive, checksum) = asset_names(id, &version, target);
                assert_eq!(archive, format!("{id}-v0.1.0-{expected}.tar.gz"));
                assert_eq!(checksum, format!("{id}-v0.1.0-{expected}.sha256"));
                assert!(seen.insert(archive.clone()), "duplicate asset {archive}");

                // The checksum file must name exactly the selected archive.
                let dir = tempfile::tempdir().unwrap();
                let file = dir.path().join(&checksum);
                let digest = "a".repeat(64);
                fs::write(&file, format!("{digest}  {archive}\n")).unwrap();
                assert_eq!(read_checksum(&file, &archive).unwrap(), digest);
                for other in SUPPORTED.iter().filter(|pair| **pair != (os, arch)) {
                    let (wrong, _) =
                        asset_names(id, &version, target_for(other.0, other.1).unwrap());
                    fs::write(&file, format!("{digest}  {wrong}\n")).unwrap();
                    assert!(
                        read_checksum(&file, &archive).is_err(),
                        "{wrong} accepted for {archive}"
                    );
                }
            }
        }
        assert_eq!(seen.len(), 16);
    }

    #[test]
    fn unsupported_os_arch_pairs_are_refused() {
        for (os, arch) in [
            ("windows", "x86_64"),
            ("windows", "aarch64"),
            ("linux", "arm"),
            ("linux", "x86"),
            ("macos", "powerpc"),
            ("freebsd", "x86_64"),
            ("", ""),
        ] {
            let error = target_for(os, arch).unwrap_err().to_string();
            assert_eq!(error, format!("unsupported release target {os}/{arch}"));
        }
    }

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
