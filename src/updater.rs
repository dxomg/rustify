//! Two-channel updater: stable GitHub Releases and nightly CI prereleases.
//! Both channels verify the downloaded archive's SHA256 against `SHA256SUMS.txt`
//! published with the release before installing anything.

use std::{
    fs,
    io::Read,
    path::Path,
    process::Stdio,
    time::Duration,
};

use sha2::{Digest, Sha256};

use crate::config::{Config, UpdateChannel};

const REPO: &str = "dxomg/rustify";
const API: &str = "https://api.github.com";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "rustify-updater";

/// Filename of the built archive for this platform (as produced by CI).
pub fn archive_name() -> Option<&'static str> {
    if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some("rustify-x86_64-pc-windows-msvc.zip")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("rustify-x86_64-unknown-linux-gnu.tar.gz")
    } else {
        None
    }
}

/// A discovered update ready to download, verify, and install.
#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub channel: UpdateChannel,
    pub label: String,
    pub download_url: String,
    /// SHA256 from `SHA256SUMS.txt` in the release.
    pub sha256: String,
    /// Inner build archive name.
    pub inner_archive: String,
}

fn api_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent(USER_AGENT)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

async fn get_json_opt(url: &str) -> Result<Option<serde_json::Value>, String> {
    let res = api_client()
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("GitHub request failed: {e}"))?;
    if res.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !res.status().is_success() {
        return Err(format!(
            "GitHub API returned HTTP {} for {}",
            res.status(),
            url.trim_start_matches(API)
        ));
    }
    res.json()
        .await
        .map(Some)
        .map_err(|e| format!("invalid GitHub response: {e}"))
}

async fn get_bytes(url: &str) -> Result<Vec<u8>, String> {
    let res = api_client()
        .get(url)
        .header("Accept", "application/octet-stream")
        .send()
        .await
        .map_err(|e| format!("download failed: {e}"))?;
    if !res.status().is_success() {
        return Err(format!(
            "download returned HTTP {} for {}",
            res.status(),
            url.trim_start_matches("https://github.com")
        ));
    }
    res.bytes()
        .await
        .map(|b| b.to_vec())
        .map_err(|e| format!("download read failed: {e}"))
}

fn state_path() -> Option<std::path::PathBuf> {
    Config::dir().ok().map(|d| d.join("update_state.json"))
}

fn last_nightly_hash() -> Option<String> {
    let json = fs::read_to_string(state_path()?).ok()?;
    serde_json::from_str::<serde_json::Value>(&json)
        .ok()?
        .get("nightly_sha256")?
        .as_str()
        .map(str::to_string)
}

fn remember_nightly_hash(hash: &str) {
    if let Some(path) = state_path() {
        let _ = fs::write(path, serde_json::json!({ "nightly_sha256": hash }).to_string());
    }
}

/// Compare dotted version strings (ignoring an optional leading `v`).
pub fn version_newer(candidate: &str, current: &str) -> bool {
    let parse = |v: &str| -> [u64; 3] {
        let mut out = [0u64; 3];
        for (i, part) in v
            .trim()
            .trim_start_matches('v')
            .split(|c: char| !c.is_ascii_digit())
            .filter(|s| !s.is_empty())
            .take(3)
            .enumerate()
        {
            out[i] = part.parse().unwrap_or(0);
        }
        out
    };
    parse(candidate) > parse(current)
}

/// Parse `<sha256>  <filename>` lines (SHA256SUMS.txt).
pub fn checksum_for(content: &str, filename: &str) -> Option<String> {
    let is_hash = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
    // Tolerate CI lines concatenated without a trailing newline by separating
    // a 64-hex hash that immediately follows a filename.
    let b = content.as_bytes();
    let mut normalized = String::with_capacity(content.len() + 1);
    for (i, &ch) in b.iter().enumerate() {
        if i > 0
            && !b[i - 1].is_ascii_whitespace()
            && i + 64 <= b.len()
            && (i + 64 == b.len() || b[i + 64].is_ascii_whitespace())
            && is_hash(&content[i..i + 64])
        {
            normalized.push(' ');
        }
        normalized.push(ch as char);
    }
    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    for (i, token) in tokens.iter().enumerate() {
        if is_hash(token) && tokens.get(i + 1).copied().unwrap_or("").trim_start_matches('*') == filename
        {
            return Some(token.to_ascii_lowercase());
        }
    }
    None
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Check the selected channel for a newer build.
pub async fn check(channel: UpdateChannel) -> Result<Option<UpdateInfo>, String> {
    if channel == UpdateChannel::Off {
        return Ok(None);
    }
    let Some(asset) = archive_name() else {
        return Err("automatic updates are not supported on this platform".into());
    };
    match channel {
        UpdateChannel::Release => {
            let Some(rel) = get_json_opt(&format!("{API}/repos/{REPO}/releases/latest")).await?
            else {
                return Ok(None); // no stable releases published yet
            };
            let tag = rel.get("tag_name").and_then(|v| v.as_str()).unwrap_or("");
            if !version_newer(tag, CURRENT_VERSION) {
                return Ok(None);
            }
            release_info(&rel, asset, channel, tag.to_string(), false).await
        }
        UpdateChannel::Nightly => {
            // CI publishes a rolling `nightly` prerelease on every push to main
            // (Actions artifact downloads themselves require auth, releases don't).
            let Some(rel) = get_json_opt(&format!("{API}/repos/{REPO}/releases/tags/nightly"))
                .await?
            else {
                return Ok(None);
            };
            let published = rel
                .get("published_at")
                .and_then(|v| v.as_str())
                .unwrap_or("nightly");
            release_info(
                &rel,
                asset,
                channel,
                format!("nightly ({published})"),
                true,
            )
            .await
        }
        UpdateChannel::Off => Ok(None),
    }
}

async fn release_info(
    rel: &serde_json::Value,
    asset: &str,
    channel: UpdateChannel,
    label: String,
    dedup_by_hash: bool,
) -> Result<Option<UpdateInfo>, String> {
    let assets = rel
        .get("assets")
        .and_then(|v| v.as_array())
        .ok_or("release has no assets")?;
    let url = assets
        .iter()
        .find(|a| a.get("name").and_then(|n| n.as_str()) == Some(asset))
        .and_then(|a| a.get("browser_download_url"))
        .and_then(|u| u.as_str())
        .ok_or_else(|| format!("{label} has no {asset}"))?;
    // SHA256 verification is mandatory for both channels.
    let sums_url = assets
        .iter()
        .find(|a| a.get("name").and_then(|n| n.as_str()) == Some("SHA256SUMS.txt"))
        .and_then(|a| a.get("browser_download_url"))
        .and_then(|u| u.as_str())
        .ok_or_else(|| format!("{label} is missing SHA256SUMS.txt"))?;
    let sums = get_bytes(sums_url).await?;
    let sha256 = checksum_for(&String::from_utf8_lossy(&sums), asset)
        .ok_or_else(|| format!("SHA256SUMS.txt has no checksum for {asset}"))?;
    if dedup_by_hash && last_nightly_hash().as_deref() == Some(sha256.as_str()) {
        return Ok(None);
    }
    Ok(Some(UpdateInfo {
        channel,
        label,
        download_url: url.to_string(),
        sha256,
        inner_archive: asset.to_string(),
    }))
}

/// Download the update, verify its SHA256 against SHA256SUMS.txt, and install.
pub async fn download_and_install(info: &UpdateInfo) -> Result<String, String> {
    let bytes = get_bytes(&info.download_url).await?;
    let actual = sha256_hex(&bytes);
    if !actual.eq_ignore_ascii_case(&info.sha256) {
        return Err(format!(
            "SHA256 mismatch: expected {}, got {actual} — update rejected",
            info.sha256
        ));
    }
    let binary = extract_binary(&bytes, &info.inner_archive)?;
    install_binary(&binary)?;
    if info.channel == UpdateChannel::Nightly {
        remember_nightly_hash(&info.sha256);
    }
    Ok(format!("Installed {} — restart rustify to run it", info.label))
}

/// Extract the `rustify` / `rustify.exe` binary from a zip or tar.gz archive.
pub fn extract_binary(archive: &[u8], name: &str) -> Result<Vec<u8>, String> {
    let want_exe = cfg!(windows);
    if name.ends_with(".zip") {
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(archive))
            .map_err(|e| format!("invalid zip: {e}"))?;
        for i in 0..zip.len() {
            let mut file = zip.by_index(i).map_err(|e| e.to_string())?;
            let base = Path::new(file.name())
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            if base == "rustify" || base == "rustify.exe" {
                if (base == "rustify.exe") != want_exe {
                    continue;
                }
                let mut out = Vec::new();
                file.read_to_end(&mut out).map_err(|e| e.to_string())?;
                if out.is_empty() {
                    return Err("archive contains an empty binary".into());
                }
                return Ok(out);
            }
        }
    } else if name.ends_with(".tar.gz") {
        let gz = flate2::read::GzDecoder::new(archive);
        let mut tar = tar::Archive::new(gz);
        for entry in tar.entries().map_err(|e| format!("invalid tar.gz: {e}"))? {
            let mut entry = entry.map_err(|e| e.to_string())?;
            let base = entry
                .path()
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_default();
            if base == "rustify" || base == "rustify.exe" {
                if (base == "rustify.exe") != want_exe {
                    continue;
                }
                let mut out = Vec::new();
                entry.read_to_end(&mut out).map_err(|e| e.to_string())?;
                if out.is_empty() {
                    return Err("archive contains an empty binary".into());
                }
                return Ok(out);
            }
        }
    }
    Err(format!("no rustify binary found in {name}"))
}

/// Stage the new binary next to the running executable and swap it in safely.
fn install_binary(binary: &[u8]) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot locate executable: {e}"))?;
    let staged = exe.with_extension(if cfg!(windows) { "exe.new" } else { "new" });
    fs::write(&staged, binary).map_err(|e| format!("cannot stage update: {e}"))?;

    #[cfg(windows)]
    {
        // Windows locks the running exe: spawn a detached PowerShell helper
        // that waits for this PID to exit, swaps the file, and relaunches.
        let exe_s = exe.to_string_lossy().replace('\'', "''");
        let staged_s = staged.to_string_lossy().replace('\'', "''");
        let pid = std::process::id();
        let cmd = format!(
            "$deadline = (Get-Date).AddSeconds(30); \
             while ((Get-Process -Id {pid} -ErrorAction SilentlyContinue) -and (Get-Date) -lt $deadline) {{ Start-Sleep -Milliseconds 200 }}; \
             Move-Item -Force -LiteralPath '{staged_s}' -Destination '{exe_s}'; \
             Start-Process -FilePath '{exe_s}'"
        );
        std::process::Command::new("powershell")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &cmd])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot spawn update helper: {e}"))?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        // `fs::write` creates 0644 files; add +x (like `chmod +x`) before swap.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&staged)
                .map(|m| m.permissions().mode())
                .unwrap_or(0o644);
            fs::set_permissions(&staged, fs::Permissions::from_mode(mode | 0o111))
                .map_err(|e| format!("cannot mark update executable: {e}"))?;
        }
        // On Unix, renaming over a running executable is allowed.
        fs::rename(&staged, &exe).map_err(|e| format!("cannot replace executable: {e}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(version_newer("v0.2.0", "0.1.0"));
        assert!(version_newer("0.1.1", "0.1.0"));
        assert!(!version_newer("v0.1.0", "0.1.0"));
        assert!(!version_newer("v0.0.9", "0.1.0"));
    }

    #[test]
    fn parses_sha256sums() {
        let text = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  rustify-x86_64-pc-windows-msvc.zip\n\
                    bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb  rustify-x86_64-unknown-linux-gnu.tar.gz\n";
        assert_eq!(
            checksum_for(text, "rustify-x86_64-pc-windows-msvc.zip").as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert!(checksum_for(text, "missing.zip").is_none());
        let joined = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  a.zipbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb  b.tar.gz";
        assert_eq!(checksum_for(joined, "b.tar.gz").as_deref(), Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
    }

    #[test]
    fn verifies_sha256() {
        assert_eq!(
            sha256_hex(b"hello"),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }

    #[test]
    fn extracts_binary_from_archives() {
        use std::io::Write;
        let bin_name = if cfg!(windows) { "rustify.exe" } else { "rustify" };
        let payload = b"fake binary bytes";

        let mut zip_bytes = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut zip_bytes));
            zip.start_file(bin_name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(payload).unwrap();
            zip.finish().unwrap();
        }
        assert_eq!(extract_binary(&zip_bytes, "test.zip").unwrap(), payload);

        let mut tar_bytes = Vec::new();
        {
            let gz = flate2::write::GzEncoder::new(&mut tar_bytes, flate2::Compression::default());
            let mut tar = tar::Builder::new(gz);
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            tar.append_data(&mut header, bin_name, &payload[..]).unwrap();
            tar.into_inner().unwrap().finish().unwrap();
        }
        assert_eq!(extract_binary(&tar_bytes, "test.tar.gz").unwrap(), payload);
    }
}
