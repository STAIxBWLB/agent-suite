//! `asuite secrets` acceptance tests (#78). Every test uses temporary homes.

use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

const ENV_VALUE: &str = "s3cr3t-fixture-env";
const VALUE_ONE: &str = "s3cr3t-fixture-one";
const VALUE_TWO: &str = "s3cr3t-fixture-two";
const FILE_VALUE: &str = "s3cr3t-fixture-file";
const VALUES: [&str; 4] = [ENV_VALUE, VALUE_ONE, VALUE_TWO, FILE_VALUE];

struct Home {
    _temp: tempfile::TempDir,
    root: PathBuf,
    /// Every output except `get` stdout and the `exec` child's, for the AC2 scan.
    scanned: Vec<(String, Vec<u8>)>,
}

impl Home {
    fn new() -> Self {
        let temp = tempfile::Builder::new()
            .prefix("sec-")
            .tempdir_in("/tmp")
            .unwrap();
        let root = temp.path().to_path_buf();
        for name in ["h", "a", "s"] {
            fs::create_dir(root.join(name)).unwrap();
            fs::set_permissions(root.join(name), fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self {
            _temp: temp,
            root,
            scanned: Vec::new(),
        }
    }

    fn suite(&self) -> PathBuf {
        self.root.join("s")
    }

    fn secrets(&self) -> PathBuf {
        self.suite().join("secrets")
    }

    fn command(&self) -> Command {
        let binary = Path::new(env!("CARGO_BIN_EXE_asuite"));
        let mut command = Command::new(binary);
        let path = format!(
            "{}:{}",
            binary.parent().unwrap().display(),
            std::env::var("PATH").unwrap()
        );
        command
            .env_clear()
            .env("PATH", path)
            .env("HOME", self.root.join("h"))
            .env("AGENTHUB_HOME", self.root.join("a"))
            .env("AGENT_SUITE_HOME", self.suite());
        command
    }

    /// Run `asuite secrets ARGS` with `stdin`; `private` marks stdout that may hold a value.
    fn run(&mut self, args: &[&str], stdin: &[u8], private: bool) -> Output {
        let mut child = self
            .command()
            .arg("secrets")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(stdin).unwrap();
        let output = child.wait_with_output().unwrap();
        let name = args.join(" ");
        if !private {
            self.scanned
                .push((format!("stdout of {name}"), output.stdout.clone()));
        }
        self.scanned
            .push((format!("stderr of {name}"), output.stderr.clone()));
        output
    }

    fn ok(&mut self, args: &[&str], stdin: &[u8]) -> String {
        let output = self.run(args, stdin, false);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            text(&output.stderr)
        );
        text(&output.stdout)
    }

    fn fails(&mut self, args: &[&str]) -> String {
        let output = self.run(args, b"", false);
        assert!(!output.status.success(), "{args:?} succeeded");
        text(&output.stderr)
    }

    fn get(&mut self, args: &[&str]) -> String {
        let output = self.run(args, b"", true);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            text(&output.stderr)
        );
        text(&output.stdout)
    }

    /// AC2: no value in any output, receipt, index or log of this home.
    fn assert_no_leak(&self) {
        let mut sources = self.scanned.clone();
        let mut pending = vec![self.root.clone()];
        while let Some(directory) = pending.pop() {
            for entry in fs::read_dir(&directory).unwrap() {
                let path = entry.unwrap().path();
                let metadata = fs::symlink_metadata(&path).unwrap();
                let relative = path.strip_prefix(self.secrets()).ok();
                if metadata.is_dir() {
                    pending.push(path);
                } else if metadata.is_file()
                    // The value files themselves are the store.
                    && !relative.is_some_and(|relative| {
                        relative.starts_with("store") || relative.starts_with("prev")
                    })
                    && !path.starts_with(self.root.join("tree"))
                {
                    sources.push((path.display().to_string(), fs::read(&path).unwrap()));
                }
            }
        }
        for (source, bytes) in sources {
            let bytes = String::from_utf8_lossy(&bytes);
            for (number, value) in VALUES.iter().enumerate() {
                assert!(
                    !bytes.contains(value),
                    "fixture value {number} leaked into {source}"
                );
            }
        }
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

fn seed(home: &mut Home) {
    home.ok(
        &["set", "services/api.env", "--kind", "env", "--apply"],
        format!("TOKEN={ENV_VALUE}\nOTHER=plain\n").as_bytes(),
    );
    home.ok(
        &[
            "set",
            "io/bot-token",
            "--kind",
            "value",
            "--description",
            "bot",
            "--apply",
        ],
        format!("{VALUE_ONE}\n").as_bytes(),
    );
    home.ok(
        &["set", "keys/deploy.pem", "--kind", "file", "--apply"],
        FILE_VALUE.as_bytes(),
    );
}

#[test]
fn store_commands_follow_the_spec() {
    let mut home = Home::new();
    // A preview writes nothing.
    let preview = home.ok(&["set", "io/bot-token", "--kind", "value"], b"x\n");
    assert!(preview.starts_with("would add io/bot-token"), "{preview}");
    assert!(!home.secrets().exists());
    // A value never comes from an argument.
    home.fails(&["set", "io/bot-token", "--kind", "value", VALUE_ONE]);
    seed(&mut home);

    let listed: serde_json::Value =
        serde_json::from_str(&home.ok(&["list", "--json"], b"")).unwrap();
    let ids = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|row| (row["id"].as_str().unwrap(), row["kind"].as_str().unwrap()))
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        [
            ("io/bot-token", "value"),
            ("keys/deploy.pem", "file"),
            ("services/api.env", "env")
        ]
    );
    let path = home.ok(&["path", "services/api.env"], b"");
    let file = home.secrets().join("store/services/api.env");
    // The suite home resolves to its canonical path (/tmp is a symlink on macOS).
    assert_eq!(Path::new(path.trim_end()), fs::canonicalize(&file).unwrap());
    assert_eq!(mode(&file), 0o600);
    for directory in ["", "store", "store/services"] {
        assert_eq!(mode(&home.secrets().join(directory)), 0o700, "{directory}");
    }
    assert_eq!(
        home.get(&["get", "services/api.env", "--key", "TOKEN"]),
        ENV_VALUE
    );
    assert_eq!(home.get(&["get", "io/bot-token"]), VALUE_ONE);
    home.ok(&["check", "services/api.env", "io/bot-token"], b"");
    home.fails(&["check", "io/bot-token", "io/missing"]);
    home.fails(&["path", "io/missing"]);

    // Replace, then undo swaps the generations both ways.
    home.ok(
        &["set", "io/bot-token", "--kind", "value", "--apply"],
        format!("{VALUE_TWO}\n").as_bytes(),
    );
    assert_eq!(home.get(&["get", "io/bot-token"]), VALUE_TWO);
    home.ok(&["undo", "io/bot-token", "--apply"], b"");
    assert_eq!(home.get(&["get", "io/bot-token"]), VALUE_ONE);
    home.ok(&["undo", "io/bot-token", "--apply"], b"");
    assert_eq!(home.get(&["get", "io/bot-token"]), VALUE_TWO);

    // rm keeps the value as the previous generation.
    home.ok(&["rm", "io/bot-token", "--apply"], b"");
    home.fails(&["get", "io/bot-token"]);
    assert!(!home.ok(&["list"], b"").contains("io/bot-token"));
    home.ok(&["undo", "io/bot-token", "--apply"], b"");
    assert_eq!(home.get(&["get", "io/bot-token"]), VALUE_TWO);
    assert!(
        home.ok(&["list", "--json"], b"")
            .contains("\"description\":\"bot\"")
    );

    // Loose modes and symlinks are refused with the path named.
    let store = home.secrets().join("store");
    fs::set_permissions(&store, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        home.fails(&["get", "io/bot-token"])
            .contains(&store.display().to_string())
    );
    fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
    let secret = store.join("io/bot-token");
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        home.fails(&["get", "io/bot-token"])
            .contains(&secret.display().to_string())
    );
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
    let link = store.join("io/link-token");
    symlink(&secret, &link).unwrap();
    assert!(
        home.fails(&["get", "io/link-token"])
            .contains(&link.display().to_string())
    );
    fs::remove_file(&link).unwrap();
    home.assert_no_leak();
}

#[test]
fn exec_resolves_everything_before_replacing_itself() {
    let mut home = Home::new();
    seed(&mut home);
    let marker = home.root.join("started");
    // One missing reference: nothing starts.
    let output = home.run(
        &[
            "exec",
            "--env",
            "TOKEN=services/api.env#TOKEN",
            "--env",
            "API=io/missing",
            "--",
            "/bin/sh",
            "-c",
            &format!("touch {}", marker.display()),
        ],
        b"",
        false,
    );
    assert!(!output.status.success());
    assert!(!marker.exists());

    let child = home
        .command()
        .args([
            "secrets",
            "exec",
            "--env",
            "TOKEN=services/api.env#TOKEN",
            "--env",
            "API=io/bot-token",
            "--env-file",
            "services/api.env",
            "--",
            "/bin/sh",
            "-c",
            "printf '%s %s %s %s' $$ \"$TOKEN\" \"$API\" \"$OTHER\"",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    home.scanned
        .push(("stderr of exec".into(), output.stderr.clone()));
    // The child kept the asuite PID: asuite replaced itself and no longer exists.
    assert_eq!(
        text(&output.stdout),
        format!("{pid} {ENV_VALUE} {VALUE_ONE} plain")
    );
    home.fails(&["exec", "--env", "K=keys/deploy.pem", "--", "/usr/bin/true"]);
    home.assert_no_leak();
}

fn tree(root: &Path) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
    let mut files = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            let metadata = fs::symlink_metadata(&path).unwrap();
            let bytes = if metadata.file_type().is_symlink() {
                fs::read_link(&path)
                    .unwrap()
                    .into_os_string()
                    .into_encoded_bytes()
            } else if metadata.is_dir() {
                pending.push(path.clone());
                Vec::new()
            } else {
                fs::read(&path).unwrap()
            };
            files.insert(path, (metadata.permissions().mode(), bytes));
        }
    }
    files
}

#[test]
fn import_previews_classifies_and_never_touches_the_source() {
    let mut home = Home::new();
    let source = home.root.join("tree");
    for (path, bytes) in [
        ("services/cloudflare.env", format!("TOKEN={ENV_VALUE}\n")),
        ("io/bot-token", format!("{VALUE_ONE}\n")),
        ("keys/deploy.pem", FILE_VALUE.to_owned()),
        ("scripts/rotate.sh", "#!/bin/sh\n".to_owned()),
        ("logs/run.log", "ran\n".to_owned()),
        ("archive/old.env", "A=1\n".to_owned()),
        ("big/large-token", "x".repeat(1024 * 1024 + 1)),
    ] {
        let path = source.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
    }
    symlink(source.join("io/bot-token"), source.join("io/linked-token")).unwrap();
    let before = tree(&source);
    let tree_arg = source.display().to_string();

    let preview = home.ok(&["import", &tree_arg], b"");
    let rows = preview.lines().collect::<Vec<_>>();
    assert_eq!(
        rows,
        [
            "skip  archive/old.env  under an archive directory",
            "skip  big/large-token  larger than 1 MiB",
            "take  io/bot-token  ->  io/bot-token (value)",
            "skip  io/linked-token  symlink",
            "take  keys/deploy.pem  ->  keys/deploy.pem (file)",
            "skip  logs/run.log  not classifiable as a credential",
            "skip  scripts/rotate.sh  not classifiable as a credential",
            "take  services/cloudflare.env  ->  services/cloudflare.env (env)",
            "preview only; rerun with --apply to copy the taken files",
        ]
    );
    assert!(!home.secrets().exists());
    // --take and --skip override the classification.
    let forced = home.ok(
        &[
            "import",
            &tree_arg,
            "--take",
            "logs/*.log",
            "--skip",
            "keys/**",
        ],
        b"",
    );
    assert!(
        forced.contains("take  logs/run.log  ->  logs/run.log (file)"),
        "{forced}"
    );
    assert!(
        forced.contains("skip  keys/deploy.pem  matched --skip"),
        "{forced}"
    );

    home.ok(&["import", &tree_arg, "--apply"], b"");
    assert_eq!(home.get(&["get", "io/bot-token"]), VALUE_ONE);
    assert_eq!(
        home.get(&["get", "services/cloudflare.env", "--key", "TOKEN"]),
        ENV_VALUE
    );
    let listed = home.ok(&["list", "--json"], b"");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&listed)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(tree(&source), before, "import changed its source");
    home.assert_no_leak();
}

fn store_files(home: &Home) -> BTreeMap<PathBuf, Vec<u8>> {
    tree(&home.secrets().join("store"))
        .into_iter()
        .map(|(path, (_, bytes))| {
            (
                path.strip_prefix(home.secrets()).unwrap().to_path_buf(),
                bytes,
            )
        })
        .collect()
}

#[test]
#[allow(deprecated)] // X25519 is what the spec requires; see suite-secrets bundle.rs.
fn export_and_restore_round_trip_byte_for_byte() {
    use age::secrecy::ExposeSecret;
    let mut source = Home::new();
    seed(&mut source);
    let identity = age::x25519::Identity::generate();
    let recipient = identity.to_public().to_string();
    let identity_file = source.root.join("identity.txt");
    fs::write(
        &identity_file,
        format!("# test\n{}\n", identity.to_string().expose_secret()),
    )
    .unwrap();
    fs::set_permissions(&identity_file, fs::Permissions::from_mode(0o600)).unwrap();
    let bundle = source.root.join("bundle.age");
    let identity_arg = identity_file.display().to_string();
    let bundle_arg = bundle.display().to_string();
    let export = [
        "export",
        "--to",
        &bundle_arg,
        "--recipient",
        &recipient,
        "--identity",
        &identity_arg,
    ];
    let preview = source.ok(&export, b"");
    assert!(preview.contains("would export 3 secrets"), "{preview}");
    assert!(!bundle.exists());
    let exported = source.ok(&[&export[..], &["--apply"]].concat(), b"");
    assert!(
        exported.contains("exported 3 secrets") && exported.contains("verified"),
        "{exported}"
    );
    assert_eq!(mode(&bundle), 0o600);
    source.fails(&[
        "export",
        "--to",
        &bundle_arg,
        "--recipient",
        "not-a-recipient",
    ]);

    let mut target = Home::new();
    let preview = target.ok(&["restore", &bundle_arg, "--identity", &identity_arg], b"");
    assert_eq!(preview.matches("added").count(), 3, "{preview}");
    assert!(!target.secrets().exists());
    target.ok(
        &[
            "restore",
            &bundle_arg,
            "--identity",
            &identity_arg,
            "--apply",
        ],
        b"",
    );
    assert_eq!(store_files(&target), store_files(&source));
    assert_eq!(
        fs::read(target.secrets().join("index.toml")).unwrap(),
        fs::read(source.secrets().join("index.toml")).unwrap()
    );

    // An id the bundle lacks stays; a second restore changes nothing else.
    target.ok(
        &["set", "only/here", "--kind", "value", "--apply"],
        b"local\n",
    );
    let again = target.ok(
        &[
            "restore",
            &bundle_arg,
            "--identity",
            &identity_arg,
            "--apply",
        ],
        b"",
    );
    assert_eq!(again.matches("unchanged").count(), 3, "{again}");
    target.ok(&["check", "only/here"], b"");

    // Empty and truncated bundles fail without writing.
    let mut fresh = Home::new();
    let empty = fresh.root.join("empty.age");
    fs::write(&empty, b"").unwrap();
    let bytes = fs::read(&bundle).unwrap();
    let truncated = fresh.root.join("truncated.age");
    fs::write(&truncated, &bytes[..bytes.len() - 20]).unwrap();
    for file in [&empty, &truncated] {
        fresh.fails(&[
            "restore",
            &file.display().to_string(),
            "--identity",
            &identity_arg,
            "--apply",
        ]);
    }
    assert!(!fresh.secrets().exists());
    for home in [&source, &target, &fresh] {
        home.assert_no_leak();
    }
}

#[test]
fn doctor_reports_each_problem_with_a_runnable_repair() {
    let mut home = Home::new();
    seed(&mut home);
    home.ok(
        &[
            "set",
            "io/old-token",
            "--kind",
            "value",
            "--expires",
            "2000-01-01",
            "--apply",
        ],
        format!("{VALUE_TWO}\n").as_bytes(),
    );
    let store = home.secrets().join("store");
    fs::set_permissions(
        store.join("keys/deploy.pem"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let stray = store.join("io/stray-token");
    fs::write(&stray, VALUE_ONE).unwrap();
    fs::set_permissions(&stray, fs::Permissions::from_mode(0o600)).unwrap();

    let output = home.command().args(["doctor", "--json"]).output().unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    home.scanned.push((
        "doctor --json".into(),
        [&output.stdout[..], &output.stderr].concat(),
    ));
    let doctor: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let findings = doctor["secrets"]["findings"].as_array().unwrap().clone();
    let codes = findings
        .iter()
        .map(|finding| finding["code"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        codes,
        ["secret-unindexed", "secrets-mode", "secret-expired"],
        "{doctor}"
    );
    let human = home.command().arg("status").output().unwrap();
    home.scanned
        .push(("status".into(), [&human.stdout[..], &human.stderr].concat()));
    assert!(
        text(&human.stdout).contains("Secrets  4 entries  3 findings"),
        "{}",
        text(&human.stdout)
    );

    // Each repair runs as printed (the expired one reads its new value on stdin).
    for finding in &findings {
        let repair = finding["repair"].as_str().unwrap();
        let mut shell = Command::new("/bin/sh");
        shell
            .arg("-c")
            .arg(repair)
            .envs(
                home.command()
                    .get_envs()
                    .filter_map(|(key, value)| Some((key, value?))),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = shell.spawn().unwrap();
        child.stdin.take().unwrap().write_all(b"renewed\n").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{repair}: {}",
            text(&output.stderr)
        );
        home.scanned
            .push((repair.to_owned(), [output.stdout, output.stderr].concat()));
    }
    let after = home.ok(&["doctor", "--json"], b"");
    let after: serde_json::Value = serde_json::from_str(&after).unwrap();
    assert_eq!(after["findings"], serde_json::json!([]), "{after}");
    home.assert_no_leak();
}

#[test]
#[allow(deprecated)] // X25519 is what the spec requires; see suite-secrets bundle.rs.
fn unsafe_trees_overlaps_and_bad_indexes_are_refused_before_writing() {
    use age::secrecy::ExposeSecret;
    let mut home = Home::new();
    seed(&mut home);
    let secrets = home.secrets();
    let store = secrets.join("store");
    let pem = store.join("keys/deploy.pem");

    // A pasted private identity is never echoed.
    let identity = age::x25519::Identity::generate();
    let private = identity.to_string().expose_secret().to_owned();
    let bundle = home.root.join("b.age").display().to_string();
    let error = home.fails(&["export", "--to", &bundle, "--recipient", &private]);
    assert!(
        error.contains("--recipient 1 is not") && !error.contains(&private),
        "{error}"
    );

    // Export never writes into the store, aliases included.
    let recipient = identity.to_public().to_string();
    fs::create_dir(home.root.join("tree")).unwrap();
    symlink(&store, home.root.join("tree/alias")).unwrap();
    for target in [pem.clone(), home.root.join("tree/alias/keys/deploy.pem")] {
        let target = target.display().to_string();
        let error = home.fails(&["export", "--to", &target, "--recipient", &recipient]);
        assert!(error.contains("inside the secrets store"), "{error}");
    }
    assert_eq!(fs::read(&pem).unwrap(), FILE_VALUE.as_bytes());

    // Import never reads from a tree that holds or lies in the store.
    for source in [
        secrets.clone(),
        home.root.join("tree/alias/keys"),
        home.suite(),
    ] {
        let source = source.display().to_string();
        let error = home.fails(&["import", &source, "--apply"]);
        assert!(error.contains("overlaps the secrets store"), "{error}");
    }

    // A bad previous index refuses a replacement before the live file moves.
    let prev_index = secrets.join("prev.toml");
    fs::write(&prev_index, "not toml [").unwrap();
    fs::set_permissions(&prev_index, fs::Permissions::from_mode(0o600)).unwrap();
    let output = home.run(
        &["set", "io/bot-token", "--kind", "value", "--apply"],
        b"replacement\n",
        false,
    );
    assert!(
        !output.status.success() && text(&output.stderr).contains("prev.toml"),
        "{}",
        text(&output.stderr)
    );
    home.fails(&["rm", "io/bot-token", "--apply"]);
    assert_eq!(home.get(&["get", "io/bot-token"]), VALUE_ONE);
    fs::remove_file(&prev_index).unwrap();

    // list refuses a loose secret like get does.
    fs::set_permissions(&pem, fs::Permissions::from_mode(0o644)).unwrap();
    let error = home.fails(&["list"]);
    assert!(error.contains("group or world accessible"), "{error}");
    fs::set_permissions(&pem, fs::Permissions::from_mode(0o600)).unwrap();

    // An unsafe empty directory is reported and blocks export.
    let loose = store.join("loose");
    fs::create_dir(&loose).unwrap();
    fs::set_permissions(&loose, fs::Permissions::from_mode(0o755)).unwrap();
    let doctor = home.ok(&["doctor", "--json"], b"");
    let doctor: serde_json::Value = serde_json::from_str(&doctor).unwrap();
    assert_eq!(doctor["findings"][0]["code"], "secrets-mode", "{doctor}");
    let error = home.fails(&["export", "--to", &bundle, "--recipient", &recipient]);
    assert!(error.contains("group or world accessible"), "{error}");
    assert!(!home.root.join("b.age").exists());
    home.assert_no_leak();
}

#[test]
#[allow(deprecated)] // X25519 is what the spec requires; see suite-secrets bundle.rs.
fn writes_check_every_destination_and_fresh_homes_work() {
    use age::secrecy::ExposeSecret;
    // A suite home that does not exist yet is created on the first write.
    let mut home = Home::new();
    fs::remove_dir(home.suite()).unwrap();
    seed(&mut home);
    let store = home.secrets().join("store");

    // An import whose later id collides refuses before replacing anything.
    let tree = home.root.join("tree");
    fs::create_dir_all(tree.join("services")).unwrap();
    fs::create_dir_all(tree.join("io/bot-token")).unwrap();
    fs::write(tree.join("services/api.env"), "TOKEN=replaced\n").unwrap();
    fs::write(tree.join("io/bot-token/api.env"), "TOKEN=other\n").unwrap();
    let source = tree.display().to_string();
    // The preview already skips a row the store would refuse; --apply takes
    // exactly the rows the preview took.
    let preview = home.ok(&["import", &source], b"");
    assert!(
        preview.contains("would sit under the secret io/bot-token"),
        "{preview}"
    );
    home.ok(&["import", &source, "--apply"], b"");
    assert_eq!(
        home.get(&["get", "services/api.env", "--key", "TOKEN"]),
        "replaced"
    );
    assert!(!store.join("io/bot-token/api.env").exists());

    // Both indexes are staged before a value is published: a read-only
    // secrets/ root refuses a new id without leaving its file behind.
    fs::set_permissions(home.secrets(), fs::Permissions::from_mode(0o500)).unwrap();
    let output = home.run(
        &["set", "io/new-token", "--kind", "value", "--apply"],
        b"v\n",
        false,
    );
    fs::set_permissions(home.secrets(), fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!output.status.success());
    assert!(!store.join("io/new-token").exists());

    // A loose index is a doctor finding, not a failed report.
    let index = home.secrets().join("index.toml");
    fs::set_permissions(&index, fs::Permissions::from_mode(0o644)).unwrap();
    let doctor = home.ok(&["doctor", "--json"], b"");
    let doctor: serde_json::Value = serde_json::from_str(&doctor).unwrap();
    assert_eq!(doctor["findings"][0]["code"], "secrets-mode", "{doctor}");
    fs::set_permissions(&index, fs::Permissions::from_mode(0o600)).unwrap();

    // An id whose last segment is 255 bytes fits on disk, so it can be written.
    let long = format!("long/{}", "x".repeat(255));
    home.ok(&["set", &long, "--kind", "value", "--apply"], b"long\n");
    assert_eq!(home.get(&["get", &long]), "long");

    // A live directory that refuses the removal fails rm before prev/ changes.
    for value in [VALUE_ONE, VALUE_TWO] {
        home.ok(
            &["set", "io/rm-token", "--kind", "value", "--apply"],
            format!("{value}\n").as_bytes(),
        );
    }
    let previous = home.secrets().join("prev/io/rm-token");
    let kept = fs::read(&previous).unwrap();
    fs::set_permissions(store.join("io"), fs::Permissions::from_mode(0o500)).unwrap();
    let output = home.run(&["rm", "io/rm-token", "--apply"], b"", false);
    fs::set_permissions(store.join("io"), fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!output.status.success());
    assert_eq!(fs::read(&previous).unwrap(), kept);
    assert_eq!(home.get(&["get", "io/rm-token"]), VALUE_TWO);

    // An indexed id whose path became a directory: doctor's repair drops only
    // the index entry and keeps the secrets below it.
    home.ok(
        &["set", "io/shadow", "--kind", "value", "--apply"],
        b"old\n",
    );
    fs::remove_file(store.join("io/shadow")).unwrap();
    fs::create_dir(store.join("io/shadow")).unwrap();
    fs::set_permissions(store.join("io/shadow"), fs::Permissions::from_mode(0o700)).unwrap();
    home.ok(
        &["set", "io/shadow/inner", "--kind", "value", "--apply"],
        b"inner\n",
    );
    let doctor = home.ok(&["doctor", "--json"], b"");
    let doctor: serde_json::Value = serde_json::from_str(&doctor).unwrap();
    let repair = doctor["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|finding| finding["subject"] == "io/shadow")
        .unwrap()["repair"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(repair, "asuite secrets rm io/shadow --apply");
    home.ok(&["rm", "io/shadow", "--apply"], b"");
    assert_eq!(home.get(&["get", "io/shadow/inner"]), "inner");

    // Every value is staged before any live value changes: a later target in
    // an owner-only read-only directory leaves earlier ones untouched.
    home.ok(&["set", "zz/a.env", "--kind", "env", "--apply"], b"A=1\n");
    fs::set_permissions(store.join("zz"), fs::Permissions::from_mode(0o500)).unwrap();
    let staged = home.root.join("tree-staged");
    fs::create_dir_all(staged.join("services")).unwrap();
    fs::create_dir_all(staged.join("zz")).unwrap();
    fs::write(staged.join("services/api.env"), "TOKEN=again\n").unwrap();
    fs::write(staged.join("zz/b.env"), "B=1\n").unwrap();
    home.fails(&["import", &staged.display().to_string(), "--apply"]);
    fs::set_permissions(store.join("zz"), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        home.get(&["get", "services/api.env", "--key", "TOKEN"]),
        "replaced"
    );
    assert!(!store.join("zz/b.env").exists());

    // Export never replaces the identity it verifies with.
    let identity = age::x25519::Identity::generate();
    let identity_file = home.root.join("identity.txt");
    let private = format!("{}\n", identity.to_string().expose_secret());
    fs::write(&identity_file, &private).unwrap();
    fs::set_permissions(&identity_file, fs::Permissions::from_mode(0o600)).unwrap();
    let identity_arg = identity_file.display().to_string();
    let recipient = identity.to_public().to_string();
    let error = home.fails(&[
        "export",
        "--to",
        &identity_arg,
        "--recipient",
        &recipient,
        "--identity",
        &identity_arg,
    ]);
    assert!(error.contains("names the --identity file"), "{error}");
    assert_eq!(fs::read_to_string(&identity_file).unwrap(), private);
    // Another name for the same file (as on a case-insensitive volume) too.
    let other_name = home.root.join("identity-link.txt");
    fs::hard_link(&identity_file, &other_name).unwrap();
    let other_name = other_name.display().to_string();
    let error = home.fails(&[
        "export",
        "--to",
        &other_name,
        "--recipient",
        &recipient,
        "--identity",
        &identity_arg,
        "--apply",
    ]);
    assert!(error.contains("names the --identity file"), "{error}");
    assert_eq!(fs::read_to_string(&identity_file).unwrap(), private);

    // A receipt that cannot be appended refuses a write before anything moves.
    let receipts = home.secrets().join("receipts.jsonl");
    fs::set_permissions(&receipts, fs::Permissions::from_mode(0o400)).unwrap();
    let output = home.run(
        &["set", "io/bot-token", "--kind", "value", "--apply"],
        b"replacement\n",
        false,
    );
    assert!(
        !output.status.success() && text(&output.stderr).contains("receipts.jsonl"),
        "{}",
        text(&output.stderr)
    );
    assert_eq!(home.get(&["get", "io/bot-token"]), VALUE_ONE);
    fs::set_permissions(&receipts, fs::Permissions::from_mode(0o600)).unwrap();

    // A value pasted into --expires is not echoed either.
    home.fails(&["set", "io/x", "--kind", "value", "--expires", VALUE_TWO]);

    // An id under another taken id is skipped in the preview, not refused at --apply.
    let nested = home.root.join("tree-nested");
    fs::create_dir_all(nested.join("creds/api-token")).unwrap();
    fs::write(nested.join("creds/api token"), "x\n").unwrap();
    fs::write(nested.join("creds/api-token/x.env"), "A=1\n").unwrap();
    let preview = home.ok(&["import", &nested.display().to_string()], b"");
    assert!(
        preview.contains("would sit under the taken id creds/api-token"),
        "{preview}"
    );

    // An export whose receipt cannot be written leaves the old bundle alone.
    let receipts = home.secrets().join("receipts.jsonl");
    let kept = fs::read(&receipts).unwrap();
    fs::remove_file(&receipts).unwrap();
    fs::create_dir(&receipts).unwrap();
    let bundle = home.root.join("kept.age");
    fs::write(&bundle, "old bundle").unwrap();
    let bundle_arg = bundle.display().to_string();
    home.fails(&[
        "export",
        "--to",
        &bundle_arg,
        "--recipient",
        &recipient,
        "--apply",
    ]);
    assert_eq!(fs::read_to_string(&bundle).unwrap(), "old bundle");
    fs::remove_dir(&receipts).unwrap();
    fs::write(&receipts, kept).unwrap();
    fs::set_permissions(&receipts, fs::Permissions::from_mode(0o600)).unwrap();

    // A value pasted as a variable name is not echoed (the output scan covers stderr).
    home.fails(&["get", "services/api.env", "--key", VALUE_TWO]);

    // A FIFO at a secret path is not a regular file.
    let status = Command::new("mkfifo")
        .arg(store.join("io/fifo-token"))
        .status()
        .unwrap();
    assert!(status.success());
    let error = home.fails(&["path", "io/fifo-token"]);
    assert!(error.contains("is not a regular file"), "{error}");
    fs::remove_file(store.join("io/fifo-token")).unwrap();

    // An export path that is a symlink is refused, whatever it points at.
    let link = home.root.join("link.age");
    symlink(home.root.join("elsewhere.age"), &link).unwrap();
    let link = link.display().to_string();
    let error = home.fails(&[
        "export",
        "--to",
        &link,
        "--recipient",
        &recipient,
        "--apply",
    ]);
    assert!(error.contains("is a symlink"), "{error}");

    // A malformed index is reported by line, never by its text.
    let index = home.secrets().join("index.toml");
    let saved = fs::read(&index).unwrap();
    fs::write(
        &index,
        format!("{saved}\nbroken = {VALUE_TWO}\n", saved = text(&saved)),
    )
    .unwrap();
    let error = home.fails(&["list"]);
    assert!(error.contains("invalid index at line"), "{error}");
    fs::write(&index, saved).unwrap();

    // check answers with its exit status alone.
    let output = home.run(&["check", "io/bot-token", "io/absent"], b"", false);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty() && output.stderr.is_empty());

    // A value pasted into --kind is not echoed (the output scan covers stderr).
    home.fails(&["set", "io/x", "--kind", VALUE_TWO]);

    // An empty index still refuses a symlinked store.
    let mut empty = Home::new();
    fs::create_dir(empty.secrets()).unwrap();
    fs::set_permissions(empty.secrets(), fs::Permissions::from_mode(0o700)).unwrap();
    symlink(&store, empty.secrets().join("store")).unwrap();
    let error = empty.fails(&["list"]);
    assert!(error.contains("is a symlink"), "{error}");
    let error = empty.fails(&["import", &source]);
    assert!(error.contains("is a symlink"), "{error}");
    home.assert_no_leak();
    empty.assert_no_leak();
}

#[test]
fn import_refuses_unsafe_destinations_before_any_write() {
    let mut home = Home::new();
    seed(&mut home);
    let source = home.root.join("tree");
    fs::create_dir_all(source.join("zz")).unwrap();
    fs::write(source.join("a.env"), "TOKEN=new\n").unwrap();
    fs::write(source.join("zz/token.env"), "TOKEN=other\n").unwrap();
    let outside = home.root.join("outside");
    fs::create_dir(&outside).unwrap();
    let destination = home.secrets().join("store/zz");
    let source_arg = source.to_str().unwrap();
    for loose in [false, true] {
        let reason = if loose {
            fs::remove_file(&destination).unwrap();
            fs::create_dir(&destination).unwrap();
            fs::set_permissions(&destination, fs::Permissions::from_mode(0o755)).unwrap();
            "group or world accessible"
        } else {
            symlink(&outside, &destination).unwrap();
            "is a symlink"
        };
        let before = tree(&home.secrets());
        let source_before = tree(&source);
        let preview = home.fails(&["import", source_arg]);
        assert!(preview.contains(reason));
        let applied = home.fails(&["import", source_arg, "--apply"]);
        assert!(applied.contains(reason));
        assert_eq!(tree(&home.secrets()), before);
        assert_eq!(tree(&source), source_before);
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
    }
    home.assert_no_leak();
}

#[test]
fn wrong_type_doctor_repair_quarantines_without_overwriting_a_secret() {
    use std::os::unix::net::UnixListener;

    let mut home = Home::new();
    home.ok(
        &["set", "wrong.aside", "--kind", "value", "--apply"],
        VALUE_ONE.as_bytes(),
    );
    let store = home.secrets().join("store");
    let wrong = store.join("wrong.env");
    let _socket = UnixListener::bind(&wrong).unwrap();
    let report: serde_json::Value =
        serde_json::from_str(&home.ok(&["doctor", "--json"], b"")).unwrap();
    let finding = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|finding| finding["code"] == "secrets-type")
        .unwrap();
    let repair = finding["repair"].as_str().unwrap();
    assert!(repair.contains("mv -n "));
    let output = Command::new("/bin/sh")
        .env_clear()
        .env("HOME", home.root.join("h"))
        .env("AGENTHUB_HOME", home.root.join("a"))
        .env("AGENT_SUITE_HOME", home.suite())
        .env("PATH", "/usr/bin:/bin")
        .args(["-c", repair])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    assert!(!wrong.exists());
    assert_eq!(home.get(&["get", "wrong.aside"]), VALUE_ONE);
    let quarantine = fs::read_dir(home.suite())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".secrets-quarantine.")
        })
        .unwrap();
    assert_eq!(mode(&quarantine), 0o700);
    assert!(quarantine.join("item").exists());
    home.assert_no_leak();
}

#[test]
fn doctor_reports_abandoned_generation_without_removing_it() {
    let mut home = Home::new();
    seed(&mut home);
    let leftover = home.secrets().join(".generation-123-4");
    fs::create_dir(&leftover).unwrap();
    fs::set_permissions(&leftover, fs::Permissions::from_mode(0o700)).unwrap();

    let output = home.ok(&["doctor", "--json"], b"");
    let report: serde_json::Value = serde_json::from_str(&output).unwrap();
    let row = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|finding| finding["code"] == "secrets-generation-leftover")
        .unwrap();
    let leftover = fs::canonicalize(leftover).unwrap();
    assert_eq!(row["subject"], leftover.to_str().unwrap());
    assert_eq!(row["repair"], format!("rm -r -- '{}'", leftover.display()));
    assert!(leftover.is_dir());
    assert_eq!(report["recovered"], false);
    home.assert_no_leak();
}

fn seed_pending_receipt(home: &Home) -> PathBuf {
    use serde_json::json;

    let pending = home.secrets().join(".pending-write");
    fs::create_dir(&pending).unwrap();
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o700)).unwrap();

    // Interrupt after publishing the only remaining destination.
    fs::hard_link(home.secrets().join("receipts.jsonl"), pending.join("0")).unwrap();
    let intent = pending.join("intent.json");
    fs::write(
        &intent,
        json!({
            "generation": ".generation-123-4",
            "entries": [{"target": "receipts.jsonl", "staged": 0}]
        })
        .to_string(),
    )
    .unwrap();
    fs::set_permissions(intent, fs::Permissions::from_mode(0o600)).unwrap();
    pending
}

#[test]
fn doctor_preserves_recovery_notice_when_the_index_is_malformed() {
    let mut home = Home::new();
    seed(&mut home);
    let pending = seed_pending_receipt(&home);
    fs::write(home.secrets().join("index.toml"), "[").unwrap();

    let output = home.ok(&["doctor", "--json"], b"");
    let report: serde_json::Value = serde_json::from_str(&output).unwrap();
    assert_eq!(report["recovered"], true);
    let finding = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["code"] == "secrets-unreadable")
        .unwrap();
    assert!(
        finding["detail"]
            .as_str()
            .unwrap()
            .contains("invalid index")
    );
    assert_eq!(finding["repair"], "asuite secrets doctor");
    assert!(!pending.exists());
    home.fails(&["doctor", "--json"]);
    home.assert_no_leak();
}

#[test]
fn status_and_doctor_show_when_they_complete_a_pending_write() {
    use serde_json::Value;

    for command in ["status", "doctor"] {
        let mut home = Home::new();
        seed(&mut home);
        for json_output in [false, true] {
            let pending = seed_pending_receipt(&home);

            let mut args = vec![command];
            if json_output {
                args.push("--json");
            }
            let out = home.command().args(args).output().unwrap();
            assert!(out.status.success(), "{}", text(&out.stderr));
            if json_output {
                let report: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(report["secrets"]["recovered"], true);
            } else {
                assert!(text(&out.stdout).contains("Completed a pending secrets write."));
            }
            assert!(!pending.exists());
            home.scanned.push(("diagnostics".into(), out.stdout));
            home.scanned.push(("diagnostics stderr".into(), out.stderr));
        }
        home.assert_no_leak();
    }
}

#[test]
fn doctor_reports_leftovers_alongside_other_findings_only_under_a_safe_root() {
    for (unsafe_path, expected) in [
        ("store", "secrets-mode"),
        ("prev.toml", "secrets-mode"),
        (".pending-write", "secrets-recovery"),
        ("", "secrets-mode"),
    ] {
        let mut home = Home::new();
        seed(&mut home);
        let leftover = home.secrets().join(".generation-123-4");
        fs::create_dir(&leftover).unwrap();
        fs::set_permissions(&leftover, fs::Permissions::from_mode(0o700)).unwrap();
        let problem = home.secrets().join(unsafe_path);
        match unsafe_path {
            "prev.toml" => {
                fs::write(&problem, "").unwrap();
                fs::set_permissions(&problem, fs::Permissions::from_mode(0o644)).unwrap();
            }
            ".pending-write" => {
                fs::create_dir(&problem).unwrap();
                fs::set_permissions(&problem, fs::Permissions::from_mode(0o700)).unwrap();
            }
            _ => fs::set_permissions(&problem, fs::Permissions::from_mode(0o755)).unwrap(),
        }
        let report: serde_json::Value =
            serde_json::from_str(&home.ok(&["doctor", "--json"], b"")).unwrap();
        let findings = report["findings"].as_array().unwrap();
        assert!(
            findings.iter().any(|row| row["code"] == expected),
            "{unsafe_path}: {report}"
        );
        assert_eq!(
            findings
                .iter()
                .any(|row| row["code"] == "secrets-generation-leftover"),
            !unsafe_path.is_empty(),
            "{unsafe_path}: {report}"
        );
        assert!(leftover.is_dir());
        home.assert_no_leak();
    }
}

#[path = "secrets/overflow.rs"]
mod overflow;
