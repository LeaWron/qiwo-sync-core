use std::path::Path;

use anyhow::Result;
use tokio::fs;

/// 确保 Rime 的 installation.yaml 包含正确的同步配置。
/// installation_id 使用设备标识，sync_dir 指向 "sync/"。
pub struct InstallationHelper;

/// Read the native identity without creating files, migrating snapshots or
/// changing the installation. Management must never guess from the hostname.
pub fn installed_device_id(root: &Path) -> Result<String> {
    let bytes = crate::lifecycle::local::read(root, "installation.yaml", 65536)?;
    let text = std::str::from_utf8(&bytes)?;
    let values: Vec<_> = text
        .lines()
        .filter_map(|line| {
            if line.trim_start().starts_with("installation_id:") {
                parse_yaml_string_value(line.trim())
            } else {
                None
            }
        })
        .collect();
    anyhow::ensure!(values.len() == 1, "Cannot confirm native device identity");
    let id = values.into_iter().next().unwrap();
    anyhow::ensure!(
        !id.is_empty() && id != "." && id != ".." && safe_device_id(&id) == id,
        "Invalid native device identity"
    );
    Ok(id)
}

impl InstallationHelper {
    const SYNC_DIR: &'static str = "sync";

    /// 确保 installation.yaml 存在且包含 installation_id 和 sync_dir。
    /// 如果文件已存在，会把 installation_id 对齐到 WebDAV 设置里的 device_id。
    pub async fn ensure(rime_user_dir: &Path, device_id: &str) -> Result<()> {
        let file = rime_user_dir.join("installation.yaml");
        let safe_id = safe_device_id(device_id);

        if file.exists() {
            let content = fs::read_to_string(&file).await?;
            let sync_dir = sync_dir_for_yaml(rime_user_dir)?;
            let mut has_sync_dir = false;
            let mut has_installation_id = false;
            let mut old_installation_id = None;
            let mut lines = Vec::new();

            for line in content.lines() {
                let trimmed = line.trim_start();
                if trimmed.starts_with("installation_id:") {
                    has_installation_id = true;
                    old_installation_id = parse_yaml_string_value(trimmed);
                    lines.push(format!("installation_id: \"{}\"", safe_id));
                } else if trimmed.starts_with("sync_dir:") {
                    has_sync_dir = true;
                    lines.push(format!("sync_dir: {}", sync_dir));
                } else {
                    lines.push(line.to_string());
                }
            }

            if !has_installation_id {
                lines.push(format!("installation_id: \"{}\"", safe_id));
            }

            if !has_sync_dir {
                lines.push(format!("sync_dir: {}", sync_dir));
            }

            let updated = format!("{}\n", lines.join("\n"));
            if updated != content {
                crate::lifecycle::local::atomic_write(
                    rime_user_dir,
                    "installation.yaml",
                    updated.as_bytes(),
                )?;
            }

            Self::migrate_sync_data(rime_user_dir, old_installation_id.as_deref(), &safe_id)?;
            Self::ensure_sync_export_dir(rime_user_dir, &safe_id)?;
            return Ok(());
        }

        // Create new file
        let yaml = format!(
            "distribution: \"Qiwo\"\ndistribution_version: \"1.0\"\ninstallation_id: \"{}\"\nsync_dir: {}\n",
            safe_id,
            sync_dir_for_yaml(rime_user_dir)?
        );

        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent).await?;
        }
        crate::lifecycle::local::atomic_write(rime_user_dir, "installation.yaml", yaml.as_bytes())?;
        Self::ensure_sync_export_dir(rime_user_dir, &safe_id)?;
        Ok(())
    }

    /// 确保 sync/{device_id}/ 目录存在,供 Rime sync_user_data() 导出使用。
    pub fn ensure_sync_export_dir(
        rime_user_dir: &Path,
        device_id: &str,
    ) -> Result<std::path::PathBuf> {
        let dir = rime_user_dir
            .join(Self::SYNC_DIR)
            .join(safe_device_id(device_id));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn migrate_sync_data(rime_user_dir: &Path, old_id: Option<&str>, new_id: &str) -> Result<()> {
        let Some(old_id) = old_id else {
            return Ok(());
        };

        let old_safe_id = safe_device_id(old_id);
        if old_safe_id == new_id {
            return Ok(());
        }

        let sync_dir = rime_user_dir.join(Self::SYNC_DIR);
        let old_dir = sync_dir.join(old_safe_id);
        let new_dir = sync_dir.join(new_id);
        if !old_dir.exists() {
            return Ok(());
        }

        std::fs::create_dir_all(&new_dir)?;
        move_dir_contents(&old_dir, &new_dir)?;
        let _ = std::fs::remove_dir(&old_dir);
        Ok(())
    }
}

/// Normalises a configured device id into one that is safe everywhere it lands.
///
/// The id is not just a label: it becomes a directory name under `sync/`, a
/// segment of the WebDAV path, and the value of `installation_id` inside a
/// double-quoted YAML scalar in `installation.yaml`. The old rule blacklisted
/// four characters and missed `"`, so a device named `my"device` produced
/// `installation_id: "my"device"` — invalid YAML that stops Rime deploying,
/// with nothing pointing at the cause. A newline was worse: it injected
/// arbitrary lines into the file.
///
/// Whitelisting instead of blacklisting also makes the result identical to what
/// Android's `defaultDeviceId()` generates, so the two frontends agree on the
/// `sync/<id>/` directory name.
///
/// **Mirrored by `safeDeviceId` in qiwo-android's `QiwoSync.kt`, and pinned by
/// `tests/fixtures/device_id_cases.jsonl`. Change all of them together.**
pub fn safe_device_id(device_id: &str) -> String {
    let mut out = String::with_capacity(device_id.len());
    for ch in device_id.chars() {
        let mapped = match ch.to_ascii_lowercase() {
            c @ ('a'..='z' | '0'..='9' | '.' | '_' | '-') => c,
            _ => '-',
        };
        // Collapse runs of the replacement character.
        if mapped == '-' && out.ends_with('-') {
            continue;
        }
        out.push(mapped);
    }

    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

fn sync_dir_for_yaml(rime_user_dir: &Path) -> Result<String> {
    let dir = rime_user_dir.join(InstallationHelper::SYNC_DIR);
    let path = dir
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/");
    Ok(serde_json::to_string(&path)?)
}

fn parse_yaml_string_value(line: &str) -> Option<String> {
    let (_, value) = line.split_once(':')?;
    let trimmed = value.trim();
    if let Some(quoted) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return Some(quoted.to_string());
    }
    if let Some(quoted) = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    {
        return Some(quoted.to_string());
    }
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn move_dir_contents(from: &Path, to: &Path) -> Result<()> {
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let source = entry.path();
        let target = to.join(entry.file_name());
        if source.is_dir() {
            std::fs::create_dir_all(&target)?;
            move_dir_contents(&source, &target)?;
            let _ = std::fs::remove_dir(&source);
        } else if !target.exists() {
            std::fs::rename(&source, &target)?;
        }
    }
    Ok(())
}
