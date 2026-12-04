use futures_util::StreamExt;
use indicatif::{ProgressBar, ProgressStyle};
use reqwest::Client;
use semver::Version;
use serde::Deserialize;
use std::process::Command;
use tokio::io::AsyncWriteExt;

use flate2::read::GzDecoder;
use std::fs::File;
use std::path::{Path, PathBuf};
use tar::Archive;

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

fn github_repository() -> Result<&'static str, Box<dyn std::error::Error>> {
    let repository = env!("CARGO_PKG_REPOSITORY");

    let repository = repository
        .trim_end_matches('/')
        .trim_start_matches("https://")
        .trim_start_matches("http://");

    let repository = repository
        .strip_prefix("github.com/")
        .ok_or("Cargo repository is not a GitHub repository")?;

    Ok(repository)
}

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let current_version = env!("CARGO_PKG_VERSION");

    println!("Current version: v{}", current_version);
    let client = Client::builder().user_agent("tmde-cli").build()?;

    let repository = github_repository()?;

    let url = format!(
        "https://api.github.com/repos/{}/releases/latest",
        repository
    );

    println!("Checking latest release...");

    let mut request = client
        .get(&url)
        .header("Accept", "application/vnd.github+json");

    if let Some(token) = github_token() {
        request = request.bearer_auth(token);
    }

    let response = request.send().await?;

    if !response.status().is_success() {
        let status = response.status();

        // 先复制 Header 内容，结束对 response 的借用
        let reset = response
            .headers()
            .get("x-ratelimit-reset")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        // 现在可以消费 response
        let body = response.text().await.unwrap_or_default();

        if status == reqwest::StatusCode::FORBIDDEN && body.to_lowercase().contains("rate limit") {
            return Err(format!(
                "GitHub API rate limit exceeded.\n\
             Reset timestamp: {}\n\
             Retry after: {}\n\
             Configure TMDE_GITHUB_TOKEN to increase the API limit.\n\
             Details: {}",
                reset, retry_after, body
            )
            .into());
        }

        return Err(format!("GitHub API request failed: {} - {}", status, body).into());
    }

    let release: GithubRelease = response.json().await?;

    let latest_version = release
        .tag_name
        .strip_prefix('v')
        .unwrap_or(&release.tag_name);

    let current = Version::parse(current_version)?;
    let latest = Version::parse(latest_version)?;

    if latest <= current {
        println!("Already up to date.");
        return Ok(());
    }

    println!("New version available: v{} → v{}", current, latest);

    // support Linux
    // not support Windows、macOS
    let asset = release.assets.first().ok_or("No release asset found")?;

    let filename = &asset.name;
    let download_url = &asset.browser_download_url;

    println!("Downloading: {download_url}");

    let path = std::env::temp_dir().join(filename);

    println!("Downloading: {}", filename);

    download_file(&client, download_url, &path).await?;

    println!("Downloaded: {}", path.display());

    // 创建独立的临时目录，避免不同版本升级时互相冲突
    let update_dir = std::env::temp_dir().join(format!(
        "tmde-upgrade-{}-{}",
        latest_version,
        std::process::id()
    ));

    println!("Extracting archive...");

    let new_binary = extract_archive(&path, &update_dir)?;

    println!("Extracted: {}", new_binary.display());

    // 替换当前运行的可执行文件
    println!("Replacing current executable...");

    replace_current_executable(&new_binary)?;

    println!("Upgrade completed: v{}", latest);

    // 清理临时文件
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir_all(&update_dir);

    Ok(())
}

async fn download_file(
    client: &reqwest::Client,
    url: &str,
    path: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let response = client.get(url).send().await?.error_for_status()?;

    let total_size = response.content_length().unwrap_or(0);

    let pb = ProgressBar::new(total_size);

    pb.set_style(
        ProgressStyle::with_template(
            "{spinner:.green} [{elapsed_precise}] \
            [{wide_bar:.cyan/blue}] {bytes}/{total_bytes} \
            ({percent}%) {bytes_per_sec} ETA {eta}",
        )?
        .progress_chars("=>-"),
    );

    let mut stream = response.bytes_stream();

    let mut file = tokio::fs::File::create(path).await?;

    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;

        file.write_all(&chunk).await?;

        pb.inc(chunk.len() as u64);
    }

    file.flush().await?;

    pb.finish_with_message("Downloaded");

    open_tmp_dir()?;

    Ok(())
}

fn open_tmp_dir() -> Result<(), Box<dyn std::error::Error>> {
    Command::new("xdg-open").arg(std::env::temp_dir()).spawn()?;

    Ok(())
}

fn github_token() -> Option<String> {
    ["TMDE_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"]
        .iter()
        .find_map(|key| {
            std::env::var(key)
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })
}

fn extract_archive(
    archive_path: &Path,
    output_dir: &Path,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    std::fs::create_dir_all(output_dir)?;

    let file = File::open(archive_path)?;
    let decoder = GzDecoder::new(file);
    let mut archive = Archive::new(decoder);

    // 只允许普通文件和目录，拒绝符号链接等特殊条目
    for entry in archive.entries()? {
        let entry = entry?;
        let entry_type = entry.header().entry_type();

        if !entry_type.is_file() && !entry_type.is_dir() {
            return Err("Unsupported archive entry type".into());
        }

        let path = entry.path()?;

        if path.components().any(|component| {
            matches!(
                component,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        }) {
            return Err("Unsafe archive path".into());
        }
    }

    // 重新打开压缩包，因为上面的 entries() 已经读取过
    let file = File::open(archive_path)?;
    let decoder = GzDecoder::new(file);
    let mut archive = Archive::new(decoder);

    archive.unpack(output_dir)?;

    // 自动寻找解压后的可执行文件
    let binary_path = std::fs::read_dir(output_dir)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name == "tmde" || name == "tmde-cli")
        })
        .ok_or("Executable not found in archive")?;

    Ok(binary_path)
}

fn replace_current_executable(
    new_binary: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let current_exe = std::env::current_exe()?;

    println!("Current executable: {}", current_exe.display());

    if !new_binary.is_file() {
        return Err("New executable does not exist".into());
    }

    match self_replace::self_replace(new_binary) {
        Ok(()) => {
            println!("Executable updated successfully.");
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => Err(format!(
            "Permission denied: {}\n\
                 Try running: sudo tmde upgrade",
            current_exe.display()
        )
        .into()),
        Err(err) => Err(err.into()),
    }
}
