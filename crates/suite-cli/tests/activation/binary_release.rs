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
    // The published pin and a synthetic candidate for rejection tests.
    fn versions(&self) -> (&'static str, &'static str) {
        match self.id {
            "achan" => (achan::VERSION, "0.1.6"),
            "abot" | "atask" => ("0.2.0", "0.2.1"),
            _ => (ajob::VERSION, "0.5.1"),
        }
    }

    pub(super) fn fixture(&self) -> Fixture {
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
        self.serve(&f);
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

    // Downloads come from the assets directory for this tool only.
    fn serve(&self, f: &Fixture) {
        let stubs = f.home.parent().unwrap().join("registry-bin");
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
    }

    fn assert_probe(&self, f: &Fixture, version: &str) {
        if matches!(self.id, "abot" | "atask") && version == "0.2.0" {
            let snapshot =
                suite_catalog::snapshot::load(&f.store, self.id, &version.parse().unwrap())
                    .unwrap()
                    .expect("expected an MCP snapshot");
            assert!(snapshot.socket.is_none(), "non-shared server");
            // Snapshot capture runs the backend once per protocol and pass.
            let log = f.home.parent().unwrap().join("invocations");
            let calls = fs::read_to_string(&log).unwrap();
            let captures = calls.strip_prefix("2\nmanifest\n--json\n").unwrap();
            assert!(
                !captures.is_empty() && captures.trim_end_matches("1\nmcp\n").is_empty(),
                "{calls}"
            );
            fs::write(log, "").unwrap();
            return;
        }
        // A successful manifest probe must not fall back to --help.
        let calls = if self.id == "atask"
            || matches!(
                (self.id, version),
                ("achan", "0.1.1" | achan::VERSION) | ("ajob", ajob::OLDER | ajob::VERSION)
            ) {
            &PROBE[..1]
        } else {
            PROBE
        };
        assert_calls(f, calls);
    }

    pub(super) fn archive(&self, f: &Fixture, version: &str, files: &[&str]) {
        let manifest = match (self.id, version) {
            ("abot", "0.2.0") => Some(abot::MANIFEST),
            ("achan", "0.1.1") => Some(achan::OLDER_MANIFEST),
            ("achan", achan::VERSION) => Some(achan::MANIFEST),
            ("ajob", ajob::OLDER) => Some(ajob::OLDER_MANIFEST),
            ("ajob", ajob::VERSION) => Some(ajob::MANIFEST),
            ("atask", "0.1.0") => Some(atask::OLDER_MANIFEST),
            ("atask", "0.2.0") => Some(atask::MANIFEST),
            _ => None,
        };
        self.archive_with_manifest(f, version, files, manifest);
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
            Some(data) => {
                let data = data.replace('\'', "'\\''");
                let server = offline_release::lifecycle::SERVER.replace('\'', "'\\''");
                format!(
                    r#"  "manifest --json") printf '%s' '{data}' ;;
  mcp) exec python3 -I -u -c '{server}' '{data}' ;;"#
                )
            }
            // Both probes list mcp on stderr and exit 2 in abot v0.1.1.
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
        let mut files = files.to_vec();
        if matches!(
            (id, version),
            ("achan", "0.1.1" | achan::VERSION) | ("ajob", ajob::VERSION)
        ) {
            fs::create_dir_all(dir.join("console")).unwrap();
            fs::write(dir.join("console/plugin.ts"), "// fixture\n").unwrap();
            files.push("console/plugin.ts");
            if id == "achan" && version == achan::VERSION {
                for name in achan::SKILLS {
                    let skill = dir.join("skills").join(name);
                    fs::create_dir_all(&skill).unwrap();
                    fs::write(skill.join("SKILL.md"), name).unwrap();
                }
                files.push("skills");
            }
        }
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
        let (pin, _) = self.versions();
        let explicit = f.checked(&["install", id, "--version", pin, "--dry-run", "--json"]);
        assert_eq!(explicit["activate"], json!({(id):pin}));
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
        check_preview: fn(Option<&Manifest>, &str, &Value),
    ) {
        let id = self.id;
        let receipt = f.store.read_receipt(id, &version.parse().unwrap()).unwrap();
        assert_eq!(receipt.source, self.source);
        assert_eq!(receipt.binaries.len(), 1);
        assert_eq!(receipt.binaries[id], Path::new(id));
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
        let before = home_snapshot(f._temp.path());
        assert_eq!(f.checked(&["blocks", "--json"]), json!([]));
        let actions = f.checked(&[
            "sync",
            "--tools",
            id,
            "--hosts",
            "claude,codex,console",
            "--json",
        ]);
        assert!(
            home_snapshot(f._temp.path()) == before,
            "preview wrote to the fixture"
        );
        check_preview(receipt.manifest.as_ref(), version, &actions);
        assert!(!f._temp.path().join("hub/console").exists());
        assert!(!f.store.home().join("receipts").exists());
        assert_eq!(
            fs::read_to_string(f.store.home().join("config.toml")).unwrap(),
            "# existing service config\n"
        );
    }

    pub(super) fn lifecycle(
        &self,
        initial: &str,
        update: &str,
        check_preview: fn(Option<&Manifest>, &str, &Value),
    ) {
        let id = self.id;
        let f = self.fixture();
        self.archive(&f, initial, &[id]);
        fs::create_dir_all(f.home.join(".local/bin")).unwrap();
        let before = home_snapshot(&f.home);
        // Explicit selection can install the older fixture below the current minimum.
        let installed = if initial == self.versions().0 {
            f.checked(&["install", id, "--json"])
        } else {
            f.checked(&["install", id, "--version", initial, "--json"])
        };
        self.assert_probe(&f, initial);
        assert!(installed.get("registry_fallbacks").is_none());
        self.assert_active(&f, initial, None, check_preview);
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
        assert_eq!(output.next().unwrap().unwrap(), initial);
        assert_calls(&f, &[&["--version"], &["hold"]]);
        self.archive(&f, update, &[id]);
        let updated = f.checked(&["update", id, "--json"]);
        self.assert_probe(&f, update);
        assert!(
            updated["live_older"]
                .as_array()
                .unwrap()
                .contains(&json!({"id":id,"version":initial,"pid":old.0.id()})),
            "{updated}"
        );
        self.assert_active(&f, update, Some(initial), check_preview);
        assert_eq!(home_snapshot(&f.home), hosts);
        writeln!(old.0.stdin.take().unwrap(), "done").unwrap();
        assert_eq!(output.next().unwrap().unwrap(), initial);
        assert!(old.0.wait().unwrap().success());

        assert_calls(&f, &[&["--version"]]);
        f.checked(&["rollback", id, "--json"]);
        assert_calls(&f, &[]);
        self.assert_active(&f, initial, Some(update), check_preview);
        assert_calls(&f, &[&["--version"]]);
        assert_eq!(home_snapshot(&f.home), hosts);
    }

    pub(super) fn installed_fixture(&self) -> Fixture {
        let f = self.fixture();
        self.install_into(&f);
        f
    }

    pub(super) fn install_into(&self, f: &Fixture) {
        self.install_version_into(f, self.versions().0);
    }

    pub(super) fn install_version_into(&self, f: &Fixture, version: &str) {
        let id = self.id;
        self.serve(f);
        self.archive(f, version, &[id]);
        f.checked(&["install", id, "--version", version, "--json"]);
        self.assert_probe(f, version);
    }

    fn assert_refused(&self, f: &Fixture, reason: &str, expected_calls: &[&[&str]]) {
        let id = self.id;
        let home = home_snapshot(&f.home);
        let active = home_snapshot(&f.store.package_dir(id));
        let links = home_snapshot(&f.store.home().join("bin"));
        let (pin, candidate) = self.versions();
        let out = f.run(&["install", id, "--version", candidate, "--json"]);
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && error.contains(reason), "{error}");
        assert_eq!(home_snapshot(&f.store.package_dir(id)), active);
        assert!(home_snapshot(&f.store.home().join("bin")) == links);
        assert_eq!(home_snapshot(&f.home), home);
        assert_calls(f, expected_calls);
        self.assert_version(f, &f.bin(id), pin);
        assert_calls(f, &[&["--version"]]);
    }

    pub(super) fn manifest_refusal(&self, manifest: &str, reason: &str) {
        let f = self.installed_fixture();
        let (_, candidate) = self.versions();
        self.archive_with_manifest(&f, candidate, &[self.id], Some(manifest));
        self.assert_refused(&f, reason, &[&["manifest", "--json"]]);
    }

    pub(super) fn archive_refusals(&self) {
        let id = self.id;
        let f = self.installed_fixture();
        let refuse = |reason: &str| self.assert_refused(&f, reason, &[]);
        let (_, candidate) = self.versions();
        self.archive(&f, candidate, &[id]);
        fs::write(
            f.home.parent().unwrap().join("assets/digest"),
            "0".repeat(64),
        )
        .unwrap();
        refuse("archive SHA-256 mismatch");
        self.archive(&f, candidate, &[]);
        refuse(&format!("archive has no binary {id}"));
        self.archive(&f, candidate, &[id, &format!("extra/{id}")]);
        refuse(&format!("archive contains duplicate binary {id}"));
    }

    pub(super) fn foreign_link(&self) {
        let id = self.id;
        let f = self.fixture();
        let (pin, _) = self.versions();
        self.archive(&f, pin, &[id]);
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
        self.assert_probe(&f, pin);
        let command = format!("asuite install {id} --version {pin} --adopt");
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
        self.assert_version(&f, &f.store.home().join("bin").join(id), pin);
        assert_calls(&f, &[&["--version"], &["--version"]]);
        f.checked(&["install", id, "--version", pin, "--adopt", "--json"]);
        assert_calls(&f, &[]);
        self.assert_version(&f, &link, pin);
        self.assert_version(&f, &standalone, "0.0.9");
        assert_calls(&f, &[&["--version"], &["--version"]]);
    }

    pub(super) fn regular_file_is_not_adoptable(&self) {
        let id = self.id;
        let f = self.fixture();
        let (pin, _) = self.versions();
        self.archive(&f, pin, &[id]);
        let bin = f.bin(id);
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        fs::write(&bin, "foreign").unwrap();
        let report = f.checked(&["install", id, "--json"]);
        assert_eq!(report["preserved_links"], json!([bin]));
        assert!(report.get(format!("{id}_takeover")).is_none());
        self.assert_probe(&f, pin);
        assert!(!f.run(&["install", id, "--adopt"]).status.success());
        assert_calls(&f, &[]);
        assert_eq!(fs::read_to_string(bin).unwrap(), "foreign");
    }
}
