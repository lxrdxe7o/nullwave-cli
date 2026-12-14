pub mod palette;

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, SystemTime};

use image::{DynamicImage, ImageReader, Limits};

use crate::config::write_atomic;
use palette::{Rgb, extract_accent};

const MAX_CACHE_ENTRIES: usize = 64;
const MAX_COVER_BYTES: usize = 10 * 1024 * 1024;
const MAX_IMAGE_DIM: u32 = 4096;
const MAX_DECODE_ALLOC: u64 = 64 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// Request queued to the cover art background worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetRequest {
    pub uri: String,
    pub cover_url: String,
}

/// Decoded cover art and derived accent color emitted by the background worker.
#[derive(Debug, Clone)]
pub struct AssetReady {
    pub uri: String,
    pub image: DynamicImage,
    pub accent: Rgb,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AssetError {
    UnsupportedUrl,
    Oversized,
    Fetch,
    Decode,
}

pub(crate) struct CoverCache {
    dir: PathBuf,
    max_entries: usize,
    access_seq: HashMap<PathBuf, u64>,
    next_seq: u64,
}

impl CoverCache {
    pub(crate) fn new(dir: PathBuf, max_entries: usize) -> Self {
        Self {
            dir,
            max_entries,
            access_seq: HashMap::new(),
            next_seq: 0,
        }
    }

    fn path_for(&self, cover_url: &str) -> PathBuf {
        self.dir.join(format!("{}.cover", fnv1a_64_hex(cover_url)))
    }

    fn bump_seq(&mut self, path: &Path) {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.access_seq.insert(path.to_path_buf(), self.next_seq);
    }

    fn load_valid(&mut self, path: &Path) -> Option<(DynamicImage, Rgb)> {
        let meta = fs::symlink_metadata(path).ok()?;
        if !meta.file_type().is_file() {
            return None;
        }
        if meta.len() > MAX_COVER_BYTES as u64 {
            let _ = fs::remove_file(path);
            self.access_seq.remove(path);
            return None;
        }
        let bytes = fs::read(path).ok()?;
        if bytes.len() > MAX_COVER_BYTES {
            let _ = fs::remove_file(path);
            self.access_seq.remove(path);
            return None;
        }
        match decode_cover_image(&bytes) {
            Ok(img) => {
                // Refresh both filesystem mtime and in-process sequence for deterministic LRU.
                if let Ok(file) = fs::OpenOptions::new().write(true).open(path) {
                    let _ = file.set_modified(SystemTime::now());
                }
                self.bump_seq(path);
                let accent = extract_accent(&img);
                Some((img, accent))
            }
            Err(_) => {
                // Delete corrupt cache files immediately so future requests can self-heal.
                let _ = fs::remove_file(path);
                self.access_seq.remove(path);
                None
            }
        }
    }

    fn store(&mut self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        write_atomic(path, ".cover", bytes, false)?;
        self.bump_seq(path);
        self.prune();
        Ok(())
    }

    fn prune(&mut self) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        let mut cached: Vec<(u64, SystemTime, PathBuf)> = entries
            .filter_map(|res| {
                let entry = res.ok()?;
                if !is_cover_cache_file(&entry.file_name()) {
                    return None;
                }
                if !entry.file_type().is_ok_and(|t| t.is_file()) {
                    return None;
                }
                let path = entry.path();
                let mtime = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                let seq = self.access_seq.get(&path).copied().unwrap_or(0);
                Some((seq, mtime, path))
            })
            .collect();

        if cached.len() <= self.max_entries {
            return;
        }
        // Order by in-process seq first (untouched entries have seq=0 and fall back to mtime).
        cached.sort();
        let evict_count = cached.len() - self.max_entries;
        for (_, _, path) in cached.into_iter().take(evict_count) {
            let _ = fs::remove_file(&path);
            self.access_seq.remove(&path);
        }
    }
}

fn is_cover_cache_file(name: &OsStr) -> bool {
    name.to_str().is_some_and(|s| {
        s.len() == 22
            && s.ends_with(".cover")
            && s[..16]
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

pub(crate) fn fnv1a_64_hex(input: &str) -> String {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0100_0000_01b3;
    let mut hash = OFFSET_BASIS;
    for &b in input.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{hash:016x}")
}

pub(crate) fn is_supported_http_url(url: &str) -> bool {
    let bytes = url.as_bytes();
    let rest = if bytes
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"https://"))
    {
        &url[8..]
    } else if bytes
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"http://"))
    {
        &url[7..]
    } else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.is_empty() && !host.chars().any(char::is_whitespace)
}

pub(crate) fn decode_cover_image(bytes: &[u8]) -> Result<DynamicImage, AssetError> {
    let mut reader = ImageReader::new(io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| AssetError::Decode)?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIM);
    limits.max_image_height = Some(MAX_IMAGE_DIM);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(limits);
    reader.decode().map_err(|_| AssetError::Decode)
}

pub(crate) fn fetch_and_decode_with<F>(
    cache: &mut CoverCache,
    cover_url: &str,
    fetcher: &mut F,
) -> Result<(DynamicImage, Rgb), AssetError>
where
    F: FnMut(&str) -> Result<Vec<u8>, AssetError>,
{
    if !is_supported_http_url(cover_url) {
        return Err(AssetError::UnsupportedUrl);
    }

    let cache_path = cache.path_for(cover_url);
    if let Some(hit) = cache.load_valid(&cache_path) {
        return Ok(hit);
    }

    let bytes = fetcher(cover_url)?;
    if bytes.len() > MAX_COVER_BYTES {
        return Err(AssetError::Oversized);
    }

    let image = decode_cover_image(&bytes)?;
    let accent = extract_accent(&image);
    // Caching failure is non-fatal; still deliver decoded artwork to the TUI.
    let _ = cache.store(&cache_path, &bytes);
    Ok((image, accent))
}

fn fetch_http(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, AssetError> {
    let mut response = agent.get(url).call().map_err(|_| AssetError::Fetch)?;
    if let Some(len) = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        && len > MAX_COVER_BYTES as u64
    {
        return Err(AssetError::Oversized);
    }
    response
        .body_mut()
        .with_config()
        .limit(MAX_COVER_BYTES as u64)
        .read_to_vec()
        .map_err(|err| {
            if matches!(err, ureq::Error::BodyExceedsLimit(_)) {
                AssetError::Oversized
            } else {
                AssetError::Fetch
            }
        })
}

/// Spawns a background thread that coalesces, caches, fetches, and decodes album covers.
pub fn spawn_asset_worker(cache_dir: PathBuf, out_tx: Sender<AssetReady>) -> Sender<AssetRequest> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(FETCH_TIMEOUT))
        .build()
        .into();
    spawn_asset_worker_with(cache_dir, out_tx, move |url| fetch_http(&agent, url))
}

pub(crate) fn spawn_asset_worker_with<F>(
    cache_dir: PathBuf,
    out_tx: Sender<AssetReady>,
    mut fetcher: F,
) -> Sender<AssetRequest>
where
    F: FnMut(&str) -> Result<Vec<u8>, AssetError> + Send + 'static,
{
    let (req_tx, req_rx) = mpsc::channel::<AssetRequest>();
    thread::Builder::new()
        .name("nullwave-assets".into())
        .spawn(move || {
            let mut cache = CoverCache::new(cache_dir, MAX_CACHE_ENTRIES);
            while let Ok(first) = req_rx.recv() {
                let mut latest = first;
                for newer in req_rx.try_iter() {
                    latest = newer;
                }
                if let Ok((image, accent)) =
                    fetch_and_decode_with(&mut cache, &latest.cover_url, &mut fetcher)
                    && out_tx
                        .send(AssetReady {
                            uri: latest.uri,
                            image,
                            accent,
                        })
                        .is_err()
                {
                    break;
                }
            }
        })
        .expect("failed to spawn asset worker thread");
    req_tx
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::tests::TempTestDir;
    use image::{ImageFormat, RgbImage};
    use std::fs;
    use std::io::Cursor;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };
    use std::time::Duration;

    fn encode_test_png(rgb: [u8; 3]) -> Vec<u8> {
        let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(8, 8, image::Rgb(rgb)));
        let mut bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
            .unwrap();
        bytes
    }

    fn encode_test_jpeg(rgb: [u8; 3]) -> Vec<u8> {
        let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(8, 8, image::Rgb(rgb)));
        let mut bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut bytes), ImageFormat::Jpeg)
            .unwrap();
        bytes
    }

    #[test]
    fn fnv1a_hash_and_url_scheme_validation() {
        let h1 = fnv1a_64_hex("https://i.scdn.co/image/abc");
        let h2 = fnv1a_64_hex("https://i.scdn.co/image/abd");
        assert_eq!(h1.len(), 16);
        assert!(
            h1.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert_eq!(h1, fnv1a_64_hex("https://i.scdn.co/image/abc"));
        assert_ne!(h1, h2);

        assert!(is_supported_http_url("https://i.scdn.co/image/abc"));
        assert!(is_supported_http_url("http://example.com/cover.jpg"));
        assert!(is_supported_http_url("HTTPS://EXAMPLE.COM/cover.jpg"));
        assert!(!is_supported_http_url("file:///etc/passwd"));
        assert!(!is_supported_http_url("ftp://example.com/a.png"));
        assert!(!is_supported_http_url("https://"));
        assert!(!is_supported_http_url(""));
    }

    #[test]
    fn fetch_and_decode_validates_rejects_oversized_and_cleans_corrupt_cache() {
        let dir = TempTestDir::new("fetch_decode_unit");
        let mut cache = CoverCache::new(dir.path().to_path_buf(), 64);

        let mut unused_fetcher = |_: &str| -> Result<Vec<u8>, AssetError> {
            panic!("fetcher must not be called for invalid URL");
        };
        assert_eq!(
            fetch_and_decode_with(&mut cache, "file:///etc/passwd", &mut unused_fetcher)
                .unwrap_err(),
            AssetError::UnsupportedUrl
        );
        assert_eq!(
            fetch_and_decode_with(&mut cache, "", &mut unused_fetcher).unwrap_err(),
            AssetError::UnsupportedUrl
        );

        let mut oversized_fetcher = |_: &str| Ok(vec![0u8; 10 * 1024 * 1024 + 1]);
        assert_eq!(
            fetch_and_decode_with(
                &mut cache,
                "https://cdn.example/huge",
                &mut oversized_fetcher
            )
            .unwrap_err(),
            AssetError::Oversized
        );

        let mut corrupt_fetcher = |_: &str| Ok(b"not-an-image".to_vec());
        assert_eq!(
            fetch_and_decode_with(&mut cache, "https://cdn.example/bad", &mut corrupt_fetcher)
                .unwrap_err(),
            AssetError::Decode
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);

        // Pre-seed corrupt cache file; when fetch subsequently fails, corrupt file is deleted.
        let valid_png = encode_test_png([20, 180, 150]);
        let mut ok_fetcher = |_: &str| Ok(valid_png.clone());
        assert!(
            fetch_and_decode_with(
                &mut cache,
                "https://cdn.example/corrupt_disk",
                &mut ok_fetcher
            )
            .is_ok()
        );
        let cached_path = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|x| x.path()))
            .find(|p| p.is_file())
            .unwrap();
        fs::write(&cached_path, b"corrupted").unwrap();

        let mut failing_fetcher = |_: &str| Err(AssetError::Fetch);
        assert_eq!(
            fetch_and_decode_with(
                &mut cache,
                "https://cdn.example/corrupt_disk",
                &mut failing_fetcher
            )
            .unwrap_err(),
            AssetError::Fetch
        );
        assert!(
            !cached_path.exists(),
            "corrupt cache file must be removed so it cannot poison future runs"
        );
    }

    #[test]
    fn worker_coalesces_burst_of_queued_requests_to_latest() {
        let dir = TempTestDir::new("asset_coalesce");
        let (out_tx, out_rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let fetched_urls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let fetched_urls_clone = Arc::clone(&fetched_urls);

        let png_a = encode_test_png([30, 180, 160]);
        let png_b = encode_test_png([210, 80, 50]);

        let req_tx = spawn_asset_worker_with(dir.path().to_path_buf(), out_tx, move |url| {
            fetched_urls_clone.lock().unwrap().push(url.to_owned());
            if url.ends_with("/0") {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                Ok(png_a.clone())
            } else {
                Ok(png_b.clone())
            }
        });

        req_tx
            .send(AssetRequest {
                uri: "spotify:track:0".into(),
                cover_url: "https://cdn.example/0".into(),
            })
            .unwrap();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        for i in 1..=5 {
            req_tx
                .send(AssetRequest {
                    uri: format!("spotify:track:{i}"),
                    cover_url: format!("https://cdn.example/{i}"),
                })
                .unwrap();
        }
        release_tx.send(()).unwrap();

        let first = out_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let latest = out_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(first.uri, "spotify:track:0");
        assert_eq!(latest.uri, "spotify:track:5");
        drop(req_tx);
        assert!(out_rx.recv().is_err());

        let urls = fetched_urls.lock().unwrap().clone();
        assert_eq!(urls, vec!["https://cdn.example/0", "https://cdn.example/5"]);
    }

    #[test]
    fn worker_disk_cache_hit_skips_network_fetch_and_decodes_jpeg() {
        let dir = TempTestDir::new("asset_cache_hit");
        let (out_tx, out_rx) = mpsc::channel();
        let fetch_count = Arc::new(AtomicUsize::new(0));
        let fetch_count_clone = Arc::clone(&fetch_count);
        let jpeg_bytes = encode_test_jpeg([40, 175, 190]);

        let req_tx = spawn_asset_worker_with(dir.path().to_path_buf(), out_tx, move |_url| {
            fetch_count_clone.fetch_add(1, Ordering::SeqCst);
            Ok(jpeg_bytes.clone())
        });

        req_tx
            .send(AssetRequest {
                uri: "spotify:track:a".into(),
                cover_url: "https://i.scdn.co/image/same".into(),
            })
            .unwrap();
        let first = out_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(first.uri, "spotify:track:a");
        assert_eq!(fetch_count.load(Ordering::SeqCst), 1);

        req_tx
            .send(AssetRequest {
                uri: "spotify:track:b".into(),
                cover_url: "https://i.scdn.co/image/same".into(),
            })
            .unwrap();
        let second = out_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(second.uri, "spotify:track:b");
        assert_eq!(second.accent, first.accent);
        assert_eq!(fetch_count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn worker_enforces_64_file_lru_cap_and_preserves_hit_and_non_cover_files() {
        let dir = TempTestDir::new("asset_lru");
        // Simulate log/pid files co-located in cache_dir on macOS/Windows.
        let log_file = dir.path().join("soloist.log");
        fs::write(&log_file, "daemon log\n").unwrap();

        let (out_tx, out_rx) = mpsc::channel();
        let fetch_count = Arc::new(AtomicUsize::new(0));
        let fetch_count_clone = Arc::clone(&fetch_count);
        let png = encode_test_png([90, 160, 200]);

        let req_tx = spawn_asset_worker_with(dir.path().to_path_buf(), out_tx, move |_url| {
            fetch_count_clone.fetch_add(1, Ordering::SeqCst);
            Ok(png.clone())
        });

        for i in 0..64 {
            req_tx
                .send(AssetRequest {
                    uri: format!("spotify:track:{i}"),
                    cover_url: format!("https://cdn.example/cover/{i}"),
                })
                .unwrap();
            out_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        assert_eq!(fetch_count.load(Ordering::SeqCst), 64);

        // Cache hit on cover 0 refreshes its recency ahead of cover 1.
        req_tx
            .send(AssetRequest {
                uri: "spotify:track:hit0".into(),
                cover_url: "https://cdn.example/cover/0".into(),
            })
            .unwrap();
        out_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(fetch_count.load(Ordering::SeqCst), 64);

        // Adding cover 64 must evict cover 1 (oldest), keeping cover 0 and soloist.log.
        req_tx
            .send(AssetRequest {
                uri: "spotify:track:64".into(),
                cover_url: "https://cdn.example/cover/64".into(),
            })
            .unwrap();
        out_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(fetch_count.load(Ordering::SeqCst), 65);

        let cache_files: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| {
                let name = e.ok()?.file_name();
                let s = name.to_string_lossy();
                (s != "soloist.log").then(|| s.into_owned())
            })
            .collect();
        assert_eq!(cache_files.len(), 64);
        assert!(log_file.exists(), "non-cover files must never be evicted");

        // Cover 0 is still cached (fetch count stays 65).
        req_tx
            .send(AssetRequest {
                uri: "spotify:track:check0".into(),
                cover_url: "https://cdn.example/cover/0".into(),
            })
            .unwrap();
        out_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(fetch_count.load(Ordering::SeqCst), 65);

        // Cover 1 was evicted, so requesting it triggers a new fetch (66).
        req_tx
            .send(AssetRequest {
                uri: "spotify:track:check1".into(),
                cover_url: "https://cdn.example/cover/1".into(),
            })
            .unwrap();
        out_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(fetch_count.load(Ordering::SeqCst), 66);
    }

    #[test]
    fn worker_survives_failures_and_processes_subsequent_valid_requests() {
        let dir = TempTestDir::new("asset_resilience");
        let (out_tx, out_rx) = mpsc::channel();
        let (attempt_tx, attempt_rx) = mpsc::channel();
        let valid_png = encode_test_png([50, 190, 120]);

        let req_tx = spawn_asset_worker_with(dir.path().to_path_buf(), out_tx, move |url| {
            let _ = attempt_tx.send(url.to_owned());
            if url.ends_with("/neterr") {
                Err(AssetError::Fetch)
            } else if url.ends_with("/corrupt") {
                Ok(b"not-a-valid-image".to_vec())
            } else if url.ends_with("/oversized") {
                Ok(vec![0u8; 10 * 1024 * 1024 + 1])
            } else {
                Ok(valid_png.clone())
            }
        });

        // Pre-seed a corrupt cache file for "/healed" and verify it self-heals on valid fetch.
        req_tx
            .send(AssetRequest {
                uri: "spotify:track:seed".into(),
                cover_url: "https://cdn.example/healed".into(),
            })
            .unwrap();
        out_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            attempt_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            "https://cdn.example/healed"
        );
        let cache_entry = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|x| x.path()))
            .find(|p| p.is_file())
            .unwrap();
        fs::write(&cache_entry, b"corrupt-bytes").unwrap();

        // Each failing request executes individually without coalescing away failures.
        for (uri, url) in [
            ("spotify:track:neterr", "https://cdn.example/neterr"),
            ("spotify:track:corrupt", "https://cdn.example/corrupt"),
            ("spotify:track:oversized", "https://cdn.example/oversized"),
        ] {
            req_tx
                .send(AssetRequest {
                    uri: uri.into(),
                    cover_url: url.into(),
                })
                .unwrap();
            assert_eq!(
                attempt_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
                url
            );
        }

        // Unsupported schemes also never crash the worker.
        req_tx
            .send(AssetRequest {
                uri: "spotify:track:badscheme".into(),
                cover_url: "file:///etc/passwd".into(),
            })
            .unwrap();
        req_tx
            .send(AssetRequest {
                uri: "spotify:track:healed".into(),
                cover_url: "https://cdn.example/healed".into(),
            })
            .unwrap();
        let healed = out_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(healed.uri, "spotify:track:healed");
        assert!(healed.accent.g > healed.accent.r);
    }

    #[test]
    fn public_worker_fetches_over_local_http_and_ignores_http_404() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let dir = TempTestDir::new("asset_local_http");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let valid_png = encode_test_png([35, 170, 210]);
        let (handled_tx, handled_rx) = mpsc::channel();

        let server = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req_buf = [0u8; 1024];
                let n = stream.read(&mut req_buf).unwrap_or(0);
                let req_text = String::from_utf8_lossy(&req_buf[..n]);
                if req_text.starts_with("GET /missing ") {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                } else {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        valid_png.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&valid_png);
                }
                let _ = handled_tx.send(());
            }
        });

        let (out_tx, out_rx) = mpsc::channel();
        let req_tx = spawn_asset_worker(dir.path().to_path_buf(), out_tx);

        // First request hits 404 and must be ignored without crashing worker.
        req_tx
            .send(AssetRequest {
                uri: "spotify:track:missing".into(),
                cover_url: format!("http://{addr}/missing"),
            })
            .unwrap();
        handled_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Second request hits 200 PNG and produces the only AssetReady event.
        req_tx
            .send(AssetRequest {
                uri: "spotify:track:ok".into(),
                cover_url: format!("http://{addr}/cover.png"),
            })
            .unwrap();
        handled_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let ready = out_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(ready.uri, "spotify:track:ok");
        assert!(ready.accent.b > ready.accent.r);

        drop(req_tx);
        assert!(out_rx.recv().is_err());
        server.join().unwrap();
    }

    #[test]
    fn decode_cover_image_rejects_oversized_dimensions() {
        // Crafted tiny-byte PNG header claiming 8192x8192 dimensions must fail without large alloc.
        let mut bomb = encode_test_png([40, 160, 200]);
        bomb[16..20].copy_from_slice(&8192_u32.to_be_bytes());
        bomb[20..24].copy_from_slice(&8192_u32.to_be_bytes());
        let mut crc: u32 = 0xffff_ffff;
        for &byte in &bomb[12..29] {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        bomb[29..33].copy_from_slice(&(!crc).to_be_bytes());
        assert_eq!(decode_cover_image(&bomb).unwrap_err(), AssetError::Decode);

        let mut wide_bytes = Vec::new();
        DynamicImage::ImageRgb8(RgbImage::from_pixel(4097, 1, image::Rgb([40, 160, 200])))
            .write_to(&mut Cursor::new(&mut wide_bytes), ImageFormat::Png)
            .unwrap();
        assert_eq!(
            decode_cover_image(&wide_bytes).unwrap_err(),
            AssetError::Decode
        );

        let mut tall_bytes = Vec::new();
        DynamicImage::ImageRgb8(RgbImage::from_pixel(1, 4097, image::Rgb([40, 160, 200])))
            .write_to(&mut Cursor::new(&mut tall_bytes), ImageFormat::Png)
            .unwrap();
        assert_eq!(
            decode_cover_image(&tall_bytes).unwrap_err(),
            AssetError::Decode
        );

        let mut ok_bytes = Vec::new();
        DynamicImage::ImageRgb8(RgbImage::from_pixel(4096, 1, image::Rgb([40, 160, 200])))
            .write_to(&mut Cursor::new(&mut ok_bytes), ImageFormat::Png)
            .unwrap();
        assert!(decode_cover_image(&ok_bytes).is_ok());
    }

    #[test]
    fn prune_orders_by_seq_before_mtime_and_untouched_by_mtime() {
        let dir = TempTestDir::new("asset_seq_prune");
        let valid_png = encode_test_png([60, 170, 140]);
        let mut cache = CoverCache::new(dir.path().to_path_buf(), 2);

        let url_pre_old = "https://cdn.example/pre_old";
        let url_pre_new = "https://cdn.example/pre_new";
        let pre_old_path = cache.path_for(url_pre_old);
        let pre_new_path = cache.path_for(url_pre_new);
        fs::write(&pre_old_path, &valid_png).unwrap();
        fs::write(&pre_new_path, &valid_png).unwrap();
        let now = SystemTime::now();
        fs::OpenOptions::new()
            .write(true)
            .open(&pre_old_path)
            .unwrap()
            .set_modified(now - Duration::from_secs(120))
            .unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&pre_new_path)
            .unwrap()
            .set_modified(now - Duration::from_secs(60))
            .unwrap();

        // Storing live_a (seq=1) even with older mtime must evict untouched pre_old (seq=0, older mtime).
        let url_a = "https://cdn.example/live_a";
        let path_a = cache.path_for(url_a);
        cache.store(&path_a, &valid_png).unwrap();
        assert!(!pre_old_path.exists());
        assert!(pre_new_path.exists());
        assert!(path_a.exists());

        // Store live_b (seq=2), then hit live_a (seq=3) and force live_a's mtime older than live_b's.
        let url_b = "https://cdn.example/live_b";
        let path_b = cache.path_for(url_b);
        cache.store(&path_b, &valid_png).unwrap();
        assert!(!pre_new_path.exists());
        assert!(cache.load_valid(&path_a).is_some());
        fs::OpenOptions::new()
            .write(true)
            .open(&path_a)
            .unwrap()
            .set_modified(now - Duration::from_secs(3600))
            .unwrap();

        // Storing live_c (seq=4) must evict live_b (seq=2), keeping live_a (seq=3) despite older mtime.
        let url_c = "https://cdn.example/live_c";
        let path_c = cache.path_for(url_c);
        cache.store(&path_c, &valid_png).unwrap();
        assert!(!path_b.exists(), "older seq entry must be evicted first");
        assert!(
            path_a.exists(),
            "higher seq entry must survive despite older mtime"
        );
        assert!(path_c.exists());
    }

    #[cfg(unix)]
    #[test]
    fn load_valid_ignores_symlinks_without_touching_target() {
        let dir = TempTestDir::new("asset_symlink");
        let target = dir.path().join("outside.png");
        let valid_png = encode_test_png([70, 150, 210]);
        fs::write(&target, &valid_png).unwrap();

        let mut cache = CoverCache::new(dir.path().to_path_buf(), 64);
        let link_path = cache.path_for("https://cdn.example/symlinked");
        std::os::unix::fs::symlink(&target, &link_path).unwrap();

        assert!(cache.load_valid(&link_path).is_none());
        assert!(target.exists());
        assert!(link_path.symlink_metadata().is_ok());
    }

    #[test]
    fn public_worker_follows_redirect_and_rejects_oversized_content_length() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let dir = TempTestDir::new("asset_http_redirect_limit");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let valid_png = encode_test_png([35, 190, 140]);
        let (handled_tx, handled_rx) = mpsc::channel();

        let server = thread::spawn(move || {
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req_buf = [0u8; 1024];
                let n = stream.read(&mut req_buf).unwrap_or(0);
                let req_text = String::from_utf8_lossy(&req_buf[..n]);
                if req_text.starts_with("GET /redirect ") {
                    let _ = stream.write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: /final.png\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                } else if req_text.starts_with("GET /too-big ") {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 20971520\r\nConnection: close\r\n\r\n",
                    );
                } else {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        valid_png.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&valid_png);
                }
                let _ = handled_tx.send(());
            }
        });

        let (out_tx, out_rx) = mpsc::channel();
        let req_tx = spawn_asset_worker(dir.path().to_path_buf(), out_tx);

        // 1. 302 redirect -> /final.png succeeds.
        req_tx
            .send(AssetRequest {
                uri: "spotify:track:redir".into(),
                cover_url: format!("http://{addr}/redirect"),
            })
            .unwrap();
        handled_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        handled_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let redir_ready = out_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(redir_ready.uri, "spotify:track:redir");

        // 2. Declared Content-Length > 10 MiB is rejected directly as AssetError::Oversized before reading body.
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(FETCH_TIMEOUT))
            .build()
            .into();
        assert_eq!(
            fetch_http(&agent, &format!("http://{addr}/too-big")).unwrap_err(),
            AssetError::Oversized
        );
        handled_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // 3. Subsequent valid request still succeeds.
        req_tx
            .send(AssetRequest {
                uri: "spotify:track:after".into(),
                cover_url: format!("http://{addr}/after.png"),
            })
            .unwrap();
        handled_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let after_ready = out_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(after_ready.uri, "spotify:track:after");

        drop(req_tx);
        assert!(out_rx.recv().is_err());
        server.join().unwrap();
    }
}
