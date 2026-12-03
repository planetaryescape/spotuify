#![allow(clippy::panic, clippy::unwrap_used, clippy::expect_used)]
#![cfg(unix)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::TempDir;

const RETRY_AFTER_SECS: u64 = 8;
const FIXTURE_BEARER: &str = "spotuify-fixture-bearer";
const FIXTURE_PLAYLIST_A: &str = "fixtureCleanupA";
const FIXTURE_PLAYLIST_B: &str = "fixtureCleanupB";

#[derive(Clone)]
struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Option<Value>,
}

#[derive(Default)]
struct MockState {
    overrides: HashMap<String, Reply>,
    requests: Vec<(Instant, String, String, Option<String>)>,
}

struct MockSpotify {
    base: String,
    state: Arc<Mutex<MockState>>,
    stop: Arc<AtomicBool>,
}

impl MockSpotify {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        listener.set_nonblocking(true).expect("nonblocking");
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(MockState::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (thread_state, thread_stop) = (state.clone(), stop.clone());
        thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let state = thread_state.clone();
                        thread::spawn(move || serve(stream, &state));
                    }
                    Err(_) => sleep(Duration::from_millis(5)),
                }
            }
        });
        Self { base, state, stop }
    }

    fn set(&self, path: &str, reply: Reply) {
        self.state
            .lock()
            .unwrap()
            .overrides
            .insert(path.to_string(), reply);
    }

    fn clear(&self, path: &str) {
        self.state.lock().unwrap().overrides.remove(path);
    }

    fn count(&self, method: &str, path: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|(_, m, p, _)| m == method && p == path)
            .count()
    }

    fn bearers(&self) -> Vec<Option<String>> {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .map(|(_, _, _, auth)| auth.clone())
            .collect()
    }
}

impl Drop for MockSpotify {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn track(n: u32) -> Value {
    let id = format!("fixture-track-{n}");
    let uri = spotuify_core::ResourceUri::spotify(spotuify_core::MediaKind::Track, &id)
        .expect("valid fixture track ID");
    json!({
        "id": id,
        "uri": uri.to_string(),
        "name": format!("Fixture Song {n}"),
        "duration_ms": 180_000,
        "artists": [{"id": "fixture-artist", "uri": "spotify:artist:fixture-artist", "name": "Fixture Artist"}],
        "album": {"id": "fixture-album", "uri": "spotify:album:fixture-album", "name": "Fixture Album", "images": []}
    })
}

fn playlist_uri(id: &str) -> String {
    spotuify_core::ResourceUri::spotify(spotuify_core::MediaKind::Playlist, id)
        .expect("valid fixture playlist ID")
        .to_string()
}

fn playlist(id: &str) -> Value {
    json!({
        "id": id,
        "uri": playlist_uri(id),
        "name": format!("Cleanup {id}"),
        "owner": {"id": "fixture-user", "display_name": "Fixture"},
        "public": false,
        "collaborative": false,
        "snapshot_id": format!("{id}-snapshot"),
        "images": [],
        "items": {"total": 0, "href": ""}
    })
}

fn page(items: Vec<Value>) -> Value {
    json!({
        "items": items.clone(),
        "total": items.len(),
        "limit": 50,
        "offset": 0,
        "next": null,
        "previous": null,
        "href": ""
    })
}

fn default_reply(method: &str, path: &str) -> Reply {
    let ok = |body| Reply {
        status: 200,
        headers: Vec::new(),
        body: Some(body),
    };
    match (method, path) {
        ("GET", "/v1/me") => ok(json!({
            "id": "fixture-user",
            "display_name": "Fixture",
            "country": "GB",
            "product": "premium"
        })),
        ("GET", "/v1/me/player") => Reply {
            status: 204,
            headers: Vec::new(),
            body: None,
        },
        ("GET", "/v1/me/player/queue") => ok(json!({"currently_playing": null, "queue": []})),
        ("GET", "/v1/me/player/devices") => ok(json!({"devices": []})),
        ("GET", "/v1/me/tracks") => ok(page(vec![
            json!({"added_at": "2026-01-01T00:00:00Z", "track": track(1)}),
            json!({"added_at": "2026-01-02T00:00:00Z", "track": track(2)}),
        ])),
        ("GET", "/v1/search") => ok(json!({"tracks": page(vec![track(3)])})),
        ("GET", "/v1/me/playlists") => ok(page(vec![
            playlist(FIXTURE_PLAYLIST_A),
            playlist(FIXTURE_PLAYLIST_B),
        ])),
        ("GET", p) if p.starts_with("/v1/playlists/") && p.matches('/').count() == 3 => {
            ok(playlist(p.trim_start_matches("/v1/playlists/")))
        }
        ("DELETE", p) if p.starts_with("/v1/playlists/") && p.ends_with("/followers") => Reply {
            status: 200,
            headers: Vec::new(),
            body: None,
        },
        ("GET", "/v1/me/following") => ok(json!({
            "artists": {"items": [], "next": null, "total": 0, "cursors": {"after": null}, "limit": 50}
        })),
        ("GET", p) if p.starts_with("/v1/me/") => ok(page(Vec::new())),
        _ => Reply {
            status: 404,
            headers: Vec::new(),
            body: Some(json!({"error": {"status": 404, "message": "fixture: no route"}})),
        },
    }
}

fn serve(stream: TcpStream, state: &Mutex<MockState>) {
    stream.set_nonblocking(false).ok();
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() || request_line.is_empty() {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();
    let path = target.split('?').next().unwrap_or_default().to_string();
    let mut content_length = 0usize;
    let mut authorization = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() || line == "\r\n" || line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            let value = value.trim().to_string();
            match name.to_ascii_lowercase().as_str() {
                "content-length" => content_length = value.parse().unwrap_or(0),
                "authorization" => authorization = Some(value),
                _ => {}
            }
        }
    }
    let mut body = vec![0u8; content_length];
    let _ = reader.read_exact(&mut body);

    let reply = {
        let mut state = state.lock().unwrap();
        state
            .requests
            .push((Instant::now(), method.clone(), path.clone(), authorization));
        state
            .overrides
            .get(&path)
            .cloned()
            .unwrap_or_else(|| default_reply(&method, &path))
    };
    let payload = reply
        .body
        .as_ref()
        .map(|body| serde_json::to_vec(body).unwrap())
        .unwrap_or_default();
    let mut response = format!(
        "HTTP/1.1 {} Fixture\r\nconnection: close\r\ncontent-length: {}\r\n",
        reply.status,
        payload.len()
    );
    if reply.body.is_some() {
        response.push_str("content-type: application/json\r\n");
    }
    for (name, value) in &reply.headers {
        response.push_str(&format!("{name}: {value}\r\n"));
    }
    response.push_str("\r\n");
    let mut stream = stream;
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.write_all(&payload);
}

struct Fixture {
    root: TempDir,
    socket: PathBuf,
    mock: MockSpotify,
}

impl Fixture {
    fn new() -> Self {
        let root = TempDir::new_in("/tmp").expect("short fixture directory");
        Self {
            socket: root.path().join("daemon.sock"),
            root,
            mock: MockSpotify::start(),
        }
    }

    fn path(&self) -> &Path {
        self.root.path()
    }

    fn command(&self, args: &[&str]) -> Command {
        let root = self.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_spotuify"));
        command
            .args(args)
            .env("SPOTUIFY_FAKE_SPOTIFY", "1")
            .env("SPOTUIFY_FAKE_SPOTIFY_API_BASE", &self.mock.base)
            .env_remove("SPOTUIFY_FAKE_DATASET")
            .env_remove("SPOTUIFY_USE_FIRST_PARTY")
            .env("SPOTUIFY_INSTANCE", "spotuify-rate-limit-fixture")
            .env("SPOTUIFY_CLIENT_ID", "fake-client-id")
            .env("SPOTUIFY_RUNTIME_DIR", root.join("runtime"))
            .env("SPOTUIFY_SOCKET", &self.socket)
            .env("SPOTUIFY_DATA_DIR", root.join("data"))
            .env("SPOTUIFY_CACHE_DIR", root.join("cache-dir"))
            .env("SPOTUIFY_CONFIG_DIR", root.join("config-dir"))
            .env("SPOTUIFY_LOG_DIR", root.join("logs"))
            .env("SPOTUIFY_KEYCHAIN_SERVICE", "spotuify-rate-limit-fixture")
            .env("SPOTUIFY_CACHE_DB", root.join("cache.sqlite"))
            .env("SPOTUIFY_SEARCH_INDEX", root.join("index"))
            .env("SPOTUIFY_ANALYTICS_DB", root.join("analytics.sqlite"))
            .env("SPOTUIFY_CONFIG", root.join("spotuify.toml"));
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run spotuify")
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "spotuify {args:?} failed: {}\n{}",
            String::from_utf8_lossy(&output.stderr),
            self.daemon_log()
        );
        serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
            panic!(
                "spotuify {args:?} printed non-JSON ({err}): {}",
                String::from_utf8_lossy(&output.stdout)
            )
        })
    }

    fn daemon_log(&self) -> String {
        let mut log = String::new();
        if let Ok(entries) = std::fs::read_dir(self.path().join("logs")) {
            let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
            paths.sort();
            for path in paths {
                log.push_str(&std::fs::read_to_string(path).unwrap_or_default());
            }
        }
        log
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.command(&["daemon", "stop"]).output();
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn track_names(value: &Value) -> Vec<String> {
    let items = value
        .as_array()
        .or_else(|| value["items"].as_array())
        .cloned()
        .unwrap_or_default();
    items
        .iter()
        .filter_map(|item| {
            item["name"]
                .as_str()
                .or_else(|| item["title"].as_str())
                .map(str::to_string)
        })
        .collect()
}

fn rate_limited(retry_after_secs: u64) -> Reply {
    Reply {
        status: 429,
        headers: vec![("retry-after".to_string(), retry_after_secs.to_string())],
        body: Some(json!({"error": {"status": 429, "message": "API rate limit exceeded"}})),
    }
}

#[test]
fn rate_limited_search_reports_cooldown_serves_cache_and_recovers() {
    let fixture = Fixture::new();
    let search = |query: &str| {
        fixture.run(&[
            "search", query, "--type", "track", "--source", "remote", "--format", "json",
        ])
    };

    let warm = fixture.json(&[
        "search", "warm", "--type", "track", "--source", "remote", "--format", "json",
    ]);
    assert_eq!(track_names(&warm), vec!["Fixture Song 3"], "{warm:#}");
    let _ = fixture.run(&["sync", "library", "--format", "json"]);
    let cached = fixture.json(&["library", "tracks", "--format", "json"]);
    assert_eq!(
        track_names(&cached),
        vec!["Fixture Song 1", "Fixture Song 2"],
        "{cached:#}"
    );

    fixture
        .mock
        .set("/v1/search", rate_limited(RETRY_AFTER_SECS));
    let limited_at = Instant::now();
    let limited = search("cooldown");
    let stderr = String::from_utf8_lossy(&limited.stderr);
    assert_eq!(limited.status.code(), Some(6), "stderr: {stderr}");
    assert!(
        stderr.contains("rate limited")
            && stderr.contains(&format!("retry in {RETRY_AFTER_SECS}s")),
        "rate-limit feedback must name the cooldown: {stderr}"
    );
    let upstream_after_429 = fixture.mock.count("GET", "/v1/search");

    fixture.mock.clear("/v1/search");
    let repeat = search("cooldown");
    let repeat_stderr = String::from_utf8_lossy(&repeat.stderr);
    assert!(
        limited_at.elapsed() < Duration::from_secs(RETRY_AFTER_SECS - 5),
        "repeat must run while the cooldown exceeds the in-request sleep cap"
    );
    assert_eq!(repeat.status.code(), Some(6), "stderr: {repeat_stderr}");
    assert!(
        repeat_stderr.contains("retry in"),
        "cooldown feedback on repeat: {repeat_stderr}"
    );
    assert_eq!(
        fixture.mock.count("GET", "/v1/search"),
        upstream_after_429,
        "no upstream search request may be sent during Retry-After"
    );

    let cached = fixture.json(&["library", "tracks", "--format", "json"]);
    assert_eq!(track_names(&cached).len(), 2, "{cached:#}");
    let local = fixture.json(&[
        "search", "Fixture", "--type", "track", "--source", "local", "--format", "json",
    ]);
    assert!(!track_names(&local).is_empty(), "{local:#}");
    assert_eq!(
        fixture.mock.count("GET", "/v1/search"),
        upstream_after_429,
        "cached reads must not reach the rate-limited endpoint"
    );

    let cooldown_end = limited_at + Duration::from_secs(RETRY_AFTER_SECS);
    if let Some(left) = cooldown_end.checked_duration_since(Instant::now()) {
        sleep(left + Duration::from_millis(500));
    }
    let recovered = search("recovered");
    assert!(
        recovered.status.success(),
        "search must recover after Retry-After: {}",
        String::from_utf8_lossy(&recovered.stderr)
    );
    let recovered: Value = serde_json::from_slice(&recovered.stdout).unwrap();
    assert_eq!(track_names(&recovered), vec!["Fixture Song 3"]);
    assert_eq!(
        fixture.mock.count("GET", "/v1/search"),
        upstream_after_429 + 1,
        "recovery sends exactly one new upstream request"
    );

    let log = fixture.daemon_log();
    assert!(
        log.contains("Spotify rate-limit cooldown recorded")
            && log.contains(&format!("cooldown_ms={}", RETRY_AFTER_SECS * 1000)),
        "daemon log must record the cooldown duration"
    );
    assert!(
        log.contains("Spotify request skipped during rate-limit cooldown"),
        "daemon log must record the skipped request"
    );
    assert!(
        !log.contains(FIXTURE_BEARER),
        "daemon log must not contain the bearer"
    );
    assert!(fixture
        .mock
        .bearers()
        .iter()
        .all(|bearer| bearer.as_deref() == Some(&format!("Bearer {FIXTURE_BEARER}"))));
}

fn followers_path(id: &str) -> String {
    format!("/v1/playlists/{id}/followers")
}

fn unfollow_ops(fixture: &Fixture) -> Vec<(String, String, Option<String>)> {
    let ops = fixture.json(&["ops", "log", "--limit", "50", "--format", "json"]);
    let mut rows: Vec<_> = ops
        .as_array()
        .expect("ops log is an array")
        .iter()
        .filter(|op| op["kind"] == "playlist_unfollow")
        .map(|op| {
            (
                op["subject_uris"][0]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                op["status"].as_str().unwrap_or_default().to_string(),
                op["error_message"].as_str().map(str::to_string),
            )
        })
        .collect();
    rows.reverse();
    rows
}

#[test]
fn rate_limited_playlist_cleanup_holds_every_playlist_and_recovers() {
    let fixture = Fixture::new();
    let unfollow = |id: &str| {
        fixture.run(&[
            "playlist",
            "unfollow",
            &playlist_uri(id),
            "--yes",
            "--format",
            "json",
        ])
    };
    let _ = fixture.run(&["sync", "playlists", "--format", "json"]);
    let listed = fixture.json(&["playlists", "--format", "json"]);
    assert_eq!(listed.as_array().map(Vec::len), Some(2), "{listed:#}");

    let path_a = followers_path(FIXTURE_PLAYLIST_A);
    let path_b = followers_path(FIXTURE_PLAYLIST_B);
    fixture.mock.set(&path_a, rate_limited(RETRY_AFTER_SECS));
    let limited_at = Instant::now();

    let limited = unfollow(FIXTURE_PLAYLIST_A);
    let stderr = String::from_utf8_lossy(&limited.stderr);
    assert_eq!(limited.status.code(), Some(6), "stderr: {stderr}");
    assert!(
        stderr.contains(&format!("retry in {RETRY_AFTER_SECS}s")),
        "a rate-limited delete must not report success: {stderr}"
    );
    assert_eq!(fixture.mock.count("DELETE", &path_a), 1);

    let second = unfollow(FIXTURE_PLAYLIST_B);
    let second_stderr = String::from_utf8_lossy(&second.stderr);
    assert_eq!(second.status.code(), Some(6), "stderr: {second_stderr}");
    assert!(second_stderr.contains("retry in"), "{second_stderr}");
    assert_eq!(
        fixture.mock.count("DELETE", &path_b),
        0,
        "a second playlist's delete must wait out the same endpoint cooldown"
    );

    let repeat = unfollow(FIXTURE_PLAYLIST_A);
    assert_eq!(repeat.status.code(), Some(6));
    assert_eq!(
        fixture.mock.count("DELETE", &path_a),
        1,
        "no upstream retry during Retry-After"
    );
    assert!(
        limited_at.elapsed() < Duration::from_secs(RETRY_AFTER_SECS - 5),
        "cooldown checks must run while the cooldown exceeds the in-request sleep cap"
    );

    let a_uri = playlist_uri(FIXTURE_PLAYLIST_A);
    let b_uri = playlist_uri(FIXTURE_PLAYLIST_B);
    let ops = unfollow_ops(&fixture);
    let subjects: Vec<_> = ops.iter().map(|(uri, _, _)| uri.clone()).collect();
    assert_eq!(subjects, vec![a_uri.clone(), b_uri.clone(), a_uri.clone()]);
    assert!(
        ops.iter().all(|(_, status, error)| status == "failed"
            && error.as_deref().is_some_and(|e| e.contains("rate limited"))),
        "{ops:?}"
    );

    fixture.mock.clear(&path_a);
    let cooldown_end = limited_at + Duration::from_secs(RETRY_AFTER_SECS);
    if let Some(left) = cooldown_end.checked_duration_since(Instant::now()) {
        sleep(left + Duration::from_millis(500));
    }
    for id in [FIXTURE_PLAYLIST_A, FIXTURE_PLAYLIST_B] {
        let recovered = unfollow(id);
        assert!(
            recovered.status.success(),
            "unfollow {id} must recover after Retry-After: {}",
            String::from_utf8_lossy(&recovered.stderr)
        );
        let receipt: Value = serde_json::from_slice(&recovered.stdout).unwrap();
        assert_eq!(receipt["ok"], true, "{receipt:#}");
    }
    assert_eq!(fixture.mock.count("DELETE", &path_a), 2);
    assert_eq!(fixture.mock.count("DELETE", &path_b), 1);
    let ops = unfollow_ops(&fixture);
    assert_eq!(
        ops[3..]
            .iter()
            .map(|(uri, status, _)| (uri.as_str(), status.as_str()))
            .collect::<Vec<_>>(),
        vec![(a_uri.as_str(), "succeeded"), (b_uri.as_str(), "succeeded")]
    );

    let log = fixture.daemon_log();
    assert!(
        log.contains("Spotify request skipped during rate-limit cooldown")
            && log.contains(&format!("DELETE /playlists/{FIXTURE_PLAYLIST_B}/followers")),
        "daemon log must record the skipped second-playlist delete"
    );
    assert!(!log.contains(FIXTURE_BEARER));
}
