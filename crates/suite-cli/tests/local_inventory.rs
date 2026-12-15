use semver::Version;
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};
use suite_catalog::{
    catalog::Catalog,
    store::{StagedPackage, Store},
};
use tempfile::TempDir;

// Both lookup programs can only reach the fixture. Count invocations before
// parsing arguments, and attempts before connect (a refused port has no log).
const CLIENT: &str = r#"#!/bin/sh
set -eu
echo lookup >> "$HOME/calls"
for arg do
    case "$arg" in
        tool*@latest) id=${arg%@latest} ;;
        https://github.com/example/*/releases/latest)
            id=${arg%/releases/latest}
            id=${id##*/}
            ;;
    esac
done
cache="$HOME/cache/$id"
cached=
if [ -f "$cache" ]; then
    read -r cached < "$cache"
    echo hit >> "$HOME/hits"
fi
echo "$id" >> "$HOME/attempts"
version=$(/usr/bin/curl -q --noproxy '*' -fsS --max-time 5 --proto '=http' \
    -H "If-None-Match: \"$cached\"" "$REGISTRY/$id") || {
    code=$?
    echo "$code" >> "$HOME/failures"
    exit "$code"
}
if [ -n "$version" ]; then
    echo "$version" > "$cache"
else
    version=${cached:?empty reply without cache}
fi
case "$0" in
    */bun) echo "$version" ;;
    */curl) printf '200\nhttps://github.com/example/%s/releases/tag/v%s' "$id" "$version" ;;
esac
"#;

struct Registry {
    addr: SocketAddr,
    server: thread::JoinHandle<()>,
}

impl Registry {
    fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = BufReader::new(&stream).lines();
                if request.next().is_none() {
                    break;
                }
                let mut cached = false;
                for header in request {
                    let header = header.unwrap();
                    if header.is_empty() {
                        break;
                    }
                    cached |= header == "If-None-Match: \"1.5.0\"";
                }
                let response = if cached {
                    "304 Not Modified\r\n\r\n"
                } else {
                    "200 OK\r\nETag: \"1.5.0\"\r\nContent-Length: 5\r\n\r\n1.5.0"
                };
                write!(stream, "HTTP/1.1 {response}").unwrap();
            }
        });
        Self { addr, server }
    }

    fn stop(self) {
        drop(TcpStream::connect(self.addr).unwrap());
        self.server.join().unwrap();
    }
}

struct Fixture {
    root: TempDir,
    _lease: File,
    count: usize,
    addr: SocketAddr,
}

fn executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

impl Fixture {
    fn new(count: usize, addr: SocketAddr) -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().canonicalize().unwrap();
        for dir in ["hub", "bin", "cache", "tmp"] {
            fs::create_dir(home.join(dir)).unwrap();
        }
        for client in ["bun", "curl"] {
            executable(&home.join("bin").join(client), CLIENT);
        }
        let store = Store::new(home.join("suite"));
        let mut text = format!("version = 1\nregistry = \"http://{addr}\"\n");
        for i in 0..13 {
            let id = format!("tool{i}");
            let (kind, source) = if i < 10 {
                ("npm", id.clone())
            } else {
                ("release", format!("example/{id}"))
            };
            text.push_str(&format!(
                r#"[[tools]]
id = "{id}"
kind = "{kind}"
source = "{source}"
binaries = ["{id}"]
"#
            ));
            if i != 12 {
                text.push_str("pin = \"1.0.0\"\n");
            }
            if i == 0 {
                text.push_str("requires = [{ tool = \"tool1\", version = \"^1.0\" }]\n");
            }
        }
        let catalog = Catalog::parse(&text).unwrap();
        for tool in &catalog.tools[..count] {
            let id = &tool.id;
            for major in [1, 2] {
                store
                    .install_staged(tool, &Version::new(major, 0, 0), |dir| {
                        executable(&dir.join(id), "#!/bin/sh\nexit 0\n");
                        Ok(StagedPackage {
                            binaries: [(id.clone(), id.into())].into(),
                            ..StagedPackage::default()
                        })
                    })
                    .unwrap();
            }
            let dir = store.package_dir(id);
            symlink("2.0.0", dir.join("current")).unwrap();
            symlink("1.0.0", dir.join("previous")).unwrap();
        }
        fs::write(store.home().join("catalog.toml"), text).unwrap();
        let leases = store.home().join("leases/tool0/1.0.0");
        fs::create_dir_all(&leases).unwrap();
        let lease = File::create(leases.join(std::process::id().to_string())).unwrap();
        lease.lock().unwrap();
        Self {
            root,
            _lease: lease,
            count,
            addr,
        }
    }

    fn command(&self, local: bool) -> Command {
        let home = self.root.path().canonicalize().unwrap();
        for log in ["calls", "attempts", "failures", "hits"] {
            fs::write(home.join(log), "").unwrap();
        }
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_asuite"));
        cmd.current_dir(&home)
            .env_clear()
            .env("HOME", &home)
            .env("AGENTHUB_HOME", home.join("hub"))
            .env("AGENT_SUITE_HOME", home.join("suite"))
            .env("TMPDIR", home.join("tmp"))
            .env("PATH", home.join("bin"))
            .env("REGISTRY", format!("http://{}", self.addr))
            .arg("list");
        if local {
            cmd.arg("--local");
        }
        cmd
    }

    fn check_requests(&self, local: bool, warm: bool, refused: bool) -> (usize, usize) {
        let log = |name| fs::read_to_string(self.root.path().join(name)).unwrap();
        let lookups = if local { 0 } else { self.count };
        assert_eq!(log("calls").lines().count(), lookups);
        let attempts = log("attempts");
        let mut ids: Vec<_> = attempts.lines().collect();
        ids.sort_unstable();
        let mut expected: Vec<_> = (0..lookups).map(|i| format!("tool{i}")).collect();
        expected.sort_unstable();
        assert_eq!(ids, expected);
        assert_eq!(log("hits").lines().count(), if warm { lookups } else { 0 });
        let failures = log("failures");
        assert_eq!(failures, "7\n".repeat(if refused { lookups } else { 0 }));
        (ids.len(), failures.lines().count())
    }
}

fn assert_parity(mut default: Value, local: Value, count: usize, refused: bool) {
    let tools = default["tools"].as_array_mut().unwrap();
    assert_eq!(tools.len(), 13);
    for (i, tool) in tools.iter_mut().enumerate() {
        if i < count {
            assert_eq!(tool["current"], "2.0.0");
            assert_eq!(tool["previous"], "1.0.0");
            assert_eq!(tool["installed"], json!(["1.0.0", "2.0.0"]));
            assert_eq!(tool["latest"], "2.0.0");
            assert_eq!(tool["held"], !refused);
            assert_eq!(tool["registry_fallback"], refused && i != 12);
            if !refused {
                assert_eq!(tool["target"], "1.5.0");
            } else {
                assert_eq!(tool["target"], tool["pin"]);
            }
        }
        // Normalize only the remote fields. Equality also requires the null
        // fields to be present, including on inactive and unpinned rows.
        tool["latest"] = Value::Null;
        tool["target"] = Value::Null;
        tool["held"] = false.into();
        tool["registry_fallback"] = false.into();
        tool.as_object_mut()
            .unwrap()
            .remove("registry_fallback_cause");
    }
    assert_eq!(local, default);
    assert_eq!(
        local["tools"][0]["live_processes"],
        json!([{
            "id":"tool0","pid":std::process::id(),"version":"1.0.0"
        }])
    );
    assert_eq!(
        local["compatibility"][0]["state"],
        if count == 1 {
            "unknown"
        } else {
            "incompatible"
        }
    );
}

#[test]
fn local_inventory_parity() {
    let registry = Registry::start();
    let fixture = Fixture::new(13, registry.addr);
    let check = |refused: bool| {
        if refused {
            // current_versions skips a file here, while process::roots
            // rejects it. Both modes must report the warning and keep leases.
            fs::write(fixture.root.path().join("suite/pkgs/stray"), "").unwrap();
        }
        let run = |local| {
            let out = fixture.command(local).arg("--json").output().unwrap();
            assert!(out.status.success(), "{:?}", out.stderr);
            assert!(out.stderr.is_empty());
            // The second pass reuses the cached versions from the first pass.
            fixture.check_requests(local, refused, refused);
            serde_json::from_slice::<Value>(&out.stdout).unwrap()
        };
        let default = run(false);
        let local = run(true);
        if refused {
            assert!(
                local["inspection_warning"]
                    .as_str()
                    .unwrap()
                    .contains("invalid package directory")
            );
        }
        assert_parity(default, local, fixture.count, refused);
        let out = fixture.command(true).output().unwrap();
        assert!(out.status.success());
        fixture.check_requests(true, false, refused);
        let text = String::from_utf8(out.stdout).unwrap();
        assert_eq!(text.matches("latest unknown").count(), 13);
        assert!(!text.contains("held (target"));
        assert!(text.contains("incompatible"));
        assert!(text.contains("tool0 1.0.0 PID"));
        if refused {
            assert!(text.contains("Process inspection incomplete"));
        }
    };
    check(false);
    registry.stop();
    check(true);
}

struct Sample {
    elapsed_us: u64,
    peak_bytes: u64,
    inspection_us: u64,
    registry_us: u64,
    attempts: usize,
    failures: usize,
}

// Reap this CLI only. RUSAGE_CHILDREN would retain maxima from earlier runs.
fn wait_for_cli(child: std::process::Child) -> (i32, u64) {
    let pid = child.id() as libc::pid_t;
    let mut status = 0;
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    loop {
        // SAFETY: both outputs are writable and wait4 fills them on success.
        let result = unsafe { libc::wait4(pid, &mut status, 0, usage.as_mut_ptr()) };
        if result == pid {
            break;
        }
        let error = std::io::Error::last_os_error();
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted, "{error}");
    }
    // SAFETY: wait4 returned the requested pid.
    let peak = unsafe { usage.assume_init() }.ru_maxrss as u64;
    let bytes = if cfg!(target_os = "macos") {
        peak
    } else {
        peak * 1024
    };
    (status, bytes)
}

fn measure(fixture: &Fixture, local: bool, warm: bool, refused: bool) -> (Value, Sample) {
    let home = fixture.root.path();
    let cache = home.join("cache");
    if !warm {
        fs::remove_dir_all(&cache).unwrap();
        fs::create_dir(&cache).unwrap();
    }
    assert_eq!(
        fs::read_dir(cache).unwrap().count(),
        if warm { fixture.count } else { 0 }
    );
    let mut cmd = fixture.command(local);
    cmd.arg("--json")
        .env("ASUITE_LIST_PROFILE", "1")
        .stdout(File::create(home.join("out")).unwrap())
        .stderr(File::create(home.join("err")).unwrap());
    let start = Instant::now();
    let (status, peak_bytes) = wait_for_cli(cmd.spawn().unwrap());
    let elapsed_us = start.elapsed().as_micros() as u64;
    let profile = fs::read_to_string(home.join("err")).unwrap();
    assert_eq!(status, 0, "{profile}");
    assert!(peak_bytes > 0);
    let (inspection, registry) = profile
        .trim()
        .strip_prefix("asuite-list-profile ")
        .unwrap()
        .split_once(' ')
        .unwrap();
    let (attempts, failures) = fixture.check_requests(local, warm, refused);
    let sample = Sample {
        elapsed_us,
        peak_bytes,
        inspection_us: inspection.parse().unwrap(),
        registry_us: registry.parse().unwrap(),
        attempts,
        failures,
    };
    assert_eq!(sample.registry_us == 0, local);
    let value = serde_json::from_slice(&fs::read(home.join("out")).unwrap()).unwrap();
    (value, sample)
}

fn summarize(samples: &[Sample]) -> (u64, u64) {
    let percentiles = |field: fn(&Sample) -> u64| {
        let mut values: Vec<_> = samples.iter().map(field).collect();
        values.sort_unstable();
        [50, 95].map(|p| values[(values.len() * p).div_ceil(100) - 1])
    };
    let times = percentiles(|s| s.elapsed_us);
    let peak = samples.iter().map(|s| s.peak_bytes).max().unwrap();
    println!(
        "n={} attempts={} failed={} wall_us={times:?} peak_bytes={peak} inspection_us={:?} registry_us={:?}",
        samples.len(),
        samples.iter().map(|s| s.attempts).sum::<usize>(),
        samples.iter().map(|s| s.failures).sum::<usize>(),
        percentiles(|s| s.inspection_us),
        percentiles(|s| s.registry_us),
    );
    (times[1], peak)
}

#[test]
#[ignore = "480 measured CLI launches plus 48 warmups, run in release mode"]
fn benchmark_local_inventory() {
    const WARMUPS: usize = 3;
    const MEASUREMENTS: usize = 30;
    for count in [1, 13] {
        for warm in [false, true] {
            for refused in [false, true] {
                let registry = Registry::start();
                let fixture = Fixture::new(count, registry.addr);
                if warm {
                    // Seed even the refused cell. Every lookup must revalidate.
                    for i in 0..count {
                        fs::write(
                            fixture.root.path().join(format!("cache/tool{i}")),
                            "1.5.0\n",
                        )
                        .unwrap();
                    }
                }
                let server = if refused {
                    registry.stop();
                    None
                } else {
                    Some(registry)
                };
                let mut default = Vec::new();
                let mut local = Vec::new();
                for pair in 0..WARMUPS + MEASUREMENTS {
                    let run = |local| measure(&fixture, local, warm, refused);
                    let ((baseline, a), (offline, b)) = if pair % 2 == 0 {
                        (run(false), run(true))
                    } else {
                        let first = run(true);
                        (run(false), first)
                    };
                    assert_parity(baseline, offline, count, refused);
                    if pair >= WARMUPS {
                        default.push(a);
                        local.push(b);
                    }
                }
                if let Some(server) = server {
                    server.stop();
                }
                println!("tools={count} warm={warm} refused={refused}");
                print!("list ");
                let (p95, rss) = summarize(&default);
                print!("local ");
                let (local_p95, local_rss) = summarize(&local);
                println!(
                    "p95_target={} rss_target={}",
                    10 * local_p95 <= 7 * p95,
                    10 * local_rss <= 11 * rss
                );
            }
        }
    }
}
