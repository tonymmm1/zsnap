use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::tempdir;
use zsnap::config::Config;
use zsnap::lock::RunLock;

#[test]
fn plans_and_executes_against_fake_zfs_tools() {
    let directory = tempdir().unwrap();
    let zfs = directory.path().join("zfs");
    let zpool = directory.path().join("zpool");
    let calls = directory.path().join("calls.log");
    let lock = directory.path().join("zsnap.lock");
    let cache = directory.path().join("zsnap.cache");
    let config = directory.path().join("zsnap.toml");

    write_executable(
        &zfs,
        &format!(
            r#"#!/bin/sh
case "$1" in
  list)
    case "$*" in
      *filesystem,volume*)
        printf 'tank\t-\ntank/data\t-\nbackup\t-\nbackup/data\t-\n'
        ;;
      *snapshot*)
        :
        ;;
    esac
    ;;
  snapshot|destroy)
    printf '%s\n' "$*" >> '{}'
    ;;
  *)
    exit 64
    ;;
esac
"#,
            calls.display()
        ),
    );
    write_executable(
        &zpool,
        "#!/bin/sh\nprintf 'tank\\t80%%\\nbackup\\t50%%\\n'\n",
    );
    fs::write(
        &config,
        format!(
            r#"version = 1

[settings]
zfs_command = "{}"
zpool_command = "{}"
lock_file = "{}"
cache_file = "{}"
max_parallel_pools = 0

[template_test]
autosnap = true
autoprune = true
frequently = 0
hourly = 1
daily = 0
weekly = 0
monthly = 0
yearly = 0

[tank/data]
use_templates = [test]

[backup/data]
use_templates = [test]
"#,
            zfs.display(),
            zpool.display(),
            lock.display(),
            cache.display()
        ),
    )
    .unwrap();

    let plan = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args(["--config", config.to_str().unwrap(), "--json", "plan"])
        .output()
        .unwrap();
    assert!(
        plan.status.success(),
        "{}",
        String::from_utf8_lossy(&plan.stderr)
    );
    let plan: Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(plan["snapshots"].as_array().unwrap().len(), 2);
    assert_eq!(plan["prunes"].as_array().unwrap().len(), 0);

    let dry_run = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args([
            "--config",
            config.to_str().unwrap(),
            "--json",
            "--verbose",
            "run",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(
        dry_run.status.success(),
        "{}",
        String::from_utf8_lossy(&dry_run.stderr)
    );
    let dry_run_report: Value = serde_json::from_slice(&dry_run.stdout).unwrap();
    let dry_run_logs = dry_run_report["logs"].as_array().unwrap();
    assert!(dry_run_logs.iter().any(|line| {
        line.as_str()
            .is_some_and(|line| line.starts_with("[tank] timing:"))
    }));
    assert!(dry_run_logs.iter().any(|line| {
        line.as_str()
            .is_some_and(|line| line.starts_with("[overall] timing: core run "))
    }));
    assert!(
        !calls.exists(),
        "dry-run unexpectedly invoked a mutating fake-ZFS command"
    );

    let run = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args(["--config", config.to_str().unwrap(), "--json", "run"])
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let report: Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(report["snapshots_created"], 2);
    assert_eq!(calls_for(&calls, "snapshot"), 2); // One batched call per independent pool.
    assert!(cache.exists(), "successful run did not update status cache");

    let status = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args(["--config", config.to_str().unwrap(), "--json", "status"])
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["source"], "cache");
    assert_eq!(status["status"]["totals"]["pools"], 2);
    assert_eq!(status["status"]["totals"]["datasets"], 4);
    assert_eq!(status["status"]["totals"]["snapshots"], 2);
    assert_eq!(status["status"]["totals"]["managed_snapshots"], 2);

    let info = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args(["--config", config.to_str().unwrap(), "info", "-v"])
        .output()
        .unwrap();
    assert!(
        info.status.success(),
        "{}",
        String::from_utf8_lossy(&info.stderr)
    );
    let info = String::from_utf8_lossy(&info.stdout);
    assert!(info.contains("zpools: 2 (backup, tank)"), "{info}");
    assert!(info.contains("pool details:"), "{info}");
    assert!(info.contains("dataset details:"), "{info}");
}

#[test]
fn distributed_example_is_inert_until_a_dataset_is_uncommented() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let raw = fs::read_to_string(root.join("config.example.toml")).unwrap();
    let config = Config::parse(&raw).unwrap();
    assert!(config.datasets.is_empty());

    let output = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args([
            "--config",
            root.join("config.example.toml").to_str().unwrap(),
            "check",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("at least one dataset"));
}

#[test]
fn installed_starter_configuration_never_assumes_a_dataset() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let raw = fs::read_to_string(root.join("contrib/zsnap.toml.example")).unwrap();
    let config = Config::parse(&raw).unwrap();
    assert!(config.datasets.is_empty());
    assert!(
        config
            .validate()
            .unwrap_err()
            .to_string()
            .contains("at least one dataset")
    );
}

#[test]
fn status_refreshes_atomically_then_reads_without_querying_zfs() {
    let directory = tempdir().unwrap();
    let zfs = directory.path().join("zfs");
    let zpool = directory.path().join("zpool");
    let config = directory.path().join("zsnap.toml");
    let cache = directory.path().join("zsnap.cache");
    let lock = directory.path().join("zsnap.lock");

    write_executable(
        &zfs,
        r#"#!/bin/sh
case "$*" in
  *filesystem,volume*) printf 'tank\t-\ntank/data\t-\ntank/data/vm\t-\n' ;;
  *snapshot*) printf 'tank/data@autosnap_hourly\t100\tyes\t0\t-\t13\ntank/data@manual\t90\t-\t0\t-\t12\n' ;;
  *) exit 64 ;;
esac
"#,
    );
    write_executable(&zpool, "#!/bin/sh\nprintf 'tank\\t63%%\\n'\n");
    fs::write(
        &config,
        format!(
            r#"version = 1
[settings]
zfs_command = "{}"
zpool_command = "{}"
lock_file = "{}"
cache_file = "{}"
[tank]
recursive = true
"#,
            zfs.display(),
            zpool.display(),
            lock.display(),
            cache.display()
        ),
    )
    .unwrap();

    // A refresh only reads ZFS, so it must not contend with the run lock.
    let run_lock = RunLock::acquire(&lock).unwrap();
    let refreshed = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args([
            "--config",
            config.to_str().unwrap(),
            "--json",
            "status",
            "--refresh",
        ])
        .output()
        .unwrap();
    drop(run_lock);
    assert!(
        refreshed.status.success(),
        "{}",
        String::from_utf8_lossy(&refreshed.stderr)
    );
    let refreshed: Value = serde_json::from_slice(&refreshed.stdout).unwrap();
    assert_eq!(refreshed["source"], "refreshed");
    assert_eq!(refreshed["status"]["totals"]["pools"], 1);
    assert_eq!(refreshed["status"]["totals"]["datasets"], 3);
    assert_eq!(refreshed["status"]["totals"]["snapshots"], 2);
    assert_eq!(refreshed["status"]["totals"]["managed_snapshots"], 1);
    assert_eq!(
        fs::metadata(&cache).unwrap().permissions().mode() & 0o777,
        0o600
    );

    write_executable(&zfs, "#!/bin/sh\nexit 99\n");
    write_executable(&zpool, "#!/bin/sh\nexit 99\n");
    let cached = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args(["--config", config.to_str().unwrap(), "--json", "status"])
        .output()
        .unwrap();
    assert!(
        cached.status.success(),
        "{}",
        String::from_utf8_lossy(&cached.stderr)
    );
    let cached: Value = serde_json::from_slice(&cached.stdout).unwrap();
    assert_eq!(cached["source"], "cache");
    assert_eq!(cached["status"]["totals"], refreshed["status"]["totals"]);
}

#[test]
fn probe_reports_all_missing_datasets_without_raw_zfs_command_noise() {
    let directory = tempdir().unwrap();
    let zfs = directory.path().join("zfs");
    let zpool = directory.path().join("zpool");
    let config = directory.path().join("zsnap.toml");

    write_executable(
        &zfs,
        "#!/bin/sh\necho \"cannot open 'pool/missing-b': dataset does not exist\" >&2\necho \"cannot open 'pool/missing-a': dataset does not exist\" >&2\nexit 1\n",
    );
    write_executable(&zpool, "#!/bin/sh\nexit 99\n");
    fs::write(
        &config,
        format!(
            r#"version = 1

[settings]
zfs_command = "{}"
zpool_command = "{}"

[pool/missing-a]

[pool/missing-b]
"#,
            zfs.display(),
            zpool.display()
        ),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args(["--config", config.to_str().unwrap(), "check", "--probe"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("configured ZFS dataset sections reference missing names"));
    assert!(stderr.contains("  - pool/missing-a"));
    assert!(stderr.contains("  - pool/missing-b"));
    assert!(stderr.contains("correct or remove these sections"));
    assert!(!stderr.contains("zfs list -H"), "{stderr}");
}

#[test]
fn notify_test_requires_an_enabled_target() {
    let directory = tempdir().unwrap();
    let config = directory.path().join("zsnap.toml");
    fs::write(
        &config,
        r#"version = 1
[tank/data]
"#,
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args([
            "--config",
            config.to_str().unwrap(),
            "--json",
            "notify-test",
            "--message",
            "integration check",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("no enabled notification webhooks are configured")
    );
}

#[test]
fn notify_test_starts_a_tls_handshake_and_handles_a_silent_peer() {
    use std::io::Read;
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let directory = tempdir().unwrap();
    let config = directory.path().join("zsnap.toml");
    fs::write(
        &config,
        format!(
            r#"version = 1
[notifications]
timeout_seconds = 1
max_attempts = 1
[[notifications.webhooks]]
name = "storage-discord"
kind = "discord"
url = "https://{address}/hook"
"#
        ),
    )
    .unwrap();

    // Leave the connection queued until the client times out. Ignore proxy settings.
    let output = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .env_clear()
        .args([
            "--config",
            config.to_str().unwrap(),
            "--json",
            "notify-test",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", String::from_utf8_lossy(&output.stderr)));
    assert_eq!(report["deliveries"][0]["error"], "request timed out");

    listener.set_nonblocking(true).unwrap();
    let (mut stream, _) = listener.accept().unwrap();
    let mut header = [0; 6];
    stream.read_exact(&mut header).unwrap();
    assert_eq!(header[0], 0x16, "expected a TLS handshake record");
    assert_eq!(header[5], 0x01, "expected a ClientHello");
}

#[test]
fn notify_test_loads_the_environment_file_next_to_the_config() {
    let directory = tempdir().unwrap();
    let config = directory.path().join("zsnap.toml");
    let environment = directory.path().join("webhooks.env");
    fs::write(
        &config,
        r#"version = 1

[notifications]
max_attempts = 1

[[notifications.webhooks]]
name = "storage-discord"
kind = "discord"
url_env = "ZSNAP_CLI_TEST_DISCORD_7D5ED06D"

[tank]
"#,
    )
    .unwrap();
    fs::write(
        environment,
        "ZSNAP_CLI_TEST_DISCORD_7D5ED06D='discord://loaded-from-file'\n",
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args(["--config", config.to_str().unwrap(), "notify-test"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("webhook URL must use HTTPS"), "{stderr}");
    assert!(!stderr.contains("environment variable ZSNAP_CLI_TEST_DISCORD_7D5ED06D is not set"));
}

#[test]
fn failed_zfs_run_attempts_a_failure_notification_and_stays_failed() {
    let directory = tempdir().unwrap();
    let zfs = directory.path().join("zfs");
    let zpool = directory.path().join("zpool");
    let config = directory.path().join("zsnap.toml");

    write_executable(
        &zfs,
        r#"#!/bin/sh
case "$1" in
  list)
    case "$*" in
      *filesystem,volume*) printf 'tank\t-\ntank/data\t-\n' ;;
      *snapshot*) : ;;
    esac
    ;;
  snapshot)
    echo 'deliberate snapshot failure' >&2
    exit 1
    ;;
esac
"#,
    );
    write_executable(&zpool, "#!/bin/sh\nprintf 'tank\\t50%%\\n'\n");
    fs::write(
        &config,
        format!(
            r#"version = 1

[settings]
zfs_command = "{}"
zpool_command = "{}"
lock_file = "{}"

[notifications]
max_attempts = 1
timeout_seconds = 1

[[notifications.webhooks]]
name = "failure-receiver"
kind = "flock"
url = "https://127.0.0.1:1/hook"

[templates.test]
frequently = 0
hourly = 1
daily = 0
weekly = 0
monthly = 0
yearly = 0

[datasets."tank/data"]
use_templates = ["test"]
"#,
            zfs.display(),
            zpool.display(),
            directory.path().join("zsnap.lock").display(),
        ),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args(["--config", config.to_str().unwrap(), "run"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("operation(s) failed"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("NOTIFICATION ERROR [flock:failure-receiver")
    );
}

#[test]
fn migrates_sanoid_to_a_new_valid_file_without_loading_zfs_config() {
    let directory = tempdir().unwrap();
    let input = directory.path().join("sanoid.conf");
    let defaults = directory.path().join("sanoid.defaults.conf");
    let output = directory.path().join("zsnap.toml");
    let source = r#"
[tank/data]
use_template = production
recursive = yes

[template_production]
autosnap = yes
autoprune = yes
hourly = 24
daily = 7
weekly = 4
monthly = 3
yearly = 0
"#;
    fs::write(&input, source).unwrap();
    fs::write(
        &defaults,
        "[version]\nversion = 2\n[template_default]\nhourly = 48\ndaily = 90\n",
    )
    .unwrap();

    let migration = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args([
            "--config",
            directory
                .path()
                .join("does-not-exist.toml")
                .to_str()
                .unwrap(),
            "migrate-sanoid",
            "--input",
            input.to_str().unwrap(),
            "--output",
            output.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        migration.status.success(),
        "{}",
        String::from_utf8_lossy(&migration.stderr)
    );
    assert_eq!(fs::read_to_string(&input).unwrap(), source);
    assert_eq!(
        fs::metadata(&output).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let generated = fs::read_to_string(&output).unwrap();
    assert!(generated.contains("Existing unmarked Sanoid snapshots are never pruned"));
    assert!(generated.contains("timezone = \"local\""));
    assert!(generated.contains("[tank/data]"));
    assert!(generated.contains("use_templates = [sanoid_defaults, production]"));
    assert!(!generated.contains("[datasets.\"tank/data\"]"));

    let check = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args(["--config", output.to_str().unwrap(), "check"])
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );

    let original_output = fs::read(&output).unwrap();
    let overwrite = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args([
            "migrate-sanoid",
            "--input",
            input.to_str().unwrap(),
            "--output",
            output.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!overwrite.status.success());
    assert!(String::from_utf8_lossy(&overwrite.stderr).contains("refusing to overwrite"));
    assert_eq!(fs::read(&output).unwrap(), original_output);
}

#[test]
fn invalid_config_never_reaches_zfs_for_snapshot_prune_or_run() {
    let directory = tempdir().unwrap();
    let zfs = directory.path().join("zfs");
    let zpool = directory.path().join("zpool");
    let calls = directory.path().join("unexpected-zfs-call");
    let config = directory.path().join("invalid.toml");
    let marker_script = format!("#!/bin/sh\nprintf called > '{}'\n", calls.display());
    write_executable(&zfs, &marker_script);
    write_executable(&zpool, &marker_script);
    fs::write(
        &config,
        format!(
            r#"version = 1
[settings]
snapshot_batch_size = 0
zfs_command = "{}"
zpool_command = "{}"
[datasets."tank/data"]
"#,
            zfs.display(),
            zpool.display()
        ),
    )
    .unwrap();

    for command in ["snapshot", "prune", "run"] {
        let output = Command::new(env!("CARGO_BIN_EXE_zsnap"))
            .args(["--config", config.to_str().unwrap(), command, "--dry-run"])
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "invalid {command} unexpectedly passed"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("snapshot_batch_size"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let check = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args(["--config", config.to_str().unwrap(), "check"])
        .output()
        .unwrap();
    assert!(!check.status.success());
    assert!(
        !calls.exists(),
        "invalid configuration invoked a ZFS command"
    );
}

/// Writes an executable script through a child process, so this test process never
/// holds a writable descriptor that a concurrently forking test could inherit (which
/// makes executing the script fail with ETXTBSY).
fn write_executable(path: &std::path::Path, contents: &str) {
    let mut writer = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = writer.stdin.take().unwrap();
    stdin.write_all(contents.as_bytes()).unwrap();
    drop(stdin);
    assert!(writer.wait().unwrap().success());
}

/// A config whose fake `zfs` lists `tank` and `tank/data` and records mutations.
fn fake_host(directory: &std::path::Path, zfs_script: &str, extra: &str) -> std::path::PathBuf {
    let zfs = directory.join("zfs");
    let zpool = directory.join("zpool");
    let config = directory.join("zsnap.toml");
    write_executable(&zfs, zfs_script);
    write_executable(&zpool, "#!/bin/sh\nprintf 'tank\\t50\\n'\n");
    fs::write(
        &config,
        format!(
            "version = 1\n[settings]\nzfs_command = \"{}\"\nzpool_command = \"{}\"\nlock_file = \"{}\"\ncache_file = \"{}\"\n{extra}",
            zfs.display(),
            zpool.display(),
            directory.join("zsnap.lock").display(),
            directory.join("zsnap.cache").display(),
        ),
    )
    .unwrap();
    config
}

const LISTING_ZFS: &str = r#"#!/bin/sh
case "$1" in
  list) case "$*" in *filesystem,volume*) printf 'tank\t-\ntank/data\t-\n' ;; esac ;;
esac
"#;

#[test]
fn nested_sections_are_not_rescanned_and_missing_ones_are_reported() {
    let directory = tempdir().unwrap();
    let calls = directory.path().join("list-args.log");
    let zfs = format!(
        r#"#!/bin/sh
case "$1" in
  list)
    printf '%s\n' "$*" >> '{}'
    case "$*" in *filesystem,volume*) printf 'tank\t-\ntank/data\t-\ntank/data/db\t-\n' ;; esac ;;
esac
"#,
        calls.display()
    );
    let config = fake_host(
        directory.path(),
        &zfs,
        "[tank]\nrecursive = true\n[tank/data/db]\nhourly = 1\n",
    );

    let plan = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args(["--config", config.to_str().unwrap(), "plan"])
        .output()
        .unwrap();
    assert!(
        plan.status.success(),
        "{}",
        String::from_utf8_lossy(&plan.stderr)
    );
    let lists = fs::read_to_string(&calls).unwrap();
    assert_eq!(lists.lines().count(), 2, "{lists}");
    for line in lists.lines() {
        // Only the topmost root is listed recursively; tank/data/db is covered by it.
        assert!(line.ends_with(" tank"), "{line}");
    }

    let config = fake_host(directory.path(), &zfs, "[tank]\n[tank/missing]\n");
    let check = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args(["--config", config.to_str().unwrap(), "check", "--probe"])
        .output()
        .unwrap();
    assert!(!check.status.success());
    let stderr = String::from_utf8_lossy(&check.stderr);
    assert!(
        stderr.contains("reference missing names:\n  - tank/missing\n"),
        "{stderr}"
    );
}

#[test]
fn deleted_datasets_are_skipped_with_a_warning() {
    let directory = tempdir().unwrap();
    // Like real ZFS: a missing root fails the whole listing, so zsnap must retry without it.
    let zfs = r#"#!/bin/sh
case "$*" in
  *tank/gone*) echo "cannot open 'tank/gone': dataset does not exist" >&2; exit 1 ;;
  list*filesystem,volume*) printf 'tank/data\t-\n' ;;
esac
"#;
    let config = fake_host(
        directory.path(),
        zfs,
        "[tank/data]\nhourly = 1\n[tank/gone]\nhourly = 1\n",
    );

    let plan = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args(["--config", config.to_str().unwrap(), "--json", "plan"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&plan.stderr);
    assert!(plan.status.success(), "{stderr}");
    assert!(
        stderr.contains("WARNING: configured dataset \"tank/gone\" does not exist"),
        "{stderr}"
    );
    let plan: Value = serde_json::from_slice(&plan.stdout).unwrap();
    let datasets: Vec<_> = plan["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|action| action["dataset"].as_str().unwrap())
        .collect();
    assert_eq!(datasets, ["tank/data"]);

    // Only deleted datasets configured: nothing to do, and ZFS is never asked to list everything.
    let config = fake_host(directory.path(), zfs, "[tank/gone]\n");
    let plan = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args(["--config", config.to_str().unwrap(), "plan"])
        .output()
        .unwrap();
    assert!(
        plan.status.success(),
        "{}",
        String::from_utf8_lossy(&plan.stderr)
    );

    let check = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args(["--config", config.to_str().unwrap(), "check", "--probe"])
        .output()
        .unwrap();
    assert!(!check.status.success());
}

#[test]
fn notify_test_works_before_any_dataset_is_configured() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let output = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args([
            "--config",
            root.join("contrib/zsnap.toml.example").to_str().unwrap(),
            "notify-test",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    // The starter config has no webhooks; it must not fail on the missing datasets.
    assert!(
        stderr.contains("no enabled notification webhooks are configured"),
        "{stderr}"
    );
}

#[test]
fn hook_output_does_not_corrupt_json_reports() {
    let directory = tempdir().unwrap();
    let hook = directory.path().join("hook");
    write_executable(&hook, "#!/bin/sh\necho 'database frozen'\n");
    let config = fake_host(
        directory.path(),
        LISTING_ZFS,
        &format!(
            "[tank/data]\nhourly = 1\ndaily = 0\nmonthly = 0\npre_snapshot_script = [\"{}\"]\n",
            hook.display()
        ),
    );

    let run = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args(["--config", config.to_str().unwrap(), "--json", "run"])
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let report: Value = serde_json::from_slice(&run.stdout).expect("stdout is only JSON");
    assert_eq!(report["snapshots_created"], 1);
    assert!(String::from_utf8_lossy(&run.stderr).contains("database frozen"));
}

#[test]
fn a_hung_zfs_command_times_out_and_reports_the_failure() {
    let directory = tempdir().unwrap();
    let config = fake_host(
        directory.path(),
        "#!/bin/sh\nexec sleep 60\n",
        "zfs_timeout = 1\n[notifications]\nmax_attempts = 1\ntimeout_seconds = 1\n[[notifications.webhooks]]\nname = \"ops\"\nkind = \"slack\"\nurl = \"https://127.0.0.1:1/hook\"\n[tank/data]\n",
    );

    let started = Instant::now();
    let run = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args(["--config", config.to_str().unwrap(), "run"])
        .output()
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(30));
    assert!(!run.status.success());
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("timed out after 1s"), "{stderr}");
    // The run returned, so the failure webhook was attempted instead of hanging silently.
    assert!(stderr.contains("NOTIFICATION ERROR [slack:ops"), "{stderr}");
}

#[test]
fn refuses_to_run_when_the_ownership_marker_is_set_on_a_dataset() {
    let directory = tempdir().unwrap();
    let calls = directory.path().join("calls.log");
    // tank/data carries the marker itself, so its unmarked snapshots would inherit it.
    let zfs = format!(
        r#"#!/bin/sh
case "$1" in
  list)
    case "$*" in
      *filesystem,volume*) printf 'tank\t-\ntank/data\tyes\n' ;;
      *snapshot*) printf 'tank/data@autosnap_2020-01-01_00:00:00_hourly\t1577836800\tyes\t0\t-\t13\n' ;;
    esac ;;
  snapshot|destroy) printf '%s\n' "$*" >> '{}' ;;
esac
"#,
        calls.display()
    );
    let config = fake_host(
        directory.path(),
        &zfs,
        "[tank/data]\nhourly = 0\ndaily = 0\nmonthly = 0\n",
    );

    let run = Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .args(["--config", config.to_str().unwrap(), "run"])
        .output()
        .unwrap();
    assert!(!run.status.success());
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("org.zsnap:managed is set on"), "{stderr}");
    assert!(stderr.contains("  - tank/data"), "{stderr}");
    assert!(!calls.exists(), "zsnap mutated ZFS despite the marker");
}

fn calls_for(path: &std::path::Path, command: &str) -> usize {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|line| line.starts_with(command))
        .count()
}

fn run_cli(config: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_zsnap"))
        .env_remove("ZSNAP_FIXTURE_UNSET_D37D0A2")
        .arg("--config")
        .arg(config)
        .args(args)
        .output()
        .unwrap()
}

const FAILURE_ONLY: &str = r#"
[notifications]
fail_on_error=true
[[notifications.webhooks]]
name="mock"
kind="discord"
url_env="ZSNAP_FIXTURE_UNSET_D37D0A2"
"#;

#[test]
fn missing_coverage_preserves_cache_and_alerts_but_optional_is_explicit() {
    let directory = tempdir().unwrap();
    let path = directory.path();
    let cfg = fake_host(path, LISTING_ZFS, &format!("{FAILURE_ONLY}\n[tank/data]\n"));
    fs::write(path.join("webhooks.env"), "MALFORMED").unwrap();
    assert!(
        run_cli(&cfg, &["run"]).status.success(),
        "no failure hook should be selected"
    );
    fs::remove_file(path.join("webhooks.env")).unwrap();
    let cache = path.join("zsnap.cache");
    let beat = path.join("zsnap.cache.last-run");
    let saved = fs::read(&cache).unwrap();
    let heartbeat = fs::read(&beat).unwrap();
    let missing = "#!/bin/sh\necho \"cannot open 'tank/data': no such pool\" >&2; exit 1\n";
    write_executable(&path.join("zfs"), missing);
    let output = run_cli(&cfg, &["run", "--json"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("NOTIFICATION ERROR [discord:mock"));
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["missing_datasets"], serde_json::json!(["tank/data"]));
    assert!(!json["errors"].as_array().unwrap().is_empty());
    assert!(!run_cli(&cfg, &["status", "--refresh"]).status.success());
    assert_eq!(fs::read(cache).unwrap(), saved);
    assert_eq!(fs::read(beat).unwrap(), heartbeat);
    let cfg = fake_host(path, missing, "[tank/data]\noptional=true\n");
    assert!(run_cli(&cfg, &["run"]).status.success());
    assert!(run_cli(&cfg, &["check", "--probe"]).status.success());
    assert!(run_cli(&cfg, &["health"]).status.success());
}

#[test]
fn healthy_pool_finishes_before_other_pool_discovery_returns() {
    let directory = tempdir().unwrap();
    let calls = directory.path().join("calls");
    let cfg = fake_host(
        directory.path(),
        &format!(
            r#"#!/bin/sh
case "$*" in
  list*broken*) i=0; while [ ! -f '{calls}' ] && [ "$i" -lt 100 ]; do sleep 0.01; i=$((i+1)); done
    test -f '{calls}' && echo 'simulated I/O error' >&2; exit 1 ;;
  list*filesystem*) printf 'tank\t-\n' ;;
  list*) exit 0 ;;
  snapshot*) echo "$*" >>'{calls}' ;;
esac
"#,
            calls = calls.display()
        ),
        "[broken]\n[tank]\ndaily=0\nmonthly=0\n",
    );
    let out = run_cli(&cfg, &["run", "--json"]);
    assert!(!out.status.success());
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["snapshots_created"], 1);
    assert!(
        report["errors"][0]
            .as_str()
            .unwrap()
            .contains("simulated I/O error")
    );
    assert_eq!(calls_for(&calls, "snapshot"), 1);
}

#[test]
fn prune_rechecks_identity_marker_protection_and_retention_after_hook() {
    let directory = tempdir().unwrap();
    let path = directory.path();
    let calls = path.join("destroy");
    let hook = path.join("hook");
    let cfg = fake_host(
        path,
        &format!(
            r#"#!/bin/sh
case "$1" in
  list) case "$*" in
      *filesystem*) printf 'tank\t-\n' ;;
      *) printf 'tank@autosnap_2020-01-01_00:00:00_hourly\t100\tyes\t0\t-\t10\ntank@autosnap_2020-01-02_00:00:00_hourly\t200\tyes\t0\t-\t11\n' ;;
    esac ;;
  get) cat '{}' ;;
  destroy) echo "$*" >> '{}' ;;
esac
"#,
            path.join("properties").display(),
            calls.display()
        ),
        &format!(
            "[tank]\nautosnap=false\nhourly=1\npre_pruning_script=[\"{}\"]\n",
            hook.display()
        ),
    );
    for (marker, source, holds, clones, guid, survivor, allow) in [
        ("-", "-", 0, "-", 10, true, false),
        ("yes", "inherited from tank", 0, "-", 10, true, false),
        ("yes", "local", 0, "-", 12, true, false),
        ("yes", "local", 1, "-", 10, true, false),
        ("yes", "local", 0, "tank/clone", 10, true, false),
        ("yes", "local", 0, "-", 10, false, false),
        ("true", "local", 0, "-", 10, true, false),
        ("yes", "received", 0, "-", 10, true, true),
        ("yes", "local", 0, "-", 10, true, true),
    ] {
        let mut rows = String::new();
        for day in 1..=if survivor { 2 } else { 1 } {
            let name = format!("tank@autosnap_2020-01-{day:02}_00:00:00_hourly");
            let (m, s, h, c, g) = if day == 1 {
                (marker, source, holds, clones, guid)
            } else {
                ("yes", "local", 0, "-", 11)
            };
            rows.push_str(&format!("{name}\tcreation\t{day}00\t-\n{name}\torg.zsnap:managed\t{m}\t{s}\n{name}\tuserrefs\t{h}\t-\n{name}\tclones\t{c}\t-\n{name}\tguid\t{g}\t-\n"));
        }
        write_executable(
            &hook,
            &format!(
                "#!/bin/sh\ncat > '{}' <<'EOF'\n{rows}EOF\n",
                path.join("properties").display()
            ),
        );
        let out = run_cli(&cfg, &["prune"]);
        assert_eq!(out.status.success(), allow, "{out:?}");
        assert_eq!(calls.exists(), allow);
        if allow {
            fs::remove_file(&calls).unwrap();
        }
        fs::remove_file(path.join("properties")).unwrap();
    }
}

#[test]
fn each_prune_batch_rechecks_the_surviving_recovery_points() {
    let directory = tempdir().unwrap();
    let path = directory.path();
    let calls = path.join("calls");
    let cfg = fake_host(
        path,
        &format!(
            r#"#!/bin/sh
calls='{}'
case "$*" in
  list*filesystem*) printf 'tank\t-\n' ;;
  list*) for i in 1 2 3; do
    printf 'tank@autosnap_2020-01-0%s_00:00:00_hourly\t%s00\tyes\t0\t-\t%s\n' "$i" "$i" "$i"
  done ;;
  get*)
    # Between batches another process also removed the newest snapshot.
    days="1 2 3"
    if [ -e "$calls" ]; then days=2; fi
    echo get >> "$calls"
    for i in $days; do
      name=tank@autosnap_2020-01-0${{i}}_00:00:00_hourly
      printf '%s\tcreation\t%s00\t-\n%s\torg.zsnap:managed\tyes\tlocal\n%s\tuserrefs\t0\t-\n%s\tclones\t-\t-\n%s\tguid\t%s\t-\n' "$name" "$i" "$name" "$name" "$name" "$name" "$i"
    done ;;
  destroy*) echo "$*" >> "$calls" ;;
esac
"#,
            calls.display()
        ),
        "prune_batch_size=1\n[tank]\nautosnap=false\nhourly=1\n",
    );
    let out = run_cli(&cfg, &["prune", "--json"]);
    assert!(!out.status.success());
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["snapshots_pruned"], 1);
    assert!(
        result["errors"][0]
            .as_str()
            .unwrap()
            .contains("no longer eligible")
    );
    assert_eq!(
        fs::read_to_string(calls).unwrap(),
        "get\ndestroy tank@autosnap_2020-01-01_00:00:00_hourly\nget\n"
    );
}

#[test]
fn clock_skew_does_not_suppress_creation_or_allow_pruning() {
    let directory = tempdir().unwrap();
    let cfg = fake_host(
        directory.path(),
        r#"#!/bin/sh
case "$*" in
  *filesystem*) printf 'tank\t-\n' ;;
  *snapshot*) printf 'tank@autosnap_2020-01-01_00:00:00_hourly\t100\tyes\t0\t-\t10\ntank@autosnap_2099-01-01_00:00:00_hourly\t4070908800\tyes\t0\t-\t11\n' ;;
esac
"#,
        "[tank]\nhourly=1\ndaily=0\nmonthly=0\n",
    );
    let out = run_cli(&cfg, &["plan", "--json"]);
    assert!(!out.status.success());
    let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(plan["prunes"], serde_json::json!([]));
    assert_eq!(plan["snapshots"][0]["kinds"], serde_json::json!(["hourly"]));
    assert!(plan["errors"][0].as_str().unwrap().contains("future"));
}

#[test]
fn invalid_inherited_calendar_date_alerts_without_touching_zfs() {
    let directory = tempdir().unwrap();
    let cfg = fake_host(
        directory.path(),
        "#!/bin/sh\nexit 64\n",
        &format!(
            "{FAILURE_ONLY}\n[tank]\nrecursive=true\nyearly_mon=4\n[tank/data]\nyearly_mday=31\n"
        ),
    );
    for args in [&["check"][..], &["check", "--probe"], &["run"]] {
        let out = run_cli(&cfg, args);
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("invalid yearly schedule date"), "{err}");
        assert_eq!(
            err.contains("NOTIFICATION ERROR [discord:mock"),
            args == ["run"]
        );
    }
}

#[test]
fn timeout_runs_thaw_once_without_further_pool_work() {
    let directory = tempdir().unwrap();
    let path = directory.path();
    let calls = path.join("calls");
    let script = format!(
        "#!/bin/sh\necho \"$1\" >> '{}'\nif [ \"$1\" = snapshot ]; then exec sleep 60; fi\n",
        calls.display()
    );
    let hook = path.join("hook");
    write_executable(&hook, &script);
    let cfg = fake_host(
        path,
        &format!(
            r#"#!/bin/sh
case "$1" in
 list) case "$*" in *filesystem*) printf 'tank\t-\n' ;; esac ;;
 *) exec '{}' "$@" ;;
esac
"#,
            hook.display()
        ),
        &format!(
            "zfs_timeout=1\n[tank]\npre_snapshot_script=[\"{0}\",\"freeze\"]\npost_snapshot_script=[\"{0}\",\"thaw\"]\n",
            hook.display()
        ),
    );
    let out = run_cli(&cfg, &["run"]);
    assert!(!out.status.success());
    assert_eq!(
        fs::read_to_string(calls).unwrap(),
        "freeze\nsnapshot\nthaw\n"
    );
}

#[test]
fn policy_failure_keeps_delivery_history_until_the_next_run() {
    let directory = tempdir().unwrap();
    let path = directory.path();
    let notices = FAILURE_ONLY.replace("fail_on_error=true", "persist_failures=true");
    let cfg = fake_host(
        path,
        LISTING_ZFS,
        &format!("{notices}\n[tank]\nhourly_min=60\n"),
    );
    let history = path.join("zsnap.cache.notifications-run");
    let failed = run_cli(&cfg, &["run"]);
    assert!(!failed.status.success());
    assert!(!path.join("zsnap.lock").exists());
    let state: Value = serde_json::from_slice(&fs::read(&history).unwrap()).unwrap();
    let pending = &state["discord:mock"]["pending"];
    assert_eq!(pending["tries"], 1);
    assert!(pending["message"].as_str().unwrap().contains("hourly_min"));

    let cfg = fake_host(path, LISTING_ZFS, &format!("{notices}\n[tank]\n"));
    let repaired = run_cli(&cfg, &["run"]);
    assert!(repaired.status.success(), "{repaired:?}");
    let state: Value = serde_json::from_slice(&fs::read(history).unwrap()).unwrap();
    assert_eq!(state["discord:mock"]["failed"], false);
    assert_eq!(state["discord:mock"]["pending"]["tries"], 2);
}

#[test]
fn invalid_state_paths_never_overwrite_the_run_lock_for_an_alert() {
    let directory = tempdir().unwrap();
    let path = directory.path();
    let notices = FAILURE_ONLY.replace("fail_on_error=true", "persist_failures=true");
    let cfg = fake_host(path, LISTING_ZFS, &format!("{notices}\n[tank]\n"));
    let lock = path.join("zsnap.cache.notifications-run");
    let config = fs::read_to_string(&cfg)
        .unwrap()
        .replace("zsnap.lock", "zsnap.cache.notifications-run");
    fs::write(&cfg, config).unwrap();
    fs::write(&lock, "untouched").unwrap();
    let failed = run_cli(&cfg, &["run"]);
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("NOTIFICATION ERROR [discord:mock"));
    assert_eq!(fs::read_to_string(lock).unwrap(), "untouched");
}

#[test]
fn health_monitor_tracks_missing_malformed_and_invalid_configs_through_recovery() {
    let directory = tempdir().unwrap();
    let path = directory.path();
    let monitor = path.join("monitor.toml");
    let history = path.join("monitor.cache.notifications-health");
    fs::write(
        &monitor,
        format!(
            r#"version=1
[settings]
cache_file="{}/monitor.cache"
[notifications]
persist_failures=true
[[notifications.webhooks]]
name="mock"
kind="discord"
url_env="ZSNAP_FIXTURE_UNSET_D37D0A2"
events=["failure","recovery"]
[[notifications.webhooks]]
name="recovery"
kind="discord"
url_env="ZSNAP_FIXTURE_UNSET_D37D0A2"
events=["recovery"]
"#,
            path.display()
        ),
    )
    .unwrap();
    let args = ["health", "--notify-config", monitor.to_str().unwrap()];
    let cfg = fake_host(path, LISTING_ZFS, "[tank]\nautosnap=false\n");
    let valid = fs::read_to_string(&cfg).unwrap();
    assert!(run_cli(&cfg, &["run"]).status.success());
    // A separate monitor may have valid paths of its own that overlap the
    // primary config's runtime files. Direct alerts should still work.
    let lock = path.join("monitor.cache.notifications-health.lock");
    fs::write(&lock, "unchanged").unwrap();
    fs::write(
        &cfg,
        valid.replace("zsnap.lock", "monitor.cache.notifications-health.lock") + "hourly_min=60\n",
    )
    .unwrap();
    let failed = run_cli(&cfg, &args);
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("NOTIFICATION ERROR [discord:mock"));
    assert_eq!(fs::read_to_string(&lock).unwrap(), "unchanged");
    assert!(!history.exists());
    fs::remove_file(&lock).unwrap();
    for broken in [
        None,
        Some("secret_fixture = ["),
        Some("version=1\n[tank]\nhourly_min=60\n"),
    ] {
        if let Some(contents) = broken {
            fs::write(&cfg, contents).unwrap();
        } else {
            fs::remove_file(&cfg).unwrap();
        }
        let failed = run_cli(&cfg, &args);
        assert!(!failed.status.success());
        let state: Value = serde_json::from_slice(&fs::read(&history).unwrap()).unwrap();
        assert_eq!(state["discord:mock"]["pending"]["failure"], true);
        assert!(!state.to_string().contains("secret_fixture"));
        assert_eq!(state["discord:recovery"]["failed"], true);

        fs::write(&cfg, &valid).unwrap();
        let restored = run_cli(&cfg, &args);
        assert!(restored.status.success(), "{restored:?}");
        let state: Value = serde_json::from_slice(&fs::read(&history).unwrap()).unwrap();
        assert_eq!(state["discord:mock"]["pending"]["tries"], 2);
        assert_eq!(state["discord:recovery"]["pending"]["failure"], false);
        assert!(
            state["discord:recovery"]["pending"]["message"]
                .as_str()
                .unwrap()
                .contains("recovered")
        );
        fs::remove_file(&history).unwrap();
    }
}

#[test]
fn health_checks_clock_skew_only_for_enabled_dataset_schedules() {
    let directory = tempdir().unwrap();
    let path = directory.path();
    let listing = r#"#!/bin/sh
case "$*" in
  *filesystem*) printf 'tank\t-\ntank/data\t-\n' ;;
  *snapshot*)
    printf 'tank@autosnap_2025-01-01_00:00:00_hourly\t%s\tyes\t0\t-\t1\n' "$(date +%s)"
    printf 'tank@autosnap_2099-01-01_00:00:00_daily\t4070908800\t-\t0\t-\t2\n'
    printf 'tank/data@autosnap_2099-01-01_00:00:00_hourly\t4070908800\tyes\t0\t-\t3\n' ;;
esac
"#;
    fs::write(
        path.join("zsnap.cache.last-run"),
        serde_json::to_vec(&chrono::Utc::now()).unwrap(),
    )
    .unwrap();
    for (extra, expected) in [
        ("recursive=false", true),
        ("recursive=true\n[tank/data]\nautosnap=false", true),
        ("recursive=true", false),
    ] {
        let cfg = fake_host(
            path,
            listing,
            &format!("[tank]\nhourly=1\ndaily=0\nmonthly=0\n{extra}\n"),
        );
        let out = run_cli(&cfg, &["health", "--json"]);
        assert_eq!(out.status.success(), expected, "{out:?}");
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        if expected {
            assert_eq!(report["coverage"].as_array().unwrap().len(), 1);
        } else {
            assert!(report["errors"][0].as_str().unwrap().contains("tank/data@"));
        }
    }
}

#[test]
fn health_uses_independent_heartbeat_and_every_recursive_child() {
    let directory = tempdir().unwrap();
    let path = directory.path();
    let cfg = fake_host(
        path,
        LISTING_ZFS,
        "[tank]\nrecursive=\"zfs\"\nhourly=1\ndaily=0\nmonthly=0\n",
    );
    let run = run_cli(&cfg, &["run", "--json"]);
    let report: Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(report["snapshots_created"], 2);
    let stamp = path.join("zsnap.cache.last-run");
    let beat = fs::read(&stamp).unwrap();
    assert!(run_cli(&cfg, &["status", "--refresh"]).status.success());
    assert_eq!(fs::read(&stamp).unwrap(), beat);
    let listing = |child: bool| {
        format!(
            r#"#!/bin/sh
case "$*" in
 *filesystem*) printf 'tank\t-\ntank/data\t-\n' ;;
 *snapshot*) printf 'tank@autosnap_2025-01-01_00:00:00_hourly\t%s\tyes\t0\t-\t1\n' "$(date +%s)"
 {} ;;
esac
"#,
            if child {
                r#"printf 'tank/data@autosnap_2025-01-01_00:00:00_hourly\t%s\tyes\t0\t-\t2\n' "$(date +%s)""#
            } else {
                ""
            }
        )
    };
    write_executable(&path.join("zfs"), &listing(false));
    let failed = run_cli(&cfg, &["health", "--json"]);
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("tank/data has no hourly"));
    write_executable(&path.join("zfs"), &listing(true));
    let passed = run_cli(&cfg, &["health", "--json"]);
    assert!(passed.status.success(), "{passed:?}");
    let report: Value = serde_json::from_slice(&passed.stdout).unwrap();
    assert_eq!(report["coverage"].as_array().unwrap().len(), 2);
    fs::write(&stamp, "\"2020-01-01T00:00:00Z\"").unwrap();
    let stale = run_cli(&cfg, &["health", "--json"]);
    assert!(!stale.status.success());
    let report: Value = serde_json::from_slice(&stale.stdout).unwrap();
    assert_eq!(report["last_successful_run"], "2020-01-01T00:00:00Z");
    assert!(
        report["errors"][0]
            .as_str()
            .unwrap()
            .contains("health window")
    );
    let notify = path.join("monitor.toml");
    fs::write(&notify, format!("version=1\n{FAILURE_ONLY}")).unwrap();
    fs::remove_file(&cfg).unwrap();
    let missing = run_cli(
        &cfg,
        &["health", "--notify-config", notify.to_str().unwrap()],
    );
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("NOTIFICATION ERROR [discord:mock"));
}
