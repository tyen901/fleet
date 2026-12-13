use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const EXAMPLE_MOD_NAME: &str = "@Fleet-Example";
const DISABLED_MOD_NAME: &str = "@disabled";
const EXAMPLE_FILE_REL: &str = "addons\\hello.txt";
pub fn initial_file() -> &'static [u8] {
    static DATA: OnceLock<Vec<u8>> = OnceLock::new();
    DATA.get_or_init(|| {
        let mut bytes = vec![b'A'; swifty_artifacts::RAW_PART_SIZE as usize];
        bytes.extend_from_slice(b"fleet dummy file\n");
        bytes
    })
}
const EXAMPLE_MOD_MD5: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const UPDATED_FILE_BYTES: &[u8] = b"fleet updated file\n";
const UPDATED_MOD_MD5: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const RETAINED_FILE_REL: &str = "addons/retained.txt";

pub struct ExampleSwiftyRepoServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    revision: Arc<AtomicUsize>,
    repo_available: Arc<AtomicBool>,
    repos: Arc<[ExampleSwiftyRepo]>,
    fail_payload_after: Arc<Mutex<Option<PathBuf>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl ExampleSwiftyRepoServer {
    pub fn start() -> std::io::Result<Self> {
        Self::start_with_files(&[])
    }

    pub fn start_with_files(extra_files: &[(&str, &'static [u8])]) -> std::io::Result<Self> {
        Self::start_with_revisions(vec![
            ExampleSwiftyRepo::new(
                "0000000000000000000000000000000000000000",
                EXAMPLE_MOD_MD5,
                initial_file(),
                extra_files,
            ),
            ExampleSwiftyRepo::new(
                "1111111111111111111111111111111111111111",
                UPDATED_MOD_MD5,
                UPDATED_FILE_BYTES,
                &[],
            ),
        ])
    }

    pub fn start_interrupted_update() -> std::io::Result<Self> {
        let retained = [(RETAINED_FILE_REL, b"first".as_slice())];
        Self::start_with_revisions(vec![
            ExampleSwiftyRepo::new("a", EXAMPLE_MOD_MD5, b"first", &[]),
            ExampleSwiftyRepo::new("b", UPDATED_MOD_MD5, b"second", &retained),
            ExampleSwiftyRepo::new("c", "cccccccccccccccccccccccccccccccc", b"first", &retained),
        ])
    }

    fn start_with_revisions(repos: Vec<ExampleSwiftyRepo>) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let revision = Arc::new(AtomicUsize::new(0));
        let repo_available = Arc::new(AtomicBool::new(true));
        let repos: Arc<[_]> = repos.into();
        let fail_payload_after = Arc::new(Mutex::new(None));
        let handle = {
            let stop = Arc::clone(&stop);
            let revision = Arc::clone(&revision);
            let repo_available = Arc::clone(&repo_available);
            let repos = repos.clone();
            let fail_payload_after = fail_payload_after.clone();
            thread::spawn(move || {
                serve(
                    listener,
                    repos,
                    revision,
                    repo_available,
                    stop,
                    fail_payload_after,
                )
            })
        };

        Ok(Self {
            addr,
            stop,
            revision,
            repo_available,
            repos,
            fail_payload_after,
            handle: Some(handle),
        })
    }

    pub fn repo_url(&self) -> String {
        format!("http://{}/repo.json", self.addr)
    }

    pub fn example_file_target_path(&self) -> PathBuf {
        PathBuf::from(EXAMPLE_MOD_NAME)
            .join("addons")
            .join("hello.txt")
    }

    pub fn example_file_bytes(&self) -> &'static [u8] {
        self.repos[self.revision.load(Ordering::Acquire)].file_bytes
    }

    pub fn payload_bytes(&self) -> usize {
        self.repos[self.revision.load(Ordering::Acquire)]
            .served
            .load(Ordering::Relaxed)
    }

    pub fn payload_gets(&self) -> usize {
        self.repos[self.revision.load(Ordering::Acquire)]
            .gets
            .load(Ordering::Relaxed)
    }

    pub fn disabled_mod_requests(&self) -> usize {
        self.repos
            .iter()
            .map(|repo| repo.disabled_mod_requests.load(Ordering::Relaxed))
            .sum()
    }

    pub fn publish_update(&self) {
        self.revision.store(1, Ordering::Release);
    }

    pub fn retain_then_fail_update(&self, target: &std::path::Path) -> PathBuf {
        let published = target.join(EXAMPLE_MOD_NAME).join(RETAINED_FILE_REL);
        *self.fail_payload_after.lock().unwrap() = Some(published.clone());
        self.publish_update();
        published
    }

    pub fn publish_latest(&self) {
        *self.fail_payload_after.lock().unwrap() = None;
        self.revision.store(self.repos.len() - 1, Ordering::Release);
    }

    pub fn set_repo_available(&self, available: bool) {
        self.repo_available.store(available, Ordering::Release);
    }
}

impl Drop for ExampleSwiftyRepoServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct ExampleSwiftyRepo {
    repo_json: Vec<u8>,
    mod_srf: Vec<u8>,
    file_bytes: &'static [u8],
    payloads: BTreeMap<String, &'static [u8]>,
    served: AtomicUsize,
    gets: AtomicUsize,
    disabled_mod_requests: AtomicUsize,
}

impl ExampleSwiftyRepo {
    fn new(
        repo_checksum: &str,
        mod_checksum: &str,
        file_bytes: &'static [u8],
        extra_files: &[(&str, &'static [u8])],
    ) -> Self {
        let mod_checksum = md5_digest(mod_checksum);
        let repo = swifty_artifacts::RepoSpec {
            repo_name: "fleet-example-test-repo".to_string(),
            checksum: repo_checksum.to_string(),
            required_mods: vec![swifty_artifacts::RepoMod {
                mod_name: EXAMPLE_MOD_NAME.to_string(),
                checksum: mod_checksum,
                enabled: true,
            }],
            optional_mods: vec![swifty_artifacts::RepoMod {
                mod_name: DISABLED_MOD_NAME.into(),
                checksum: swifty_artifacts::Md5Digest::default(),
                enabled: false,
            }],
            icon_image_path: None,
            icon_image_checksum: None,
            repo_image_path: None,
            repo_image_checksum: None,
            required_dlcs: vec![],
            client_parameters: String::new(),
            repo_basic_authentication: None,
            version: String::new(),
            servers: vec![],
        };
        let mut payloads = BTreeMap::new();
        let mut files = Vec::new();
        for (path, bytes) in
            std::iter::once((EXAMPLE_FILE_REL, file_bytes)).chain(extra_files.iter().copied())
        {
            let (file_checksum, parts) = swifty_artifacts::swifty_file_info_from_bytes(path, bytes);
            files.push(swifty_artifacts::SrfFile {
                path: path.to_string(),
                length: bytes.len() as u64,
                checksum: file_checksum,
                r#type: None,
                parts,
            });
            let route = format!("/{EXAMPLE_MOD_NAME}/{}", path.replace('\\', "/"));
            payloads.insert(route, bytes);
        }
        let mod_manifest = swifty_artifacts::SrfMod {
            name: EXAMPLE_MOD_NAME.to_string(),
            checksum: mod_checksum,
            files,
        };

        Self {
            repo_json: serde_json::to_vec(&repo).expect("serialize repo.json"),
            mod_srf: serde_json::to_vec(&mod_manifest).expect("serialize mod.srf"),
            file_bytes,
            payloads,
            served: AtomicUsize::new(0),
            gets: AtomicUsize::new(0),
            disabled_mod_requests: AtomicUsize::new(0),
        }
    }

    fn response(&self, request: &str, repo_available: bool) -> Vec<u8> {
        let request = HttpRequest::parse(request);
        if request.path == format!("/{DISABLED_MOD_NAME}/mod.srf") {
            self.disabled_mod_requests.fetch_add(1, Ordering::Relaxed);
        }
        let payload = self.payloads.get(&request.path);
        let (status, content_type, body) = match request.path.as_str() {
            "/repo.json" if !repo_available => (
                "503 Service Unavailable",
                "text/plain",
                b"repository unavailable".to_vec(),
            ),
            "/repo.json" => (
                "200 OK",
                "application/json",
                self.repo_json.as_slice().to_vec(),
            ),
            path if path == format!("/{EXAMPLE_MOD_NAME}/mod.srf") => (
                "200 OK",
                "application/json",
                self.mod_srf.as_slice().to_vec(),
            ),
            _ if let Some(bytes) = payload => {
                ("200 OK", "application/octet-stream", bytes.to_vec())
            }
            _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
        };

        let (status, body, content_range) = if payload.is_some() {
            match requested_range(request.raw, body.len()) {
                Some((start, end)) => (
                    "206 Partial Content",
                    body[start..=end].to_vec(),
                    Some(format!(
                        "Content-Range: bytes {start}-{end}/{}\r\n",
                        body.len()
                    )),
                ),
                None => (status, body, None),
            }
        } else {
            (status, body, None)
        };

        if payload.is_some() && request.method == "GET" {
            self.served.fetch_add(body.len(), Ordering::Relaxed);
            self.gets.fetch_add(1, Ordering::Relaxed);
        }
        http_response(
            status,
            content_type,
            body,
            content_range,
            request.method == "HEAD",
        )
    }
}

struct HttpRequest<'a> {
    method: &'a str,
    path: String,
    raw: &'a str,
}

impl<'a> HttpRequest<'a> {
    fn parse(raw: &'a str) -> Self {
        let (method, raw_path) = raw
            .lines()
            .next()
            .and_then(|line| {
                let mut parts = line.split_whitespace();
                Some((parts.next()?, parts.next()?))
            })
            .unwrap_or(("GET", "/"));
        let path = raw_path.split_once('?').map_or(raw_path, |(path, _)| path);

        Self {
            method,
            path: path.to_string(),
            raw,
        }
    }
}

fn serve(
    listener: TcpListener,
    repos: Arc<[ExampleSwiftyRepo]>,
    revision: Arc<AtomicUsize>,
    repo_available: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    fail_payload_after: Arc<Mutex<Option<PathBuf>>>,
) {
    for stream in listener.incoming() {
        if stop.load(Ordering::Relaxed) {
            break;
        }

        let Ok(mut stream) = stream else {
            break;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut request = [0u8; 8192];
        let bytes_read = stream.read(&mut request).unwrap_or(0);
        if bytes_read == 0 {
            continue;
        }

        let request = String::from_utf8_lossy(&request[..bytes_read]);
        let selected = revision.load(Ordering::Acquire).min(repos.len() - 1);
        let failure_path = fail_payload_after.lock().unwrap().clone();
        let partial_update = HttpRequest::parse(&request);
        let response = match failure_path {
            Some(path)
                if partial_update.method == "GET"
                    && partial_update.path == format!("/{EXAMPLE_MOD_NAME}/addons/hello.txt") =>
            {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !path.is_file() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(10));
                }
                http_response("404 Not Found", "text/plain", vec![], None, false)
            }
            _ => repos[selected].response(&request, repo_available.load(Ordering::Acquire)),
        };
        let _ = stream.write_all(&response);
        let _ = stream.flush();
    }
}

fn http_response(
    status: &str,
    content_type: &str,
    body: Vec<u8>,
    content_range: Option<String>,
    head_only: bool,
) -> Vec<u8> {
    let content_len = body.len();
    let response_body = if head_only { Vec::new() } else { body };
    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{}Connection: close\r\n\r\n",
        content_len,
        content_range.unwrap_or_default()
    )
    .into_bytes();
    response.extend_from_slice(&response_body);
    response
}

fn requested_range(request: &str, len: usize) -> Option<(usize, usize)> {
    for line in request.lines() {
        let lower = line.to_ascii_lowercase();
        let Some(spec) = lower.strip_prefix("range: bytes=") else {
            continue;
        };
        let (start, end) = spec.split_once('-')?;
        let start = start.parse::<usize>().ok()?;
        let end = if end.is_empty() {
            len.checked_sub(1)?
        } else {
            end.parse::<usize>().ok()?
        };
        if start <= end && end < len {
            return Some((start, end));
        }
    }
    None
}

fn md5_digest(hex: &str) -> swifty_artifacts::Md5Digest {
    swifty_artifacts::Md5Digest::parse_hex(hex).expect("valid md5")
}
