use super::*;
use suite_catalog::store::file_digest;

pub(super) struct BinaryRelease {
    pub id: &'static str,
    pub source: &'static str,
}

const PROBE: &[&[&str]] = &[&["manifest", "--json"], &["--help"]];
const LOG_ARGS: &str = r#"printf '%s\n' "$#" "$@" >> "$HOME/../invocations" || exit 1"#;

// The log lives outside HOME so checking the installer never masks a host write.
fn assert_calls(f: &Fixture, expected: &[&[&str]]) {
    let file = f.home.parent().unwrap().join("invocations");
    let mut calls = String::new();
    for args in expected {
        calls.push_str(&format!("{}\n{}\n", args.len(), args.join("\n")));
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), calls);
    fs::write(file, "").unwrap();
}

impl BinaryRelease {
    fn fixture(&self) -> Fixture {
        let f = Fixture::new("");
        fs::remove_file(f.store.home().join("catalog.toml")).unwrap();
        let stubs = f.home.parent().unwrap().join("registry-bin");
        fs::write(f.home.parent().unwrap().join("invocations"), "").unwrap();
        for name in ["launchctl", "systemctl", "crontab"] {
            let stub = stubs.join(name);
            fs::write(
                &stub,
                "#!/bin/sh\necho scheduler >> \"$HOME/../invocations\"\nexit 1\n",
            )
            .unwrap();
            fs::set_permissions(stub, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(stubs.join("bun"), "#!/bin/sh\necho 1.0.0\n").unwrap();
        fs::write(
            stubs.join("curl"),
            r#"#!/bin/sh
set -eu
while [ "$1" != --output ]; do shift; done
dest=$2
for url do :; done
assets="$HOME/../assets"
case "$url" in
  https://github.com/@source@/releases/latest)
    version=$(cat "$assets/latest") || exit 22
    printf '200\n%s/tag/v%s\n' "${url%/latest}" "$version" ;;
  https://github.com/*/releases/latest)
    printf '200\n%s/tag/v1.0.0\n' "${url%/latest}" ;;
  https://github.com/@source@/releases/download/v*/@id@-v*)
    version=$(cat "$assets/latest") || exit 22
    case "$url" in
      */v"$version"/@id@-v"$version"-*.tar.gz) cp "$assets/archive" "$dest" ;;
      */v"$version"/@id@-v"$version"-*.sha256)
        digest=$(cat "$assets/digest") || exit 22
        name=${url##*/}
        printf '%s  %s.tar.gz\n' "$digest" "${name%.sha256}" > "$dest" ;;
      *) exit 22 ;;
    esac ;;
  *) exit 22 ;;
esac
"#
            .replace("@source@", self.source)
            .replace("@id@", self.id),
        )
        .unwrap();
        fs::write(
            f.home.join(".claude.json"),
            r#"{"mcpServers":{"foreign":{"command":"keep"}}}"#,
        )
        .unwrap();
        fs::create_dir(f.home.join(".codex")).unwrap();
        fs::write(f.home.join(".codex/config.toml"), "# keep\n").unwrap();
        fs::write(
            f.store.home().join("config.toml"),
            "# existing service config\n",
        )
        .unwrap();
        f
    }

    fn assert_probe(&self, f: &Fixture) {
        // A successful manifest probe must not fall back to --help.
        let calls = if self.id == "atask" {
            &PROBE[..1]
        } else {
            PROBE
        };
        assert_calls(f, calls);
    }

    // Only 0.1.0 uses the published manifest. The update is synthetic.
    fn archive(&self, f: &Fixture, version: &str, files: &[&str]) {
        let manifest = match (self.id, version) {
            ("atask", "0.1.0") => Some(atask::MANIFEST.to_owned()),
            ("atask", _) => Some(json!({"name":self.id,"version":version}).to_string()),
            _ => None,
        };
        self.archive_with_manifest(f, version, files, manifest.as_deref());
    }

    fn archive_with_manifest(
        &self,
        f: &Fixture,
        version: &str,
        files: &[&str],
        manifest: Option<&str>,
    ) {
        let id = self.id;
        let probe = match manifest {
            Some(data) => format!(
                r#"  "manifest --json") printf '%s' '{}' ;;"#,
                data.replace('\'', "'\\''")
            ),
            // Both probes list mcp on stderr and exit 2 in abot v0.1.0.
            None if id == "abot" => {
                r#"  --help|"manifest --json") echo 'usage: abot mcp' >&2; exit 2 ;;"#.to_owned()
            }
            None => format!("  --help) echo '{id} Help' ;;"),
        };
        let dir = f.home.parent().unwrap().join("assets");
        fs::create_dir_all(dir.join("extra")).unwrap();
        fs::write(dir.join("latest"), version).unwrap();
        fs::write(dir.join("LICENSE"), "fixture").unwrap();
        let binary = dir.join(id);
        fs::write(
            &binary,
            format!(
                r#"#!/bin/sh
{LOG_ARGS}
case "$*" in
  --version) echo '{id} {version}' ;;
{probe}
  hold) echo '{version}'; read -r line || exit 1; echo '{version}' ;;
  *) exit 2 ;;
esac
"#
            ),
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        fs::copy(&binary, dir.join("extra").join(id)).unwrap();
        assert!(
            f.command("tar")
                .current_dir(&dir)
                .env("COPYFILE_DISABLE", "1")
                .args(["-czf", "archive", "LICENSE"])
                .args(files)
                .status()
                .unwrap()
                .success()
        );
        fs::write(
            dir.join("digest"),
            file_digest(&dir.join("archive")).unwrap(),
        )
        .unwrap();
    }

    pub(super) fn bundled_preview(&self) {
        let id = self.id;
        let f = self.fixture();
        let before = home_snapshot(f._temp.path());
        let all = f.checked(&["install", "--all", "--dry-run", "--json"]);
        let selected = all["activate"].as_object().unwrap();
        assert!(selected.contains_key("asuite") && !selected.contains_key(id));
        assert_eq!(home_snapshot(f._temp.path()), before);
        let explicit = f.checked(&["install", id, "--version", "0.1.0", "--dry-run", "--json"]);
        assert_eq!(explicit["activate"], json!({(id):"0.1.0"}));
        assert_eq!(home_snapshot(f._temp.path()), before);
    }

    fn assert_version(&self, f: &Fixture, bin: &Path, version: &str) {
        let out = f.command(bin).arg("--version").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, format!("{} {version}\n", self.id).as_bytes());
    }

    fn assert_active(
        &self,
        f: &Fixture,
        version: &str,
        previous: Option<&str>,
        check_manifest: fn(Option<&Manifest>, &str),
    ) {
        let id = self.id;
        let receipt = f.store.read_receipt(id, &version.parse().unwrap()).unwrap();
        assert_eq!(receipt.source, self.source);
        assert_eq!(receipt.binaries.len(), 1);
        assert_eq!(receipt.binaries[id], Path::new(id));
        check_manifest(receipt.manifest.as_ref(), version);
        let inventory = f.checked(&["list", "--local", "--json"]);
        let tool = inventory["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["id"] == id)
            .unwrap();
        assert_eq!(tool["current"], version);
        assert_eq!(tool["previous"], json!(previous));
        assert_eq!(
            fs::read_link(f.bin(id)).unwrap(),
            f.store.home().join("bin").join(id)
        );
        self.assert_version(f, &f.bin(id), version);
        assert_eq!(f.checked(&["blocks", "--json"]), json!([]));
        assert_eq!(
            f.checked(&[
                "sync",
                "--tools",
                id,
                "--hosts",
                "claude,codex,console",
                "--json"
            ]),
            json!([])
        );
        assert!(!f._temp.path().join("hub/console").exists());
        assert!(!f.store.home().join("receipts").exists());
        assert_eq!(
            fs::read_to_string(f.store.home().join("config.toml")).unwrap(),
            "# existing service config\n"
        );
    }

    pub(super) fn binary_only_lifecycle(&self) {
        self.lifecycle(|manifest, _| assert!(manifest.is_none()));
    }

    pub(super) fn lifecycle(&self, check_manifest: fn(Option<&Manifest>, &str)) {
        let id = self.id;
        let f = self.fixture();
        self.archive(&f, "0.1.0", &[id]);
        fs::create_dir_all(f.home.join(".local/bin")).unwrap();
        let before = home_snapshot(&f.home);
        let installed = f.checked(&["install", id, "--json"]);
        self.assert_probe(&f);
        assert!(installed.get("registry_fallbacks").is_none());
        self.assert_active(&f, "0.1.0", None, check_manifest);
        let hosts = home_snapshot(&f.home);
        let mut without_launcher = hosts.clone();
        without_launcher.remove(&Path::new(".local/bin").join(id));
        assert_eq!(without_launcher, before);

        let mut old = Running(
            f.command(f.bin(id))
                .arg("hold")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut output = BufReader::new(old.0.stdout.take().unwrap()).lines();
        assert_eq!(output.next().unwrap().unwrap(), "0.1.0");
        assert_calls(&f, &[&["--version"], &["hold"]]);
        self.archive(&f, "0.1.1", &[id]);
        let updated = f.checked(&["update", id, "--json"]);
        self.assert_probe(&f);
        assert!(
            updated["live_older"]
                .as_array()
                .unwrap()
                .contains(&json!({"id":id,"version":"0.1.0","pid":old.0.id()})),
            "{updated}"
        );
        self.assert_active(&f, "0.1.1", Some("0.1.0"), check_manifest);
        assert_eq!(home_snapshot(&f.home), hosts);
        writeln!(old.0.stdin.take().unwrap(), "done").unwrap();
        assert_eq!(output.next().unwrap().unwrap(), "0.1.0");
        assert!(old.0.wait().unwrap().success());

        assert_calls(&f, &[&["--version"]]);
        f.checked(&["rollback", id, "--json"]);
        assert_calls(&f, &[]);
        self.assert_active(&f, "0.1.0", Some("0.1.1"), check_manifest);
        assert_calls(&f, &[&["--version"]]);
        assert_eq!(home_snapshot(&f.home), hosts);
    }

    fn installed_fixture(&self) -> Fixture {
        let id = self.id;
        let f = self.fixture();
        self.archive(&f, "0.1.0", &[id]);
        f.checked(&["install", id, "--version", "0.1.0", "--json"]);
        self.assert_probe(&f);
        f
    }

    fn assert_refused(&self, f: &Fixture, reason: &str, expected_calls: &[&[&str]]) {
        let id = self.id;
        let home = home_snapshot(&f.home);
        let active = home_snapshot(&f.store.package_dir(id));
        let links = home_snapshot(&f.store.home().join("bin"));
        let out = f.run(&["install", id, "--version", "0.1.1", "--json"]);
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && error.contains(reason), "{error}");
        assert_eq!(home_snapshot(&f.store.package_dir(id)), active);
        assert!(home_snapshot(&f.store.home().join("bin")) == links);
        assert_eq!(home_snapshot(&f.home), home);
        assert_calls(f, expected_calls);
        self.assert_version(f, &f.bin(id), "0.1.0");
        assert_calls(f, &[&["--version"]]);
    }

    pub(super) fn manifest_refusal(&self, manifest: &str, reason: &str) {
        let f = self.installed_fixture();
        self.archive_with_manifest(&f, "0.1.1", &[self.id], Some(manifest));
        self.assert_refused(&f, reason, &[&["manifest", "--json"]]);
    }

    pub(super) fn archive_refusals(&self) {
        let id = self.id;
        let f = self.installed_fixture();
        let refuse = |reason: &str| self.assert_refused(&f, reason, &[]);
        self.archive(&f, "0.1.1", &[id]);
        fs::write(
            f.home.parent().unwrap().join("assets/digest"),
            "0".repeat(64),
        )
        .unwrap();
        refuse("archive SHA-256 mismatch");
        self.archive(&f, "0.1.1", &[]);
        refuse(&format!("archive has no binary {id}"));
        self.archive(&f, "0.1.1", &[id, &format!("extra/{id}")]);
        refuse(&format!("archive contains duplicate binary {id}"));
    }

    pub(super) fn foreign_link(&self) {
        let id = self.id;
        let f = self.fixture();
        self.archive(&f, "0.1.0", &[id]);
        let standalone = f.home.join("standalone");
        fs::write(
            &standalone,
            format!("#!/bin/sh\n{LOG_ARGS}\necho '{id} 0.0.9'\n"),
        )
        .unwrap();
        fs::set_permissions(&standalone, fs::Permissions::from_mode(0o755)).unwrap();
        let link = f.bin(id);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(&standalone, &link).unwrap();
        let home = home_snapshot(&f.home);
        let out = f.run(&["install", id]);
        assert!(out.status.success(), "{out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        self.assert_probe(&f);
        let command = format!("asuite install {id} --version 0.1.0 --adopt");
        assert!(
            text.contains("kept existing") && text.contains(&command),
            "{text}"
        );
        let report = f.checked(&["install", id, "--json"]);
        assert_eq!(report["preserved_links"], json!([link]));
        assert_eq!(report[format!("{id}_takeover")], command);
        assert!(report.get("alean_takeover").is_none());
        assert_calls(&f, &[]);
        assert_eq!(home_snapshot(&f.home), home);
        self.assert_version(&f, &link, "0.0.9");
        self.assert_version(&f, &f.store.home().join("bin").join(id), "0.1.0");
        assert_calls(&f, &[&["--version"], &["--version"]]);
        f.checked(&["install", id, "--version", "0.1.0", "--adopt", "--json"]);
        assert_calls(&f, &[]);
        self.assert_version(&f, &link, "0.1.0");
        self.assert_version(&f, &standalone, "0.0.9");
        assert_calls(&f, &[&["--version"], &["--version"]]);
    }

    pub(super) fn regular_file_is_not_adoptable(&self) {
        let id = self.id;
        let f = self.fixture();
        self.archive(&f, "0.1.0", &[id]);
        let bin = f.bin(id);
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        fs::write(&bin, "foreign").unwrap();
        let report = f.checked(&["install", id, "--json"]);
        assert_eq!(report["preserved_links"], json!([bin]));
        assert!(report.get(format!("{id}_takeover")).is_none());
        self.assert_probe(&f);
        assert!(!f.run(&["install", id, "--adopt"]).status.success());
        assert_calls(&f, &[]);
        assert_eq!(fs::read_to_string(bin).unwrap(), "foreign");
    }
}
