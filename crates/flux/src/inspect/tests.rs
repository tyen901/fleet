use super::*;
use crate::{
    input::FLEET_DIRECTORY,
    profile::{read_recipe, SwiftyVerifier, PROFILE_ID},
};
use flux::{Goal, ProtectedNames};
use relative_path::RelativePath;
use std::fs;

fn split_request(target: &std::path::Path, parts: &[&[u8]]) -> Request {
    let name: Arc<RelativePath> = RelativePath::new("split.txt").into();
    let keys = parts
        .iter()
        .map(|part| {
            let digest = swifty_artifacts::checksum::part_md5_from_bytes(part);
            flux::Key::new(digest.as_bytes().to_vec(), part.len() as u64).unwrap()
        })
        .collect();
    let goal = Goal::new(
        PROFILE_ID,
        vec![(name, flux::Recipe::new(keys).unwrap())],
        vec![],
    )
    .unwrap()
    .with_protected_names(ProtectedNames::new([FLEET_DIRECTORY]).unwrap())
    .unwrap();
    Request {
        goal,
        target: target.to_owned(),
        sources: vec![],
        verifier: Arc::new(SwiftyVerifier),
        local: Default::default(),
    }
}

#[tokio::test]
async fn verifies_known_files_at_declared_part_boundaries() {
    let target = tempfile::tempdir().unwrap();
    fs::write(target.path().join("split.txt"), b"abcdef").unwrap();
    let request = split_request(target.path(), &[b"abc", b"def"]);
    assert!(prepare(
        request.clone(),
        CancellationToken::new(),
        Default::default(),
        InventoryPolicy::Preserve,
    )
    .await
    .unwrap()
    .is_none());
    for _ in 0..2 {
        assert!(verify(
            request.clone(),
            CancellationToken::new(),
            Default::default()
        )
        .await
        .unwrap());
        assert!(check(request.clone(), CancellationToken::new())
            .await
            .unwrap());
    }
}

#[tokio::test]
async fn verified_mismatch_takes_precedence_over_cached_digest() {
    let target = tempfile::tempdir().unwrap();
    let path = target.path().join("split.txt");
    fs::write(&path, b"abczzz").unwrap();
    let request = split_request(target.path(), &[b"abc", b"def"]);
    let (relative, expected) = request.goal.files().first_key_value().unwrap();
    let stamp = flux::Stamp::from_file(&fs::File::open(path).unwrap()).unwrap();
    {
        let root = scanner::root(target.path(), false).unwrap();
        let inventory = Inventory::open(&root, Mode::Prepare(InventoryPolicy::Preserve)).unwrap();
        inventory
            .update(
                &Files::from([(
                    relative.clone(),
                    LocalFile {
                        stamp,
                        recipe: expected.clone(),
                    },
                )]),
                None,
            )
            .unwrap();
    }
    let cancel = CancellationToken::new();
    assert!(check(request.clone(), cancel.clone()).await.unwrap());
    assert!(!verify(request.clone(), cancel.clone(), Default::default())
        .await
        .unwrap());
    assert!(!check(request, cancel).await.unwrap());
}

#[tokio::test]
async fn changed_part_boundaries_keep_valid_prior_donors() {
    let target = tempfile::tempdir().unwrap();
    let path = target.path().join("split.txt");
    fs::write(&path, b"abcde").unwrap();
    let cancel = CancellationToken::new();
    assert!(prepare(
        split_request(target.path(), &[b"abc", b"de"]),
        cancel.clone(),
        Default::default(),
        InventoryPolicy::Preserve,
    )
    .await
    .unwrap()
    .is_none());
    let reordered = split_request(target.path(), &[b"de", b"abc"]);
    assert!(
        !verify(reordered.clone(), cancel.clone(), Default::default())
            .await
            .unwrap()
    );
    let prepared = prepare(
        reordered,
        cancel,
        Default::default(),
        InventoryPolicy::Preserve,
    )
    .await
    .unwrap()
    .unwrap();
    let outcome = prepared.materialize(Default::default()).0.await.unwrap();
    assert_eq!(outcome.fetched_bytes, 0);
    assert_eq!(fs::read(path).unwrap(), b"deabc");
}

#[tokio::test]
async fn cold_donor_and_warm_deletion_only_sync_account_for_local_reads() {
    let dir = tempfile::tempdir().unwrap();
    let data = b"payload already installed";
    let path: Arc<RelativePath> = RelativePath::new("installed").into();
    let recipe = read_recipe(&path, data.len() as u64, &mut &data[..]).unwrap();
    let goal = Goal::new(PROFILE_ID, vec![(path, recipe)], vec![])
        .unwrap()
        .with_protected_names(ProtectedNames::new([FLEET_DIRECTORY]).unwrap())
        .unwrap();
    let request = Request {
        goal,
        target: dir.path().into(),
        sources: vec![],
        verifier: Arc::new(SwiftyVerifier),
        local: Default::default(),
    };
    fs::write(dir.path().join("old-name"), data).unwrap();
    let bytes = Arc::new(ScanProgress::default());
    let cold = prepare(
        request.clone(),
        CancellationToken::new(),
        bytes.clone(),
        InventoryPolicy::Preserve,
    )
    .await
    .unwrap()
    .expect("sync required");
    assert_eq!(bytes.sample().bytes_read, data.len() as u64);
    assert_eq!(bytes.sample().total_bytes, Some(data.len() as u64));
    assert_eq!(bytes.sample().files_found, 1);
    assert_eq!(bytes.sample().bytes_found, data.len() as u64);
    let outcome = cold.materialize(Default::default()).0.await.unwrap();
    assert_eq!(outcome.fetched_bytes, 0);
    assert_eq!(fs::read(dir.path().join("installed")).unwrap(), data);
    fs::write(dir.path().join("extra"), b"unneeded donor").unwrap();
    let bytes = Arc::new(ScanProgress::default());
    let warm = prepare(
        request.clone(),
        CancellationToken::new(),
        bytes.clone(),
        InventoryPolicy::Preserve,
    )
    .await
    .unwrap()
    .expect("sync required");
    assert_eq!(bytes.sample().bytes_read, 0);
    assert_eq!(bytes.sample().total_bytes, Some(0));
    assert_eq!(bytes.sample().files_found, 2);
    assert_eq!(
        bytes.sample().bytes_found,
        (data.len() + b"unneeded donor".len()) as u64
    );
    let outcome = warm.materialize(Default::default()).0.await.unwrap();
    assert_eq!((outcome.deleted_entries, outcome.written_bytes), (1, 0));
    assert!(verify(request, CancellationToken::new(), bytes.clone())
        .await
        .unwrap());
    assert_eq!(bytes.sample().bytes_read, data.len() as u64);
}

const CHECKPOINT_LINE: &str = "CHECKPOINT ";
const CHILD_ROOT: &str = "FLEET_CHECKPOINT_TEST_CHILD";

fn scan_request(root: &std::path::Path, expected: bool) -> Request {
    let mut entries = Vec::new();
    for entry in fs::read_dir(root).unwrap().map(std::result::Result::unwrap) {
        if !entry.file_type().unwrap().is_file() {
            continue;
        }
        let name = entry.file_name().into_string().unwrap();
        let path: Arc<RelativePath> = RelativePath::new(&name).into();
        let recipe = if expected {
            let mut file = fs::File::open(entry.path()).unwrap();
            read_recipe(&path, file.metadata().unwrap().len(), &mut file).unwrap()
        } else {
            flux::Recipe::new(vec![]).unwrap()
        };
        entries.push((path, recipe));
    }
    let goal = Goal::new(PROFILE_ID, entries, vec![])
        .unwrap()
        .with_protected_names(ProtectedNames::new([FLEET_DIRECTORY]).unwrap())
        .unwrap();
    Request {
        goal,
        target: root.to_owned(),
        sources: vec![],
        verifier: Arc::new(SwiftyVerifier),
        local: Default::default(),
    }
}

struct CheckpointSignal(Arc<ScanProgress>);
impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CheckpointSignal {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().name() == super::scanner::CHECKPOINT_EVENT {
            use std::io::Write;
            let mut out = std::io::stdout().lock();
            writeln!(out, "{CHECKPOINT_LINE}{}", self.0.sample().bytes_read).unwrap();
            out.flush().unwrap();
            // Keep the scanner at the durable boundary until the parent kills this process.
            drop(out);
            std::thread::sleep(std::time::Duration::from_secs(30));
            panic!("parent did not interrupt the scanner");
        }
    }
}

#[tokio::test]
async fn killed_scan_reuses_committed_files() {
    use std::{
        io::{BufRead, BufReader},
        process::{Command, Stdio},
        time::Instant,
    };
    use tracing_subscriber::prelude::*;
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        let bytes = Arc::new(ScanProgress::default());
        tracing_subscriber::registry()
            .with(CheckpointSignal(bytes.clone()))
            .init();
        prepare(
            scan_request(std::path::Path::new(&root), false),
            CancellationToken::new(),
            bytes,
            InventoryPolicy::Preserve,
        )
        .await
        .unwrap();
        panic!("scan ended before the first checkpoint");
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("payload");
    fs::create_dir(&root).unwrap();
    if let Some(source) = std::env::var_os("FLEET_TEST_SCAN_SOURCE") {
        for entry in fs::read_dir(source)
            .unwrap()
            .map(std::result::Result::unwrap)
        {
            if entry.file_type().unwrap().is_file() {
                fs::copy(entry.path(), root.join(entry.file_name())).unwrap();
            }
        }
    } else {
        for index in 0..140 {
            fs::write(root.join(index.to_string()), format!("payload-{index}")).unwrap();
        }
    }
    let request = scan_request(&root, true);
    let bytes = Arc::new(ScanProgress::default());
    let started = Instant::now();
    assert!(prepare(
        request.clone(),
        CancellationToken::new(),
        bytes.clone(),
        InventoryPolicy::Preserve
    )
    .await
    .unwrap()
    .is_none());
    let cold_ms = started.elapsed().as_millis();
    let full = bytes.sample().bytes_read;
    let bytes = Arc::new(ScanProgress::default());
    fs::rename(
        root.join(FLEET_DIRECTORY),
        tmp.path().join("control-inventory"),
    )
    .unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "inspect::tests::killed_scan_reuses_committed_files",
            "--nocapture",
        ])
        .env(CHILD_ROOT, &root)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    let committed = loop {
        line.clear();
        assert_ne!(
            output.read_line(&mut line).unwrap(),
            0,
            "child exited before its first commit"
        );
        if let Some((_, n)) = line.trim().split_once(CHECKPOINT_LINE) {
            break n.parse::<u64>().unwrap();
        }
    };
    child.kill().unwrap();
    assert!(!child.wait().unwrap().success());
    let started = Instant::now();
    assert!(prepare(
        request,
        CancellationToken::new(),
        bytes.clone(),
        InventoryPolicy::Preserve
    )
    .await
    .unwrap()
    .is_none());
    let restarted = bytes.sample().bytes_read;
    assert_eq!(bytes.sample().total_bytes, Some(restarted));
    assert!(committed > 0 && restarted > 0);
    assert_eq!(committed + restarted, full);
    println!("cold_bytes={full} checkpoint_bytes={committed} restart_bytes={restarted} cold_ms={cold_ms} restart_ms={}",started.elapsed().as_millis());
}
