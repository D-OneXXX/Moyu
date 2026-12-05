//! 本地备份 / 恢复（`.mrbackup` = zip 容器）。
//!
//! 备份只包含轻量核心资产，绝不包含图片缓存：
//! - `manifest.json`：格式、schema、应用版本、创建时间、计数与排除项；
//! - `library.db`：**净化后**的 SQLite 一致性快照（不含 `online_headers`、
//!   `online_filter_events`、`app_meta`，并 `VACUUM` 抹除空闲页残留）；
//! - `preferences.json`（可选）：前端白名单偏好（主题/语言/阅读器偏好），
//!   后端只校验「JSON 对象 + ≤64 KiB」并透传，不读取也不理解 localStorage。
//!
//! 安全红线：
//! - 会话请求头只驻留内存；导出时先删除 `settings.online_headers`，恢复时也绝不
//!   用备份里的值覆盖当前凭据；
//! - 浏览痕迹（`online_filter_events`，含脱敏 URL）与内部版本标记（`app_meta`）不迁移；
//! - 错误消息只允许出现固定文案 / 压缩包条目名，不输出任何 URL、凭据或偏好内容。

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use tauri::State;
use tauri_plugin_opener::OpenerExt;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::db;
use crate::state::AppState;

const BACKUP_FORMAT: &str = "mangareader-backup";
const BACKUP_SCHEMA: u32 = 1;
/// 压缩包条目数上限（正常备份只有 2~3 个条目，宽松留给未来扩展）。
const MAX_ZIP_ENTRIES: usize = 16;
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
/// 导出时前端偏好上限（白名单偏好通常 <2 KiB）。
const MAX_PREFERENCES_BYTES: usize = 64 * 1024;
/// 导入时允许的偏好上限（宽松一档，避免旧版本导出被误拒）。
const MAX_RESTORE_PREFERENCES_BYTES: usize = 256 * 1024;
const MAX_DB_BYTES: u64 = 1024 * 1024 * 1024;
/// 保留最近三次启动恢复前的活库隔离组；每组包含主库及其 WAL/SHM 边车。
const MAX_CORRUPT_RECOVERY_GROUPS: usize = 3;

const EXCLUDED_ASSETS: &[&str] = &[
    "caches",
    "online_headers",
    "online_filter_events",
    "app_meta",
    "unapproved_settings",
    "opds_credentials",
    "opds_downloads",
];

/// 允许随备份迁移的 SQLite settings 白名单。
///
/// 网络代理、在线实验开关、并发与请求头属于“当前设备环境/凭据”，
/// 不随备份迁移，避免恶意备份把未审计的网络配置注入新设备。
const BACKUP_SETTING_KEYS: &[&str] = &[
    "theme",
    "cache_budget_mb",
    "disk_cache_budget_mb",
    "library_dir",
    "experimental_webtoon",
    "feature_webtoon",
    // 纯 UX 偏好：关闭主窗口时最小化到托盘。托盘不可用时运行时会自动忽略。
    "close_to_tray",
];

/// 恢复时必须存在且会被复制的表。
const REQUIRED_TABLES: &[&str] = &[
    "books",
    "reading_log",
    "settings",
    "online_filter_profiles",
    "online_filter_rules",
];

/// 显式列复制：顺序即 INSERT 列顺序，避免依赖 `SELECT *`。
const BOOK_COLUMNS: &[&str] = &[
    "id",
    "path",
    "title",
    "page_count",
    "current_page",
    "updated_at",
    "removed",
    "scroll_pct",
    "source_type",
    "meta_json",
    "format",
    // W3（方案 C）：「最近打开」与进度修订号。
    // 不进 BOOK_COLUMNS_REQUIRED —— 老备份没有这两列，进了就不可恢复。
    "last_opened_at",
    "progress_rev",
    // 21-1：收藏。同样不进 BOOK_COLUMNS_REQUIRED：
    // v0.16–v0.20 的备份没有该列，恢复时必须回落 DEFAULT 0。
    "is_favorite",
];

/// 备份校验所需的**最小**列集合（不含 PDF-1 新增的 `format`）。
///
/// PDF-1 之前导出的备份没有 `format` 列，若把它算进必需列，
/// 老备份会直接变成“不可恢复”。因此校验用这份最小集合，
/// 真正的复制语句再按备份库**实际**拥有的列生成。
const BOOK_COLUMNS_REQUIRED: &[&str] = &[
    "id",
    "path",
    "title",
    "page_count",
    "current_page",
    "updated_at",
    "removed",
    "scroll_pct",
    "source_type",
    "meta_json",
];
const READING_LOG_COLUMNS: &[&str] = &["date", "book_id", "pages"];
const PROFILE_COLUMNS: &[&str] = &[
    "host",
    "main_selector",
    "cdn_pattern",
    "width_min",
    "width_max",
    "aspect_max",
    "uses",
    "updated_at",
];
const RULE_COLUMNS: &[&str] = &[
    "id",
    "host",
    "action",
    "source",
    "pattern_json",
    "reason",
    "created_at",
    "hits",
];

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupCounts {
    pub books: u32,
    pub reading_days: u32,
    pub rules: u32,
    pub profiles: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupExportResult {
    pub path: String,
    pub bytes: u64,
    pub books: u32,
    pub reading_days: u32,
    pub rules: u32,
    pub profiles: u32,
    pub preferences_included: bool,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SkippedBook {
    pub id: String,
    pub title: String,
    /// 稳定原因码：path-relative / path-missing / path-not-book / path-unsafe。
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupRestoreResult {
    pub books: u32,
    pub reading_days: u32,
    pub rules: u32,
    pub profiles: u32,
    pub preferences_json: Option<String>,
    pub created_at: Option<String>,
    pub app_version: Option<String>,
    /// 因路径不存在/不是书源/命中敏感目录而跳过的本地书（不阻断整包恢复）。
    #[serde(default)]
    pub skipped_books: Vec<SkippedBook>,
    /// 恢复前自动生成的活库快照（绝对路径）。恢复会整库替换：
    /// 备份里被跳过的书（外置盘/NAS 暂时不可达）在活库中的进度与历史会被移除，
    /// 这份快照是唯一的回滚依据。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_restore_snapshot: Option<String>,
    /// 前向兼容标记：备份 manifest 的 schema 高于当前程序时记录其值，
    /// 前端据此提示「已按兼容模式提取核心数据」。同版本恢复时为 None。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forward_schema: Option<u32>,
}

struct ValidatedBackup {
    allowed_books: Vec<String>,
    skipped_books: Vec<SkippedBook>,
    /// 备份库的 books 表是否带 `format` 列（PDF-1 之前导出的备份没有）。
    backup_has_format: bool,
    /// 备份库的 books 表是否带 W3（方案 C）新增的两列
    /// `last_opened_at` 与 `progress_rev`。两列由同一次迁移加入，
    /// 因此备份要么都有、要么都没有——一个 bool 即可。
    backup_has_progress_columns: bool,
    /// 备份库的 books 表是否带 21-1 的 `is_favorite` 列。
    backup_has_favorite_column: bool,
    /// 备份库是否同时带 `tags` 与 `book_tags`（21-1）。
    /// 老备份缺表时平滑跳过标签恢复，绝不因此拒绝整包。
    backup_has_tags: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DbHealth {
    pub ok: bool,
    /// 数据库启动/恢复自检错误码；健康时为 None。
    pub error_code: Option<String>,
    pub data_dir: String,
}

/// `manifest.json`（格式固定，schema=1）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackupManifest {
    format: String,
    schema: u32,
    app_version: String,
    created_at: String,
    counts: BackupCounts,
    #[serde(default)]
    excludes: Vec<String>,
}

// ---------- Tauri 命令（只负责 spawn_blocking + 状态刷新） ----------

#[tauri::command]
pub async fn export_backup(
    state: State<'_, Arc<AppState>>,
    dest_path: String,
    preferences_json: Option<String>,
) -> Result<BackupExportResult, String> {
    crate::features::ensure_enabled(
        &state.settings.lock().features,
        crate::features::FeatureId::Backup,
    )?;
    let db_path = state.db_path();
    let dest = PathBuf::from(dest_path);
    tokio::task::spawn_blocking(move || {
        export_backup_blocking(
            &db_path,
            &dest,
            preferences_json.as_deref(),
            env!("CARGO_PKG_VERSION"),
        )
    })
    .await
    .map_err(|e| format!("后台任务失败：{e}"))?
}

#[tauri::command]
pub async fn import_backup(
    state: State<'_, Arc<AppState>>,
    source_path: String,
    allow_skipped: Option<bool>,
) -> Result<BackupRestoreResult, String> {
    crate::features::ensure_enabled(
        &state.settings.lock().features,
        crate::features::FeatureId::Backup,
    )?;
    let db_path = state.db_path();
    let source = PathBuf::from(source_path);
    let allow_skipped = allow_skipped.unwrap_or(false);
    let result = tokio::task::spawn_blocking(move || {
        restore_backup_blocking(&db_path, &source, allow_skipped)
    })
    .await
    .map_err(|e| format!("后台任务失败：{e}"))?
    .map_err(|e| {
        // 未归类错误统一补恢复失败码；已带具体备份码的原样保留。
        if e.contains("（backup-") {
            e
        } else {
            format!("{e}（backup-restore-failed）")
        }
    })?;
    // 事务提交且阻塞连接已释放后再回读设置，避免在持锁状态下刷新缓存。
    let refresh_state = state.inner().clone();
    let settings = tokio::task::spawn_blocking(move || load_settings_after_restore(&refresh_state))
        .await
        .map_err(|e| format!("后台任务失败：{e}"))?
        .map_err(|error| {
            state.set_db_error(error.code());
            format!("恢复后书库设置无法安全加载（{}）", error.code())
        })?;
    apply_restored_settings(state.inner(), settings);
    Ok(result)
}

/// 启动自检状态（数据库损坏/未初始化时前端阻塞并引导恢复）。
#[tauri::command]
pub fn get_db_health(state: State<'_, Arc<AppState>>) -> DbHealth {
    let error_code = state.db_error_code();
    DbHealth {
        ok: error_code.is_none(),
        error_code,
        data_dir: crate::data_dir()
            .map(|dir| dir.display().to_string())
            .unwrap_or_default(),
    }
}

/// 在系统文件管理器中打开数据目录（用户显式点击）。
#[tauri::command]
pub fn open_data_dir(app: tauri::AppHandle) -> Result<(), String> {
    let dir = crate::data_dir()?;
    app.opener()
        .open_path(dir.to_string_lossy().to_string(), None::<&str>)
        .map_err(|error| format!("打开数据目录失败：{error}"))
}

/// 启动恢复：把损坏库隔离，用 `.mrbackup` 在 staging 重建后再原子替换。
///
/// 只有启动自检失败时允许调用；正常状态请使用设置页的 `import_backup`。
#[tauri::command]
pub async fn recover_database_from_backup(
    state: State<'_, Arc<AppState>>,
    source_path: String,
) -> Result<BackupRestoreResult, String> {
    if state.db_error_code().is_none() {
        return Err("数据库状态正常，请使用设置中的从备份恢复（db-already-healthy）".to_string());
    }
    let db_path = state.db_path();
    let source = PathBuf::from(source_path);
    let result =
        tokio::task::spawn_blocking(move || recover_from_backup_blocking(&db_path, &source))
            .await
            .map_err(|error| format!("后台任务失败：{error}"))??;

    let db_path = state.db_path();
    let (conn, settings) = tokio::task::spawn_blocking(move || {
        let conn = db::open(db_path).map_err(|error| format!("恢复后打开书库失败：{error}"))?;
        db::init_schema(&conn).map_err(|error| format!("恢复后初始化书库失败：{error}"))?;
        db::quick_check(&conn).map_err(|error| format!("恢复后完整性检查失败：{error}"))?;
        let settings = load_settings_from_connection(&conn);
        Ok::<_, String>((conn, settings))
    })
    .await
    .map_err(|error| format!("后台任务失败：{error}"))??;
    install_recovered_database(state.inner(), conn, settings)?;
    crate::logging::log_error("backup", "启动恢复完成：损坏库已隔离，备份已替换为活库");
    Ok(result)
}

fn install_recovered_database(
    state: &AppState,
    conn: Connection,
    settings: Result<crate::Settings, SettingsLoadError>,
) -> Result<(), String> {
    let settings = settings.map_err(|error| {
        let code = error.code();
        state.set_db_error(code);
        let message = match error {
            SettingsLoadError::Read => "启动恢复后读取书库设置失败",
            SettingsLoadError::Normalize => "启动恢复后规范化书库设置失败",
        };
        crate::logging::log_error("backup", &format!("{message}（{code}）"));
        format!("{message}（{code}）")
    })?;

    state.db.set(conn);
    apply_restored_settings(state, settings);
    Ok(())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut raw = path.as_os_str().to_os_string();
    raw.push(suffix);
    PathBuf::from(raw)
}

fn rollback_quarantine(moved: &[(PathBuf, PathBuf)]) {
    for (live, quarantined) in moved.iter().rev() {
        let _ = fs::rename(quarantined, live);
    }
}

/// Isolate the live database and its sidecars, then replace it with the
/// already-validated staging database. Retention runs only after replacement
/// succeeds, so a failed swap cannot delete rollback material.
fn quarantine_and_replace<F>(
    db_path: &Path,
    staging_path: &Path,
    stamp: &str,
    replace: F,
) -> Result<(), String>
where
    F: FnOnce(&Path, &Path) -> std::io::Result<()>,
{
    let mut quarantined = Vec::new();
    for suffix in ["", "-wal", "-shm"] {
        let live = with_suffix(db_path, suffix);
        if !live.exists() {
            continue;
        }
        let backup_path = with_suffix(&live, &format!(".corrupt-{stamp}"));
        if let Err(error) = fs::rename(&live, &backup_path) {
            rollback_quarantine(&quarantined);
            return Err(format!("隔离旧数据库失败：{error}"));
        }
        quarantined.push((live, backup_path));
    }

    if let Err(error) = replace(staging_path, db_path) {
        rollback_quarantine(&quarantined);
        return Err(format!("替换数据库失败：{error}"));
    }

    if prune_corrupt_recovery_groups(db_path).is_err() {
        crate::logging::log_error(
            "backup",
            "旧数据库隔离组清理失败（backup-quarantine-prune-failed）",
        );
    }
    Ok(())
}

struct CorruptRecoveryGroup {
    stamp: String,
    created_at: SystemTime,
    files: Vec<PathBuf>,
}

fn corrupt_group_created_at(stamp: &str, fallback_path: &Path) -> SystemTime {
    // `unique_token()` is PID-nanoseconds-sequence; use its timestamp across
    // process restarts instead of relying on the quarantined database mtime.
    let nanos = stamp
        .split('-')
        .nth(1)
        .and_then(|value| value.parse::<u128>().ok());
    if let Some(nanos) = nanos {
        let seconds = (nanos / 1_000_000_000).min(u64::MAX as u128) as u64;
        let subsec_nanos = (nanos % 1_000_000_000) as u32;
        return UNIX_EPOCH + std::time::Duration::new(seconds, subsec_nanos);
    }
    fs::metadata(fallback_path)
        .and_then(|metadata| metadata.modified())
        .unwrap_or(UNIX_EPOCH)
}

fn collect_corrupt_recovery_groups(db_path: &Path) -> Result<Vec<CorruptRecoveryGroup>, String> {
    let parent = db_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or_else(|| "书库数据库缺少父目录".to_string())?;
    let file_name = db_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "书库数据库文件名无效".to_string())?;
    let prefixes = [
        format!("{file_name}.corrupt-"),
        format!("{file_name}-wal.corrupt-"),
        format!("{file_name}-shm.corrupt-"),
    ];
    let mut groups = BTreeMap::<String, CorruptRecoveryGroup>::new();
    for entry in fs::read_dir(parent).map_err(|_| "读取旧数据库隔离组失败".to_string())?
    {
        let entry = entry.map_err(|_| "读取旧数据库隔离组失败".to_string())?;
        if !entry
            .file_type()
            .map_err(|_| "读取旧数据库隔离组失败".to_string())?
            .is_file()
        {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(stamp) = prefixes
            .iter()
            .find_map(|prefix| name.strip_prefix(prefix))
            .filter(|stamp| !stamp.is_empty())
        else {
            continue;
        };
        let path = entry.path();
        let group = groups
            .entry(stamp.to_string())
            .or_insert_with(|| CorruptRecoveryGroup {
                stamp: stamp.to_string(),
                created_at: corrupt_group_created_at(stamp, &path),
                files: Vec::new(),
            });
        group.files.push(path);
    }
    let mut groups: Vec<_> = groups.into_values().collect();
    groups.sort_by(|left, right| {
        left.created_at
            .cmp(&right.created_at)
            .then_with(|| left.stamp.cmp(&right.stamp))
    });
    Ok(groups)
}

/// Count a database plus its optional WAL/SHM siblings as one recovery group.
fn prune_corrupt_recovery_groups(db_path: &Path) -> Result<(), String> {
    let mut groups = collect_corrupt_recovery_groups(db_path)?;
    let remove_count = groups.len().saturating_sub(MAX_CORRUPT_RECOVERY_GROUPS);
    for group in groups.drain(..remove_count) {
        for file in group.files {
            fs::remove_file(file).map_err(|_| "清理旧数据库隔离组失败".to_string())?;
        }
    }
    Ok(())
}

fn recover_from_backup_blocking(
    db_path: &Path,
    source: &Path,
) -> Result<BackupRestoreResult, String> {
    if !source.is_file() {
        return Err("备份文件不存在或不是文件（backup-file-missing）".into());
    }
    let parent = db_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or_else(|| "书库数据库缺少父目录".to_string())?;
    fs::create_dir_all(parent).map_err(|error| format!("创建数据目录失败：{error}"))?;

    // 先在一份全新 staging 库里完成校验与恢复；失败时活库完全不动。
    let staging =
        TempFileGuard::new(parent.join(format!("library.recovery-{}.db", unique_token())));
    {
        let conn =
            db::open(staging.path()).map_err(|error| format!("创建恢复临时库失败：{error}"))?;
        db::init_schema(&conn).map_err(|error| format!("初始化恢复临时库失败：{error}"))?;
        db::quick_check(&conn).map_err(|error| format!("恢复临时库自检失败：{error}"))?;
    }
    // 启动恢复是自动路径：用户无法在此刻确认，跳过不可达的书属于既有语义。
    let result = restore_backup_blocking(staging.path(), source, true)?;
    {
        let conn =
            db::open(staging.path()).map_err(|error| format!("打开恢复临时库失败：{error}"))?;
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .map_err(|error| format!("收尾恢复临时库失败：{error}"))?;
    }

    // 隔离旧库与边车文件，再以同目录 rename 原子替换；替换成功后才裁剪旧隔离组。
    let stamp = unique_token();
    quarantine_and_replace(db_path, staging.path(), &stamp, |from, to| {
        fs::rename(from, to)
    })?;
    // staging 已 checkpoint，残留边车文件不应覆盖新库。
    let _ = fs::remove_file(with_suffix(staging.path(), "-wal"));
    let _ = fs::remove_file(with_suffix(staging.path(), "-shm"));
    Ok(result)
}

/// 恢复后回读设置并修复越界值。调用方必须在 blocking pool 中执行。
fn load_settings_after_restore(state: &AppState) -> Result<crate::Settings, SettingsLoadError> {
    state
        .db
        .with(|conn| Ok(load_settings_from_connection(conn)))
        .map_err(|_| SettingsLoadError::Read)?
}

#[derive(Debug)]
enum SettingsLoadError {
    Read,
    Normalize,
}

impl SettingsLoadError {
    fn code(&self) -> &'static str {
        match self {
            Self::Read => "db-settings-load-failed",
            Self::Normalize => "db-settings-normalize-failed",
        }
    }
}

fn load_settings_from_connection(conn: &Connection) -> Result<crate::Settings, SettingsLoadError> {
    let mut settings = crate::Settings::default();
    crate::hydrate_settings(conn, &mut settings).map_err(|_| SettingsLoadError::Read)?;
    crate::versioning::normalize_settings(conn, &mut settings)
        .map_err(|_| SettingsLoadError::Normalize)?;
    Ok(settings)
}

/// Apply normalized settings and clear derived caches after the blocking DB read.
fn apply_restored_settings(state: &AppState, settings: crate::Settings) {
    state
        .cache
        .set_budgets((settings.cache_budget_mb.max(16) as u64) * 1024 * 1024);
    *state.settings.lock() = settings;
    state.cache.clear_pages();
    state.cache.clear_thumbs();
    state.webtoon_layouts.lock().clear();
    state.render.clear_all();
    state.online_cache.clear_all();
    state.invalidate_sources();
    state.clear_db_error();
}

// ---------- 导出（阻塞、可单测） ----------

fn export_backup_blocking(
    db_path: &Path,
    dest: &Path,
    preferences: Option<&str>,
    app_version: &str,
) -> Result<BackupExportResult, String> {
    validate_dest(dest)?;
    if dest == db_path {
        return Err("备份目标不能是书库数据库".into());
    }
    if !db_path.is_file() {
        return Err("书库数据库不存在".into());
    }
    let preferences = normalize_preferences(preferences)?;

    // 1) 一致性快照：VACUUM INTO 唯一临时文件（系统临时目录，用户私有）。
    let snapshot = TempFileGuard::new(unique_temp_path("snapshot"));
    let snapshot_str = snapshot
        .path()
        .to_str()
        .ok_or_else(|| "临时目录路径不是 UTF-8".to_string())?;
    {
        let conn = db::open(db_path).map_err(|e| format!("打开书库失败：{e}"))?;
        conn.execute("VACUUM INTO ?1", params![snapshot_str])
            .map_err(|e| format!("创建书库快照失败：{e}"))?;
    }

    // 2) 净化快照：删除凭据 / 浏览痕迹 / 内部标记，VACUUM 抹除空闲页，切独立日志模式。
    let counts = {
        let conn = db::open(snapshot.path()).map_err(|e| format!("打开书库快照失败：{e}"))?;
        sanitize_snapshot(&conn)?;
        count_core_rows(&conn)?
    };

    let db_bytes = fs::metadata(snapshot.path())
        .map_err(|e| format!("读取书库快照大小失败：{e}"))?
        .len();
    if db_bytes > MAX_DB_BYTES {
        return Err("书库数据库超过 1 GiB 备份上限（backup-too-large）".into());
    }

    let created_at = db::now_str();
    let manifest = BackupManifest {
        format: BACKUP_FORMAT.to_string(),
        schema: BACKUP_SCHEMA,
        app_version: app_version.to_string(),
        created_at: created_at.clone(),
        counts: counts.clone(),
        excludes: EXCLUDED_ASSETS.iter().map(|v| (*v).to_string()).collect(),
    };

    // 3) 同目录唯一 .tmp → 完整写入后替换目标，任何错误由 guard 清理半成品。
    let temp = TempFileGuard::new(temp_dest_path(dest)?);
    write_backup_zip(
        temp.path(),
        &manifest,
        snapshot.path(),
        preferences.as_deref(),
    )?;
    // 直接原子替换旧备份：先删旧文件会在两步之间留下“没有备份”的窗口，
    // 崩溃时用户会失去上一份可用快照。同目录 rename 覆盖是原子操作。
    fs::rename(temp.path(), dest).map_err(|e| format!("写入备份文件失败：{e}"))?;
    // 目录项落盘（Unix 有效；Windows 打开目录失败时忽略）。
    if let Some(parent) = dest.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }

    let bytes = fs::metadata(dest)
        .map_err(|e| format!("读取备份文件大小失败：{e}"))?
        .len();
    crate::logging::log_error(
        "backup",
        &format!(
            "本地备份已导出：books={} readingDays={} rules={} profiles={} preferences={}",
            counts.books,
            counts.reading_days,
            counts.rules,
            counts.profiles,
            preferences.is_some()
        ),
    );
    Ok(BackupExportResult {
        path: dest.display().to_string(),
        bytes,
        books: counts.books,
        reading_days: counts.reading_days,
        rules: counts.rules,
        profiles: counts.profiles,
        preferences_included: preferences.is_some(),
        created_at,
    })
}

fn validate_dest(dest: &Path) -> Result<(), String> {
    if !dest.is_absolute() {
        return Err("备份目标必须是绝对路径".into());
    }
    if dest.is_dir() {
        return Err("备份目标不能是目录".into());
    }
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| "备份目标缺少父目录".to_string())?;
    if !parent.is_dir() {
        return Err("备份目标目录不存在".into());
    }
    Ok(())
}

/// 只接受 JSON 对象且 ≤64 KiB；重新序列化为 pretty 后写入备份（不改变语义）。
fn normalize_preferences(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    if raw.len() > MAX_PREFERENCES_BYTES {
        return Err("偏好数据过大（上限 64 KiB）".into());
    }
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("偏好数据不是有效 JSON：{e}"))?;
    if !value.is_object() {
        return Err("偏好数据必须是 JSON 对象".into());
    }
    let pretty =
        serde_json::to_string_pretty(&value).map_err(|e| format!("偏好数据序列化失败：{e}"))?;
    Ok(Some(pretty))
}

fn quoted_setting_keys() -> String {
    BACKUP_SETTING_KEYS
        .iter()
        .map(|key| format!("'{key}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn sanitize_snapshot(conn: &Connection) -> Result<(), String> {
    if table_exists(conn, "settings")? {
        conn.execute(
            &format!(
                "DELETE FROM settings WHERE k NOT IN ({})",
                quoted_setting_keys()
            ),
            [],
        )
        .map_err(|e| format!("净化备份设置失败：{e}"))?;
    }
    if table_exists(conn, "online_filter_events")? {
        conn.execute("DELETE FROM online_filter_events", [])
            .map_err(|e| format!("净化备份浏览痕迹失败：{e}"))?;
    }
    // 21-1：标签定义随快照导出；只保留仍指向真实书籍/真实标签的关联，
    // 绝不把孤儿关联带进备份（恢复端还会按白名单再过滤一次）。
    if table_exists(conn, "book_tags")? {
        conn.execute(
            "DELETE FROM book_tags
              WHERE book_id NOT IN (SELECT id FROM books)
                 OR tag_id NOT IN (SELECT id FROM tags)",
            [],
        )
        .map_err(|e| format!("净化备份标签关联失败：{e}"))?;
    }
    if table_exists(conn, "app_meta")? {
        conn.execute("DELETE FROM app_meta", [])
            .map_err(|e| format!("净化备份内部标记失败：{e}"))?;
    }
    // VACUUM 重写整库，删除页里的残留内容不会随空闲页一起泄露。
    conn.execute_batch("VACUUM;")
        .map_err(|e| format!("压缩备份快照失败：{e}"))?;
    let mode: String = conn
        .query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))
        .map_err(|e| format!("切换备份快照日志模式失败：{e}"))?;
    if !mode.eq_ignore_ascii_case("delete") {
        return Err("备份快照无法切换到独立日志模式".into());
    }
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .map_err(|e| format!("备份快照完整性校验失败：{e}"))?;
    if !integrity.eq_ignore_ascii_case("ok") {
        return Err("备份快照完整性校验失败（backup-integrity-failed）".into());
    }
    Ok(())
}

fn write_backup_zip(
    path: &Path,
    manifest: &BackupManifest,
    db_snapshot: &Path,
    preferences: Option<&str>,
) -> Result<(), String> {
    let file = File::create(path).map_err(|e| format!("创建备份文件失败：{e}"))?;
    let mut zip = ZipWriter::new(file);
    let json_options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    let manifest_json =
        serde_json::to_string_pretty(manifest).map_err(|e| format!("备份清单序列化失败：{e}"))?;
    zip.start_file("manifest.json", json_options)
        .map_err(|e| format!("写入备份清单失败：{e}"))?;
    zip.write_all(manifest_json.as_bytes())
        .map_err(|e| format!("写入备份清单失败：{e}"))?;

    if let Some(preferences) = preferences {
        zip.start_file("preferences.json", json_options)
            .map_err(|e| format!("写入备份偏好失败：{e}"))?;
        zip.write_all(preferences.as_bytes())
            .map_err(|e| format!("写入备份偏好失败：{e}"))?;
    }

    // SQLite 快照本身已紧凑，直接 Stored，避免为省几 MB 付出明显 CPU。
    zip.start_file(
        "library.db",
        SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
    )
    .map_err(|e| format!("写入备份数据库失败：{e}"))?;
    let mut db = File::open(db_snapshot).map_err(|e| format!("读取书库快照失败：{e}"))?;
    std::io::copy(&mut db, &mut zip).map_err(|e| format!("写入备份数据库失败：{e}"))?;

    let mut file = zip
        .finish()
        .map_err(|e| format!("完成备份压缩包失败：{e}"))?;
    file.flush().map_err(|e| format!("落盘备份文件失败：{e}"))?;
    file.sync_all()
        .map_err(|e| format!("落盘备份文件失败：{e}"))?;
    Ok(())
}

// ---------- 恢复（阻塞、可单测） ----------

fn restore_backup_blocking(
    db_path: &Path,
    source: &Path,
    allow_skipped: bool,
) -> Result<BackupRestoreResult, String> {
    if !source.is_file() {
        return Err("备份文件不存在或不是文件（backup-file-missing）".into());
    }
    if !db_path.is_file() {
        return Err("书库数据库不存在".into());
    }
    let file = File::open(source).map_err(|e| format!("打开备份文件失败：{e}"))?;
    let mut archive = ZipArchive::new(file).map_err(|e| format!("备份压缩包无效：{e}"))?;
    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(format!("备份压缩包条目过多（上限 {MAX_ZIP_ENTRIES}）"));
    }

    // 第一遍：只读取条目名与未压缩大小，不解压；任何路径穿越/重复条目直接拒绝。
    let mut manifest_index: Option<usize> = None;
    let mut db_index: Option<usize> = None;
    let mut prefs_index: Option<usize> = None;
    for index in 0..archive.len() {
        let name = {
            let entry = archive
                .by_index_raw(index)
                .map_err(|e| format!("读取备份条目失败：{e}"))?;
            entry
                .name()
                .map(|name| name.into_owned())
                .unwrap_or_else(|_| String::from_utf8_lossy(entry.name_raw()).into_owned())
        };
        if name.is_empty()
            || name.contains('\0')
            || name.contains('/')
            || name.contains('\\')
            || name.contains("..")
        {
            return Err(format!("备份包含非法条目名：{name}"));
        }
        let slot = match name.as_str() {
            "manifest.json" => &mut manifest_index,
            "library.db" => &mut db_index,
            "preferences.json" => &mut prefs_index,
            _ => continue,
        };
        if slot.replace(index).is_some() {
            return Err(format!("备份包含重复条目：{name}"));
        }
    }

    let manifest_index = manifest_index.ok_or_else(|| "备份缺少 manifest.json".to_string())?;
    let db_index = db_index.ok_or_else(|| "备份缺少 library.db".to_string())?;

    let manifest_bytes = read_entry_limited(
        &mut archive,
        manifest_index,
        MAX_MANIFEST_BYTES,
        "manifest.json",
    )?;
    let manifest: BackupManifest =
        serde_json::from_slice(&manifest_bytes).map_err(|e| format!("备份清单损坏：{e}"))?;
    if manifest.format != BACKUP_FORMAT {
        return Err("不是 Moyu 备份文件（backup-invalid-format）".into());
    }
    // 前向兼容：Windows 主线版本演进快于 Linux 分支，高版本导出的备份
    // （schema > 当前）允许恢复——manifest 未知字段已被 serde 忽略，
    // library.db 中未知表/列在 copy_sql 显式列复制中被丢弃，只提取核心
    // 书库路径、章节进度、阅读统计与过滤规则。仅拒绝 0（从未存在过）。
    if manifest.schema == 0 || manifest.schema < BACKUP_SCHEMA {
        return Err(format!(
            "不支持的备份格式版本：{}（backup-unsupported-schema）",
            manifest.schema
        ));
    }
    let forward_schema = (manifest.schema > BACKUP_SCHEMA).then_some(manifest.schema);

    let preferences_json = match prefs_index {
        Some(index) => {
            let bytes = read_entry_limited(
                &mut archive,
                index,
                MAX_RESTORE_PREFERENCES_BYTES,
                "preferences.json",
            )?;
            let text = String::from_utf8(bytes)
                .map_err(|_| "preferences.json 不是 UTF-8 文本".to_string())?;
            serde_json::from_str::<serde_json::Value>(&text)
                .map_err(|_| "preferences.json 不是有效 JSON".to_string())?;
            Some(text)
        }
        None => None,
    };

    // 只把 library.db 解压到系统临时目录的唯一文件（create_new），未知条目不落盘。
    let extracted = TempFileGuard::new(unique_temp_path("restore"));
    extract_db_entry(&mut archive, db_index, extracted.path())?;
    drop(archive);

    // 校验全部通过之前绝不触碰活库。
    let validated = validate_restored_db(extracted.path(), &manifest)?;
    // 恢复是整库替换：备份里被跳过的书（外置盘/NAS 暂时不可达）在活库中的
    // 进度与阅读历史会被移除。这必须先让用户确认，而不是恢复完再提示。
    // 前缀 `restore-skipped-books:<n>` 供前端识别并弹出确认；确认后以
    // allow_skipped=true 重试。此时尚未发生任何写入。
    if !allow_skipped && !validated.skipped_books.is_empty() {
        let count = validated.skipped_books.len();
        return Err(format!(
            "restore-skipped-books:{count} 备份中有 {count} 本本地书路径当前不可达，恢复会删除它们在当前书库中的进度与阅读历史（恢复前会自动保存快照）。确认继续后重试（backup-requires-confirmation）"
        ));
    }
    let pre_restore_snapshot = apply_restore(
        db_path,
        extracted.path(),
        &validated.allowed_books,
        validated.backup_has_format,
        validated.backup_has_progress_columns,
        validated.backup_has_favorite_column,
        validated.backup_has_tags,
    )?;
    let restored_counts = count_live_core_rows(db_path)?;

    let created_at = (!manifest.created_at.trim().is_empty()).then_some(manifest.created_at);
    let app_version = (!manifest.app_version.trim().is_empty()).then_some(manifest.app_version);
    crate::logging::log_error(
        "backup",
        &format!(
            "本地备份已恢复：books={} readingDays={} rules={} profiles={} skippedBooks={} preferences={}",
            restored_counts.books,
            restored_counts.reading_days,
            restored_counts.rules,
            restored_counts.profiles,
            validated.skipped_books.len(),
            preferences_json.is_some()
        ),
    );
    Ok(BackupRestoreResult {
        books: restored_counts.books,
        reading_days: restored_counts.reading_days,
        rules: restored_counts.rules,
        profiles: restored_counts.profiles,
        preferences_json,
        created_at,
        app_version,
        skipped_books: validated.skipped_books,
        pre_restore_snapshot: pre_restore_snapshot.map(|path| path.to_string_lossy().to_string()),
        forward_schema,
    })
}

fn count_live_core_rows(db_path: &Path) -> Result<BackupCounts, String> {
    let conn = db::open(db_path).map_err(|e| format!("打开恢复后的书库失败：{e}"))?;
    count_core_rows(&conn)
}

fn read_entry_limited(
    archive: &mut ZipArchive<File>,
    index: usize,
    cap: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    let declared = {
        let entry = archive
            .by_index_raw(index)
            .map_err(|e| format!("读取 {label} 失败：{e}"))?;
        entry.size()
    };
    if declared > cap as u64 {
        return Err(format!("{label} 超过大小上限（{cap} 字节）"));
    }
    // take(cap+1)：即使 zip 头声明的 size 被伪造，也不会无限读入内存。
    let mut reader = archive
        .by_index(index)
        .map_err(|e| format!("读取 {label} 失败：{e}"))?
        .take(cap as u64 + 1);
    let mut data = Vec::new();
    reader
        .read_to_end(&mut data)
        .map_err(|e| format!("读取 {label} 失败：{e}"))?;
    if data.len() > cap {
        return Err(format!("{label} 超过大小上限（{cap} 字节）"));
    }
    Ok(data)
}

fn extract_db_entry(
    archive: &mut ZipArchive<File>,
    index: usize,
    dest: &Path,
) -> Result<(), String> {
    let declared = {
        let entry = archive
            .by_index_raw(index)
            .map_err(|e| format!("读取 library.db 失败：{e}"))?;
        entry.size()
    };
    if declared > MAX_DB_BYTES {
        return Err("library.db 超过大小上限（1 GiB）".into());
    }
    let mut reader = archive
        .by_index(index)
        .map_err(|e| format!("读取 library.db 失败：{e}"))?
        .take(MAX_DB_BYTES + 1);
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .map_err(|e| format!("创建备份临时库失败：{e}"))?;
    let copied =
        std::io::copy(&mut reader, &mut out).map_err(|e| format!("解压备份数据库失败：{e}"))?;
    out.sync_all()
        .map_err(|e| format!("落盘备份临时库失败：{e}"))?;
    // 解包出的书库含本地路径与阅读历史：Unix 下仅当前用户可读写。
    crate::paths::harden_private_file(dest);
    if copied > MAX_DB_BYTES {
        return Err("library.db 超过大小上限（1 GiB）".into());
    }
    Ok(())
}

fn validate_restored_db(path: &Path, manifest: &BackupManifest) -> Result<ValidatedBackup, String> {
    let conn = db::open_readonly(path).map_err(|e| format!("打开备份数据库失败：{e}"))?;
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .map_err(|e| format!("备份数据库完整性校验失败：{e}"))?;
    if !integrity.eq_ignore_ascii_case("ok") {
        return Err("备份数据库完整性校验失败（backup-integrity-failed）".into());
    }
    for table in REQUIRED_TABLES {
        if !table_exists(&conn, table)? {
            return Err(format!("备份数据库缺少表：{table}"));
        }
    }
    // 只校验**必需**列：PDF-1 新增的 `format` 列在老备份里不存在，
    // 不能因为它而拒绝恢复（老备份必须仍然可恢复）。
    require_columns(&conn, "books", BOOK_COLUMNS_REQUIRED)?;
    require_columns(&conn, "reading_log", READING_LOG_COLUMNS)?;
    require_columns(&conn, "online_filter_profiles", PROFILE_COLUMNS)?;
    require_columns(&conn, "online_filter_rules", RULE_COLUMNS)?;
    require_columns(&conn, "settings", &["k", "v"])?;

    // 备份库实际有没有 `format` 列：决定复制语句是否带上该列。
    let backup_has_format = backup_has_format_column(&conn)?;
    // W3（方案 C）新增的两列：老备份没有，复制语句必须剔除，
    // 否则 `SELECT ... last_opened_at FROM backup_db.books` 会 no such column，
    // **全部历史备份**恢复失败（活库不损坏，但恢复功能整体失效）。
    let backup_has_progress_columns = backup_has_progress_columns_column(&conn)?;
    // 21-1：收藏列与标签表同样在**备份库自身连接**上探测。
    let backup_has_favorite_column = table_has_column(&conn, "books", "is_favorite")?;
    let backup_has_tags = table_exists(&conn, "tags")? && table_exists(&conn, "book_tags")?;

    let counts = count_core_rows(&conn)?;
    if counts != manifest.counts {
        return Err("备份清单计数与数据库不一致（backup-integrity-failed）".into());
    }

    // 本地书路径逐行校验：必须存在、是目录/.zip/.cbz/.pdf，且不能命中宽目录。
    // 在线书（URL 路径）不参与本地文件校验；无效本地书跳过而不是整包失败。
    let mut allowed_books = Vec::new();
    let mut skipped_books = Vec::new();
    let mut stmt = conn
        .prepare("SELECT id, title, path, source_type FROM books ORDER BY id")
        .map_err(|e| format!("读取备份书籍失败：{e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(|e| format!("读取备份书籍失败：{e}"))?;
    for row in rows {
        let (id, title, path, source_type) = row.map_err(|e| format!("读取备份书籍失败：{e}"))?;
        if source_type != "local" {
            allowed_books.push(id);
            continue;
        }
        let path_buf = PathBuf::from(&path);
        let reason = if !path_buf.is_absolute() {
            Some("path-relative")
        } else if !path_buf.exists() {
            Some("path-missing")
        } else if path_buf.is_file() && !is_local_book_file(&path_buf) {
            Some("path-not-book")
        } else if !is_safe_book_source_path(&path_buf) {
            Some("path-unsafe")
        } else {
            None
        };
        match reason {
            Some(reason) => skipped_books.push(SkippedBook {
                id,
                title,
                reason: reason.to_string(),
            }),
            None => allowed_books.push(id),
        }
    }
    Ok(ValidatedBackup {
        allowed_books,
        skipped_books,
        backup_has_format,
        backup_has_progress_columns,
        backup_has_favorite_column,
        backup_has_tags,
    })
}

#[allow(clippy::too_many_arguments)]
fn apply_restore(
    db_path: &Path,
    backup_db: &Path,
    allowed_books: &[String],
    backup_has_format: bool,
    backup_has_progress_columns: bool,
    backup_has_favorite_column: bool,
    backup_has_tags: bool,
) -> Result<Option<PathBuf>, String> {
    let backup = backup_db
        .to_str()
        .ok_or_else(|| "备份临时路径不是 UTF-8".to_string())?;
    // 活库连接仍走唯一入口 db::open（WAL + busy_timeout + foreign_keys）。
    let conn = db::open(db_path).map_err(|e| format!("打开书库失败：{e}"))?;
    // 与启动路径一致地补齐活库结构：旧库可能还没有 `format` 列，
    // 带该列的 INSERT 会直接失败；缺表时复制也会失败。
    db::init_schema(&conn).map_err(|e| format!("准备书库结构失败：{e}"))?;
    // 恢复是整库替换：先落一份一致性快照。快照失败即中止恢复，
    // 绝不在"没有回滚依据"的情况下删除活库数据。
    let snapshot = snapshot_before_restore(&conn, db_path)?;
    conn.execute("ATTACH DATABASE ?1 AS backup_db", params![backup])
        .map_err(|e| format!("挂载备份数据库失败：{e}"))?;
    let applied = copy_from_backup(
        &conn,
        allowed_books,
        backup_has_format,
        backup_has_progress_columns,
        backup_has_favorite_column,
        backup_has_tags,
    );
    let detached = conn
        .execute("DETACH DATABASE backup_db", [])
        .map_err(|e| format!("卸载备份数据库失败：{e}"));
    match (applied, detached) {
        (Ok(()), Ok(_)) => Ok(Some(snapshot)),
        (Err(error), _) => Err(error),
        (Ok(()), Err(error)) => Err(error),
    }
}

/// 恢复前快照：`VACUUM INTO` 生成一致性副本（同目录，避免跨盘 rename 失败）。
/// 只保留最近 3 份，防止长期积累。
fn snapshot_before_restore(conn: &Connection, db_path: &Path) -> Result<PathBuf, String> {
    let file_name = db_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "书库文件名不是 UTF-8，无法创建恢复前快照".to_string())?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0);
    let target = db_path.with_file_name(format!("{file_name}.pre-restore-{stamp}.db"));
    let target_str = target
        .to_str()
        .ok_or_else(|| "快照路径不是 UTF-8".to_string())?;
    conn.execute("VACUUM INTO ?1", params![target_str])
        .map_err(|e| format!("无法创建恢复前快照，已中止恢复：{e}"))?;
    prune_restore_snapshots(db_path, 3);
    Ok(target)
}

fn prune_restore_snapshots(db_path: &Path, keep: usize) {
    let Some(dir) = db_path.parent() else {
        return;
    };
    let Some(prefix) = db_path
        .file_name()
        .map(|name| format!("{}.pre-restore-", name.to_string_lossy()))
    else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut snapshots: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .map(|entry| entry.path())
        .collect();
    snapshots.sort();
    while snapshots.len() > keep {
        let oldest = snapshots.remove(0);
        let _ = std::fs::remove_file(oldest);
    }
}

#[allow(clippy::too_many_arguments)]
fn copy_from_backup(
    conn: &Connection,
    allowed_books: &[String],
    backup_has_format: bool,
    backup_has_progress_columns: bool,
    backup_has_favorite_column: bool,
    backup_has_tags: bool,
) -> Result<(), String> {
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| format!("开始恢复事务失败：{e}"))?;
    match copy_all_tables(
        conn,
        allowed_books,
        backup_has_format,
        backup_has_progress_columns,
        backup_has_favorite_column,
        backup_has_tags,
    ) {
        Ok(()) => match conn.execute_batch("COMMIT") {
            Ok(()) => Ok(()),
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(format!("提交恢复事务失败：{error}"))
            }
        },
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn copy_all_tables(
    conn: &Connection,
    allowed_books: &[String],
    backup_has_format: bool,
    backup_has_progress_columns: bool,
    backup_has_favorite_column: bool,
    backup_has_tags: bool,
) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS restore_allowed_books(id TEXT PRIMARY KEY);
         DELETE FROM restore_allowed_books;",
    )
    .map_err(|e| format!("准备恢复白名单失败：{e}"))?;
    {
        let mut stmt = conn
            .prepare("INSERT OR IGNORE INTO restore_allowed_books(id) VALUES (?1)")
            .map_err(|e| format!("准备恢复白名单失败：{e}"))?;
        for id in allowed_books {
            stmt.execute(params![id])
                .map_err(|e| format!("写入恢复白名单失败：{e}"))?;
        }
    }

    let keys = quoted_setting_keys();
    let mut sql = format!(
        "DELETE FROM online_filter_events;
         DELETE FROM online_filter_rules;
         DELETE FROM online_filter_profiles;
         DELETE FROM reading_log;
         DELETE FROM books;
         DELETE FROM settings WHERE k IN ({keys});
         INSERT INTO settings(k, v)
            SELECT k, v FROM backup_db.settings WHERE k IN ({keys});"
    );
    // 备份库可能来自更早的版本（books 表没有 `format` / `last_opened_at` /
    // `progress_rev` 列）：这些列不写进复制语句，活库表的 DEFAULT 生效。
    // **少剔除一列就会让全部历史备份恢复失败**（no such column → 事务回滚）。
    let book_columns = book_columns_for_backup(
        backup_has_format,
        backup_has_progress_columns,
        backup_has_favorite_column,
    );
    sql.push_str(&copy_sql_where(
        "books",
        &book_columns,
        "id IN (SELECT id FROM restore_allowed_books)",
    ));
    // 旧备份的 book_id='' 是全局旧史，迁移为新 schema 的 NULL；
    // 外键忽略 NULL，真实 book_id 只复制白名单书。
    sql.push_str(
        "INSERT INTO reading_log(date, book_id, pages)
         SELECT date, NULLIF(book_id, ''), pages FROM backup_db.reading_log
         WHERE book_id IS NULL OR book_id='' OR book_id IN
               (SELECT id FROM restore_allowed_books);\n",
    );
    // 21-1：标签仅从带表的备份恢复（老备份平滑跳过）。
    // 先整体替换标签定义，再只恢复白名单书籍的关联；双 IN 过滤保证
    // 不引入孤儿关联（书籍被跳过、标签不存在的一律不落库）。
    if backup_has_tags {
        sql.push_str(
            "DELETE FROM book_tags;
             DELETE FROM tags;
             INSERT INTO tags(id, name, color, created_at)
                SELECT id, name, color, created_at FROM backup_db.tags;
             INSERT OR IGNORE INTO book_tags(book_id, tag_id, created_at)
                SELECT book_id, tag_id, created_at FROM backup_db.book_tags
                WHERE book_id IN (SELECT id FROM restore_allowed_books)
                  AND tag_id IN (SELECT id FROM tags);
",
        );
    }
    sql.push_str(&copy_sql("online_filter_profiles", PROFILE_COLUMNS));
    sql.push_str(&copy_sql("online_filter_rules", RULE_COLUMNS));
    conn.execute_batch(&sql)
        .map_err(|e| format!("写入恢复数据失败：{e}"))?;
    Ok(())
}

/// 表名/列名全部来自本文件常量，不拼接外部输入。
fn copy_sql(table: &str, columns: &[&str]) -> String {
    let cols = columns.join(", ");
    format!("INSERT INTO {table}({cols}) SELECT {cols} FROM backup_db.{table};\n")
}

fn copy_sql_where(table: &str, columns: &[&str], filter: &str) -> String {
    let cols = columns.join(", ");
    format!("INSERT INTO {table}({cols}) SELECT {cols} FROM backup_db.{table} WHERE {filter};\n")
}

// ---------- 通用小工具 ----------

fn table_exists(conn: &Connection, table: &str) -> Result<bool, String> {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
            params![table],
            |r| r.get(0),
        )
        .map_err(|e| format!("读取数据库结构失败：{e}"))?;
    Ok(count > 0)
}

fn count_rows(conn: &Connection, table: &str) -> Result<u32, String> {
    if !table_exists(conn, table)? {
        return Ok(0);
    }
    let count: i64 = conn
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
        .map_err(|e| format!("读取备份计数失败：{e}"))?;
    Ok(count.clamp(0, u32::MAX as i64) as u32)
}

fn count_core_rows(conn: &Connection) -> Result<BackupCounts, String> {
    Ok(BackupCounts {
        books: count_rows(conn, "books")?,
        reading_days: count_rows(conn, "reading_log")?,
        rules: count_rows(conn, "online_filter_rules")?,
        profiles: count_rows(conn, "online_filter_profiles")?,
    })
}

fn require_columns(conn: &Connection, table: &str, columns: &[&str]) -> Result<(), String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| format!("读取备份表结构失败：{e}"))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|e| format!("读取备份表结构失败：{e}"))?;
    let mut existing = Vec::new();
    for row in rows {
        existing.push(row.map_err(|e| format!("读取备份表结构失败：{e}"))?);
    }
    for column in columns {
        if !existing.iter().any(|name| name == column) {
            return Err(format!("备份数据库表 {table} 缺少列：{column}"));
        }
    }
    Ok(())
}

/// 单列存在性探测（在备份库自身连接上调用，裸表名命中备份库）。
fn table_has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, String> {
    let count: i64 = conn
        .query_row(
            &format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name=?1"),
            params![column],
            |row| row.get(0),
        )
        .map_err(|e| format!("读取备份表结构失败：{e}"))?;
    Ok(count > 0)
}

/// 备份库缺哪些可选列，复制语句就**不带**哪些列。
///
/// 可选列按"引入它们的版本"分组：
/// - `format`（PDF-1 引入）
/// - `last_opened_at` / `progress_rev`（W3 方案 C 引入，两列同时存在）
/// - `is_favorite`（21-1 引入）
///
/// 活库表的 DEFAULT 负责补上被剔除的列，因此**老备份必须仍然能恢复**。
/// 反过来，漏剔除一列就会让恢复报 `no such column` 并整体回滚——
/// 那会让**全部历史备份**不可恢复，故此函数单测逐列钉死。
fn book_columns_for_backup(
    backup_has_format: bool,
    backup_has_progress_columns: bool,
    backup_has_favorite_column: bool,
) -> Vec<&'static str> {
    let mut columns: Vec<&'static str> = BOOK_COLUMNS.to_vec();
    for (present, column) in [
        (backup_has_format, "format"),
        (backup_has_progress_columns, "last_opened_at"),
        (backup_has_progress_columns, "progress_rev"),
        (backup_has_favorite_column, "is_favorite"),
    ] {
        if !present {
            columns.retain(|c| *c != column);
        }
    }
    columns
}

/// 备份库的 books 表是否带 `format` 列（PDF-1 之前导出的备份没有该列）。
///
/// 只读探测备份库自身的表结构，决定复制语句是否带上 `format`。
fn backup_has_format_column(conn: &Connection) -> Result<bool, String> {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('books') WHERE name='format'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| format!("读取备份表结构失败：{e}"))?;
    Ok(count > 0)
}

/// 备份库的 books 表是否带 W3（方案 C）新增的两列 `last_opened_at` 与 `progress_rev`。
///
/// 两列由同一次迁移加入，备份要么都有、要么都没有，因此一个 bool 即可；
/// 这里要求**两列都在**才算有（只在一列时也按"没有"处理，宁可丢列也不让恢复失败）。
///
/// **必须**在**备份库自身的连接**上探测（`validate_restored_db` 打开备份文件的那条连接，
/// 此时 `main` 就是备份库）。若搬到已 `ATTACH backup_db` 的活库连接上，
/// 裸表名会按 `main` 优先命中**活库**、恒返回"有该列"，门控静默失效，
/// 最终表现为**全部历史备份恢复失败**。
fn backup_has_progress_columns_column(conn: &Connection) -> Result<bool, String> {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('books')
             WHERE name='last_opened_at' OR name='progress_rev'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| format!("读取备份表结构失败：{e}"))?;
    Ok(count == 2)
}

// ---------- 本地书源判定（目录 / 压缩包 / PDF） ----------

/// 书源**文件**判定：`.zip`/`.cbz` 压缩包或 `.pdf` 文件。
///
/// PDF-1 只做导入与格式识别（尚无渲染器），但 PDF 书必须能随备份/恢复存活。
/// PDF 判定复用 `source::is_pdf_path`（唯一事实源）。
fn is_local_book_file(path: &Path) -> bool {
    crate::source::is_archive_path(path) || crate::source::is_pdf_path(path)
}

/// 书源路径安全校验。
///
/// - 目录 / 压缩包：沿用统一判定 `is_safe_library_source_path`；
/// - PDF 文件：走单文件判定（见 [`is_safe_pdf_book_path`]）。
fn is_safe_book_source_path(path: &Path) -> bool {
    if path.is_file() && crate::source::is_pdf_path(path) {
        return is_safe_pdf_book_path(path);
    }
    crate::commands::is_safe_library_source_path(path)
}

/// PDF 书源文件的安全判定。
///
/// 与目录/压缩包不同，PDF 一定是**单个文件**：删源文件时
/// `is_safe_library_source_path` 会因为「不是压缩包文件」而拒绝删除，
/// 因此这里只需挡住真正危险的路径：应用数据/缓存目录内部与系统目录内部。
fn is_safe_pdf_book_path(path: &Path) -> bool {
    if !path.is_absolute() || !path.is_file() || !crate::source::is_pdf_path(path) {
        return false;
    }
    let mut protected: Vec<PathBuf> = Vec::new();
    if let Ok(data) = crate::data_dir() {
        protected.push(data);
    }
    if let Some(cache) = crate::paths::cache_dir() {
        protected.push(cache.to_path_buf());
    }
    if protected.iter().any(|root| is_within(path, root)) {
        return false;
    }
    if system_dirs().iter().any(|root| is_within(path, root)) {
        return false;
    }
    true
}

/// 路径比较键：Windows 归一反斜杠并忽略大小写；Unix 保持原样。
fn path_key(path: &Path) -> String {
    let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        let raw = canon.to_string_lossy().replace('/', "\\");
        // Windows canonicalize 会加 `\\?\` 逐字前缀；去掉它（UNC 保留），
        // 否则「存在路径」与「不存在路径」的前缀不一致，比较会失真。
        let trimmed = match raw.strip_prefix("\\\\?\\") {
            Some(rest) if !rest.starts_with("UNC\\") => Some(rest.to_string()),
            _ => None,
        };
        let text = trimmed.unwrap_or(raw);
        text.trim_end_matches('\\').to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        canon.to_string_lossy().trim_end_matches('/').to_string()
    }
}

/// 目标路径是否位于 root 之内（含 root 本身）。
fn is_within(target: &Path, root: &Path) -> bool {
    let target_key = path_key(target);
    let root_key = path_key(root);
    if root_key.is_empty() {
        return false;
    }
    #[cfg(windows)]
    {
        target_key == root_key || target_key.starts_with(&format!("{root_key}\\"))
    }
    #[cfg(not(windows))]
    {
        target_key == root_key || target_key.starts_with(&format!("{root_key}/"))
    }
}

/// 系统目录清单：这些目录内部的文件不是书源。
fn system_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(windows)]
    {
        for key in [
            "SystemRoot",
            "windir",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramData",
        ] {
            if let Some(value) = std::env::var_os(key) {
                dirs.push(PathBuf::from(value));
            }
        }
    }
    #[cfg(not(windows))]
    {
        let paths = vec![
            "/usr", "/etc", "/var", "/opt", "/bin", "/sbin", "/lib", "/lib64", "/boot", "/dev",
            "/proc", "/sys", "/run",
        ];
        // macOS 的用户临时目录位于 /var/folders 下，且 /var 是指向
        // /private/var 的系统别名；把 /var 当系统目录会让测试与用户
        // 临时目录里的书源全部被误判为 path-unsafe。
        #[cfg(target_os = "macos")]
        let paths = paths
            .into_iter()
            .filter(|path| *path != "/var")
            .collect::<Vec<_>>();
        for path in paths {
            dirs.push(PathBuf::from(path));
        }
    }
    dirs
}

fn unique_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}-{nanos}-{seq}", std::process::id())
}

fn unique_temp_path(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("mr-backup-{tag}-{}.db", unique_token()))
}

fn temp_dest_path(dest: &Path) -> Result<PathBuf, String> {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| "备份目标缺少父目录".to_string())?;
    Ok(parent.join(format!(".mr-backup-{}.tmp", unique_token())))
}

/// 删除唯一临时文件及其日志旁文件（`-wal` / `-shm` / `-journal`）。
struct TempFileGuard {
    path: PathBuf,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut raw = self.path.as_os_str().to_os_string();
            raw.push(suffix);
            let _ = fs::remove_file(PathBuf::from(raw));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::online::filter::{FilterAction, FilterRule, RulePattern, RuleSource, SiteProfile};

    #[tokio::test]
    async fn settings_after_restore_reads_database_on_blocking_pool() {
        let state = Arc::new(AppState::new());
        let conn = Connection::open_in_memory().expect("open in-memory db");
        db::init_schema(&conn).expect("init schema");
        state.db.set(conn);

        let caller_thread = std::thread::current().id();
        let worker_state = Arc::clone(&state);
        let (settings, worker_thread) = tokio::task::spawn_blocking(move || {
            let settings = load_settings_after_restore(&worker_state)?;
            Ok::<_, SettingsLoadError>((settings, std::thread::current().id()))
        })
        .await
        .expect("blocking settings refresh joins")
        .expect("settings refresh succeeds");

        assert_ne!(caller_thread, worker_thread);
        assert!((16..=2048).contains(&settings.cache_budget_mb));
    }

    #[test]
    fn read_only_backup_validation_avoids_sidecars_and_temp_guard_cleans_them() {
        let dir = temp_dir("readonly-validation");
        let source_db = seeded_db(&dir);
        let archive = dir.join("readonly-validation.mrbackup");
        export_backup_blocking(&source_db, &archive, None, "0.19.1").expect("导出测试备份");
        let extracted = exported_db(&archive, &dir);
        let manifest: BackupManifest =
            serde_json::from_slice(&zip_entry_bytes(&archive, "manifest.json"))
                .expect("读取测试清单");

        validate_restored_db(&extracted, &manifest).expect("只读校验备份库");
        assert!(!with_suffix(&extracted, "-wal").exists());
        assert!(!with_suffix(&extracted, "-shm").exists());

        let guarded_path = dir.join("guarded-temp.db");
        let guard = TempFileGuard::new(guarded_path.clone());
        for suffix in ["", "-wal", "-shm", "-journal"] {
            fs::write(with_suffix(&guarded_path, suffix), b"temporary").expect("创建临时库及边车");
        }
        drop(guard);
        for suffix in ["", "-wal", "-shm", "-journal"] {
            assert!(
                !with_suffix(&guarded_path, suffix).exists(),
                "临时库边车 {suffix} 应由 guard 清理"
            );
        }
        fs::remove_dir_all(&dir).ok();
    }

    fn write_quarantine_group(db_path: &Path, stamp: &str) {
        for suffix in ["", "-wal", "-shm"] {
            let quarantined =
                with_suffix(&with_suffix(db_path, suffix), &format!(".corrupt-{stamp}"));
            fs::write(quarantined, format!("{stamp}{suffix}")).expect("创建隔离组成员");
        }
    }

    fn assert_quarantine_group(db_path: &Path, stamp: &str, expected: bool) {
        for suffix in ["", "-wal", "-shm"] {
            let quarantined =
                with_suffix(&with_suffix(db_path, suffix), &format!(".corrupt-{stamp}"));
            assert_eq!(quarantined.exists(), expected, "{quarantined:?}");
        }
    }

    #[test]
    fn successful_recovery_prunes_oldest_quarantine_as_db_wal_shm_group() {
        let dir = temp_dir("quarantine-retention");
        let db_path = dir.join("library.db");
        for index in 1..=3 {
            write_quarantine_group(&db_path, &format!("1-{index}-0"));
        }
        for suffix in ["", "-wal", "-shm"] {
            fs::write(with_suffix(&db_path, suffix), format!("live{suffix}"))
                .expect("创建当前活库成员");
        }
        let staging = dir.join("staging.db");
        fs::write(&staging, b"restored database").expect("创建恢复暂存库");

        quarantine_and_replace(&db_path, &staging, "1-4-0", |from, to| fs::rename(from, to))
            .expect("替换成功后执行保留裁剪");

        assert_quarantine_group(&db_path, "1-1-0", false);
        for stamp in ["1-2-0", "1-3-0", "1-4-0"] {
            assert_quarantine_group(&db_path, stamp, true);
        }
        assert_eq!(fs::read(&db_path).unwrap(), b"restored database");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn failed_recovery_replacement_rolls_back_without_pruning_quarantine_groups() {
        let dir = temp_dir("quarantine-rollback");
        let db_path = dir.join("library.db");
        for index in 1..=3 {
            write_quarantine_group(&db_path, &format!("1-{index}-0"));
        }
        for suffix in ["", "-wal", "-shm"] {
            fs::write(with_suffix(&db_path, suffix), format!("live{suffix}"))
                .expect("创建当前活库成员");
        }
        let staging = dir.join("staging.db");
        fs::write(&staging, b"restored database").expect("创建恢复暂存库");

        let result = quarantine_and_replace(&db_path, &staging, "1-4-0", |_, _| {
            Err(std::io::Error::other("injected replacement failure"))
        });

        assert!(result.is_err());
        for stamp in ["1-1-0", "1-2-0", "1-3-0"] {
            assert_quarantine_group(&db_path, stamp, true);
        }
        assert_quarantine_group(&db_path, "1-4-0", false);
        for suffix in ["", "-wal", "-shm"] {
            assert_eq!(
                fs::read(with_suffix(&db_path, suffix)).unwrap(),
                format!("live{suffix}").as_bytes()
            );
        }
        assert!(staging.exists());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn normalization_failure_keeps_database_recovery_gate_closed() {
        let dir = temp_dir("normalize-failure");
        let path = dir.join("library.db");
        {
            let conn = db::open(&path).expect("创建测试数据库");
            db::init_schema(&conn).expect("初始化测试数据库");
            db::set_setting(&conn, "theme", "invalid-theme").expect("写入非法主题");
        }
        let conn = db::open_readonly(&path).expect("以只读连接模拟归一化写入失败");
        let settings = load_settings_from_connection(&conn);
        assert!(settings.is_err(), "只读连接不能写入修复后的设置");

        let state = AppState::new();
        state.set_db_error("db-quick-check-failed");
        let error = install_recovered_database(&state, conn, settings).unwrap_err();
        assert!(error.contains("db-settings-normalize-failed"));
        assert_eq!(
            state.db_error_code().as_deref(),
            Some("db-settings-normalize-failed")
        );
        assert!(state.db.with(|_| Ok(())).is_err(), "失败时不得安装恢复库");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn settings_read_failure_keeps_database_recovery_gate_closed() {
        let conn = Connection::open_in_memory().expect("open empty in-memory database");
        let settings = load_settings_from_connection(&conn);
        assert!(matches!(settings, Err(SettingsLoadError::Read)));

        let state = AppState::new();
        state.set_db_error("db-quick-check-failed");
        let error = install_recovered_database(&state, conn, settings).unwrap_err();
        assert!(error.contains("db-settings-load-failed"));
        assert_eq!(
            state.db_error_code().as_deref(),
            Some("db-settings-load-failed")
        );
        assert!(
            state.db.with(|_| Ok(())).is_err(),
            "failed read must not install the database"
        );
    }

    #[test]
    fn applying_restored_settings_clears_the_recovery_gate() {
        let state = AppState::new();
        state.set_db_error("db-settings-load-failed");
        apply_restored_settings(&state, crate::Settings::default());
        assert!(state.db_error_code().is_none());
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mr-backup-test-{tag}-{}", unique_token()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn profile(host: &str) -> SiteProfile {
        SiteProfile {
            host: host.into(),
            main_selector: Some(".reader".into()),
            cdn_pattern: Some(format!("https://{host}/ch/#/#.jpg")),
            width_min: Some(700),
            width_max: Some(1000),
            aspect_max: Some(2.8),
            uses: 3,
            updated_at: "2026-10-23 10:00:00".into(),
        }
    }

    fn rule(id: &str, host: &str) -> FilterRule {
        FilterRule {
            id: id.into(),
            host: host.into(),
            action: FilterAction::Block,
            source: RuleSource::User,
            pattern: RulePattern::UrlTemplate {
                template: format!("https://{host}/extras/#.png"),
            },
            reason: "user".into(),
            created_at: "2026-10-23 10:00:00".into(),
            hits: 2,
        }
    }

    fn seed(conn: &Connection, dir: &Path) {
        let b1 = dir.join("books/b1");
        let b2 = dir.join("books/b2");
        fs::create_dir_all(&b1).unwrap();
        fs::create_dir_all(&b2).unwrap();
        db::upsert_book(conn, "b1", &b1.to_string_lossy(), "第一卷", 30).unwrap();
        db::upsert_book(conn, "b2", &b2.to_string_lossy(), "第二卷", 10).unwrap();
        db::set_progress(conn, "b1", 12, Some(0.5)).unwrap();
        db::set_setting(conn, "theme", "dark").unwrap();
        db::set_setting(conn, "cache_budget_mb", "256").unwrap();
        db::set_setting(conn, "close_to_tray", "true").unwrap();
        db::set_setting(conn, "online_proxy", "socks5://backup-proxy:1080").unwrap();
        db::set_setting(conn, "experimental_online", "true").unwrap();
        db::set_setting(conn, "online_headers", "Cookie: secret=1").unwrap();
        db::set_setting(conn, "opds_enabled", "true").unwrap();
        db::set_setting(conn, "opds_url", "http://192.168.1.20/opds/v1.2/catalog").unwrap();
        db::set_setting(conn, "opds_username", "reader").unwrap();
        db::set_setting(conn, "opds_password", "opds-secret").unwrap();
        db::set_meta(conn, "last_run_version", "0.15.0").unwrap();
        db::upsert_filter_profile(conn, &profile("example.com")).unwrap();
        db::upsert_filter_rule(conn, &rule("r1", "example.com")).unwrap();
        db::record_filter_event(
            conn,
            "example.com",
            "b1",
            "https://example.com/x.png",
            "blocked",
            "user",
            Some(800),
            Some(1200),
            None,
        )
        .unwrap();
    }

    fn seeded_db(dir: &Path) -> PathBuf {
        let path = dir.join("library.db");
        let conn = db::open(&path).unwrap();
        db::init_schema(&conn).unwrap();
        seed(&conn, dir);
        path
    }

    fn zip_entry_bytes(path: &Path, name: &str) -> Vec<u8> {
        let file = File::open(path).unwrap();
        let mut archive = ZipArchive::new(file).unwrap();
        let mut entry = archive.by_name(name).unwrap();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        bytes
    }

    fn write_raw_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let file = File::create(path).unwrap();
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, data) in entries {
            zip.start_file(*name, options).unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap();
    }

    fn write_test_zip(
        path: &Path,
        manifest: Option<&[u8]>,
        db_path: Option<&Path>,
        preferences: Option<&[u8]>,
    ) {
        let file = File::create(path).unwrap();
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        if let Some(manifest) = manifest {
            zip.start_file("manifest.json", options).unwrap();
            zip.write_all(manifest).unwrap();
        }
        if let Some(preferences) = preferences {
            zip.start_file("preferences.json", options).unwrap();
            zip.write_all(preferences).unwrap();
        }
        if let Some(db_path) = db_path {
            zip.start_file("library.db", options).unwrap();
            let mut db = File::open(db_path).unwrap();
            std::io::copy(&mut db, &mut zip).unwrap();
        }
        zip.finish().unwrap();
    }

    fn manifest_json(counts: &BackupCounts) -> String {
        serde_json::to_string(&BackupManifest {
            format: BACKUP_FORMAT.into(),
            schema: BACKUP_SCHEMA,
            app_version: "0.15.0".into(),
            created_at: db::now_str(),
            counts: counts.clone(),
            excludes: EXCLUDED_ASSETS.iter().map(|v| (*v).to_string()).collect(),
        })
        .unwrap()
    }

    /// 从备份里取出 library.db 并落成独立文件，返回只读结果。
    fn exported_db(backup: &Path, dir: &Path) -> PathBuf {
        let bytes = zip_entry_bytes(backup, "library.db");
        let path = dir.join("exported.db");
        fs::write(&path, bytes).unwrap();
        path
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn export_then_restore_recovers_core_assets_and_keeps_live_headers() {
        let dir = temp_dir("roundtrip");
        let db_path = seeded_db(&dir);
        let backup = dir.join("snapshot.mrbackup");

        let export = export_backup_blocking(
            &db_path,
            &backup,
            Some(r#"{"theme":"light","locale":"ja"}"#),
            "9.9.9",
        )
        .unwrap();
        assert_eq!(export.books, 2);
        assert_eq!(export.reading_days, 1);
        assert_eq!(export.rules, 1);
        assert_eq!(export.profiles, 1);
        assert!(export.preferences_included);
        assert!(backup.is_file());
        assert_eq!(export.bytes, fs::metadata(&backup).unwrap().len());

        // 篡改活库：换主题、删书、加规则/阅读记录/凭据/事件/内部版本。
        {
            let conn = db::open(&db_path).unwrap();
            db::set_setting(&conn, "theme", "light").unwrap();
            db::set_setting(&conn, "cache_budget_mb", "64").unwrap();
            db::set_setting(&conn, "online_proxy", "socks5://live-proxy:1080").unwrap();
            db::set_setting(&conn, "experimental_online", "false").unwrap();
            db::set_setting(&conn, "online_headers", "Cookie: live=9").unwrap();
            conn.execute("DELETE FROM reading_log", []).unwrap();
            conn.execute("DELETE FROM books", []).unwrap();
            db::upsert_book(&conn, "ghost", "p/ghost", "ghost", 1).unwrap();
            conn.execute(
                "INSERT INTO reading_log(date, book_id, pages) VALUES ('2020-01-01','ghost',7)",
                [],
            )
            .unwrap();
            db::upsert_filter_rule(&conn, &rule("r2", "other.com")).unwrap();
            db::upsert_filter_profile(&conn, &profile("other.com")).unwrap();
            db::record_filter_event(
                &conn,
                "other.com",
                "b1",
                "https://other.com/a.png",
                "blocked",
                "user",
                None,
                None,
                None,
            )
            .unwrap();
            db::set_meta(&conn, "last_run_version", "9.9.9").unwrap();
        }

        let result = restore_backup_blocking(&db_path, &backup, true).unwrap();
        assert_eq!(result.books, 2);
        assert_eq!(result.reading_days, 1);
        assert_eq!(result.rules, 1);
        assert_eq!(result.profiles, 1);
        assert!(
            result.skipped_books.is_empty(),
            "合法本地书不得被跳过：{:?}",
            result.skipped_books
        );
        assert_eq!(
            result.created_at.as_deref(),
            Some(export.created_at.as_str())
        );
        assert_eq!(result.app_version.as_deref(), Some("9.9.9"));

        // 恢复是整库替换：必须先留下恢复前快照，且快照里保存的是被替换掉的活库状态。
        let snapshot = result
            .pre_restore_snapshot
            .as_deref()
            .expect("恢复必须留下 pre-restore 快照");
        let snapshot_path = Path::new(snapshot);
        assert!(snapshot_path.is_file(), "快照文件必须存在：{snapshot}");
        assert!(
            snapshot.contains(".pre-restore-"),
            "快照文件名必须可识别：{snapshot}"
        );
        {
            let snap = Connection::open(snapshot_path).unwrap();
            assert!(
                db::get_book(&snap, "ghost").unwrap().is_some(),
                "快照必须保留恢复前存在、恢复后被移除的书"
            );
            assert_eq!(
                db::get_setting(&snap, "theme").unwrap().as_deref(),
                Some("light"),
                "快照必须保留恢复前的设置"
            );
        }

        let conn = db::open(&db_path).unwrap();
        let books = db::list_books(&conn, None).unwrap();
        assert_eq!(books.len(), 2);
        let b1 = db::get_book(&conn, "b1").unwrap().unwrap();
        assert_eq!(b1.current_page, 12);
        assert_eq!(b1.scroll_pct, 0.5);
        assert_eq!(db::today_pages(&conn).unwrap(), 12);
        assert_eq!(
            db::get_setting(&conn, "theme").unwrap().as_deref(),
            Some("dark")
        );
        assert_eq!(
            db::get_setting(&conn, "cache_budget_mb")
                .unwrap()
                .as_deref(),
            Some("256")
        );
        // 凭据与网络环境以当前活库为准，绝不被备份覆盖。
        assert_eq!(
            db::get_setting(&conn, "online_headers").unwrap().as_deref(),
            Some("Cookie: live=9")
        );
        assert_eq!(
            db::get_setting(&conn, "online_proxy").unwrap().as_deref(),
            Some("socks5://live-proxy:1080")
        );
        assert_eq!(
            db::get_setting(&conn, "experimental_online")
                .unwrap()
                .as_deref(),
            Some("false")
        );
        let rules = db::list_filter_rules(&conn).unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].id, "r1");
        let profiles = db::list_filter_profiles(&conn).unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].host, "example.com");
        // 事件不恢复，app_meta 不迁移。
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM online_filter_events"), 0);
        assert_eq!(
            db::get_meta(&conn, "last_run_version").unwrap().as_deref(),
            Some("9.9.9")
        );

        let prefs = result.preferences_json.expect("应带回偏好 JSON");
        let parsed: serde_json::Value = serde_json::from_str(&prefs).unwrap();
        assert_eq!(parsed["theme"], "light");
        assert_eq!(parsed["locale"], "ja");

        drop(conn);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn restore_accepts_future_schema_and_reports_forward_flag() {
        // 模拟 Windows 主线高版本导出的备份：manifest.schema 高于当前程序，
        // 且 manifest 携带未知字段（serde 应忽略）。
        let dir = temp_dir("forward");
        let db_path = seeded_db(&dir);
        let source_backup = dir.join("v1.mrbackup");
        export_backup_blocking(&db_path, &source_backup, None, "9.9.9").unwrap();

        let counts = BackupCounts {
            books: 2,
            reading_days: 1,
            rules: 1,
            profiles: 1,
        };
        let manifest = format!(
            "{{\"format\":\"{BACKUP_FORMAT}\",\"schema\":{},\"appVersion\":\"99.0.0\",\
             \"createdAt\":\"2026-10-24 00:00:00\",\"counts\":{},\
             \"futureUnknownField\":true}}",
            BACKUP_SCHEMA + 1,
            serde_json::to_string(&counts).unwrap()
        );
        let db_bytes = fs::read(exported_db(&source_backup, &dir)).unwrap();
        let forward_backup = dir.join("future.mrbackup");
        write_raw_zip(
            &forward_backup,
            &[
                ("manifest.json", manifest.as_bytes()),
                ("library.db", &db_bytes),
            ],
        );

        let result = restore_backup_blocking(&db_path, &forward_backup, true).unwrap();
        assert_eq!(result.forward_schema, Some(BACKUP_SCHEMA + 1));
        assert_eq!(result.books, 2);
        assert_eq!(result.app_version.as_deref(), Some("99.0.0"));

        // schema=0（从未存在过）仍被拒绝。
        let zero_manifest =
            manifest.replace(&format!("\"schema\":{}", BACKUP_SCHEMA + 1), "\"schema\":0");
        let zero_backup = dir.join("zero.mrbackup");
        write_raw_zip(
            &zero_backup,
            &[
                ("manifest.json", zero_manifest.as_bytes()),
                ("library.db", &db_bytes),
            ],
        );
        let err = restore_backup_blocking(&db_path, &zero_backup, true).unwrap_err();
        assert!(err.contains("不支持的备份格式版本"), "got: {err}");
        assert!(
            err.contains("（backup-unsupported-schema）"),
            "非中文界面依赖稳定码本地化：{err}"
        );

        // 同版本恢复不带前向标记。
        let result = restore_backup_blocking(&db_path, &source_backup, true).unwrap();
        assert_eq!(result.forward_schema, None);

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn restore_accepts_legacy_016_shape_backup() {
        let dir = temp_dir("legacy-backup");
        let legacy_path = dir.join("legacy.db");
        let legacy_book = dir.join("旧书.cbz");
        fs::write(&legacy_book, b"legacy-cbz-placeholder").unwrap();
        {
            let conn = Connection::open(&legacy_path).unwrap();
            // 0.16 形态：无 source_stats，reading_log 仍是 (date, book_id) 主键，
            // 全局旧史用空串 book_id。
            conn.execute_batch(
                "CREATE TABLE books(
                    id TEXT PRIMARY KEY, path TEXT NOT NULL UNIQUE, title TEXT NOT NULL,
                    page_count INTEGER NOT NULL DEFAULT 0,
                    current_page INTEGER NOT NULL DEFAULT 0,
                    updated_at TEXT NOT NULL DEFAULT '',
                    removed INTEGER NOT NULL DEFAULT 0,
                    scroll_pct REAL NOT NULL DEFAULT -1,
                    source_type TEXT NOT NULL DEFAULT 'local',
                    meta_json TEXT NOT NULL DEFAULT '{}'
                 );
                 CREATE TABLE reading_log(
                    date TEXT NOT NULL, book_id TEXT NOT NULL DEFAULT '',
                    pages INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(date, book_id)
                 );
                 CREATE TABLE settings(k TEXT PRIMARY KEY, v TEXT NOT NULL DEFAULT '');
                 CREATE TABLE online_filter_profiles(
                    host TEXT PRIMARY KEY, main_selector TEXT, cdn_pattern TEXT,
                    width_min INTEGER, width_max INTEGER, aspect_max REAL,
                    uses INTEGER NOT NULL DEFAULT 0, updated_at TEXT NOT NULL DEFAULT ''
                 );
                 CREATE TABLE online_filter_rules(
                    id TEXT PRIMARY KEY, host TEXT NOT NULL, action TEXT NOT NULL,
                    source TEXT NOT NULL, pattern_json TEXT NOT NULL,
                    reason TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL DEFAULT '',
                    hits INTEGER NOT NULL DEFAULT 0
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO books(id, path, title, page_count, current_page)
                 VALUES ('b1', ?1, '旧书', 20, 12)",
                params![legacy_book.to_string_lossy()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO reading_log(date, book_id, pages) VALUES
                 ('2026-01-01', '', 10), ('2026-01-02', 'b1', 5)",
                [],
            )
            .unwrap();
        }
        let counts = {
            let conn = Connection::open(&legacy_path).unwrap();
            count_core_rows(&conn).unwrap()
        };
        let manifest = serde_json::to_vec(&serde_json::json!({
            "format": BACKUP_FORMAT,
            "schema": 1,
            "appVersion": "0.16.0",
            "createdAt": "2026-01-02 00:00:00",
            "counts": counts,
            "excludes": ["online_headers"],
        }))
        .unwrap();
        let db_bytes = fs::read(&legacy_path).unwrap();
        let backup = dir.join("legacy.mrbackup");
        write_raw_zip(
            &backup,
            &[("manifest.json", &manifest), ("library.db", &db_bytes)],
        );

        let live = dir.join("live.db");
        {
            let conn = db::open(&live).unwrap();
            db::init_schema(&conn).unwrap();
        }
        let restored = restore_backup_blocking(&live, &backup, true).expect("旧版备份应可恢复");
        assert_eq!(restored.books, 1);
        let conn = db::open(&live).unwrap();
        let book = db::get_book(&conn, "b1").unwrap().unwrap();
        assert_eq!(book.title, "旧书");
        assert_eq!(book.current_page, 12);
        assert_eq!(
            book.format,
            db::BOOK_FORMAT_IMAGE,
            "0.16 老备份没有 format 列，恢复后必须落到默认 image"
        );
        assert_eq!(
            db::reading_log_days(&conn, None, 3650)
                .unwrap()
                .iter()
                .map(|row| row.1)
                .sum::<u32>(),
            15,
            "全局旧史 10 + 书 b1 的 5 页都必须保留"
        );
        drop(conn);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn exported_database_excludes_credentials_events_and_internal_meta() {
        let dir = temp_dir("purge");
        let db_path = seeded_db(&dir);
        let backup = dir.join("purge.mrbackup");
        export_backup_blocking(&db_path, &backup, None, "0.15.0").unwrap();

        let manifest_bytes = zip_entry_bytes(&backup, "manifest.json");
        let manifest: BackupManifest = serde_json::from_slice(&manifest_bytes).unwrap();
        assert_eq!(manifest.format, BACKUP_FORMAT);
        assert_eq!(manifest.schema, BACKUP_SCHEMA);
        assert_eq!(manifest.counts.books, 2);
        assert!(manifest.excludes.iter().any(|v| v == "online_headers"));
        assert!(manifest.excludes.iter().any(|v| v == "caches"));
        assert!(manifest.excludes.iter().any(|v| v == "opds_credentials"));

        let exported = exported_db(&backup, &dir);
        let conn = Connection::open(&exported).unwrap();
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM settings WHERE k IN ('online_headers','online_proxy','experimental_online','online_concurrency')"
            ),
            0,
            "凭据与未审计网络设置绝不进入备份"
        );
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM settings WHERE k IN ('opds_enabled','opds_url','opds_username','opds_password')"
            ),
            0,
            "OPDS 地址与凭据绝不进入备份"
        );
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM settings WHERE k IN ('theme','cache_budget_mb','close_to_tray')"
            ),
            3,
            "白名单偏好（含托盘关闭偏好）必须保留"
        );
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM online_filter_events"), 0);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM app_meta"), 0);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM online_filter_rules"), 1);
        assert_eq!(
            count(&conn, "SELECT COUNT(*) FROM online_filter_profiles"),
            1
        );
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "delete");
        drop(conn);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn preferences_are_validated_and_roundtripped() {
        let dir = temp_dir("prefs");
        let db_path = seeded_db(&dir);
        let backup = dir.join("prefs.mrbackup");
        let raw = r#"{"theme":"dark","reader":{"mode":"single","dir":"rtl"}}"#;
        let export = export_backup_blocking(&db_path, &backup, Some(raw), "0.15.0").unwrap();
        assert!(export.preferences_included);

        let stored = String::from_utf8(zip_entry_bytes(&backup, "preferences.json")).unwrap();
        let stored_json: serde_json::Value = serde_json::from_str(&stored).unwrap();
        let raw_json: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert_eq!(stored_json, raw_json, "偏好内容原样透传（仅 pretty 重排）");

        let result = restore_backup_blocking(&db_path, &backup, true).unwrap();
        let returned: serde_json::Value =
            serde_json::from_str(result.preferences_json.as_deref().unwrap()).unwrap();
        assert_eq!(returned, raw_json);

        // 非对象 / 超限一律拒绝。
        let err =
            export_backup_blocking(&db_path, &dir.join("bad.mrbackup"), Some("[1,2]"), "0.15.0")
                .unwrap_err();
        assert!(err.contains("JSON 对象"), "{err}");
        let huge = format!("{{\"blob\":\"{}\"}}", "a".repeat(MAX_PREFERENCES_BYTES));
        let err =
            export_backup_blocking(&db_path, &dir.join("huge.mrbackup"), Some(&huge), "0.15.0")
                .unwrap_err();
        assert!(err.contains("64 KiB"), "{err}");

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn export_replaces_existing_backup_without_leaving_temp_files() {
        let dir = temp_dir("atomic-export");
        let db_path = seeded_db(&dir);
        let backup = dir.join("snapshot.mrbackup");

        export_backup_blocking(&db_path, &backup, None, "0.15.0").unwrap();
        let first = fs::read(&backup).unwrap();
        export_backup_blocking(&db_path, &backup, None, "0.15.1").unwrap();
        assert!(backup.is_file(), "原子覆盖后备份仍必须存在");
        assert!(!fs::read(&backup).unwrap().is_empty());
        assert_ne!(first, fs::read(&backup).unwrap(), "第二次导出应替换内容");

        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".mr-backup-")
            })
            .collect();
        assert!(leftovers.is_empty(), "不得残留临时备份：{leftovers:?}");

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn export_rejects_invalid_destination() {
        let dir = temp_dir("dest");
        let db_path = seeded_db(&dir);

        let err = export_backup_blocking(&db_path, Path::new("relative.mrbackup"), None, "0.15.0")
            .unwrap_err();
        assert!(err.contains("绝对路径"), "{err}");

        let err = export_backup_blocking(&db_path, &dir, None, "0.15.0").unwrap_err();
        assert!(err.contains("目录"), "{err}");

        let err = export_backup_blocking(
            &db_path,
            &dir.join("missing").join("out.mrbackup"),
            None,
            "0.15.0",
        )
        .unwrap_err();
        assert!(err.contains("目录不存在"), "{err}");

        let err = export_backup_blocking(&db_path, &db_path, None, "0.15.0").unwrap_err();
        assert!(err.contains("书库数据库"), "{err}");

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn restore_requires_confirmation_before_dropping_unreachable_books() {
        let dir = temp_dir("restore-confirm");
        let db_path = seeded_db(&dir);

        // 备份里有一本路径已不存在的书（模拟外置盘/NAS 未挂载）。
        let backup_db = dir.join("missing-book.db");
        {
            let conn = db::open(&backup_db).unwrap();
            db::init_schema(&conn).unwrap();
            db::upsert_book(
                &conn,
                "gone",
                &dir.join("offline/never-mounted").to_string_lossy(),
                "Offline",
                1,
            )
            .unwrap();
        }
        let archive = dir.join("missing-book.mrbackup");
        let manifest = manifest_json(&BackupCounts {
            books: 1,
            reading_days: 0,
            rules: 0,
            profiles: 0,
        });
        write_test_zip(&archive, Some(manifest.as_bytes()), Some(&backup_db), None);

        // 未经确认：必须在写入前失败，且活库一行都不能少、不能留下快照。
        let err = restore_backup_blocking(&db_path, &archive, false).unwrap_err();
        assert!(
            err.starts_with("restore-skipped-books:1"),
            "错误必须带可识别前缀：{err}"
        );
        assert!(
            err.contains("backup-requires-confirmation"),
            "错误必须带稳定码：{err}"
        );
        {
            let conn = db::open(&db_path).unwrap();
            assert_eq!(
                count(&conn, "SELECT COUNT(*) FROM books"),
                2,
                "拒绝时活库不得变化"
            );
        }
        let snapshots: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .contains(".pre-restore-")
            })
            .collect();
        assert!(snapshots.is_empty(), "拒绝时不得创建快照");

        // 用户确认后再执行：跳过该书，并留下恢复前快照。
        let result = restore_backup_blocking(&db_path, &archive, true).unwrap();
        assert_eq!(result.skipped_books.len(), 1);
        assert_eq!(result.skipped_books[0].reason, "path-missing");
        let snapshot = result.pre_restore_snapshot.expect("确认后必须留快照");
        assert!(Path::new(&snapshot).is_file(), "{snapshot}");

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn malicious_book_path_is_skipped_and_never_deletable() {
        let dir = temp_dir("evil-path");
        let live_dir = dir.join("live");
        fs::create_dir_all(&live_dir).unwrap();
        let db_path = seeded_db(&live_dir);

        // 使用真实的用户文档目录（存在时）或主目录作为恶意目标；
        // 测试只读校验，绝不创建、修改或删除这些目录。
        let victim = dirs::document_dir()
            .filter(|path| path.exists())
            .or_else(dirs::home_dir)
            .expect("测试环境必须存在用户主目录");
        let safe = dir.join("books/safe");
        fs::create_dir_all(&safe).unwrap();

        let backup_db = dir.join("evil.db");
        {
            let conn = db::open(&backup_db).unwrap();
            db::init_schema(&conn).unwrap();
            db::upsert_book(&conn, "evil", &victim.to_string_lossy(), "UserDir", 1).unwrap();
            db::upsert_book(&conn, "safe", &safe.to_string_lossy(), "Safe", 1).unwrap();
        }
        let archive = dir.join("evil.mrbackup");
        let manifest = manifest_json(&BackupCounts {
            books: 2,
            reading_days: 0,
            rules: 0,
            profiles: 0,
        });
        write_test_zip(&archive, Some(manifest.as_bytes()), Some(&backup_db), None);

        let result = restore_backup_blocking(&db_path, &archive, true).unwrap();
        assert_eq!(result.books, 1, "只应恢复安全路径");
        assert_eq!(result.skipped_books.len(), 1);
        assert_eq!(result.skipped_books[0].id, "evil");
        assert_eq!(result.skipped_books[0].reason, "path-unsafe");

        let conn = db::open(&db_path).unwrap();
        assert!(db::get_book(&conn, "evil").unwrap().is_none());
        assert!(db::get_book(&conn, "safe").unwrap().is_some());
        drop(conn);

        assert!(victim.exists(), "敏感目录本身必须原样保留");
        assert!(!crate::commands::is_safe_library_source_path(&victim));
        assert!(crate::commands::is_safe_library_source_path(&safe));

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn startup_recovery_quarantines_corrupt_db_and_restores_backup() {
        let dir = temp_dir("startup-recover");
        let source_db = seeded_db(&dir);
        let backup = dir.join("recover.mrbackup");
        export_backup_blocking(&source_db, &backup, None, "0.17.0").unwrap();

        let live_dir = dir.join("live");
        fs::create_dir_all(&live_dir).unwrap();
        let live_db = live_dir.join("library.db");
        fs::write(&live_db, b"this is not sqlite").unwrap();

        let result = recover_from_backup_blocking(&live_db, &backup).unwrap();
        assert_eq!(result.books, 2);
        assert!(result.skipped_books.is_empty());

        let conn = db::open(&live_db).unwrap();
        assert_eq!(db::list_books(&conn, None).unwrap().len(), 2);
        assert_eq!(db::get_book(&conn, "b1").unwrap().unwrap().current_page, 12);
        drop(conn);

        let quarantined = fs::read_dir(&live_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .any(|name| name.contains(".corrupt-"));
        assert!(quarantined, "损坏库必须被隔离保留，不能直接删除");

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn import_rejects_invalid_archives_without_touching_live_db() {
        let dir = temp_dir("reject");
        let db_path = seeded_db(&dir);

        // 1) 不是 zip。
        let junk = dir.join("junk.mrbackup");
        fs::write(&junk, b"this is not a zip file").unwrap();
        let err = restore_backup_blocking(&db_path, &junk, true).unwrap_err();
        assert!(err.contains("压缩包"), "{err}");

        // 2) 缺 manifest。
        let no_manifest = dir.join("no-manifest.mrbackup");
        write_test_zip(&no_manifest, None, Some(&db_path), None);
        let err = restore_backup_blocking(&db_path, &no_manifest, true).unwrap_err();
        assert!(err.contains("manifest"), "{err}");

        // 3) 路径穿越条目名直接拒绝。
        let nested = dir.join("nested.mrbackup");
        write_raw_zip(&nested, &[("../library.db", &b"x"[..])]);
        let err = restore_backup_blocking(&db_path, &nested, true).unwrap_err();
        assert!(err.contains("非法条目名"), "{err}");

        // 4) 必需表缺失。
        let broken_db = dir.join("broken.db");
        {
            let conn = Connection::open(&broken_db).unwrap();
            conn.execute_batch("CREATE TABLE books(id TEXT);").unwrap();
        }
        let missing_table = dir.join("missing-table.mrbackup");
        let manifest = manifest_json(&BackupCounts::default());
        write_test_zip(
            &missing_table,
            Some(manifest.as_bytes()),
            Some(&broken_db),
            None,
        );
        let err = restore_backup_blocking(&db_path, &missing_table, true).unwrap_err();
        assert!(err.contains("缺少表"), "{err}");

        // 5) 清单计数不一致（用净化快照构造，避免依赖 WAL 状态）。
        let base = dir.join("base.mrbackup");
        export_backup_blocking(&db_path, &base, None, "0.15.0").unwrap();
        let snapshot = exported_db(&base, &dir);
        let mismatch = dir.join("mismatch.mrbackup");
        let manifest = manifest_json(&BackupCounts {
            books: 99,
            reading_days: 0,
            rules: 0,
            profiles: 0,
        });
        write_test_zip(&mismatch, Some(manifest.as_bytes()), Some(&snapshot), None);
        let err = restore_backup_blocking(&db_path, &mismatch, true).unwrap_err();
        assert!(err.contains("计数"), "{err}");

        // 全部失败路径都不得修改活库。
        let conn = db::open(&db_path).unwrap();
        assert_eq!(db::list_books(&conn, None).unwrap().len(), 2);
        assert_eq!(
            db::get_setting(&conn, "online_headers").unwrap().as_deref(),
            Some("Cookie: secret=1")
        );
        drop(conn);
        fs::remove_dir_all(&dir).ok();
    }

    /* ---------------- PDF-1：books.format 的备份/恢复 ---------------- */

    /// 造一个「PDF-1 之前」形态的备份库：books 表**没有** format 列。
    fn legacy_backup_db(path: &Path, book_path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE books(
                id TEXT PRIMARY KEY, path TEXT NOT NULL UNIQUE, title TEXT NOT NULL,
                page_count INTEGER NOT NULL DEFAULT 0, current_page INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL DEFAULT '', removed INTEGER NOT NULL DEFAULT 0,
                scroll_pct REAL NOT NULL DEFAULT -1, source_type TEXT NOT NULL DEFAULT 'local',
                meta_json TEXT NOT NULL DEFAULT '{}'
             );
             CREATE TABLE reading_log(
                date TEXT NOT NULL, book_id TEXT NOT NULL DEFAULT '',
                pages INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(date, book_id)
             );
             CREATE TABLE settings(k TEXT PRIMARY KEY, v TEXT NOT NULL DEFAULT '');
             CREATE TABLE online_filter_profiles(
                host TEXT PRIMARY KEY, main_selector TEXT, cdn_pattern TEXT,
                width_min INTEGER, width_max INTEGER, aspect_max REAL,
                uses INTEGER NOT NULL DEFAULT 0, updated_at TEXT NOT NULL DEFAULT ''
             );
             CREATE TABLE online_filter_rules(
                id TEXT PRIMARY KEY, host TEXT NOT NULL, action TEXT NOT NULL,
                source TEXT NOT NULL, pattern_json TEXT NOT NULL,
                reason TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL DEFAULT '',
                hits INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO reading_log(date, book_id, pages) VALUES ('2026-01-01', '', 10);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO books(id, path, title, page_count, current_page)
             VALUES ('b1', ?1, '旧书', 20, 12)",
            params![book_path.to_string_lossy()],
        )
        .unwrap();
    }

    /// 导出 → 恢复必须保留 format：PDF 书仍是 pdf，普通书仍是 image。
    #[test]
    fn export_restore_roundtrip_preserves_book_format() {
        let dir = temp_dir("format-roundtrip");
        let db_path = seeded_db(&dir);
        let pdf_path = dir.join("books/漫画.pdf");
        fs::create_dir_all(pdf_path.parent().unwrap()).unwrap();
        fs::write(&pdf_path, b"%PDF-1.7 placeholder").unwrap();
        {
            let conn = db::open(&db_path).unwrap();
            db::upsert_book_with_format(
                &conn,
                "p1",
                &pdf_path.to_string_lossy(),
                "PDF 书",
                0,
                db::BOOK_FORMAT_PDF,
            )
            .unwrap();
        }

        let backup = dir.join("format.mrbackup");
        export_backup_blocking(&db_path, &backup, None, "0.17.3").unwrap();

        let result = restore_backup_blocking(&db_path, &backup, true).unwrap();
        assert_eq!(result.books, 3);
        assert!(
            result.skipped_books.is_empty(),
            "PDF 书不得被跳过：{:?}",
            result.skipped_books
        );

        let conn = db::open(&db_path).unwrap();
        assert_eq!(
            db::get_book(&conn, "p1").unwrap().unwrap().format,
            db::BOOK_FORMAT_PDF,
            "PDF 书的 format 必须随备份往返"
        );
        assert_eq!(
            db::get_book(&conn, "b1").unwrap().unwrap().format,
            db::BOOK_FORMAT_IMAGE
        );
        assert_eq!(
            db::get_book(&conn, "b1").unwrap().unwrap().current_page,
            12,
            "恢复不得丢阅读进度"
        );
        drop(conn);
        fs::remove_dir_all(&dir).ok();
    }

    /// 老备份（books 表没有 format 列）必须仍然可恢复，
    /// 恢复后的书按活库默认值读回 image，不得报「缺少列」。
    #[test]
    fn restore_legacy_backup_without_format_column_still_succeeds() {
        let dir = temp_dir("legacy-format");
        let legacy_path = dir.join("legacy.db");
        let legacy_book = dir.join("旧书.cbz");
        fs::write(&legacy_book, b"legacy-cbz-placeholder").unwrap();
        legacy_backup_db(&legacy_path, &legacy_book);

        let counts = {
            let conn = Connection::open(&legacy_path).unwrap();
            count_core_rows(&conn).unwrap()
        };
        let manifest = manifest_json(&counts);
        let archive = dir.join("legacy-format.mrbackup");
        write_test_zip(
            &archive,
            Some(manifest.as_bytes()),
            Some(&legacy_path),
            None,
        );

        let live = dir.join("live.db");
        {
            let conn = db::open(&live).unwrap();
            db::init_schema(&conn).unwrap();
        }
        let restored = restore_backup_blocking(&live, &archive, true).expect("老备份必须仍可恢复");
        assert_eq!(restored.books, 1);
        assert!(restored.skipped_books.is_empty());

        let conn = db::open(&live).unwrap();
        let book = db::get_book(&conn, "b1").unwrap().unwrap();
        assert_eq!(
            book.format,
            db::BOOK_FORMAT_IMAGE,
            "老备份没有 format 列，恢复后必须落到默认值 image"
        );
        assert_eq!(book.current_page, 12, "老备份的阅读进度必须保留");
        assert_eq!(book.title, "旧书");
        drop(conn);
        fs::remove_dir_all(&dir).ok();
    }

    /// `.pdf` 本地书路径必须被接受（不能当作非法路径跳过）。
    #[test]
    fn restore_keeps_pdf_local_book_path() {
        let dir = temp_dir("pdf-path");
        let pdf = dir.join("books/漫画.pdf");
        fs::create_dir_all(pdf.parent().unwrap()).unwrap();
        fs::write(&pdf, b"%PDF-1.7 placeholder").unwrap();

        let backup_db = dir.join("pdf-backup.db");
        {
            let conn = db::open(&backup_db).unwrap();
            db::init_schema(&conn).unwrap();
            db::upsert_book_with_format(
                &conn,
                "p1",
                &pdf.to_string_lossy(),
                "PDF 书",
                0,
                db::BOOK_FORMAT_PDF,
            )
            .unwrap();
        }
        let counts = {
            let conn = Connection::open(&backup_db).unwrap();
            count_core_rows(&conn).unwrap()
        };
        let manifest = manifest_json(&counts);
        let archive = dir.join("pdf.mrbackup");
        write_test_zip(&archive, Some(manifest.as_bytes()), Some(&backup_db), None);

        let live = dir.join("live.db");
        {
            let conn = db::open(&live).unwrap();
            db::init_schema(&conn).unwrap();
        }
        let result = restore_backup_blocking(&live, &archive, true).unwrap();
        assert_eq!(result.books, 1);
        assert!(
            result.skipped_books.is_empty(),
            "PDF 书不得被当作非法路径跳过：{:?}",
            result.skipped_books
        );

        let conn = db::open(&live).unwrap();
        let book = db::get_book(&conn, "p1").unwrap().unwrap();
        assert_eq!(book.path, pdf.to_string_lossy().to_string());
        assert_eq!(book.format, db::BOOK_FORMAT_PDF);
        drop(conn);
        fs::remove_dir_all(&dir).ok();
    }

    /// 非书籍文件（未知扩展名）依旧必须被跳过，PDF 放行不得放宽其它扩展名。
    #[test]
    fn restore_still_skips_unknown_file_extensions() {
        let dir = temp_dir("unknown-ext");
        let text = dir.join("books/notes.txt");
        fs::create_dir_all(text.parent().unwrap()).unwrap();
        fs::write(&text, b"not a book").unwrap();

        let backup_db = dir.join("unknown.db");
        {
            let conn = db::open(&backup_db).unwrap();
            db::init_schema(&conn).unwrap();
            db::upsert_book(&conn, "t1", &text.to_string_lossy(), "文本", 1).unwrap();
        }
        let counts = {
            let conn = Connection::open(&backup_db).unwrap();
            count_core_rows(&conn).unwrap()
        };
        let manifest = manifest_json(&counts);
        let archive = dir.join("unknown.mrbackup");
        write_test_zip(&archive, Some(manifest.as_bytes()), Some(&backup_db), None);

        let live = dir.join("live.db");
        {
            let conn = db::open(&live).unwrap();
            db::init_schema(&conn).unwrap();
        }
        let result = restore_backup_blocking(&live, &archive, true).unwrap();
        assert_eq!(result.books, 0);
        assert_eq!(result.skipped_books.len(), 1);
        assert_eq!(result.skipped_books[0].reason, "path-not-book");
        fs::remove_dir_all(&dir).ok();
    }

    /// M-05a：列清单必须**逐列**剔除——备份缺哪列，复制语句就不带哪列。
    ///
    /// 漏剔除一列的后果不是"少一个字段"，而是恢复时报 `no such column`
    /// 并整体回滚 ⇒ **全部历史备份不可恢复**。故逐列钉死。
    #[test]
    fn book_columns_exclude_missing_optional_columns() {
        let full = book_columns_for_backup(true, true, true);
        assert!(full.contains(&"format"));
        assert!(full.contains(&"last_opened_at"));
        assert!(full.contains(&"progress_rev"));
        assert!(full.contains(&"is_favorite"));

        // PDF-1 之后 / W3 之前：真实历史备份的常见形态。
        let mid = book_columns_for_backup(true, false, false);
        assert!(mid.contains(&"format"), "PDF-1 之后的备份带 format 列");
        assert!(
            !mid.contains(&"last_opened_at"),
            "W3 之前的备份不得带 last_opened_at 列"
        );
        assert!(
            !mid.contains(&"progress_rev"),
            "W3 之前的备份不得带 progress_rev 列"
        );
        assert!(
            !mid.contains(&"is_favorite"),
            "21-1 之前的备份不得带 is_favorite 列"
        );
        assert!(mid.contains(&"updated_at"), "必需列必须始终保留");
        assert!(mid.contains(&"current_page"));

        // PDF-1 之前：连 format 都没有。
        let oldest = book_columns_for_backup(false, false, false);
        assert!(!oldest.contains(&"format"));
        assert!(!oldest.contains(&"last_opened_at"));
        assert!(!oldest.contains(&"progress_rev"));
        assert!(!oldest.contains(&"is_favorite"));
        assert!(oldest.contains(&"id"));
        assert!(oldest.contains(&"path"));
    }

    /// M-05b：列探测必须在**备份库自己的连接**上做，且要能识别老备份。
    ///
    /// 陷阱：若在已 `ATTACH backup_db` 的**活库**连接上探测，裸表名会按 `main`
    /// 优先命中活库 → 恒返回"有该列" → 门控静默失效 → 老备份恢复失败。
    #[test]
    fn progress_columns_probe_reads_the_backup_database_itself() {
        let dir = temp_dir("probe-cols");
        // PDF-1 之后 / W3 之前的备份库：有 format，没有 W3 两列。
        let legacy_path = dir.join("legacy.db");
        {
            let conn = rusqlite::Connection::open(&legacy_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE books(id TEXT PRIMARY KEY, path TEXT NOT NULL UNIQUE, title TEXT NOT NULL,
                    page_count INTEGER NOT NULL DEFAULT 0, current_page INTEGER NOT NULL DEFAULT 0,
                    updated_at TEXT NOT NULL DEFAULT '', removed INTEGER NOT NULL DEFAULT 0,
                    scroll_pct REAL NOT NULL DEFAULT -1, source_type TEXT NOT NULL DEFAULT 'local',
                    meta_json TEXT NOT NULL DEFAULT '{}', format TEXT NOT NULL DEFAULT 'image');",
            )
            .unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&legacy_path).unwrap();
            assert!(backup_has_format_column(&conn).unwrap());
            assert!(
                !backup_has_progress_columns_column(&conn).unwrap(),
                "老备份不得被判定为带 W3 两列"
            );
        }
        // v3 备份库：两列都在。
        let v3_path = dir.join("v3.db");
        {
            let conn = db::open(&v3_path).unwrap();
            db::init_schema(&conn).unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&v3_path).unwrap();
            assert!(backup_has_progress_columns_column(&conn).unwrap());
        }
        fs::remove_dir_all(&dir).ok();
    }

    /// M-04：备份往返后 `last_opened_at` 与 `progress_rev` 必须原值保留。
    #[test]
    fn export_then_restore_preserves_progress_columns() {
        let dir = temp_dir("roundtrip-cols");
        let db_path = dir.join("library.db");
        let book_dir = dir.join("books/b1");
        fs::create_dir_all(&book_dir).unwrap();
        {
            let conn = db::open(&db_path).unwrap();
            db::init_schema(&conn).unwrap();
            db::upsert_book(&conn, "b1", &book_dir.to_string_lossy(), "第一卷", 30).unwrap();
            db::set_progress(&conn, "b1", 12, Some(0.5)).unwrap();
            conn.execute(
                "UPDATE books SET last_opened_at='2026-05-05 05:05:05' WHERE id='b1'",
                [],
            )
            .unwrap();
        }
        let backup = dir.join("s.mrbackup");
        export_backup_blocking(&db_path, &backup, None, "9.9.9").unwrap();
        {
            // 破坏活库，确保恢复确实来自备份。
            let conn = db::open(&db_path).unwrap();
            conn.execute("DELETE FROM books", []).unwrap();
            conn.execute("DELETE FROM reading_log", []).unwrap();
        }
        restore_backup_blocking(&db_path, &backup, true).unwrap();

        let conn = db::open(&db_path).unwrap();
        let row = db::get_book(&conn, "b1").unwrap().unwrap();
        assert_eq!(
            row.last_opened_at, "2026-05-05 05:05:05",
            "last_opened_at 必须原值保留"
        );
        assert_eq!(row.progress_rev, 1, "progress_rev 必须原值保留");
        assert_eq!(row.current_page, 12, "页码必须原值保留");
        assert_eq!(row.scroll_pct, 0.5, "条漫百分比必须原值保留");
        fs::remove_dir_all(&dir).ok();
    }

    /// 21-1：v0.20 备份（无 is_favorite / tags / book_tags）必须仍可恢复，
    /// 收藏回落 0，且不会因为建表/列探测失败而拒绝整包。
    #[test]
    fn restore_accepts_v020_backup_without_favorite_or_tags() {
        let dir = temp_dir("v020-shape");
        let backup_db = dir.join("v020.db");
        let book_dir = dir.join("books/legacy");
        fs::create_dir_all(&book_dir).unwrap();
        {
            let conn = Connection::open(&backup_db).unwrap();
            db::init_schema(&conn).unwrap();
            db::upsert_book(&conn, "b1", &book_dir.to_string_lossy(), "Legacy", 8).unwrap();
            // 退回 21-1 之前的形态：删列、删表、版本回落。
            conn.execute_batch(
                "DROP INDEX IF EXISTS idx_books_favorite;
                 ALTER TABLE books DROP COLUMN is_favorite;
                 DROP TABLE book_tags;
                 DROP TABLE tags;
                 PRAGMA user_version = 3;",
            )
            .unwrap();
        }
        let counts = {
            let conn = Connection::open(&backup_db).unwrap();
            count_core_rows(&conn).unwrap()
        };
        let manifest = serde_json::to_vec(&serde_json::json!({
            "format": BACKUP_FORMAT,
            "schema": 1,
            "appVersion": "0.20.1",
            "createdAt": "2026-11-12 10:00:00",
            "counts": counts,
            "excludes": ["online_headers"],
        }))
        .unwrap();
        let db_bytes = fs::read(&backup_db).unwrap();
        let backup = dir.join("v020.mrbackup");
        write_raw_zip(
            &backup,
            &[
                ("manifest.json", manifest.as_slice()),
                ("library.db", db_bytes.as_slice()),
            ],
        );

        let live = dir.join("live.db");
        {
            let conn = db::open(&live).unwrap();
            db::init_schema(&conn).unwrap();
        }
        let result = restore_backup_blocking(&live, &backup, true).unwrap();
        assert_eq!(result.books, 1);
        let conn = db::open(&live).unwrap();
        let row = db::get_book(&conn, "b1").unwrap().unwrap();
        assert_eq!(row.title, "Legacy");
        assert!(!row.is_favorite, "老备份没有收藏列时必须回落未收藏");
        assert!(db::tags_for_books(&conn, &["b1".to_string()])
            .unwrap()
            .is_empty());
        fs::remove_dir_all(&dir).ok();
    }

    /// 21-1：v4 备份完整导出/恢复收藏 + 标签 + 关联。
    #[test]
    fn export_then_restore_preserves_favorites_and_tags() {
        let dir = temp_dir("roundtrip-tags");
        let db_path = dir.join("library.db");
        let first = dir.join("books/one");
        let second = dir.join("books/two");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        let (tag_one, tag_two);
        {
            let conn = db::open(&db_path).unwrap();
            db::init_schema(&conn).unwrap();
            db::upsert_book(&conn, "b1", &first.to_string_lossy(), "One", 10).unwrap();
            db::upsert_book(&conn, "b2", &second.to_string_lossy(), "Two", 10).unwrap();
            db::set_book_favorite(&conn, "b1", true).unwrap();
            tag_one = db::create_tag(&conn, "Reading", Some("#38A8F8")).unwrap();
            tag_two = db::create_tag(&conn, "Classic", Some("#FDE68A")).unwrap();
            db::set_book_tags(&conn, "b1", &[tag_one.id, tag_two.id]).unwrap();
            db::set_book_tags(&conn, "b2", &[tag_two.id]).unwrap();
        }
        let backup = dir.join("tags.mrbackup");
        export_backup_blocking(&db_path, &backup, None, "9.9.9").unwrap();
        {
            let conn = db::open(&db_path).unwrap();
            conn.execute("DELETE FROM books", []).unwrap();
            conn.execute("DELETE FROM reading_log", []).unwrap();
        }
        restore_backup_blocking(&db_path, &backup, true).unwrap();

        let conn = db::open(&db_path).unwrap();
        let one = db::get_book(&conn, "b1").unwrap().unwrap();
        assert!(one.is_favorite, "收藏必须完整往返");
        let map = db::tags_for_books(&conn, &["b1".to_string(), "b2".to_string()]).unwrap();
        assert_eq!(map.get("b1").map(Vec::len), Some(2), "标签关联必须完整往返");
        assert_eq!(map.get("b2").map(Vec::len), Some(1));
        let tags = db::list_tags(&conn).unwrap();
        assert_eq!(tags.len(), 2);
        assert_eq!(
            tags.iter()
                .find(|tag| tag.name == "Reading")
                .map(|tag| (tag.color.as_str(), tag.book_count)),
            Some(("#38A8F8", 1))
        );
        fs::remove_dir_all(&dir).ok();
    }
}
