//! Two-channel updater: stable GitHub Releases (with SHA256SUMS verification)
//! and nightly GitHub Actions artifacts (with CI-generated .sha256 verification).

use std::{fs, io::Read, path::Path, time::Duration};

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

/// Name of the GitHub Actions artifact containing this platform's archive.
pub fn artifact_name() -> Option<&'static str> {
    archive_name().map(|name| name.trim_end_matches(".zip").trim_end_matches(".tar.gz"))
}

/// A discovered update ready to download, verify, and install.
#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub channel: UpdateChannel,
    pub label: String,
    /// URL of the release asset or the Actions artifact zip.
    pub download_url: String,
    /// Release channel: SHA256 from `SHA256SUMS.txt`; nightly: `None`
    /// (checksum is read from the `.sha256` file inside the artifact zip).
    pub sha256: Option<String>,
    /// Inner build archive name (release asset or file inside artifact zip).
    pub inner_archive: String,
    /// Nightly run id to remember after installing.
    pub nightly_run_id: Option<u64>,
}

fn api_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent(USER_AGENT)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

async fn get_json(url: &str) -> Result<serde_json::Value, String> {
    let res = api_client()
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("GitHub request failed: {e}"))?;
    if !res.status().is_success() {
        return Err(format!("GitHub API returned HTTP {}", res.status()));
    }
    res.json()
        .await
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
        return Err(format!("download returned HTTP {}", res.status()));
    }
    res.bytes()
        .await
        .map(|b| b.to_vec())
        .map_err(|e| format!("download read failed: {e}"))
}

fn state_path() -> Option<std::path::PathBuf> {
    Config::dir().ok().map(|d| d.join("update_state.json"))
}

fn last_nightly_id() -> Option<u64> {
    let json = fs::read_to_string(state_path()?).ok()?;
    serde_json::from_str::<serde_json::Value>(&json)
        .ok()?
        .get("nightly_run_id")?
        .as_u64()
}

fn remember_nightly_id(id: u64) {
    if let Some(path) = state_path() {
        let _ = fs::write(&path, serde_json::json!({ "nightly_run_id": id }).to_string());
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

/// Parse `<sha256>  <filename>` lines (SHA256SUMS.txt or CI `.sha256` file).
pub fn checksum_for(content: &str, filename: &str) -> Option<String> {
    content.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) && name == filename {
            Some(hash.to_ascii_lowercase())
        } else {
            None
        }
    })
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
        UpdateChannel::Release => check_release(asset).await,
        UpdateChannel::Nightly => check_nightly(asset).await,
        UpdateChannel::Off => Ok(None),
    }
}

async fn check_release(asset: &str) -> Result<Option<UpdateInfo>, String> {
    let rel = get_json(&format!("{API}/repos/{REPO}/releases/latest")).await?;
    let tag = rel
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !version_newer(tag, CURRENT_VERSION) {
        return Ok(None);
    }
    let assets = rel
        .get("assets")
        .and_then(|v| v.as_array())
        .ok_or("release has no assets")?;
    let url = assets
        .iter()
        .find(|a| a.get("name").and_then(|n| n.as_str()) == Some(asset))
        .and_then(|a| a.get("browser_download_url"))
        .and_then(|u| u.as_str())
        .ok_or_else(|| format!("release {tag} has no {asset}"))?;
    // SHA256 verification is required for releases.
    let sums_url = assets
        .iter()
        .find(|a| a.get("name").and_then(|n| n.as_str()) == Some("SHA256SUMS.txt"))
        .and_then(|a| a.get("browser_download_url"))
        .and_then(|u| u.as_str())
        .ok_or_else(|| format!("release {tag} is missing SHA256SUMS.txt"))?;
    let sums = get_bytes(sums_url).await?;
    let sums_text = String::from_utf8_lossy(&sums);
    let sha256 = checksum_for(&sums_text, asset)
        .ok_or_else(|| format!("SHA256SUMS.txt has no checksum for {asset}"))?;
    Ok(Some(UpdateInfo {
        channel: UpdateChannel::Release,
        label: tag.to_string(),
        download_url: url.to_string(),
        sha256: Some(sha256),
        inner_archive: asset.to_string(),
        nightly_run_id: None,
    }))
}

async fn check_nightly(asset: &str) -> Result<Option<UpdateInfo>, String> {
    let runs = get_json(&format!(
        "{API}/repos/{REPO}/actions/runs?branch=main&status=success&per_page=1"
    ))
    .await?;
    let run = runs
        .pointer("/workflow_runs/0")
        .ok_or("no successful nightly build found")?;
    let run_id = run.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
    if run_id == 0 || Some(run_id) == last_nightly_id() {
        return Ok(None);
    }
    let artifact = artifact_name().ok_or("unknown platform artifact")?;
    let list = get_json(&format!("{API}/repos/{REPO}/actions/runs/{run_id}/artifacts")).await?;
    let found = list
        .get("artifacts")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .find(|a| {
            a.get("name").and_then(|n| n.as_str()) == Some(artifact)
                && a.get("expired").and_then(|e| e.as_bool()) != Some(true)
        })
        .ok_or_else(|| format!("nightly #{run_id} has no {artifact} artifact"))?;
    let url = found
        .get("archive_download_url")
        .and_then(|u| u.as_str())
        .ok_or("artifact has no download URL")?;
    let number = run.get("run_number").and_then(|v| v.as_u64()).unwrap_or(run_id);
    let sha = run
        .get("head_sha")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .chars()
        .take(7)
        .collect::<String>();
    Ok(Some(UpdateInfo {
        channel: UpdateChannel::Nightly,
        label: format!("nightly #{number} ({sha})"),
        download_url: url.to_string(),
        sha256: None,
        inner_archive: asset.to_string(),
        nightly_run_id: Some(run_id),
    }))
}

/// Download the update, verify its SHA256 (against SHA256SUMS.txt for releases
/// or the CI-generated `.sha256` inside the artifact for nightly), and install.
pub async fn download_and_install(info: &UpdateInfo) -> Result<String, String> {
    let bytes = get_bytes(&info.download_url).await?;
    let archive_bytes = if let Some(expected) = &info.sha256 {
        let actual = sha256_hex(&bytes);
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(format!(
                "SHA256 mismatch: expected {expected}, got {actual} — update rejected"
            ));
        }
        bytes
    } else {
        // Nightly: GitHub wraps artifact contents in a zip with `<archive>` and
        // `<archive>.sha256` generated by CI.
        let mut wrapper = zip::ZipArchive::new(std::io::Cursor::new(bytes))
            .map_err(|e| format!("invalid nightly artifact zip: {e}"))?;
        let checksum_name = format!("{}.sha256", info.inner_archive);
        let mut sums = String::new();
        wrapper
            .by_name(&checksum_name)
            .map_err(|_| format!("nightly artifact missing {checksum_name}"))?
            .read_to_string(&mut sums)
            .map_err(|e| format!("cannot read {checksum_name}: {e}"))?;
        let expected = checksum_for(&sums, &info.inner_archive)
            .ok_or_else(|| format!("{checksum_name} has no checksum for {}", info.inner_archive))?;
        let mut inner = Vec::new();
        wrapper
            .by_name(&info.inner_archive)
            .map_err(|_| format!("nightly artifact missing {}", info.inner_archive))?
            .read_to_end(&mut inner)
            .map_err(|e| format!("cannot read {}: {e}", info.inner_archive))?;
        let actual = sha256_hex(&inner);
        if !actual.eq_ignore_ascii_case(&expected) {
            return Err(format!(
                "SHA256 mismatch: expected {expected}, got {actual} — update rejected"
            ));
        }
        inner
    };
    let binary = extract_binary(&archive_bytes, &info.inner_archive)?;
    install_binary(&binary)?;
    if let Some(id) = info.nightly_run_id {
        remember_nightly_id(id);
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
    let dir = exe
        .parent()
        .ok_or("cannot locate executable directory")?;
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
            "while (Get-Process -Id {pid} -ErrorAction SilentlyContinue) {{ Start-Sleep -Milliseconds 200 }}; \
             Move-Item -Force -LiteralPath '{staged_s}' -Destination '{exe_s}'; \
             Start-Process -FilePath '{exe_s}'"
        );
        std::process::Command::new("powershell")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &cmd])
            .spawn()
            .map_err(|e| format!("cannot spawn update helper: {e}"))?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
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
