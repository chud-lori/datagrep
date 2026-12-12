use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::manifest::EngineManifest;

// `<platform>/<engine>=<sha256>` entries, comma or space separated, written by the release build.
const PINS: Option<&str> = option_env!("DATAGREP_ENGINE_PINS");
const RELEASES: &str = "https://github.com/chud-lori/datagrep/releases/download";
const FLATPAK_APP_ID: &str = "io.github.chud_lori.datagrep";
const MAX_BYTES: u64 = 256 << 20;

// The suffix of this build's release assets, e.g. `datagrep-sidecar-oracle-linux-x86_64`.
fn platform() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("macos-arm64"),
        ("macos", "x86_64") => Some("macos-x86_64"),
        ("linux", "x86_64") => Some("linux-x86_64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        _ => None,
    }
}

fn in_flatpak() -> bool {
    Path::new("/.flatpak-info").exists()
}

// The per-user cache: `<data dir>/datagrep/engines/<engine>/<sha256>/<program>`.
fn cache_root() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("datagrep").join("engines"))
}

// A malformed table refuses every engine rather than guessing which entry was meant.
fn pin_in(pins: Option<&str>, platform: &str, engine: &str) -> Result<Option<String>, String> {
    let mut found = None;
    for entry in pins
        .unwrap_or("")
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|e| !e.is_empty())
    {
        let bad = || format!("this build's engine pin `{entry}` is malformed");
        let (target, sha) = entry.split_once('=').ok_or_else(bad)?;
        let (plat, id) = target.split_once('/').ok_or_else(bad)?;
        let name = |s: &str| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        };
        if !name(plat)
            || !name(id)
            || sha.len() != 64
            || !sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(bad());
        }
        if plat == platform && id == engine && found.replace(sha.to_string()).is_some() {
            return Err(format!("this build pins the {engine} engine twice"));
        }
    }
    Ok(found)
}

fn pin(m: &EngineManifest) -> Result<Option<String>, String> {
    match platform() {
        Some(p) => pin_in(PINS, p, m.id),
        None => Ok(None),
    }
}

// Whether this build can download the engine: a pinned hash for this platform, outside Flatpak.
pub fn installable(m: &EngineManifest) -> bool {
    !in_flatpak() && cache_root().is_some() && matches!(pin(m), Ok(Some(_)))
}

fn cached_path(root: &Path, m: &EngineManifest, sha: &str) -> PathBuf {
    root.join(m.id).join(sha).join(m.program)
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// The cached binary for this build's pin, re-hashed so a changed file is never run.
fn cached_in(root: &Path, m: &EngineManifest, sha: &str) -> Result<Option<PathBuf>, String> {
    let path = cached_path(root, m, sha);
    if !path.is_file() {
        return Ok(None);
    }
    let actual =
        sha256_file(&path).map_err(|e| format!("could not read {}: {e}", path.display()))?;
    if actual != sha {
        return Err(format!(
            "the installed {} engine at {} does not match the hash this build pins; install it again",
            m.display_name,
            path.display()
        ));
    }
    Ok(Some(path))
}

pub(crate) fn cached(m: &EngineManifest) -> Result<Option<PathBuf>, String> {
    match (pin(m)?, cache_root()) {
        (Some(sha), Some(root)) => cached_in(&root, m, &sha),
        _ => Ok(None),
    }
}

// A download in progress: a 0600 temp file beside its final directory, hashed as it is written.
struct Staging {
    file: tempfile::NamedTempFile,
    hasher: Sha256,
    len: u64,
    target: PathBuf,
    expected: String,
}

impl Staging {
    fn new(root: &Path, m: &EngineManifest, sha: &str) -> Result<Self, String> {
        let dir = root.join(m.id);
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
        let file = tempfile::Builder::new()
            .prefix(".download-")
            .tempfile_in(&dir)
            .map_err(|e| format!("could not create a file in {}: {e}", dir.display()))?;
        Ok(Self {
            file,
            hasher: Sha256::new(),
            len: 0,
            target: cached_path(root, m, sha),
            expected: sha.to_string(),
        })
    }

    fn write(&mut self, chunk: &[u8]) -> Result<(), String> {
        self.len += chunk.len() as u64;
        if self.len > MAX_BYTES {
            return Err(format!("the download is larger than {MAX_BYTES} bytes"));
        }
        self.hasher.update(chunk);
        self.file
            .write_all(chunk)
            .map_err(|e| format!("could not write the download: {e}"))
    }

    // Dropping a Staging that never commits removes its temp file.
    fn commit(self) -> Result<PathBuf, String> {
        let actual = hex(&self.hasher.finalize());
        if actual != self.expected {
            return Err(format!(
                "the download's SHA-256 is {actual}, this build pins {}; refusing to install it",
                self.expected
            ));
        }
        let file = self.file;
        file.as_file()
            .sync_all()
            .map_err(|e| format!("could not write the download: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("could not mark the engine executable: {e}"))?;
        }
        let dir = self.target.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
        file.persist(&self.target)
            .map_err(|e| format!("could not install {}: {}", self.target.display(), e.error))?;
        Ok(self.target)
    }
}

fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        // Also refuses a redirect to plain http.
        .https_only(true)
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(60))
        .user_agent(concat!("datagrep/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("could not start the download: {e}"))
}

async fn download(url: &str, staging: &mut Staging) -> Result<(), String> {
    let failed = |e: reqwest::Error| format!("could not download {url}: {e}");
    let mut response = client()?
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(failed)?;
    if response.content_length().is_some_and(|n| n > MAX_BYTES) {
        return Err(format!("{url} is larger than {MAX_BYTES} bytes"));
    }
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        staging.write(&chunk)?;
    }
    Ok(())
}

// Downloads the engine this build pins, verifies it, and installs it into the per-user cache.
pub async fn install(m: &EngineManifest) -> Result<PathBuf, String> {
    if in_flatpak() {
        return Err(format!(
            "the Flatpak build does not download engines; install the {FLATPAK_APP_ID}.Engine.{} extension",
            m.id
        ));
    }
    let not_offered = || {
        format!(
            "this build offers no download of the {} engine",
            m.display_name
        )
    };
    let platform = platform().ok_or_else(not_offered)?;
    let sha = pin(m)?.ok_or_else(not_offered)?;
    let root = cache_root().ok_or("no per-user data directory to install engines into")?;
    if let Ok(Some(path)) = cached_in(&root, m, &sha) {
        return Ok(path);
    }
    let url = format!(
        "{RELEASES}/v{}/{}-{platform}",
        env!("CARGO_PKG_VERSION"),
        m.program
    );
    let mut staging = Staging::new(&root, m, &sha)?;
    download(&url, &mut staging).await?;
    staging.commit()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{CLICKHOUSE, ORACLE};

    fn sha_of(bytes: &[u8]) -> String {
        hex(&Sha256::digest(bytes))
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .map(|d| {
                d.filter_map(Result::ok)
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn pins_are_read_for_this_platform_and_engine_only() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let pins =
            format!("linux-x86_64/oracle={a}, macos-arm64/oracle={b} linux-x86_64/clickhouse={b}");
        assert_eq!(
            pin_in(Some(&pins), "linux-x86_64", "oracle").unwrap(),
            Some(a.clone())
        );
        assert_eq!(
            pin_in(Some(&pins), "macos-arm64", "oracle").unwrap(),
            Some(b.clone())
        );
        assert_eq!(
            pin_in(Some(&pins), "macos-arm64", "clickhouse").unwrap(),
            None
        );
        assert_eq!(pin_in(None, "macos-arm64", "oracle").unwrap(), None);
        // An engine this app has no manifest for is not an error.
        let later = format!("{pins} linux-x86_64/neo4j={a}");
        assert_eq!(
            pin_in(Some(&later), "linux-x86_64", "oracle").unwrap(),
            Some(a.clone())
        );
    }

    #[test]
    fn a_malformed_or_traversing_pin_refuses_every_engine() {
        let sha = "c".repeat(64);
        for pins in [
            format!("linux-x86_64/../oracle={sha}"),
            format!("linux-x86_64/oracle/../../x={sha}"),
            format!("../linux/oracle={sha}"),
            format!("linux-x86_64/ora.cle={sha}"),
            format!("linux-x86_64/oracle={}", "C".repeat(64)),
            format!("linux-x86_64/oracle={}", "c".repeat(63)),
            format!("linux-x86_64/oracle=../{}", "c".repeat(61)),
            format!("oracle={sha}"),
            format!("linux-x86_64/oracle={sha},linux-x86_64/oracle={sha}"),
        ] {
            assert!(
                pin_in(Some(&pins), "linux-x86_64", "oracle").is_err(),
                "{pins}"
            );
        }
    }

    #[test]
    fn a_verified_download_lands_executable_at_its_hash() {
        let root = tempfile::tempdir().unwrap();
        let body = b"#!/bin/sh\necho engine\n";
        let sha = sha_of(body);
        let mut staging = Staging::new(root.path(), &ORACLE, &sha).unwrap();
        staging.write(&body[..5]).unwrap();
        staging.write(&body[5..]).unwrap();
        let path = staging.commit().unwrap();
        assert_eq!(path, cached_path(root.path(), &ORACLE, &sha));
        assert_eq!(std::fs::read(&path).unwrap(), body);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
        assert_eq!(cached_in(root.path(), &ORACLE, &sha).unwrap(), Some(path));
        assert_eq!(leftovers(&root.path().join("oracle")), [sha]);
    }

    #[test]
    fn a_download_that_does_not_match_its_pin_is_refused_and_removed() {
        let root = tempfile::tempdir().unwrap();
        let sha = sha_of(b"the real engine");
        let mut staging = Staging::new(root.path(), &ORACLE, &sha).unwrap();
        staging.write(b"something else").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = staging
                .file
                .as_file()
                .metadata()
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o111, 0, "executable before it was verified");
        }
        let err = staging.commit().unwrap_err();
        assert!(err.contains("refusing"), "{err}");
        assert!(!cached_path(root.path(), &ORACLE, &sha).exists());
        assert_eq!(leftovers(&root.path().join("oracle")), Vec::<String>::new());
    }

    #[test]
    fn a_download_over_the_cap_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let mut staging = Staging::new(root.path(), &ORACLE, &"d".repeat(64)).unwrap();
        staging.len = MAX_BYTES;
        assert!(staging.write(b"x").is_err());
    }

    #[test]
    fn a_cached_engine_whose_bytes_changed_is_not_run() {
        let root = tempfile::tempdir().unwrap();
        let body = b"engine";
        let sha = sha_of(body);
        let mut staging = Staging::new(root.path(), &CLICKHOUSE, &sha).unwrap();
        staging.write(body).unwrap();
        let path = staging.commit().unwrap();
        std::fs::write(&path, b"tampered").unwrap();
        let err = cached_in(root.path(), &CLICKHOUSE, &sha).unwrap_err();
        assert!(err.contains("does not match"), "{err}");
        assert_eq!(
            cached_in(root.path(), &CLICKHOUSE, &sha_of(b"other")).unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn a_plain_http_url_is_refused_before_connecting() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!(
            "http://{}/datagrep-sidecar-oracle",
            listener.local_addr().unwrap()
        );
        let root = tempfile::tempdir().unwrap();
        let mut staging = Staging::new(root.path(), &ORACLE, &"e".repeat(64)).unwrap();
        let outcome =
            tokio::time::timeout(Duration::from_secs(2), download(&url, &mut staging)).await;
        assert!(matches!(outcome, Ok(Err(_))), "{outcome:?}");
        assert!(listener.accept().is_err(), "the http URL was dialled");
    }
}
