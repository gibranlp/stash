use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};

const REPO: &str = "gibranlp/stash";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_DOWNLOAD: u64 = 128 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Release {
    pub version: String,
    url: String,
    size: u64,
    digest: Option<String>,
    checksums_url: Option<String>,
    asset: String,
}

#[derive(Debug, Clone)]
pub enum UpdateProgress {
    Idle,
    Checking,
    Available {
        release: Release,
    },
    Error(String),
}

pub type UpdateSlot = Arc<Mutex<UpdateProgress>>;

pub fn new_slot() -> UpdateSlot {
    Arc::new(Mutex::new(UpdateProgress::Idle))
}

pub fn check_interval(state: &UpdateProgress) -> Duration {
    if matches!(state, UpdateProgress::Error(_)) {
        Duration::from_secs(15 * 60)
    } else {
        Duration::from_secs(6 * 60 * 60)
    }
}

fn asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("stash-linux-x86_64"),
        ("macos", "x86_64") => Some("stash-macos-x86_64"),
        ("macos", "aarch64") => Some("stash-macos-arm64"),
        ("windows", "x86_64") => Some("stash-windows-x86_64.exe"),
        _ => None,
    }
}

fn is_newer(current: &str, remote: &str) -> bool {
    fn parse(s: &str) -> Option<semver::Version> {
        // Release tags historically used both v0.x.y and stash-v0.x.y.
        let version = s
            .strip_prefix("stash-")
            .unwrap_or(s)
            .trim_start_matches('v');
        let (core, suffix) = version
            .find(['-', '+'])
            .map_or((version, ""), |i| version.split_at(i));
        let mut core = core.to_string();
        while core.matches('.').count() < 2 {
            core.push_str(".0");
        }
        semver::Version::parse(&format!("{core}{suffix}")).ok()
    }
    match (parse(current), parse(remote)) {
        (Some(current), Some(remote)) => remote.cmp_precedence(&current).is_gt(),
        _ => false,
    }
}

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<GithubAsset>,
}

#[derive(Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    size: u64,
    digest: Option<String>,
    state: String,
}

fn release_from_json(json: &str, current: &str, asset: &str) -> anyhow::Result<Option<Release>> {
    let release: GithubRelease =
        serde_json::from_str(json).context("Invalid GitHub release response")?;
    if release.draft || release.prerelease || !is_newer(current, &release.tag_name) {
        return Ok(None);
    }
    let binary = release
        .assets
        .iter()
        .find(|a| a.name == asset && a.state == "uploaded")
        .with_context(|| {
            format!(
                "Release {} has no uploaded {asset} asset yet",
                release.tag_name
            )
        })?;
    if binary.size == 0 || binary.size > MAX_DOWNLOAD {
        bail!("Invalid release asset size");
    }
    let digest = binary
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|d| valid_digest(d))
        .map(str::to_ascii_lowercase);
    let checksums_url = release
        .assets
        .iter()
        .find(|a| a.name == "SHA256SUMS" && a.state == "uploaded")
        .map(|a| a.browser_download_url.clone());
    if digest.is_none() && checksums_url.is_none() {
        bail!("Release has no SHA-256 checksum");
    }
    for url in std::iter::once(&binary.browser_download_url).chain(checksums_url.iter()) {
        let parsed = url::Url::parse(url)?;
        if parsed.scheme() != "https"
            || parsed.host_str() != Some("github.com")
            || !parsed
                .path()
                .starts_with(&format!("/{REPO}/releases/download/"))
        {
            bail!("Unexpected GitHub release download URL");
        }
    }
    Ok(Some(Release {
        version: release.tag_name,
        url: binary.browser_download_url.clone(),
        size: binary.size,
        digest,
        checksums_url,
        asset: asset.to_string(),
    }))
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .user_agent(&format!("stash/{CURRENT_VERSION}"))
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(30))
        .timeout(Duration::from_secs(180))
        .build()
}

// Claim the check before spawning so repeated keypresses/ticks cannot overlap.
fn begin_check(slot: &UpdateSlot) -> bool {
    let mut state = slot.lock().unwrap();
    if matches!(*state, UpdateProgress::Checking) {
        return false;
    }
    *state = UpdateProgress::Checking;
    true
}

pub fn spawn_check(slot: UpdateSlot) {
    if !begin_check(&slot) {
        return;
    }
    std::thread::spawn(move || {
        let result = (|| -> anyhow::Result<Option<Release>> {
            let asset =
                asset_name().context("Automatic updates are unavailable for this platform")?;
            fetch_release(CURRENT_VERSION, asset)
        })();
        match result {
            Ok(Some(release)) => *slot.lock().unwrap() = UpdateProgress::Available { release },
            Ok(None) => *slot.lock().unwrap() = UpdateProgress::Idle,
            Err(error) => *slot.lock().unwrap() = UpdateProgress::Error(format!("{error:#}")),
        }
    });
}

fn fetch_release(current: &str, asset: &str) -> anyhow::Result<Option<Release>> {
    let response = agent()
        .get(&format!(
            "https://api.github.com/repos/{REPO}/releases/latest"
        ))
        .set("Accept", "application/vnd.github+json")
        .call()
        .context("Could not check GitHub for updates")?;
    let mut json = String::new();
    response
        .into_reader()
        .take(2 * 1024 * 1024)
        .read_to_string(&mut json)?;
    release_from_json(&json, current, asset)
}

// Environment variables a relaunched Stash reads to report the update result.
pub const UPDATED_ENV: &str = "STASH_UPDATED_TO";
pub const FAILED_ENV: &str = "STASH_UPDATE_FAILED";

/// Runs after the TUI has closed: download, verify and install `release` with
/// progress on the plain terminal, then start Stash again with the same
/// arguments. Installing while Stash is closed avoids replacing an executable
/// the OS still has locked (Windows reports that as access denied).
pub fn install_and_restart(release: &Release) -> anyhow::Result<std::convert::Infallible> {
    let current_exe = std::env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .context("Cannot locate the installed Stash executable")?;
    #[cfg(target_os = "linux")]
    let install_path = std::path::PathBuf::from("/usr/bin/stash");
    #[cfg(not(target_os = "linux"))]
    let install_path = current_exe.clone();
    println!("Updating Stash {CURRENT_VERSION} → {}", release.version);
    let mut last_pct = None;
    let result = download_to(release, &install_path, &mut |downloaded| {
        let pct = downloaded.saturating_mul(100).checked_div(release.size).unwrap_or(0);
        if last_pct != Some(pct) {
            last_pct = Some(pct);
            print!("\r  Downloading... {pct:>3}%");
            let _ = std::io::stdout().flush();
        }
    });
    println!();
    let mut relaunch = std::process::Command::new(&current_exe);
    relaunch.args(std::env::args_os().skip(1));
    match result {
        Ok(()) => {
            relaunch = std::process::Command::new(&install_path);
            relaunch.args(std::env::args_os().skip(1));
            // Remove the old per-user copy so it cannot shadow /usr/bin/stash.
            #[cfg(target_os = "linux")]
            if dirs::home_dir().is_some_and(|home| current_exe == home.join(".local/bin/stash"))
                && current_exe != install_path
                && let Err(error) = std::fs::remove_file(&current_exe) {
                    eprintln!("  Could not remove the old copy at {}: {error}", current_exe.display());
            }
            println!("  Installed {}. Restarting Stash...", release.version);
            relaunch.env(UPDATED_ENV, &release.version).env_remove(FAILED_ENV);
        }
        Err(error) => {
            eprintln!("  Update failed: {error:#}");
            eprintln!("  Your current version was left untouched. Press Enter to reopen Stash.");
            let _ = std::io::stdin().read_line(&mut String::new());
            relaunch.env(FAILED_ENV, &release.version).env_remove(UPDATED_ENV);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // exec only returns on failure.
        Err(relaunch.exec()).context("Could not restart Stash; start it again manually")
    }
    #[cfg(not(unix))]
    {
        let status = relaunch
            .status()
            .context("Could not restart Stash; start it again manually")?;
        std::process::exit(status.code().unwrap_or(0));
    }
}

/// Windows keeps the previous executable beside the new one until the next start.
pub fn remove_previous_executable() {
    #[cfg(windows)]
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(exe.with_extension("old.exe"));
    }
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|c| c.is_ascii_hexdigit())
}

fn checksum_for_asset(manifest: &str, asset: &str) -> anyhow::Result<String> {
    for line in manifest.lines() {
        let mut fields = line.split_whitespace();
        if let (Some(hash), Some(name)) = (fields.next(), fields.next())
            && name.trim_start_matches('*') == asset
            && valid_digest(hash)
        {
            return Ok(hash.to_ascii_lowercase());
        }
    }
    bail!("SHA256SUMS has no valid checksum for {asset}")
}

fn download_to(release: &Release, current_exe: &Path, progress: &mut dyn FnMut(u64)) -> anyhow::Result<()> {
    // Create the temporary file alongside the executable before downloading.
    // This detects directory permissions early and keeps the final rename atomic.
    // System-wide installs (e.g. /usr/bin) are staged in the temp directory
    // instead and installed with administrator rights afterwards.
    let install_dir = current_exe.parent().context("Executable has no directory")?;
    let (mut staged, elevate) = match tempfile::NamedTempFile::new_in(install_dir) {
        Ok(staged) => (staged, false),
        #[cfg(unix)]
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => (
            tempfile::NamedTempFile::new().context("Could not create a temporary file")?,
            true,
        ),
        Err(error) => {
            return Err(error).context(
                "Stash's installation directory is not writable; update it using its package manager or reinstall with install.sh",
            );
        }
    };
    let agent = agent();
    let digest = match &release.digest {
        Some(digest) => digest.clone(),
        None => {
            let url = release
                .checksums_url
                .as_ref()
                .context("Missing checksum URL")?;
            let response = agent
                .get(url)
                .call()
                .context("Could not download SHA256SUMS")?;
            let mut manifest = String::new();
            response
                .into_reader()
                .take(64 * 1024)
                .read_to_string(&mut manifest)?;
            checksum_for_asset(&manifest, &release.asset)?
        }
    };
    let response = agent
        .get(&release.url)
        .call()
        .context("Could not download the update")?;
    if let Some(length) = response
        .header("Content-Length")
        .and_then(|v| v.parse::<u64>().ok())
        && length != release.size
    {
        bail!("Update size does not match GitHub's release metadata");
    }
    stage_download(response.into_reader(), &mut staged, release, &digest, progress)?;
    if elevate {
        #[cfg(unix)]
        return replace_elevated(&staged, current_exe);
    }
    replace(staged, current_exe)?;
    Ok(())
}

/// Installs a verified download into a directory only an administrator can
/// write to, asking for the password with sudo (or doas) on the terminal.
#[cfg(unix)]
fn replace_elevated(staged: &tempfile::NamedTempFile, current_exe: &Path) -> anyhow::Result<()> {
    let tool = ["sudo", "doas"]
        .into_iter()
        .find(|tool| {
            std::env::var_os("PATH").is_some_and(|path| {
                std::env::split_paths(&path).any(|dir| dir.join(tool).is_file())
            })
        })
        .with_context(|| {
            format!(
                "{} needs administrator rights and neither sudo nor doas is available",
                current_exe.display()
            )
        })?;
    println!();
    println!(
        "  {} is in a system directory; {tool} needs your password to install the update.",
        current_exe.display()
    );
    // Copy next to the target, then rename over it: atomic, and safe while
    // other Stash windows still run the old executable. Paths are passed as
    // arguments, never interpolated into the script.
    let status = std::process::Command::new(tool)
        .args(["sh", "-c"])
        .arg(r#"set -e; tmp="$2.stash-update"; cp -- "$1" "$tmp"; chmod 755 -- "$tmp"; mv -f -- "$tmp" "$2""#)
        .arg("sh")
        .arg(staged.path())
        .arg(current_exe)
        .status()
        .with_context(|| format!("Could not run {tool}"))?;
    if !status.success() {
        bail!("{tool} did not install the update (wrong password or permission denied)");
    }
    Ok(())
}

fn stage_download(
    mut reader: impl Read,
    staged: &mut tempfile::NamedTempFile,
    release: &Release,
    expected_digest: &str,
    progress: &mut dyn FnMut(u64),
) -> anyhow::Result<()> {
    let mut hasher = Sha256::new();
    let mut chunk = [0; 65536];
    let mut downloaded = 0u64;
    loop {
        let count = reader.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        downloaded += count as u64;
        if downloaded > release.size || downloaded > MAX_DOWNLOAD {
            bail!("Update download exceeds expected size");
        }
        hasher.update(&chunk[..count]);
        staged.write_all(&chunk[..count])?;
        progress(downloaded);
    }
    if downloaded == 0 || downloaded != release.size {
        bail!("Incomplete update download");
    }
    if format!("{:x}", hasher.finalize()) != expected_digest {
        bail!("Update SHA-256 checksum mismatch; installed Stash was left untouched");
    }
    staged.as_file().sync_all()?;
    Ok(())
}

fn replace(staged: tempfile::NamedTempFile, current_exe: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        staged
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o755))?;
    }
    // Windows refuses to overwrite a running executable but allows renaming it,
    // so move the old one aside first (another Stash window may still be open).
    #[cfg(windows)]
    let previous = {
        let previous = current_exe.with_extension("old.exe");
        let _ = std::fs::remove_file(&previous);
        std::fs::rename(current_exe, &previous)
            .context("Could not move the current Stash executable aside")?;
        previous
    };
    staged.persist(current_exe).map_err(|e| {
        #[cfg(windows)]
        let _ = std::fs::rename(&previous, current_exe);
        // PersistError retains the temporary file; dropping it removes it.
        anyhow::anyhow!("Could not replace Stash: {}. Check installation-directory permissions.", e.error)
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn release(bytes: &[u8]) -> Release {
        Release {
            version: "v9.0.0".into(),
            url: format!("https://github.com/{REPO}/releases/download/v9.0.0/stash-linux-x86_64"),
            size: bytes.len() as u64,
            digest: Some(format!("{:x}", Sha256::digest(bytes))),
            checksums_url: None,
            asset: "stash-linux-x86_64".into(),
        }
    }

    fn metadata() -> serde_json::Value {
        serde_json::json!({
            "tag_name": "v9.0.0", "draft": false, "prerelease": false,
            "assets": [{ "name": "stash-linux-x86_64", "size": 3, "state": "uploaded",
                "digest": format!("sha256:{:x}", Sha256::digest(b"new")),
                "browser_download_url": format!("https://github.com/{REPO}/releases/download/v9.0.0/stash-linux-x86_64") }]
        })
    }

    #[test]
    fn compares_versions_and_historical_prefixes() {
        assert!(is_newer("0.7.1", "v0.10.0"));
        assert!(is_newer("0.7.1", "stash-v0.7.2"));
        assert!(!is_newer("0.7", "v0.7.0"));
        assert!(!is_newer("0.7.1", "v0.7.1"));
        assert!(!is_newer("0.7.1", "v0.7.0"));
        assert!(!is_newer("0.7.1", "v0.7.1-beta.1"));
        assert!(!is_newer("0.7.1+local", "v0.7.1+github"));
        assert!(!is_newer("0.7.1", "release tomorrow"));
    }

    #[test]
    fn selects_uploaded_asset_and_uses_its_download_url() {
        let json = metadata();
        let selected = release_from_json(&json.to_string(), "0.7.1", "stash-linux-x86_64")
            .unwrap()
            .unwrap();
        assert_eq!(selected.url, json["assets"][0]["browser_download_url"]);
        assert_eq!(selected.size, 3);
        assert_eq!(selected.digest, release(b"new").digest);
        assert!(
            release_from_json(&json.to_string(), "9.0.0", "stash-linux-x86_64")
                .unwrap()
                .is_none()
        );
        assert!(release_from_json(&json.to_string(), "0.7.1", "stash-macos-arm64").is_err());
    }

    #[test]
    fn skips_drafts_and_prereleases() {
        for flag in ["draft", "prerelease"] {
            let mut json = metadata();
            json[flag] = true.into();
            assert!(
                release_from_json(&json.to_string(), "0.7.1", "stash-linux-x86_64")
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn incomplete_or_untrusted_release_is_an_error() {
        assert!(release_from_json("not JSON", "0.7.1", "stash-linux-x86_64").is_err());
        for (field, value) in [
            ("state", serde_json::json!("new")),
            ("size", serde_json::json!(0)),
            ("size", serde_json::json!(MAX_DOWNLOAD + 1)),
            ("digest", serde_json::Value::Null),
            (
                "browser_download_url",
                serde_json::json!("https://example.com/stash"),
            ),
        ] {
            let mut json = metadata();
            json["assets"][0][field] = value;
            assert!(
                release_from_json(&json.to_string(), "0.7.1", "stash-linux-x86_64").is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn older_releases_can_use_sha256sums() {
        let mut json = metadata();
        json["assets"][0]["digest"] = serde_json::Value::Null;
        json["assets"].as_array_mut().unwrap().push(serde_json::json!({
            "name": "SHA256SUMS", "size": 100, "state": "uploaded", "digest": null,
            "browser_download_url": format!("https://github.com/{REPO}/releases/download/v9.0.0/SHA256SUMS")
        }));
        let selected = release_from_json(&json.to_string(), "0.7.1", "stash-linux-x86_64")
            .unwrap()
            .unwrap();
        assert!(selected.digest.is_none() && selected.checksums_url.is_some());
        let hash = release(b"new").digest.unwrap();
        assert_eq!(
            checksum_for_asset(&format!("{hash}  stash-linux-x86_64\n"), &selected.asset).unwrap(),
            hash
        );
        assert_eq!(
            checksum_for_asset(&format!("{hash} *stash-linux-x86_64\r\n"), &selected.asset)
                .unwrap(),
            hash
        );
        assert!(checksum_for_asset(&format!("{hash}  another-app\n"), &selected.asset).is_err());
    }

    #[test]
    fn prevents_overlapping_checks() {
        let slot = new_slot();
        assert!(begin_check(&slot));
        assert!(!begin_check(&slot));
        *slot.lock().unwrap() = UpdateProgress::Error("offline".into());
        assert!(begin_check(&slot));
        assert!(
            check_interval(&UpdateProgress::Error("offline".into()))
                < check_interval(&UpdateProgress::Idle)
        );
    }

    #[test]
    fn invalid_downloads_preserve_installed_binary_and_clean_up() {
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("stash");
        std::fs::write(&installed, b"original executable").unwrap();
        for bytes in [b"".as_slice(), b"ne", b"new plus unexpected bytes", b"bad"] {
            let mut staged = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
            let staged_path = staged.path().to_path_buf();
            let descriptor = release(b"new");
            assert!(
                stage_download(
                    Cursor::new(bytes),
                    &mut staged,
                    &descriptor,
                    descriptor.digest.as_deref().unwrap(),
                    &mut |_| {}
                )
                .is_err()
            );
            drop(staged);
            assert!(!staged_path.exists());
            assert_eq!(std::fs::read(&installed).unwrap(), b"original executable");
        }
    }

    #[cfg(unix)]
    #[test]
    fn atomically_replaces_a_running_executable() {
        use std::io::ErrorKind;
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        use std::time::{Duration, Instant};

        let spawn = |command: &mut Command| {
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                match command.spawn() {
                    // A parallel test's fork can briefly inherit a writable
                    // descriptor for this fixture before exec closes it.
                    Err(error)
                        if error.kind() == ErrorKind::ExecutableFileBusy
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    result => return result.unwrap(),
                }
            }
        };

        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("stash");
        std::fs::copy("/bin/sleep", &installed).unwrap();
        let mut running = spawn(Command::new(&installed).arg("5"));
        let bytes = std::fs::read("/bin/true").unwrap();
        let descriptor = release(&bytes);
        let mut staged = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        stage_download(
            Cursor::new(bytes),
            &mut staged,
            &descriptor,
            descriptor.digest.as_deref().unwrap(),
            &mut |_| {},
        )
        .unwrap();
        replace(staged, &installed).unwrap();
        assert!(running.try_wait().unwrap().is_none());
        running.kill().unwrap();
        running.wait().unwrap();
        assert!(spawn(&mut Command::new(&installed)).wait().unwrap().success());
        assert_eq!(
            std::fs::metadata(&installed).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    #[ignore = "requires access to GitHub"]
    fn live_github_check() {
        // Test downloading and replacement in an isolated temp directory.
        // Never replace or execute the user's installed binary.
        let selected = fetch_release("0.0.0", asset_name().unwrap())
            .unwrap()
            .unwrap();
        assert!(is_newer("0.0.0", &selected.version));
        assert!(selected.size > 0);
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("stash");
        std::fs::write(&installed, b"old executable").unwrap();
        download_to(&selected, &installed, &mut |_| {}).unwrap();
        assert_eq!(std::fs::metadata(&installed).unwrap().len(), selected.size);
        let hash = format!("{:x}", Sha256::digest(std::fs::read(&installed).unwrap()));
        assert_eq!(Some(hash), selected.digest);
        println!(
            "GitHub release: {} ({} bytes)",
            selected.version, selected.size
        );
    }
}
