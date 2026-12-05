//! Storage breakdown and orphan-cache garbage collection.
//!
//! All filesystem traversal here is intentionally narrow: orphan cleanup only
//! removes hashed `online_cache` book directories that no live book references,
//! and `.part` files inside app-owned download/converted/temp locations. It never
//! touches `library.db`, live book sources, skin packs, or browser login state.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::State;

use crate::db;
use crate::state::AppState;

/// Cache directory names reserved for the three desktop webview backends.
///
/// Windows (WebView2), Linux (WebKitGTK) and macOS (WKWebView) all keep HTTP /
/// media caches in differently named subdirectories. Keeping the union here
/// means the macOS port only has to wire the platform, not redesign cleanup.
pub(crate) const BROWSER_CACHE_DIR_NAMES: &[&str] = &[
    // WebView2 (Windows)
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "ShaderCache",
    "GrShaderCache",
    // WebKitGTK (Linux)
    "cache",
    "WebKitCache",
    "GPU-Cache",
    // WKWebView (macOS)
    "NetworkCache",
    "Caches",
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageBreakdown {
    pub render_cache_bytes: u64,
    pub render_cache_files: u64,
    pub online_cache_bytes: u64,
    pub online_cache_files: u64,
    pub orphan_online_cache_bytes: u64,
    pub orphan_online_cache_files: u64,
    pub orphan_online_cache_dirs: u64,
    pub browser_profile_bytes: u64,
    pub browser_profile_files: u64,
    pub downloads_bytes: u64,
    pub downloads_files: u64,
    pub converted_bytes: u64,
    pub converted_files: u64,
    pub skins_bytes: u64,
    pub skins_files: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReclaimResult {
    pub bytes_freed: u64,
    pub files: u64,
    pub dirs: u64,
    /// `.part` half-finished downloads removed from app-owned locations.
    pub part_files: u64,
}

pub(crate) fn dir_stats(root: &Path) -> (u64, u64) {
    let mut bytes = 0u64;
    let mut files = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                bytes = bytes.saturating_add(meta.len());
                files = files.saturating_add(1);
            }
        }
    }
    (bytes, files)
}

pub(crate) fn wants_browser_cache_dir(name: &str) -> bool {
    BROWSER_CACHE_DIR_NAMES
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(name))
}

pub(crate) fn collect_browser_cache_dirs(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if wants_browser_cache_dir(&name) {
                out.push(path);
            } else {
                stack.push(path);
            }
        }
    }
    out
}

pub(crate) fn collect_part_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file()
                && entry
                    .file_name()
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .ends_with(".part")
            {
                out.push(path);
            }
        }
    }
    out
}

fn sha256_hex(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

fn live_hash_set(ids: &[String]) -> HashSet<String> {
    ids.iter().map(|id| sha256_hex(id)).collect()
}

pub(crate) fn is_orphan_cache_dir(name: &str, live: &HashSet<String>) -> bool {
    name.len() == 64
        && name.bytes().all(|b| b.is_ascii_hexdigit())
        && !live.contains(&name.to_ascii_lowercase())
}

fn orphan_usage(root: &Path, live: &HashSet<String>) -> (u64, u64, u64) {
    let mut bytes = 0u64;
    let mut files = 0u64;
    let mut dirs = 0u64;
    let Ok(entries) = std::fs::read_dir(root) else {
        return (0, 0, 0);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        if is_orphan_cache_dir(&entry.file_name().to_string_lossy(), live) {
            let (b, f) = dir_stats(&path);
            bytes = bytes.saturating_add(b);
            files = files.saturating_add(f);
            dirs = dirs.saturating_add(1);
        }
    }
    (bytes, files, dirs)
}

fn remove_orphan_dirs(root: &Path, live: &HashSet<String>) -> Result<(u64, u64, u64), String> {
    let (mut bytes_freed, mut files, mut dirs) = (0u64, 0u64, 0u64);
    let Ok(entries) = std::fs::read_dir(root) else {
        return Ok((0, 0, 0));
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        if !is_orphan_cache_dir(&entry.file_name().to_string_lossy(), live) {
            continue;
        }
        let (b, f) = dir_stats(&path);
        remove_dir_retry(&path)
            .map_err(|e| format!("清理孤儿缓存失败：{e}（orphan-cache-clear-failed）"))?;
        bytes_freed = bytes_freed.saturating_add(b);
        files = files.saturating_add(f);
        dirs = dirs.saturating_add(1);
    }
    Ok((bytes_freed, files, dirs))
}

fn remove_dir_retry(path: &Path) -> Result<(), String> {
    for attempt in 0..8u64 {
        match std::fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                if attempt == 7 {
                    return Err(error.to_string());
                }
                std::thread::sleep(std::time::Duration::from_millis(120 * (attempt + 1)));
            }
        }
    }
    Ok(())
}

/// App-owned leftovers in the system temp directory. Only `mr-*` / `moyu-*`
/// names ending in `.part` are eligible; other applications' files are ignored.
fn app_temp_part_files() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if !name.ends_with(".part") || !(name.starts_with("mr-") || name.starts_with("moyu-")) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_file() && !meta.file_type().is_symlink() {
            out.push(path);
        }
    }
    out
}

fn live_hashes(st: &AppState) -> Result<HashSet<String>, String> {
    let ids = st
        .db
        .with(|conn| db::live_book_ids(conn).map_err(|e| e.to_string()))?;
    Ok(live_hash_set(&ids))
}

fn breakdown_blocking(st: &AppState) -> Result<StorageBreakdown, String> {
    let data = crate::data_dir()?;
    let live = live_hashes(st);
    let (render_bytes, render_files) = (st.render.disk_bytes(), st.render.file_count());
    let (online_bytes, online_files) = (st.online_cache.disk_bytes(), st.online_cache.file_count());
    let (orphan_bytes, orphan_files, orphan_dirs) = match &live {
        Ok(live) => orphan_usage(st.online_cache.root(), live),
        Err(_) => (0, 0, 0),
    };
    let (profile_bytes, profile_files) = dir_stats(&data.join("browser_profile"));
    let (downloads_bytes, downloads_files) = dir_stats(&data.join("downloads"));
    let converted = crate::commands::converted_root_for(&st.db_path());
    let (converted_bytes, converted_files) = dir_stats(&converted);
    let (skins_bytes, skins_files) = dir_stats(&data.join("skins"));
    Ok(StorageBreakdown {
        render_cache_bytes: render_bytes,
        render_cache_files: render_files,
        online_cache_bytes: online_bytes,
        online_cache_files: online_files,
        orphan_online_cache_bytes: orphan_bytes,
        orphan_online_cache_files: orphan_files,
        orphan_online_cache_dirs: orphan_dirs,
        browser_profile_bytes: profile_bytes,
        browser_profile_files: profile_files,
        downloads_bytes,
        downloads_files,
        converted_bytes,
        converted_files,
        skins_bytes,
        skins_files,
    })
}

fn blocking_failed() -> String {
    "后台任务失败（blocking-task-failed）".to_string()
}

#[tauri::command]
pub async fn get_storage_breakdown(
    state: State<'_, Arc<AppState>>,
) -> Result<StorageBreakdown, String> {
    let st = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        breakdown_blocking(&st).map_err(|e| format!("{e}（storage-breakdown-failed）"))
    })
    .await
    .map_err(|_| blocking_failed())?
}

#[tauri::command]
pub async fn clear_orphan_caches(state: State<'_, Arc<AppState>>) -> Result<ReclaimResult, String> {
    let st = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        let data = crate::data_dir().map_err(|e| format!("{e}（orphan-cache-clear-failed）"))?;
        let live = live_hashes(&st).map_err(|e| format!("{e}（orphan-cache-clear-failed）"))?;
        let (mut bytes_freed, mut files, dirs) = remove_orphan_dirs(st.online_cache.root(), &live)?;

        let converted = crate::commands::converted_root_for(&st.db_path());
        let mut parts = collect_part_files(&data.join("downloads"));
        parts.extend(collect_part_files(&converted));
        parts.extend(app_temp_part_files());
        parts.sort();
        parts.dedup();
        let mut part_files = 0u64;
        for part in parts {
            let Ok(meta) = std::fs::symlink_metadata(&part) else {
                continue;
            };
            if !meta.is_file() || meta.file_type().is_symlink() {
                continue;
            }
            let len = meta.len();
            std::fs::remove_file(&part)
                .map_err(|e| format!("清理下载半成品失败：{e}（orphan-cache-clear-failed）"))?;
            bytes_freed = bytes_freed.saturating_add(len);
            files = files.saturating_add(1);
            part_files = part_files.saturating_add(1);
        }
        Ok(ReclaimResult {
            bytes_freed,
            files,
            dirs,
            part_files,
        })
    })
    .await
    .map_err(|_| blocking_failed())?
}

/// Remove only HTTP/media cache subdirectories from the isolated browser
/// profile. Cookies, local storage, IndexedDB and other login state stay put.
#[tauri::command]
pub async fn clear_browser_temp_cache(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<ReclaimResult, String> {
    crate::browser::close_browser_window(&app);
    let _ = state;
    tokio::task::spawn_blocking(move || {
        let data = crate::data_dir().map_err(|e| format!("{e}（browser-temp-clear-failed）"))?;
        let profile = data.join("browser_profile");
        if !profile.exists() {
            return Ok(ReclaimResult::default());
        }
        let dirs = collect_browser_cache_dirs(&profile);
        let (mut bytes_freed, mut files, mut removed) = (0u64, 0u64, 0u64);
        for dir in dirs {
            let (b, f) = dir_stats(&dir);
            remove_dir_retry(&dir)
                .map_err(|e| format!("清理浏览器临时缓存失败：{e}（browser-temp-clear-failed）"))?;
            bytes_freed = bytes_freed.saturating_add(b);
            files = files.saturating_add(f);
            removed = removed.saturating_add(1);
        }
        Ok(ReclaimResult {
            bytes_freed,
            files,
            dirs: removed,
            part_files: 0,
        })
    })
    .await
    .map_err(|_| blocking_failed())?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "mr-storage-gc-{}-{tag}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn dir_stats_counts_nested_files_and_skips_missing_root() {
        let root = temp_root("stats");
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/one.bin"), b"12345").unwrap();
        std::fs::write(root.join("a/b/two.bin"), b"123").unwrap();
        assert_eq!(dir_stats(&root), (8, 2));
        assert_eq!(dir_stats(&root.join("missing")), (0, 0));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn orphan_detection_only_accepts_hash_dirs_absent_from_live_set() {
        let mut live = HashSet::new();
        live.insert(sha256_hex("book-a"));
        assert!(!is_orphan_cache_dir(&sha256_hex("book-a"), &live));
        assert!(is_orphan_cache_dir(&sha256_hex("book-b"), &live));
        assert!(
            !is_orphan_cache_dir("not-a-hash", &live),
            "非哈希目录不得被当作孤儿删除"
        );
    }

    #[test]
    fn orphan_removal_keeps_live_and_non_hash_dirs() {
        let root = temp_root("orphan-remove");
        let live_id = sha256_hex("live-book");
        let orphan = root.join(sha256_hex("gone-book"));
        let live = root.join(&live_id);
        let foreign = root.join("not-a-hash");
        for dir in [&orphan, &live, &foreign] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("page.bin"), b"1234").unwrap();
        }
        let mut live_set = HashSet::new();
        live_set.insert(live_id);
        let (bytes, files, dirs) = remove_orphan_dirs(&root, &live_set).unwrap();
        assert_eq!((bytes, files, dirs), (4, 1, 1));
        assert!(!orphan.exists());
        assert!(live.exists(), "活书缓存必须保留");
        assert!(foreign.exists(), "非哈希目录不得删除");
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn part_scan_matches_only_part_files() {
        let root = temp_root("parts");
        std::fs::create_dir_all(root.join("telegram")).unwrap();
        std::fs::write(root.join("keep.cbz"), b"x").unwrap();
        std::fs::write(root.join("keep-converted.cbz"), b"x").unwrap();
        std::fs::write(root.join(crate::demo::DEMO_FILE_NAME), b"x").unwrap();
        std::fs::write(root.join("half.cbz.part"), b"x").unwrap();
        std::fs::write(root.join("telegram/other.part"), b"x").unwrap();
        let mut found = collect_part_files(&root);
        found.sort();
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|p| p.to_string_lossy().ends_with(".part")));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn browser_cache_scan_keeps_cookies_and_site_storage() {
        let root = temp_root("browser");
        let default = root.join("EBWebView/Default");
        for dir in [
            "Cache",
            "Code Cache",
            "GPUCache",
            "Local Storage",
            "CacheStorage",
            "Cookies",
        ] {
            std::fs::create_dir_all(default.join(dir)).unwrap();
            std::fs::write(default.join(dir).join("blob"), b"x").unwrap();
        }
        std::fs::create_dir_all(root.join("WebKit/NetworkCache")).unwrap();
        let dirs = collect_browser_cache_dirs(&root);
        let names: Vec<String> = dirs
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert!(names.iter().any(|n| n == "Cache"));
        assert!(names.iter().any(|n| n == "Code Cache"));
        assert!(names.iter().any(|n| n == "GPUCache"));
        assert!(names.iter().any(|n| n == "NetworkCache"));
        assert!(!names.iter().any(|n| n == "Cookies"));
        assert!(!names.iter().any(|n| n == "Local Storage"));
        assert!(!names.iter().any(|n| n == "CacheStorage"));
        std::fs::remove_dir_all(root).ok();
    }
}
