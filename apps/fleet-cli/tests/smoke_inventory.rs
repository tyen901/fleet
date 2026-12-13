mod support;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};
use support::swifty_repo_server::ExampleSwiftyRepoServer;

fn unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{}", std::process::id(), nanos)
}

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_fleet-cli"))
}

fn run_cmd(bin: &Path, args: &[&str], config_root: &Path) -> String {
    let mut cmd = Command::new(bin);
    cmd.args(args);
    cmd.arg("--config-dir").arg(config_root);
    let out = cmd.output().expect("run command");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        out.status.success(),
        "command failed: {:?}\nstdout: {}\nstderr: {}",
        args,
        stdout,
        stderr
    );
    format!("{}{}", stdout, stderr)
}

fn run_cmd_expect_failure(bin: &Path, args: &[&str], config_root: &Path) -> String {
    let mut cmd = Command::new(bin);
    cmd.args(args);
    cmd.arg("--config-dir").arg(config_root);
    let out = cmd.output().expect("run command");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        !out.status.success(),
        "command unexpectedly succeeded: {:?}\nstdout: {}\nstderr: {}",
        args,
        stdout,
        stderr
    );
    format!("{}{}", stdout, stderr)
}

fn snapshot_files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn visit(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(dir).expect("read snapshot directory") {
            let entry = entry.expect("read snapshot entry");
            let path = entry.path();
            if path.is_dir() {
                visit(root, &path, out);
            } else if path.is_file() {
                out.insert(
                    path.strip_prefix(root)
                        .expect("relative snapshot path")
                        .to_path_buf(),
                    fs::read(path).expect("read snapshot file"),
                );
            }
        }
    }

    let mut files = BTreeMap::new();
    visit(root, root, &mut files);
    files
}

fn smoke_test_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("smoke_inventory_tests")
}

#[test]
fn sync_reuses_inventoried_and_newly_downloaded_parts_across_files() {
    let bytes = support::swifty_repo_server::initial_file();
    let (prefix, tail) = bytes.split_at(swifty_artifacts::RAW_PART_SIZE as usize);
    let parts = [
        ("installed/prefix.txt", prefix),
        ("another/tail.txt", tail),
        ("copies/tail.txt", tail),
    ];
    let server = ExampleSwiftyRepoServer::start_with_files(&parts).unwrap();
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config");
    let dest = root.path().join("target");
    let target_path = server.example_file_target_path();
    let mod_dir = dest.join(target_path.components().next().unwrap());
    let prefix_path = mod_dir.join(parts[0].0);
    fs::create_dir_all(prefix_path.parent().unwrap()).unwrap();
    fs::write(prefix_path, prefix).unwrap();
    let bin = bin_path();
    run_cmd(
        &bin,
        &[
            "profile",
            "add",
            "reuse",
            "Reuse",
            "--source",
            &server.repo_url(),
            "--dest",
            dest.to_str().unwrap(),
        ],
        &config,
    );
    let sync = |changed| {
        let output = run_cmd(&bin, &["sync", "reuse", "--no-progress"], &config);
        let (_, after_scan) = output.split_once("Stage: Planning changes").expect(&output);
        assert!(!after_scan.contains("Local check:"), "{output}");
        assert!(
            after_scan.contains(&format!("Published: {changed}/{changed} files")),
            "{output}"
        );
        assert!(after_scan.contains("Stage: Finishing up"), "{output}");
        assert_eq!(fs::read(dest.join(&target_path)).unwrap(), bytes);
        for (path, contents) in parts {
            assert_eq!(fs::read(mod_dir.join(path)).unwrap(), contents);
        }
    };

    // The prefix is installed. Three outputs need the same missing tail.
    sync(3);
    assert_eq!(
        (server.payload_gets(), server.payload_bytes()),
        (1, tail.len())
    );

    // The full file is gone. The two surviving, inventoried files each hold a different part.
    fs::remove_file(dest.join(&target_path)).unwrap();
    fs::remove_file(mod_dir.join(parts[2].0)).unwrap();
    sync(2);
    assert_eq!(
        (server.payload_gets(), server.payload_bytes()),
        (1, tail.len())
    );
}

fn run_local_swifty_repo_sync_flow(profile_id: &str) {
    let suffix = unique_suffix();
    let run_root = smoke_test_root().join(format!("fleet_run_{suffix}"));
    let dest_root = run_root.join("dest");
    let config_root = run_root.join("config");

    fs::create_dir_all(&run_root).expect("create run root");
    fs::create_dir_all(&dest_root).expect("create dest root");
    fs::create_dir_all(&config_root).expect("create config root");
    fs::write(
        config_root.join("settings.json"),
        r#"{"auto_check_profiles_on_startup":false}"#,
    )
    .expect("write test settings");

    let protected = dest_root.join(".fleet").join("user-state");
    fs::create_dir_all(protected.parent().unwrap()).unwrap();
    fs::write(&protected, b"retained").unwrap();

    let server = ExampleSwiftyRepoServer::start().expect("spawn repo server");
    let repo_url = server.repo_url();

    let bin = bin_path();

    let out = run_cmd(
        &bin,
        &[
            "profile",
            "add",
            profile_id,
            "Smoke Test",
            "--source",
            &repo_url,
            "--dest",
            dest_root.to_str().expect("dest path"),
        ],
        &config_root,
    );
    assert!(
        out.contains(&format!("Profile '{profile_id}' created.")),
        "expected profile creation output, got: {out}"
    );

    let out = run_cmd(&bin, &["check", profile_id], &config_root);
    assert!(
        out.contains("repo_check:")
            && out.contains("local_check:")
            && out.contains("health: ExpectedStateUnavailable")
            && out.contains("sync_required: true"),
        "expected profile check output, got: {out}"
    );

    run_cmd(&bin, &["sync", profile_id, "--no-progress"], &config_root);

    let synced_file = dest_root.join(server.example_file_target_path());
    assert_eq!(
        fs::read(&synced_file).expect("read synced file"),
        server.example_file_bytes()
    );

    let out = run_cmd(&bin, &["check", profile_id], &config_root);
    assert!(
        out.contains("verification: Fast") && out.contains("health: Clean"),
        "expected ready profile check output, got: {out}"
    );

    // Fleet can check and byte-verify with the materializer workspace entirely absent.
    let workspace = dest_root.join(".fleet").join("flux");
    assert!(workspace.is_dir());
    assert!(!dest_root.join(".flux").exists());
    let parked = run_root.join("staging");
    fs::rename(&workspace, &parked).unwrap();
    let payload_before = server.payload_bytes();
    assert!(run_cmd(&bin, &["check", profile_id], &config_root).contains("health: Clean"));
    assert!(run_cmd(
        &bin,
        &["validate", profile_id, "--no-progress"],
        &config_root
    )
    .contains("local_health: Clean"));
    run_cmd(&bin, &["sync", profile_id, "--no-progress"], &config_root);
    assert!(!workspace.exists());
    assert!(!dest_root.join(".flux").exists());
    assert_eq!(server.payload_bytes(), payload_before);
    fs::rename(parked, workspace).unwrap();

    let unmanaged_file = dest_root.join("user-owned-not-managed.txt");
    fs::write(&unmanaged_file, b"not part of the managed manifest").expect("write unmanaged file");
    let out = run_cmd(&bin, &["check", profile_id], &config_root);
    assert!(
        out.contains("verification: Fast")
            && out.contains("health: Dirty")
            && out.contains("sync_required: true"),
        "an exact-mirror check must report an unmanaged destination path, got: {out}"
    );

    let profile_state_root = config_root.join("profile_state");
    let profile_state_dir = profile_state_root.join(fleet_domain::profile_state_key(profile_id));
    let repo_cache_dir = profile_state_dir.join("repo_cache");
    let installed_cache = snapshot_files(&repo_cache_dir);
    server.set_repo_available(false);
    let out = run_cmd(&bin, &["check", profile_id], &config_root);
    assert!(
        out.contains("freshness: Error") && out.contains("health: Dirty"),
        "a failed remote update check must preserve the existing local exact-mirror state, got: {out}"
    );
    let failure =
        run_cmd_expect_failure(&bin, &["sync", profile_id, "--no-progress"], &config_root);
    assert!(
        failure.contains("sync_failed"),
        "expected unavailable repository to fail sync, got: {failure}"
    );
    assert_eq!(
        snapshot_files(&repo_cache_dir),
        installed_cache,
        "failed sync must not advance or corrupt the installed repository cache"
    );
    assert_eq!(
        fs::read(&synced_file).expect("read installed file after failed sync"),
        server.example_file_bytes(),
        "failed sync must leave the installed managed file usable"
    );
    server.set_repo_available(true);

    let mut modified_bytes = server.example_file_bytes().to_vec();
    *modified_bytes.last_mut().unwrap() ^= 0x20;
    fs::write(&synced_file, &modified_bytes).expect("modify synced file in place");
    assert_eq!(
        fs::metadata(&synced_file).expect("modified metadata").len(),
        server.example_file_bytes().len() as u64,
        "the drift scenario must not be detectable from file length alone"
    );

    let out = run_cmd(&bin, &["check", profile_id], &config_root);
    assert!(
        out.contains("health: Dirty") && out.contains("sync_required: true"),
        "the existing exact-mirror discrepancy must continue to require sync, got: {out}"
    );

    let served_before = server.payload_bytes();
    run_cmd(&bin, &["sync", profile_id, "--no-progress"], &config_root);
    assert_eq!(
        server.payload_bytes() - served_before,
        server.example_file_bytes().len() - swifty_artifacts::RAW_PART_SIZE as usize,
        "repair should download only the damaged tail part"
    );
    assert_eq!(
        fs::read(&synced_file).expect("read repaired file"),
        server.example_file_bytes(),
        "sync must repair a changed managed file"
    );

    let out = run_cmd(&bin, &["check", profile_id], &config_root);
    assert!(
        out.contains("health: Clean"),
        "expected repaired profile check output, got: {out}"
    );

    server.publish_update();
    let out = run_cmd(&bin, &["check", profile_id], &config_root);
    assert!(
        out.contains("freshness: UpdateAvailable")
            && out.contains("update_available: true")
            && out.contains("health: Clean"),
        "expected published repository update to be detected, got: {out}"
    );

    run_cmd(&bin, &["sync", profile_id, "--no-progress"], &config_root);
    assert_eq!(
        fs::read(&synced_file).expect("read updated file"),
        server.example_file_bytes(),
        "sync must pull and materialize the published repository update"
    );

    let out = run_cmd(&bin, &["check", profile_id], &config_root);
    assert!(
        out.contains("freshness: UpToDate")
            && out.contains("update_available: false")
            && out.contains("health: Clean"),
        "expected updated profile to be fully healthy, got: {out}"
    );
    assert!(
        !unmanaged_file.exists(),
        "sync must remove destination paths outside the requested manifest"
    );

    assert_eq!(fs::read(&protected).unwrap(), b"retained");
    assert_eq!(server.disabled_mod_requests(), 0);
    let inventory_db = fs::read_dir(dest_root.join(".fleet"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|p| p.extension().is_some_and(|ext| ext == "redb"))
        .expect("target catalog");
    assert!(inventory_db.exists(), "inventory db missing");

    // An existing installation may predate the inventory. No payload is needed
    // to rebuild it, and neither private directory is a donor or cleanup target.
    let old_workspace = dest_root.join(".flux");
    fs::create_dir(&old_workspace).unwrap();
    let old_state = old_workspace.join("untouched");
    fs::write(&old_state, b"original").unwrap();
    let payload = (server.payload_gets(), server.payload_bytes());
    let check_inventory = |health: &str| {
        let out = run_cmd(&bin, &["check", profile_id], &config_root);
        assert!(
            out.contains(&format!("health: {health}"))
                && out.contains("sync_required: true")
                && !out.contains("local_files_dirty: true"),
            "missing facts must not imply changed payload, got: {out}"
        );
    };
    let rebuild = || {
        run_cmd(&bin, &["sync", profile_id, "--no-progress"], &config_root);
        assert!(run_cmd(&bin, &["check", profile_id], &config_root).contains("health: Clean"));
        assert_eq!((server.payload_gets(), server.payload_bytes()), payload);
        assert_eq!(fs::read(&synced_file).unwrap(), server.example_file_bytes());
        assert_eq!(fs::read(&protected).unwrap(), b"retained");
        assert_eq!(fs::read(&old_state).unwrap(), b"original");
    };
    fs::remove_file(&inventory_db).unwrap();
    check_inventory("InventoryUnavailable");
    assert!(!inventory_db.exists());
    rebuild();

    let damaged = b"corrupt inventory";
    fs::write(&inventory_db, damaged).unwrap();
    check_inventory("InventoryCorrupt");
    let failure = run_cmd_expect_failure(
        &bin,
        &["validate", profile_id, "--no-progress"],
        &config_root,
    );
    assert!(failure.contains("inventory_corrupt"), "{failure}");
    assert_eq!(fs::read(&inventory_db).unwrap(), damaged);
    // Without cached repository data Validate falls through to automatic
    // Sync. It still cannot discard the damaged inventory on this path.
    fs::rename(&repo_cache_dir, run_root.join("parked-repo")).unwrap();
    let failure = run_cmd_expect_failure(
        &bin,
        &["validate", profile_id, "--no-progress"],
        &config_root,
    );
    assert!(failure.contains("inventory_corrupt"), "{failure}");
    assert_eq!(fs::read(&inventory_db).unwrap(), damaged);
    rebuild();

    let _ = fs::remove_dir_all(run_root);
}

#[test]
fn failed_update_keeps_the_installed_revision_and_reuses_published_files() {
    let server = ExampleSwiftyRepoServer::start_interrupted_update().unwrap();
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config");
    let target = root.path().join("target");
    let bin = bin_path();
    run_cmd(
        &bin,
        &[
            "profile",
            "add",
            "retry",
            "Retry",
            "--source",
            &server.repo_url(),
            "--dest",
            target.to_str().unwrap(),
        ],
        &config,
    );
    let sync = &["sync", "retry", "--no-progress"];
    run_cmd(&bin, sync, &config);
    let cache = fleet_domain::repo_cache_dir(&config.join("profile_state"), "retry");
    let initial = snapshot_files(&cache);
    let retained = server.retain_then_fail_update(&target);
    assert!(run_cmd_expect_failure(&bin, sync, &config).contains("sync_failed"));
    assert_eq!(fs::read(&retained).unwrap(), b"first");
    assert_eq!(snapshot_files(&cache), initial);
    assert!(run_cmd(&bin, &["check", "retry"], &config).contains("freshness: UpdateAvailable"));
    server.publish_latest();
    run_cmd(&bin, sync, &config);
    assert_eq!(server.payload_gets(), 0);
    assert_eq!(
        fs::read(target.join(server.example_file_target_path())).unwrap(),
        b"first"
    );
    assert_eq!(fs::read(retained).unwrap(), b"first");
    let final_check = run_cmd(&bin, &["check", "retry"], &config);
    assert!(final_check.contains("freshness: UpToDate") && final_check.contains("health: Clean"));
}

#[test]
fn user_story_sync_installs_repairs_and_updates_only_managed_files() {
    run_local_swifty_repo_sync_flow("smoke-test-remote");
}

#[test]
fn user_story_validate_automatically_repairs_byte_corruption() {
    let suffix = unique_suffix();
    let run_root = smoke_test_root().join(format!("validate_{suffix}"));
    let dest_root = run_root.join("dest");
    let config_root = run_root.join("config");
    fs::create_dir_all(&dest_root).expect("create destination");
    fs::create_dir_all(&config_root).expect("create config");
    fs::write(
        config_root.join("settings.json"),
        r#"{"auto_check_profiles_on_startup":false}"#,
    )
    .expect("write settings");
    let server = ExampleSwiftyRepoServer::start().expect("spawn repo server");
    let repo_url = server.repo_url();
    let bin = bin_path();
    run_cmd(
        &bin,
        &[
            "profile",
            "add",
            "validate-story",
            "Validate Story",
            "--source",
            &repo_url,
            "--dest",
            dest_root.to_str().expect("destination path"),
        ],
        &config_root,
    );
    run_cmd(
        &bin,
        &["sync", "validate-story", "--no-progress"],
        &config_root,
    );
    let file = dest_root.join(server.example_file_target_path());
    let mut corrupt = server.example_file_bytes().to_vec();
    corrupt[0] ^= 0xff;
    fs::write(&file, corrupt).expect("modify managed bytes without changing file length");

    let validation = run_cmd(
        &bin,
        &["validate", "validate-story", "--no-progress"],
        &config_root,
    );
    assert!(
        validation.contains("local_health: Clean") && validation.contains("Patch:"),
        "byte validation must automatically repair corruption in the same task, got: {validation}"
    );

    assert_eq!(
        fs::read(file).expect("read fully repaired file"),
        server.example_file_bytes()
    );
    let _ = fs::remove_dir_all(run_root);
}
