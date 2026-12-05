//! SQLite 书库（全新设计）：
//! - `books(id, path, title, page_count, current_page, updated_at)`
//! - `reading_log(date, pages)`：按日累计阅读页数（热力图/今日统计用）
//! - `settings(k, v)`：持久化前端设置（主题/缓存预算/目录/在线源）
//!
//! `id` 为路径的 SHA-256 hex（稳定、可跨扫描复用，保留进度）。

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use chrono::{Local, NaiveDateTime, TimeZone};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use sha2::{Digest, Sha256};

use crate::online::StoredMeta;
use crate::source::BackendError;

/// 写锁等待上限：并发扫描/阅读写入时最多排队 5 秒，超出才报 `database is locked`。
pub(crate) const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// 统一连接配置（所有生产入口共用，规则唯一）：
/// - `busy_timeout` 先设置，后续 PRAGMA 切换也能等待锁；
/// - `journal_mode=WAL` 是持久化库属性；内存库返回 `"memory"`，不视为错误；
/// - `synchronous=NORMAL` 在 WAL 下兼顾安全与吞吐；
/// - `foreign_keys=ON` 让级联删除/约束真实生效。
pub(crate) fn configure(conn: &Connection) -> Result<(), BackendError> {
    conn.busy_timeout(BUSY_TIMEOUT)?;
    let _mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(())
}

/// 打开生产库的唯一入口：`Connection::open` + [`configure`]。
pub(crate) fn open(path: impl AsRef<Path>) -> Result<Connection, BackendError> {
    let conn = Connection::open(path)?;
    configure(&conn)?;
    Ok(conn)
}

/// Open a database strictly for read-only validation without switching it to
/// WAL mode or creating SQLite sidecar files. Used for extracted backup
/// snapshots; production library databases must use [`open`].
pub(crate) fn open_readonly(path: impl AsRef<Path>) -> Result<Connection, BackendError> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "query_only", "ON")?;
    Ok(conn)
}

/// 启动自检：`quick_check` 必须返回 ok。比完整 integrity_check 快，
/// 足以在打开/迁移后捕获损坏页、截断库与结构异常。
pub fn quick_check(conn: &Connection) -> Result<(), BackendError> {
    let result: String = conn.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if result.eq_ignore_ascii_case("ok") {
        Ok(())
    } else {
        Err(BackendError::Db(format!("quick_check 未通过：{result}")))
    }
}

pub fn book_id_for_path(path: &str) -> String {
    let mut h = Sha256::new();
    h.update(path.as_bytes());
    hex::encode(h.finalize())
}

/// 路径身份键：Windows 统一分隔符、去掉尾部分隔符并忽略大小写；
/// Unix 只去掉多余尾部 `/`（反斜杠是合法文件名字符）。
pub fn normalize_path_identity(path: &str) -> String {
    let mut value = path.trim().to_string();
    #[cfg(windows)]
    {
        value = value.replace('/', "\\");
        while value.len() > 3 && value.ends_with('\\') {
            value.pop();
        }
        value = value.to_ascii_lowercase();
    }
    #[cfg(not(windows))]
    {
        while value.len() > 1 && value.ends_with('/') {
            value.pop();
        }
    }
    value
}

/// 按路径找已入库的 id：先走精确 sha256，再按平台身份键兜底。
/// 只为本地书使用；在线 URL 仍走规范化 URL 的精确 id。
pub fn find_book_id_by_path(conn: &Connection, path: &str) -> Result<Option<String>, BackendError> {
    let exact = book_id_for_path(path);
    if get_book(conn, &exact)?.is_some() {
        return Ok(Some(exact));
    }
    let identity = normalize_path_identity(path);
    let mut stmt = conn.prepare("SELECT id, path FROM books")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (id, stored) = row?;
        if normalize_path_identity(&stored) == identity {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

/// 书库 schema 版本（`PRAGMA user_version`）。
///
/// 1 = 0.17.0 起：reading_log 可空外键 + 表达式唯一索引 + source_stats。
/// 2 = PDF-1：books.format 记录书籍来源格式（image / pdf），增量 ALTER，老库默认 image。
/// 3 = W3（方案 C）：books.last_opened_at / progress_rev。
/// 4 = 21-1：books.is_favorite（默认 0）+ tags / book_tags 与收藏联合索引。
/// 只增不减；前向库（更高版本）保持原值，绝不降级。
pub const SCHEMA_VERSION: i32 = 4;

/// 标签名上限（按 Unicode 字符计，trim 后 1..=32）。
pub const TAG_NAME_MAX_CHARS: usize = 32;

/// 书籍来源格式：图片（目录 / `.zip` / `.cbz` / 在线书）。
pub const BOOK_FORMAT_IMAGE: &str = "image";
/// 书籍来源格式：PDF 文件（PDF-1：仅导入与格式识别，尚无渲染器）。
pub const BOOK_FORMAT_PDF: &str = "pdf";

pub fn schema_version(conn: &Connection) -> Result<i32, BackendError> {
    Ok(conn.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

pub fn today_str() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

pub fn now_str() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

pub fn init_schema(conn: &Connection) -> Result<(), BackendError> {
    // 任何入口（生产 open / 测试内存库）在第一条 SQL 前都完成并发加固。
    configure(conn)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS books(
            id TEXT PRIMARY KEY,
            path TEXT NOT NULL UNIQUE,
            title TEXT NOT NULL,
            page_count INTEGER NOT NULL DEFAULT 0,
            current_page INTEGER NOT NULL DEFAULT 0,
            updated_at TEXT NOT NULL DEFAULT '',
            removed INTEGER NOT NULL DEFAULT 0,
            scroll_pct REAL NOT NULL DEFAULT -1,
            source_type TEXT NOT NULL DEFAULT 'local',
            meta_json TEXT NOT NULL DEFAULT '{}',
            format TEXT NOT NULL DEFAULT 'image',
            last_opened_at TEXT NOT NULL DEFAULT '',
            progress_rev INTEGER NOT NULL DEFAULT 0,
            is_favorite INTEGER NOT NULL DEFAULT 0
        );
        -- 21-1：自定义标签元数据（名称大小写不敏感唯一；颜色为空或 #RRGGBB）。
        CREATE TABLE IF NOT EXISTS tags(
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL COLLATE NOCASE UNIQUE,
            color TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL
        );
        -- 21-1：书籍 ↔ 标签关联；随书删除/重定位级联，绝不留下孤儿关联。
        CREATE TABLE IF NOT EXISTS book_tags(
            book_id TEXT NOT NULL
                REFERENCES books(id) ON DELETE CASCADE ON UPDATE CASCADE,
            tag_id INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
            created_at TEXT NOT NULL,
            PRIMARY KEY (book_id, tag_id)
        );
        CREATE TABLE IF NOT EXISTS source_stats(
            book_id TEXT PRIMARY KEY
                REFERENCES books(id) ON DELETE CASCADE ON UPDATE CASCADE,
            mtime INTEGER NOT NULL DEFAULT 0,
            size INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS reading_log(
            date TEXT NOT NULL,
            book_id TEXT REFERENCES books(id) ON DELETE CASCADE,
            pages INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS settings(
            k TEXT PRIMARY KEY,
            v TEXT NOT NULL DEFAULT ''
        );
        CREATE TABLE IF NOT EXISTS app_meta(
            k TEXT PRIMARY KEY,
            v TEXT NOT NULL DEFAULT ''
        );
        CREATE TABLE IF NOT EXISTS online_filter_profiles(
            host TEXT PRIMARY KEY,
            main_selector TEXT,
            cdn_pattern TEXT,
            width_min INTEGER,
            width_max INTEGER,
            aspect_max REAL,
            uses INTEGER NOT NULL DEFAULT 0,
            updated_at TEXT NOT NULL DEFAULT ''
        );
        CREATE TABLE IF NOT EXISTS online_filter_rules(
            id TEXT PRIMARY KEY,
            host TEXT NOT NULL,
            action TEXT NOT NULL,
            source TEXT NOT NULL,
            pattern_json TEXT NOT NULL,
            reason TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL DEFAULT '',
            hits INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_online_filter_rules_host
            ON online_filter_rules(host);
        CREATE TABLE IF NOT EXISTS online_filter_events(
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            host TEXT NOT NULL,
            book_id TEXT NOT NULL DEFAULT '',
            url TEXT NOT NULL,
            action TEXT NOT NULL,
            reason TEXT NOT NULL DEFAULT '',
            width INTEGER,
            height INTEGER,
            sha256 TEXT,
            created_at TEXT NOT NULL DEFAULT ''
        );
        CREATE INDEX IF NOT EXISTS idx_online_filter_events_book
            ON online_filter_events(book_id);
        CREATE UNIQUE INDEX IF NOT EXISTS idx_online_filter_events_unique
            ON online_filter_events(book_id, url, action);",
    )?;
    migrate_reading_log(conn)?;
    migrate_book_columns(conn)?;
    migrate_reading_log_foreign_key(conn)?;
    // 索引必须在旧表形态迁移完成后再建（旧 reading_log 可能还没有 book_id，
    // 旧 books 可能还没有 removed）。
    conn.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_reading_log_book_date
             ON reading_log(date, COALESCE(book_id, ''));
         CREATE INDEX IF NOT EXISTS idx_books_list
             ON books(removed, updated_at DESC);
         -- 方案 C：默认书库排序按「最近打开」（last_opened_at），
         -- 「最近阅读」排序仍走 updated_at（上面的索引）。
         CREATE INDEX IF NOT EXISTS idx_books_list_opened
             ON books(removed, last_opened_at DESC);
         -- 21-1：收藏置顶 + 最近打开排序（桌面书库「收藏优先」）。
         CREATE INDEX IF NOT EXISTS idx_books_favorite
             ON books(removed, is_favorite DESC, last_opened_at DESC, id ASC);
         -- 21-1：按标签反查书籍（标签筛选）。
         CREATE INDEX IF NOT EXISTS idx_book_tags_tag
             ON book_tags(tag_id, book_id);",
    )?;
    if schema_version(conn)? < SCHEMA_VERSION {
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    Ok(())
}

/// 退出前把 WAL 合并回主库并截断，避免 `library.db-wal` 长期膨胀。
/// `busy=1` 表示仍有读者；退出路径忽略错误，下次启动会继续 checkpoint。
pub fn wal_checkpoint(conn: &Connection) -> Result<(), BackendError> {
    let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
    if busy != 0 {
        return Err(BackendError::Msg("WAL checkpoint busy".into()));
    }
    Ok(())
}

/// 旧库列迁移：
/// - reading_log(date PK) → (date, book_id)，旧数据并入 book_id=''（全局视图仍聚合）；
/// - books 加 removed / scroll_pct / source_type / meta_json / format 列。
fn table_exists(conn: &Connection, name: &str) -> Result<bool, BackendError> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        params![name],
        |r| r.get(0),
    )?;
    Ok(count > 0)
}

fn create_reading_log(conn: &Connection) -> Result<(), BackendError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS reading_log(
             date TEXT NOT NULL,
             book_id TEXT REFERENCES books(id) ON DELETE CASCADE,
             pages INTEGER NOT NULL DEFAULT 0
         );
         CREATE UNIQUE INDEX IF NOT EXISTS idx_reading_log_book_date
             ON reading_log(date, COALESCE(book_id, ''));",
    )?;
    Ok(())
}

/// 旧库迁移必须在单事务内完成：rename 后崩溃不能留下半个库。
/// 同时能恢复上次崩在 rename/merge 之间留下的 `reading_log_legacy`。
fn migrate_reading_log(conn: &Connection) -> Result<(), BackendError> {
    let new_exists = table_exists(conn, "reading_log")?;
    let legacy_exists = table_exists(conn, "reading_log_legacy")?;
    let has_book_id: i64 = if new_exists {
        conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('reading_log') WHERE name='book_id'",
            [],
            |r| r.get(0),
        )?
    } else {
        0
    };
    if new_exists && has_book_id > 0 && !legacy_exists {
        return Ok(());
    }

    conn.execute_batch("BEGIN IMMEDIATE")?;
    let migrated = (|| -> Result<(), BackendError> {
        if !new_exists {
            create_reading_log(conn)?;
        }
        if legacy_exists {
            // 崩溃恢复：旧表已 rename，但新表/合并未完成。
            conn.execute(
                "INSERT OR IGNORE INTO reading_log(date, book_id, pages)
                 SELECT date, NULL, pages FROM reading_log_legacy",
                [],
            )?;
            conn.execute("DROP TABLE reading_log_legacy", [])?;
        } else if new_exists && has_book_id == 0 {
            // 正常旧库：先 rename，再建新表、合并、删旧表。
            conn.execute("ALTER TABLE reading_log RENAME TO reading_log_legacy", [])?;
            create_reading_log(conn)?;
            conn.execute(
                "INSERT OR IGNORE INTO reading_log(date, book_id, pages)
                 SELECT date, NULL, pages FROM reading_log_legacy",
                [],
            )?;
            conn.execute("DROP TABLE reading_log_legacy", [])?;
        }
        Ok(())
    })();

    match migrated {
        Ok(()) => {
            conn.execute_batch("COMMIT")?;
            Ok(())
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

fn reading_log_has_books_fk(conn: &Connection) -> Result<bool, BackendError> {
    let mut stmt = conn.prepare("PRAGMA foreign_key_list('reading_log')")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let table: String = row.get(2)?;
        if table == "books" {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 给 reading_log 补 books 外键（可空 book_id 承载旧全局历史）。
///
/// - 全局旧史 `book_id=''` 迁移为 NULL（外键忽略 NULL）；
/// - 真实但已不存在的 book_id 视为孤儿并清掉；
/// - 表达式唯一索引保证 `(date, COALESCE(book_id,''))` 唯一；
/// - 单事务重建，失败回滚。
fn migrate_reading_log_foreign_key(conn: &Connection) -> Result<(), BackendError> {
    if reading_log_has_books_fk(conn)? {
        return Ok(());
    }
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let migrated = (|| -> Result<(), BackendError> {
        conn.execute("ALTER TABLE reading_log RENAME TO reading_log_old_fk", [])?;
        create_reading_log(conn)?;
        conn.execute(
            "INSERT INTO reading_log(date, book_id, pages)
             SELECT date, NULLIF(book_id, ''), pages
             FROM reading_log_old_fk
             WHERE book_id = '' OR book_id IN (SELECT id FROM books)",
            [],
        )?;
        conn.execute("DROP TABLE reading_log_old_fk", [])?;
        Ok(())
    })();
    match migrated {
        Ok(()) => {
            conn.execute_batch("COMMIT")?;
            Ok(())
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

/// 无则加列（SQLite ALTER ADD 带默认值，老行自动取默认）。
fn migrate_book_columns(conn: &Connection) -> Result<(), BackendError> {
    let books_has_removed: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('books') WHERE name='removed'",
        [],
        |r| r.get(0),
    )?;
    if books_has_removed == 0 {
        conn.execute(
            "ALTER TABLE books ADD COLUMN removed INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    let books_has_pct: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('books') WHERE name='scroll_pct'",
        [],
        |r| r.get(0),
    )?;
    if books_has_pct == 0 {
        // 条漫模式：滚动偏移百分比（-1 = 尚无条漫阅读记录/分页模式）。
        conn.execute(
            "ALTER TABLE books ADD COLUMN scroll_pct REAL NOT NULL DEFAULT -1",
            [],
        )?;
    }
    let books_has_source: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('books') WHERE name='source_type'",
        [],
        |r| r.get(0),
    )?;
    if books_has_source == 0 {
        conn.execute(
            "ALTER TABLE books ADD COLUMN source_type TEXT NOT NULL DEFAULT 'local'",
            [],
        )?;
    }
    let books_has_meta: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('books') WHERE name='meta_json'",
        [],
        |r| r.get(0),
    )?;
    if books_has_meta == 0 {
        conn.execute(
            "ALTER TABLE books ADD COLUMN meta_json TEXT NOT NULL DEFAULT '{}'",
            [],
        )?;
    }
    // PDF-1：记录书籍来源格式（image / pdf）。老库一律按 image 处理。
    let books_has_format: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('books') WHERE name='format'",
        [],
        |r| r.get(0),
    )?;
    if books_has_format == 0 {
        conn.execute(
            "ALTER TABLE books ADD COLUMN format TEXT NOT NULL DEFAULT 'image'",
            [],
        )?;
    }
    // W3（方案 C）：「最近打开」与「最近阅读进度」分列。
    let books_has_opened: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('books') WHERE name='last_opened_at'",
        [],
        |r| r.get(0),
    )?;
    if books_has_opened == 0 {
        conn.execute(
            "ALTER TABLE books ADD COLUMN last_opened_at TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }
    let books_has_rev: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('books') WHERE name='progress_rev'",
        [],
        |r| r.get(0),
    )?;
    if books_has_rev == 0 {
        conn.execute(
            "ALTER TABLE books ADD COLUMN progress_rev INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    // 21-1：收藏标记。老库/老备份一律回落 0（未收藏），不改变任何既有语义。
    let books_has_favorite: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('books') WHERE name='is_favorite'",
        [],
        |r| r.get(0),
    )?;
    if books_has_favorite == 0 {
        conn.execute(
            "ALTER TABLE books ADD COLUMN is_favorite INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    // 回填：迁移前 updated_at 会被「打开」动作刷新，它的实际语义就是"最近打开"；
    // 回填后默认书库排序与迁移前完全一致（观感不变）。
    // 带 WHERE 保证幂等；只在确有待回填行时才写，避免每次启动都产生写事务。
    let pending_backfill: i64 = conn.query_row(
        "SELECT COUNT(*) FROM books WHERE last_opened_at = '' AND updated_at <> ''",
        [],
        |r| r.get(0),
    )?;
    if pending_backfill > 0 {
        conn.execute(
            "UPDATE books SET last_opened_at = updated_at
             WHERE last_opened_at = '' AND updated_at <> ''",
            [],
        )?;
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct BookRow {
    pub id: String,
    pub path: String,
    pub title: String,
    pub page_count: u32,
    pub current_page: u32,
    pub updated_at: String,
    pub scroll_pct: f64,
    pub source_type: String,
    pub meta_json: String,
    /// 来源格式：`image`（目录/压缩包/在线）或 `pdf`（PDF-1）。
    pub format: String,
    /// 最近一次**打开**这本书的时间（方案 C：与"最近阅读进度"分列）。
    pub last_opened_at: String,
    /// 进度修订号：进度每次变化 +1，供未来的乐观并发控制。
    pub progress_rev: i64,
    /// 21-1：书库收藏星标（默认 false；软删书同样保留该标记）。
    pub is_favorite: bool,
}

fn row_to_book(row: &rusqlite::Row<'_>) -> rusqlite::Result<BookRow> {
    Ok(BookRow {
        id: row.get(0)?,
        path: row.get(1)?,
        title: row.get(2)?,
        page_count: row.get::<_, i64>(3).map(|v| v.max(0) as u32)?,
        current_page: row.get::<_, i64>(4).map(|v| v.max(0) as u32)?,
        updated_at: row.get(5)?,
        scroll_pct: row.get::<_, f64>(6).unwrap_or(-1.0),
        source_type: row.get(7)?,
        meta_json: row.get(8)?,
        // 老库迁移后 format 必有值；仍容忍 NULL/缺失，避免历史脏行读崩。
        format: row
            .get::<_, Option<String>>(9)?
            .unwrap_or_else(|| BOOK_FORMAT_IMAGE.to_string()),
        // 同样容忍缺失：这两列由 W3 迁移补齐，但历史脏行/外部导入库仍可能没有。
        last_opened_at: row.get::<_, Option<String>>(10)?.unwrap_or_default(),
        progress_rev: row.get::<_, Option<i64>>(11)?.unwrap_or(0),
        // 21-1：老库/老备份没有该列时按未收藏处理。
        is_favorite: row.get::<_, Option<i64>>(12)?.unwrap_or(0) != 0,
    })
}

/// 入库/刷新：重导入恢复软删书；仅当已知新页数更短时修正越界进度。
pub fn upsert_book(
    conn: &Connection,
    id: &str,
    path: &str,
    title: &str,
    page_count: u32,
) -> Result<(), BackendError> {
    upsert_book_with_format(conn, id, path, title, page_count, BOOK_FORMAT_IMAGE)
}

/// 入库/刷新（带来源格式）：PDF-1 引入。
///
/// - `format` 在插入与冲突更新时都会落库（`format=excluded.format`），
///   重导入同一路径不会把 PDF 静默降级回 `image`；
/// - 页数未知或进度仍有效时保留进度；已知页数缩短导致越界时原子钳制、
///   清除旧页的滚动偏移并递增版本，不修改阅读统计。
pub fn upsert_book_with_format(
    conn: &Connection,
    id: &str,
    path: &str,
    title: &str,
    page_count: u32,
    format: &str,
) -> Result<(), BackendError> {
    let now = now_str();
    conn.execute(
        "INSERT INTO books(id, path, title, page_count, updated_at, last_opened_at, source_type, meta_json, format)
         VALUES (?1, ?2, ?3, ?4, '', ?5, 'local', '{}', ?6)
         ON CONFLICT(id) DO UPDATE SET
            path=excluded.path, title=excluded.title,
            page_count=excluded.page_count,
            current_page=CASE WHEN excluded.page_count > 0 AND books.current_page >= excluded.page_count
                              THEN excluded.page_count - 1 ELSE books.current_page END,
            scroll_pct=CASE WHEN excluded.page_count > 0 AND books.current_page >= excluded.page_count
                            THEN -1.0 ELSE books.scroll_pct END,
            progress_rev=books.progress_rev + CASE WHEN excluded.page_count > 0 AND books.current_page >= excluded.page_count
                                                   THEN 1 ELSE 0 END,
            updated_at=CASE WHEN excluded.page_count > 0 AND books.current_page >= excluded.page_count
                            THEN ?5 ELSE books.updated_at END,
            removed=0, source_type='local', meta_json='{}',
            format=excluded.format",
        params![id, path, title, page_count as i64, now, format],
    )?;
    Ok(())
}

/// 在线书入库/恢复：保留进度与条漫偏移；页数缩小时钳制 current_page。
pub fn upsert_online_book(
    conn: &Connection,
    id: &str,
    path: &str,
    title: &str,
    page_count: u32,
    source_type: &str,
    meta_json: &str,
) -> Result<(), BackendError> {
    let now = now_str();
    // 方案 C：updated_at 只在**进度真的变化**时更新。
    // 在线书重新解析会把 current_page 钳到新页数末尾——钳动了就是进度变了，
    // updated_at 与 progress_rev 同步更新；没钳动则两者都不动。
    // （SQLite 的 SET 右侧一律看到**更新前**的行值，故 MIN(...) 的比较可靠。）
    conn.execute(
        "INSERT INTO books(id, path, title, page_count, updated_at, last_opened_at, source_type, meta_json)
         VALUES (?1, ?2, ?3, ?4, '', ?5, ?6, ?7)
         ON CONFLICT(id) DO UPDATE SET
            path=excluded.path, title=excluded.title,
            page_count=excluded.page_count,
            last_opened_at=?5,
            removed=0, source_type=excluded.source_type, meta_json=excluded.meta_json,
            current_page=CASE WHEN excluded.page_count > 0 THEN MIN(books.current_page, excluded.page_count - 1) ELSE books.current_page END,
            updated_at=CASE WHEN excluded.page_count > 0 AND books.current_page >= excluded.page_count
                            THEN ?5 ELSE books.updated_at END,
            progress_rev=books.progress_rev + CASE WHEN excluded.page_count > 0 AND books.current_page >= excluded.page_count
                            THEN 1 ELSE 0 END",
        params![
            id,
            path,
            title,
            page_count as i64,
            now,
            source_type,
            meta_json
        ],
    )?;
    Ok(())
}

/// 在线原图缓存清理候选（Issue #338）。
///
/// - 只有在线书（`source_type <> 'local'`）且未软删（`removed=0`）参与；
/// - `keep_unread=true`：保留未读完且 30 天内打开过的书，只选中
///   「已完成」（`page_count > 0 AND current_page + 1 >= page_count`）或
///   「超过 30 天未活动」的书；从未打开过的书（`last_opened_at = ''`）
///   以 `updated_at` 作为活动时间；
/// - `keep_unread=false`：显式全量清理，返回全部在线书。
///
/// 时间比较统一使用本地 `YYYY-MM-DD HH:MM:SS`（与 `now_str` 同格式），
/// 由调用方传入 30 天前的 cutoff。只返回书 id，绝不返回路径或标题。
pub fn online_cache_clear_candidates(
    conn: &Connection,
    keep_unread: bool,
    cutoff: &str,
) -> Result<Vec<String>, BackendError> {
    let mut ids = Vec::new();
    if keep_unread {
        let mut stmt = conn.prepare(
            "SELECT id FROM books
             WHERE removed=0 AND source_type <> 'local'
               AND (
                 (page_count > 0 AND current_page + 1 >= page_count)
                 OR (CASE WHEN last_opened_at = '' THEN updated_at ELSE last_opened_at END) < ?1
               )
             ORDER BY id",
        )?;
        let rows = stmt.query_map(params![cutoff], |row| row.get::<_, String>(0))?;
        for row in rows {
            ids.push(row?);
        }
    } else {
        let mut stmt = conn.prepare(
            "SELECT id FROM books
             WHERE removed=0 AND source_type <> 'local'
             ORDER BY id",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        for row in rows {
            ids.push(row?);
        }
    }
    Ok(ids)
}

/// 未软删书籍的 id 列表（按 id 排序）。供存储孤儿判定使用，不含路径/标题。
pub fn live_book_ids(conn: &Connection) -> Result<Vec<String>, BackendError> {
    let mut stmt = conn.prepare("SELECT id FROM books WHERE removed=0 ORDER BY id")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut ids = Vec::new();
    for row in rows {
        ids.push(row?);
    }
    Ok(ids)
}

/// 只更新在线书的 `meta_json`（`source_type <> 'local'`）。
///
/// **不得**复用 [`upsert_online_book`]：那条路径会把 `last_opened_at` 改成
/// “现在”、重写 path/title/页数，并在页数缩小时递增 `progress_rev`。
/// 这里只做元数据替换，身份列与进度列一律不碰。返回是否命中一行。
pub fn update_online_book_meta(
    conn: &Connection,
    id: &str,
    meta_json: &str,
) -> Result<bool, BackendError> {
    let changed = conn.execute(
        "UPDATE books SET meta_json=?2 WHERE id=?1 AND source_type <> 'local'",
        params![id, meta_json],
    )?;
    Ok(changed > 0)
}

/// 纯函数：把单页真实尺寸合并进 `meta_json`。
///
/// - 解析失败（脏 JSON）→ `None`，绝不覆盖原值；
/// - 解码尺寸非正 → `None`；
/// - 下标越界或该页尺寸已一致 → `None`（无变化不写库）；
/// - 只改目标页的 `width`/`height`，其它页、系列字段与过滤元数据原样保留。
pub fn merge_page_dimensions(
    meta_json: &str,
    index: u32,
    width: u32,
    height: u32,
) -> Option<String> {
    if width == 0 || height == 0 {
        return None;
    }
    let mut meta: StoredMeta = serde_json::from_str(meta_json).ok()?;
    let page = meta.pages.get_mut(index as usize)?;
    if page.width == Some(width) && page.height == Some(height) {
        return None;
    }
    page.width = Some(width);
    page.height = Some(height);
    serde_json::to_string(&meta).ok()
}

/// 读-合并-写：仅当合并确实产生变化时才落库，返回新的 `meta_json`。
/// 非在线书、下标越界、尺寸未变一律返回 `None`（调用方据此跳过内存同步）。
pub fn update_online_page_dimensions(
    conn: &Connection,
    id: &str,
    index: u32,
    width: u32,
    height: u32,
) -> Result<Option<String>, BackendError> {
    let meta_json: Option<String> = conn
        .query_row(
            "SELECT meta_json FROM books WHERE id=?1 AND source_type <> 'local'",
            params![id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(meta_json) = meta_json else {
        return Ok(None);
    };
    let Some(merged) = merge_page_dimensions(&meta_json, index, width, height) else {
        return Ok(None);
    };
    if !update_online_book_meta(conn, id, &merged)? {
        return Ok(None);
    }
    Ok(Some(merged))
}

/// 无损重定位：把一本书从旧 id/path 迁到新 id/path（单事务）。
///
/// - 保留 `scroll_pct` / `updated_at` / `source_type` / `meta_json` / `format`，清 `removed`；
/// - `current_page` 按新页数钳制（`MIN(current_page, page_count-1)`）；
///   **页数未知（`page_count == 0`，PDF 重定位恒如此）时保持原值不动**，
///   否则一次「文件搬家」就会把阅读进度清零；
/// - 阅读历史随书迁移：同日冲突取 `SUM(existing, migrated)`，两段阅读都保留；
/// - 过滤事件尽力迁移（唯一索引冲突忽略），不阻断主流程。
pub fn relocate_book(
    conn: &Connection,
    old_id: &str,
    new_id: &str,
    path: &str,
    title: &str,
    page_count: u32,
) -> Result<BookRow, BackendError> {
    relocate_book_inner(conn, old_id, new_id, path, title, page_count, None)
}

/// 无损重定位（可改写来源格式）：PDF-1 引入。
///
/// 与 [`relocate_book`] 的唯一差别：事务内的 UPDATE 会写入新的 `format`
/// （例如重定位到 `.pdf` 时写 `pdf`）。进度与阅读历史的保留语义完全一致。
pub fn relocate_book_with_format(
    conn: &Connection,
    old_id: &str,
    new_id: &str,
    path: &str,
    title: &str,
    page_count: u32,
    format: &str,
) -> Result<BookRow, BackendError> {
    relocate_book_inner(conn, old_id, new_id, path, title, page_count, Some(format))
}

fn relocate_book_inner(
    conn: &Connection,
    old_id: &str,
    new_id: &str,
    path: &str,
    title: &str,
    page_count: u32,
    format: Option<&str>,
) -> Result<BookRow, BackendError> {
    let tx = conn.unchecked_transaction()?;
    // id 变更会短暂让 reading_log 旧子行指向不存在的父行；延迟到事务提交
    // 前校验，等下面把子行合并/迁移到新 id 后再统一验证。
    tx.execute_batch("PRAGMA defer_foreign_keys=ON")?;
    if old_id != new_id {
        // 21-1：标签关联必须先合并去重、再删旧行，**然后**才改 books.id。
        // 外键 `ON UPDATE CASCADE` 会改写 book_tags.book_id；若新旧 id 共享
        // 同一标签，级联更新会直接撞 (book_id, tag_id) 主键，导致整次重定位
        // 失败、标签丢失。INSERT OR IGNORE + 先删旧行可以无损去重。
        // defer_foreign_keys 已开启：新关联在事务提交前才校验父行。
        tx.execute(
            "INSERT OR IGNORE INTO book_tags(book_id, tag_id, created_at)
             SELECT ?2, tag_id, created_at FROM book_tags WHERE book_id=?1",
            params![old_id, new_id],
        )?;
        tx.execute("DELETE FROM book_tags WHERE book_id=?1", params![old_id])?;
    }
    // format=None 时**不碰** format 列：沿用原书的来源格式，绝不静默重置。
    //
    // 页数语义（两个分支一致）：
    // - `?5 > 0`（页数已知）：写入新页数，并把 current_page 钳到 `?5 - 1`；
    // - `?5 = 0`（页数未知，PDF 重定位恒如此）：**原样保留** page_count 与
    //   current_page。旧实现无条件写 `MIN(current_page, MAX(?5-1,0))`，
    //   在页数未知时等于把阅读进度清零——一次「文件搬家」就会毁掉 PDF 的
    //   阅读位置（AGENTS.md §5「失效路径无损重定位」）。
    let updated = match format {
        Some(format) => tx.execute(
            "UPDATE books SET id=?2, path=?3, title=?4,
                page_count=CASE WHEN ?5 > 0 THEN ?5 ELSE page_count END,
                current_page=CASE WHEN ?5 > 0 THEN MIN(current_page, ?5 - 1) ELSE current_page END,
                removed=0, format=?6
             WHERE id=?1",
            params![old_id, new_id, path, title, page_count as i64, format],
        )?,
        None => tx.execute(
            "UPDATE books SET id=?2, path=?3, title=?4,
                page_count=CASE WHEN ?5 > 0 THEN ?5 ELSE page_count END,
                current_page=CASE WHEN ?5 > 0 THEN MIN(current_page, ?5 - 1) ELSE current_page END,
                removed=0
             WHERE id=?1",
            params![old_id, new_id, path, title, page_count as i64],
        )?,
    };
    if updated == 0 {
        return Err(BackendError::Msg("书籍不存在".into()));
    }
    if old_id != new_id {
        // 先合并进新 id（同日求和），再删旧行；顺序不能反，否则丢历史。
        // 两个 id 代表同一本实体书的两次登记，页数应相加而不是取最大值。
        tx.execute(
            "INSERT INTO reading_log(date, book_id, pages)
             SELECT date, ?2, pages FROM reading_log WHERE book_id=?1
             ON CONFLICT DO UPDATE
                SET pages=reading_log.pages + excluded.pages",
            params![old_id, new_id],
        )?;
        tx.execute("DELETE FROM reading_log WHERE book_id=?1", params![old_id])?;
        // 唯一索引 (book_id, url, action) 冲突时跳过该条，绝不阻断重定位。
        let _ = tx.execute(
            "UPDATE OR IGNORE online_filter_events SET book_id=?2 WHERE book_id=?1",
            params![old_id, new_id],
        );
    }
    tx.commit()?;
    get_book(conn, new_id)?.ok_or_else(|| BackendError::Msg("重定位后回读失败".into()))
}

pub fn get_book(conn: &Connection, id: &str) -> Result<Option<BookRow>, BackendError> {
    let mut stmt = conn.prepare(
        "SELECT id, path, title, page_count, current_page, updated_at, scroll_pct, source_type, meta_json, format, last_opened_at, progress_rev, is_favorite FROM books WHERE id=?1",
    )?;
    let mut rows = stmt.query(params![id])?;
    if let Some(r) = rows.next()? {
        Ok(Some(row_to_book(r)?))
    } else {
        Ok(None)
    }
}

/// Read-only lookup for the Web data plane. Removed books are treated as
/// nonexistent so every `{id}` route can return the same `book-not-found`.
pub fn get_active_book(conn: &Connection, id: &str) -> Result<Option<BookRow>, BackendError> {
    let mut stmt = conn.prepare(
        "SELECT id, path, title, page_count, current_page, updated_at, scroll_pct, source_type, meta_json, format, last_opened_at, progress_rev, is_favorite
         FROM books WHERE id=?1 AND removed=0",
    )?;
    let mut rows = stmt.query(params![id])?;
    Ok(rows.next()?.map(row_to_book).transpose()?)
}

/// 压缩包源文件的增量扫描指纹（修改时间秒 + 字节数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceStamp {
    pub mtime: i64,
    pub size: i64,
}

pub fn source_stamp(conn: &Connection, book_id: &str) -> Result<Option<SourceStamp>, BackendError> {
    let mut stmt = conn.prepare("SELECT mtime, size FROM source_stats WHERE book_id=?1")?;
    let mut rows = stmt.query(params![book_id])?;
    if let Some(row) = rows.next()? {
        Ok(Some(SourceStamp {
            mtime: row.get(0)?,
            size: row.get(1)?,
        }))
    } else {
        Ok(None)
    }
}

pub fn set_source_stamp(
    conn: &Connection,
    book_id: &str,
    stamp: SourceStamp,
) -> Result<(), BackendError> {
    conn.execute(
        "INSERT INTO source_stats(book_id, mtime, size) VALUES (?1, ?2, ?3)
         ON CONFLICT(book_id) DO UPDATE SET
            mtime=excluded.mtime, size=excluded.size",
        params![book_id, stamp.mtime, stamp.size],
    )?;
    Ok(())
}

pub fn clear_source_stamp(conn: &Connection, book_id: &str) -> Result<(), BackendError> {
    conn.execute(
        "DELETE FROM source_stats WHERE book_id=?1",
        params![book_id],
    )?;
    Ok(())
}

/// 该书是否处于软删（移除）状态；不存在返回 false。
pub fn book_is_removed(conn: &Connection, id: &str) -> Result<bool, BackendError> {
    let removed: Option<i64> = conn
        .query_row("SELECT removed FROM books WHERE id=?1", params![id], |r| {
            r.get(0)
        })
        .ok();
    Ok(removed.unwrap_or(0) != 0)
}

/// Web 只读分页：按 `(updated_at, id)` 稳定游标，只搜索标题。
///
/// Path 不参与搜索，避免把本地目录布局变成可探测的 oracle；调用方传入
/// `limit + 1` 行用于判断 `nextCursor`。桌面 `list_books` 行为不变。
/// 21-1：支持仅收藏（`favorite_only`）与单标签（`tag_id`）筛选。
pub fn list_books_page(
    conn: &Connection,
    query: Option<&str>,
    cursor_updated: Option<&str>,
    cursor_id: Option<&str>,
    limit: u32,
    favorite_only: bool,
    tag_id: Option<i64>,
) -> Result<Vec<BookRow>, BackendError> {
    let like = query.map(|q| format!("%{}%", q.trim()));
    let mut stmt = conn.prepare(
        "SELECT id, path, title, page_count, current_page, updated_at, scroll_pct, source_type, meta_json, format, last_opened_at, progress_rev, is_favorite
         FROM books
         WHERE removed=0
           AND (?1 IS NULL OR title LIKE ?1)
           AND (?5 = 0 OR is_favorite = 1)
           AND (?6 IS NULL OR EXISTS(
                 SELECT 1 FROM book_tags bt WHERE bt.book_id=books.id AND bt.tag_id=?6))
           AND (
             ?2 IS NULL
             OR (?2 = '' AND updated_at = '' AND id > ?3)
             OR updated_at < ?2
             OR (updated_at = ?2 AND id > ?3)
           )
         ORDER BY updated_at DESC, id ASC
         LIMIT ?4",
    )?;
    let rows = stmt.query_map(
        params![
            like,
            cursor_updated,
            cursor_id,
            i64::from(limit) + 1,
            if favorite_only { 1i64 } else { 0 },
            tag_id
        ],
        row_to_book,
    )?;
    rows.map(|row| row.map_err(BackendError::from)).collect()
}

/// 桌面书库排序方式（21-1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BooksSort {
    /// 最近打开（默认，方案 C）。
    RecentOpened,
    /// 最近阅读进度变化。
    RecentRead,
    /// 收藏置顶，其余按最近打开。
    FavoritesFirst,
}

/// 桌面书库分页查询（ADR-018 + 21-1 筛选/排序扩展）。
///
/// 游标键随排序方式变化：`RecentOpened`/`FavoritesFirst` 用
/// `last_opened_at`，`RecentRead` 用 `updated_at`；`FavoritesFirst` 的游标
/// 额外携带收藏位，避免收藏组与普通组之间漏页/重复。
#[derive(Debug, Clone)]
pub struct DesktopBooksQuery<'a> {
    pub query: Option<&'a str>,
    pub cursor_timestamp: Option<&'a str>,
    pub cursor_id: Option<&'a str>,
    pub cursor_favorite: Option<bool>,
    pub limit: u32,
    pub favorite_only: bool,
    pub tag_id: Option<i64>,
    pub sort: BooksSort,
}

/// 桌面书库分页：按排序键稳定游标，搜索 title+path。
///
/// 与 Web [`list_books_page`] 镜像同一套「空时间戳边界」处理，但搜索字段
/// 补上 `path`，保持桌面 `list_books` 既有语义不变。调用方取 `limit + 1`
/// 行用于判断 `nextCursor`；参数校验在命令层完成。
pub fn list_books_page_desktop(
    conn: &Connection,
    query: &DesktopBooksQuery<'_>,
) -> Result<Vec<BookRow>, BackendError> {
    let like = query.query.map(|q| format!("%{}%", q.trim()));
    let column = match query.sort {
        BooksSort::RecentRead => "updated_at",
        BooksSort::RecentOpened | BooksSort::FavoritesFirst => "last_opened_at",
    };
    let order = match query.sort {
        BooksSort::RecentRead => "updated_at DESC, id ASC",
        BooksSort::RecentOpened => "last_opened_at DESC, id ASC",
        BooksSort::FavoritesFirst => "is_favorite DESC, last_opened_at DESC, id ASC",
    };
    // 排序键列名来自上面的静态枚举，不接受外部字符串拼接。
    let cursor = if query.sort == BooksSort::FavoritesFirst {
        format!(
            "(?2 IS NULL
              OR is_favorite < ?7
              OR (is_favorite = ?7 AND (
                    {column} < ?2 OR ({column} = ?2 AND id > ?3))))"
        )
    } else {
        format!(
            "(?2 IS NULL
              OR (?2 = '' AND {column} = '' AND id > ?3)
              OR {column} < ?2
              OR ({column} = ?2 AND id > ?3))"
        )
    };
    let sql = format!(
        "SELECT id, path, title, page_count, current_page, updated_at, scroll_pct, source_type, meta_json, format, last_opened_at, progress_rev, is_favorite
         FROM books
         WHERE removed=0
           AND (?1 IS NULL OR title LIKE ?1 OR path LIKE ?1)
           AND (?5 = 0 OR is_favorite = 1)
           AND (?6 IS NULL OR EXISTS(
                 SELECT 1 FROM book_tags bt WHERE bt.book_id=books.id AND bt.tag_id=?6))
           AND {cursor}
         ORDER BY {order}
         LIMIT ?4"
    );
    let mut stmt = conn.prepare(&sql)?;
    // 收藏优先排序需要第 7 个参数（游标收藏位）；其余排序只绑定 6 个。
    let rows = if query.sort == BooksSort::FavoritesFirst {
        stmt.query_map(
            params![
                like,
                query.cursor_timestamp,
                query.cursor_id,
                i64::from(query.limit) + 1,
                if query.favorite_only { 1i64 } else { 0 },
                query.tag_id,
                if query.cursor_favorite.unwrap_or(false) {
                    1i64
                } else {
                    0
                }
            ],
            row_to_book,
        )?
    } else {
        stmt.query_map(
            params![
                like,
                query.cursor_timestamp,
                query.cursor_id,
                i64::from(query.limit) + 1,
                if query.favorite_only { 1i64 } else { 0 },
                query.tag_id
            ],
            row_to_book,
        )?
    };
    rows.map(|row| row.map_err(BackendError::from)).collect()
}

/// 书库分页游标：1 字节标志 + 可选 8 字节本地时间戳 + 32 字节书 id（base64url，无填充）。
///
/// `timestamp` 由调用方指定排序字段（Web 用 `updated_at`，桌面用 `last_opened_at`）；
/// 空时间戳是「新导入未打开」的真实状态，必须保留独立分支，不能塌缩成 epoch 键。
/// 21-1：标志位 bit1 承载「收藏优先」排序下的收藏位（bit0 = 时间戳存在），
/// 旧游标（flag 0/1）解码为未收藏，保持向后兼容且不扩大解码面。
pub(crate) fn encode_book_cursor(timestamp: &str, id: &str) -> Option<String> {
    encode_book_cursor_with_favorite(timestamp, id, false)
}

pub(crate) fn encode_book_cursor_with_favorite(
    timestamp: &str,
    id: &str,
    favorite: bool,
) -> Option<String> {
    let id_bytes = hex::decode(id).ok()?;
    if id_bytes.len() != 32 {
        return None;
    }
    let mut raw = Vec::with_capacity(41);
    let favorite_bit = if favorite { 2 } else { 0 };
    if timestamp.is_empty() {
        raw.push(favorite_bit);
    } else {
        let seconds = NaiveDateTime::parse_from_str(timestamp, "%Y-%m-%d %H:%M:%S")
            .ok()
            .and_then(|naive| Local.from_local_datetime(&naive).earliest())
            .map(|value| value.timestamp())
            .unwrap_or(0);
        raw.push(favorite_bit | 1);
        raw.extend_from_slice(&seconds.to_be_bytes());
    }
    raw.extend_from_slice(&id_bytes);
    Some(URL_SAFE_NO_PAD.encode(raw))
}

/// 解码游标为 `(timestamp, id)`（丢弃收藏位，供 Web 只读分页使用）。
pub(crate) fn decode_book_cursor(raw: &str) -> Option<(String, String)> {
    decode_book_cursor_full(raw).map(|(timestamp, id, _)| (timestamp, id))
}

/// 解码游标为 `(timestamp, id, is_favorite)`；拒绝 >64 字符、错误标志位、
/// 错误长度、非法 id 与填充变体。
pub(crate) fn decode_book_cursor_full(raw: &str) -> Option<(String, String, bool)> {
    if raw.len() > 64 {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(raw).ok()?;
    let flag = bytes.first().copied()?;
    if flag > 3 {
        return None;
    }
    let favorite = flag & 2 != 0;
    let (timestamp, id_bytes) = match (flag & 1, bytes.len()) {
        (0, 33) => (String::new(), &bytes[1..]),
        (1, 41) => {
            let seconds = i64::from_be_bytes(bytes[1..9].try_into().ok()?);
            let value = Local.timestamp_opt(seconds, 0).single()?;
            (value.format("%Y-%m-%d %H:%M:%S").to_string(), &bytes[9..])
        }
        _ => return None,
    };
    let id = hex::encode(id_bytes);
    if id.len() != 64
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    Some((timestamp, id, favorite))
}

/// 书库列表（不含已移除的软删书）。
pub fn list_books(conn: &Connection, query: Option<&str>) -> Result<Vec<BookRow>, BackendError> {
    let (sql, param): (&str, Option<String>) = match query {
        Some(q) if !q.trim().is_empty() => (
            "SELECT id, path, title, page_count, current_page, updated_at, scroll_pct, source_type, meta_json, format, last_opened_at, progress_rev, is_favorite FROM books
             WHERE removed=0 AND (title LIKE ?1 OR path LIKE ?1) ORDER BY last_opened_at DESC",
            Some(format!("%{}%", q.trim())),
        ),
        _ => (
            "SELECT id, path, title, page_count, current_page, updated_at, scroll_pct, source_type, meta_json, format, last_opened_at, progress_rev, is_favorite FROM books
             WHERE removed=0 ORDER BY last_opened_at DESC",
            None,
        ),
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = match param {
        Some(p) => stmt.query_map(params![p], row_to_book)?,
        None => stmt.query_map([], row_to_book)?,
    };
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// 标签元数据 + 未软删书籍计数（21-1）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagRow {
    pub id: i64,
    pub name: String,
    pub color: String,
    pub created_at: String,
    pub book_count: u32,
}

const TAG_INVALID_NAME: &str = "tag-invalid-name";
const TAG_INVALID_COLOR: &str = "tag-invalid-color";
const TAG_ALREADY_EXISTS: &str = "tag-already-exists";
const TAG_NOT_FOUND: &str = "tag-not-found";

fn tag_invalid_name() -> BackendError {
    BackendError::Msg(format!(
        "标签名无效：需为 1..=32 个字符（{TAG_INVALID_NAME}）"
    ))
}

fn tag_invalid_color() -> BackendError {
    BackendError::Msg(format!(
        "标签颜色无效：需为 #RRGGBB 或留空（{TAG_INVALID_COLOR}）"
    ))
}

fn tag_already_exists() -> BackendError {
    BackendError::Msg(format!("标签名已存在（{TAG_ALREADY_EXISTS}）"))
}

fn tag_not_found() -> BackendError {
    BackendError::Msg(format!("标签不存在（{TAG_NOT_FOUND}）"))
}

/// trim 后 1..=32 个 Unicode 字符；不允许控制字符，避免不可见重名。
fn normalize_tag_name(name: &str) -> Result<String, BackendError> {
    let trimmed = name.trim();
    let length = trimmed.chars().count();
    if !(1..=TAG_NAME_MAX_CHARS).contains(&length) || trimmed.chars().any(|ch| ch.is_control()) {
        return Err(tag_invalid_name());
    }
    Ok(trimmed.to_string())
}

/// 颜色只接受空串或 `#RRGGBB`：前端预设色板之外的值一律拒绝，
/// 避免任意 CSS 注入到标签胶囊的 `style`。
fn normalize_tag_color(color: Option<&str>) -> Result<Option<String>, BackendError> {
    let Some(raw) = color else {
        return Ok(None);
    };
    let value = raw.trim();
    if value.is_empty() {
        return Ok(Some(String::new()));
    }
    let bytes = value.as_bytes();
    if bytes.len() == 7
        && bytes[0] == b'#'
        && bytes[1..].iter().all(|byte| byte.is_ascii_hexdigit())
    {
        return Ok(Some(value.to_ascii_uppercase()));
    }
    Err(tag_invalid_color())
}

fn tag_row(row: &rusqlite::Row<'_>, count_index: usize) -> rusqlite::Result<TagRow> {
    Ok(TagRow {
        id: row.get(0)?,
        name: row.get(1)?,
        color: row.get(2)?,
        created_at: row.get(3)?,
        book_count: row
            .get::<_, i64>(count_index)
            .map(|value| value.clamp(0, u32::MAX as i64) as u32)?,
    })
}

fn get_tag(conn: &Connection, id: i64) -> Result<TagRow, BackendError> {
    conn.query_row(
        "SELECT t.id, t.name, t.color, t.created_at,
                (SELECT COUNT(*) FROM book_tags bt
                   JOIN books b ON b.id = bt.book_id
                  WHERE bt.tag_id = t.id AND b.removed = 0)
         FROM tags t WHERE t.id=?1",
        params![id],
        |row| tag_row(row, 4),
    )
    .optional()?
    .ok_or_else(tag_not_found)
}

fn tag_name_taken(
    conn: &Connection,
    name: &str,
    excluding: Option<i64>,
) -> Result<bool, BackendError> {
    let count: i64 = match excluding {
        Some(id) => conn.query_row(
            "SELECT COUNT(*) FROM tags WHERE name=?1 AND id<>?2",
            params![name, id],
            |row| row.get(0),
        )?,
        None => conn.query_row(
            "SELECT COUNT(*) FROM tags WHERE name=?1",
            params![name],
            |row| row.get(0),
        )?,
    };
    Ok(count > 0)
}

/// 全部标签 + 未软删书籍计数；按名称大小写不敏感排序。
pub fn list_tags(conn: &Connection) -> Result<Vec<TagRow>, BackendError> {
    let mut stmt = conn.prepare(
        "SELECT t.id, t.name, t.color, t.created_at,
                (SELECT COUNT(*) FROM book_tags bt
                   JOIN books b ON b.id = bt.book_id
                  WHERE bt.tag_id = t.id AND b.removed = 0)
         FROM tags t
         ORDER BY t.name COLLATE NOCASE ASC, t.id ASC",
    )?;
    let rows = stmt.query_map([], |row| tag_row(row, 4))?;
    rows.map(|row| row.map_err(BackendError::from)).collect()
}

/// 批量装配书籍标签（一次 `IN (...)`，避免 N+1）。
///
/// 返回 `book_id -> [TagRow]`；每行的 `book_count` 是该标签的全局未软删计数。
/// 没有标签的书籍不会出现在映射中。
pub fn tags_for_books(
    conn: &Connection,
    book_ids: &[String],
) -> Result<BTreeMap<String, Vec<TagRow>>, BackendError> {
    let mut out: BTreeMap<String, Vec<TagRow>> = BTreeMap::new();
    if book_ids.is_empty() {
        return Ok(out);
    }
    let placeholders = (1..=book_ids.len())
        .map(|index| format!("?{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT bt.book_id, t.id, t.name, t.color, t.created_at,
                (SELECT COUNT(*) FROM book_tags x
                   JOIN books b ON b.id = x.book_id
                  WHERE x.tag_id = t.id AND b.removed = 0)
         FROM book_tags bt
         JOIN tags t ON t.id = bt.tag_id
         WHERE bt.book_id IN ({placeholders})
         ORDER BY bt.book_id ASC, t.name COLLATE NOCASE ASC, t.id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(book_ids.iter()))?;
    while let Some(row) = rows.next()? {
        let book_id: String = row.get(0)?;
        let tag = TagRow {
            id: row.get(1)?,
            name: row.get(2)?,
            color: row.get(3)?,
            created_at: row.get(4)?,
            book_count: row
                .get::<_, i64>(5)
                .map(|value| value.clamp(0, u32::MAX as i64) as u32)?,
        };
        out.entry(book_id).or_default().push(tag);
    }
    Ok(out)
}

/// 新建标签；名称大小写不敏感去重，颜色只允许空串或 `#RRGGBB`。
pub fn create_tag(
    conn: &Connection,
    name: &str,
    color: Option<&str>,
) -> Result<TagRow, BackendError> {
    let name = normalize_tag_name(name)?;
    let color = normalize_tag_color(color)?.unwrap_or_default();
    if tag_name_taken(conn, &name, None)? {
        return Err(tag_already_exists());
    }
    let inserted = conn.execute(
        "INSERT INTO tags(name, color, created_at) VALUES(?1, ?2, ?3)",
        params![name, color, now_str()],
    );
    match inserted {
        Ok(_) => get_tag(conn, conn.last_insert_rowid()),
        // 并发下仍可能撞 UNIQUE：统一折叠成稳定码。
        Err(rusqlite::Error::SqliteFailure(error, _))
            if error.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Err(tag_already_exists())
        }
        Err(error) => Err(error.into()),
    }
}

/// 重命名/改色；`color=None` 保留原颜色。
pub fn rename_tag(
    conn: &Connection,
    id: i64,
    name: &str,
    color: Option<&str>,
) -> Result<TagRow, BackendError> {
    let name = normalize_tag_name(name)?;
    let color = normalize_tag_color(color)?;
    get_tag(conn, id)?;
    if tag_name_taken(conn, &name, Some(id))? {
        return Err(tag_already_exists());
    }
    let updated = match color {
        Some(color) => conn.execute(
            "UPDATE tags SET name=?2, color=?3 WHERE id=?1",
            params![id, name, color],
        ),
        None => conn.execute("UPDATE tags SET name=?2 WHERE id=?1", params![id, name]),
    };
    match updated {
        Ok(0) => Err(tag_not_found()),
        Ok(_) => get_tag(conn, id),
        Err(rusqlite::Error::SqliteFailure(error, _))
            if error.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Err(tag_already_exists())
        }
        Err(error) => Err(error.into()),
    }
}

/// 删除标签（关联行由外键级联删除，不留孤儿）。
pub fn delete_tag(conn: &Connection, id: i64) -> Result<(), BackendError> {
    let deleted = conn.execute("DELETE FROM tags WHERE id=?1", params![id])?;
    if deleted == 0 {
        return Err(tag_not_found());
    }
    Ok(())
}

fn ensure_book_exists(conn: &Connection, book_id: &str) -> Result<(), BackendError> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM books WHERE id=?1",
        params![book_id],
        |row| row.get(0),
    )?;
    if exists == 0 {
        return Err(BackendError::Msg("书籍不存在".into()));
    }
    Ok(())
}

fn ensure_tag_exists(conn: &Connection, tag_id: i64) -> Result<(), BackendError> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM tags WHERE id=?1",
        params![tag_id],
        |row| row.get(0),
    )?;
    if exists == 0 {
        return Err(tag_not_found());
    }
    Ok(())
}

/// 覆盖式设置一本书的标签（去重；未知标签 id → `tag-not-found`）。
pub fn set_book_tags(
    conn: &Connection,
    book_id: &str,
    tag_ids: &[i64],
) -> Result<(), BackendError> {
    ensure_book_exists(conn, book_id)?;
    let mut unique: Vec<i64> = tag_ids.to_vec();
    unique.sort_unstable();
    unique.dedup();
    let tx = conn.unchecked_transaction()?;
    for tag_id in &unique {
        ensure_tag_exists(&tx, *tag_id)?;
    }
    tx.execute("DELETE FROM book_tags WHERE book_id=?1", params![book_id])?;
    {
        let mut stmt = tx.prepare(
            "INSERT OR IGNORE INTO book_tags(book_id, tag_id, created_at)
             VALUES(?1, ?2, ?3)",
        )?;
        let now = now_str();
        for tag_id in &unique {
            stmt.execute(params![book_id, tag_id, now])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// 批量追加标签；返回实际新增的关联数（已存在的不重复计数）。
pub fn batch_add_tag(
    conn: &Connection,
    book_ids: &[String],
    tag_id: i64,
) -> Result<u32, BackendError> {
    ensure_tag_exists(conn, tag_id)?;
    let tx = conn.unchecked_transaction()?;
    let mut added = 0u32;
    {
        let mut stmt = tx.prepare(
            "INSERT OR IGNORE INTO book_tags(book_id, tag_id, created_at)
             SELECT id, ?1, ?2 FROM books WHERE id=?3",
        )?;
        let now = now_str();
        for book_id in book_ids {
            added = added.saturating_add(
                u32::try_from(stmt.execute(params![tag_id, now, book_id])?).unwrap_or(0),
            );
        }
    }
    tx.commit()?;
    Ok(added)
}

/// 批量移除标签；返回实际删除的关联数。
pub fn batch_remove_tag(
    conn: &Connection,
    book_ids: &[String],
    tag_id: i64,
) -> Result<u32, BackendError> {
    ensure_tag_exists(conn, tag_id)?;
    let tx = conn.unchecked_transaction()?;
    let mut removed = 0u32;
    {
        let mut stmt = tx.prepare("DELETE FROM book_tags WHERE book_id=?1 AND tag_id=?2")?;
        for book_id in book_ids {
            removed = removed.saturating_add(
                u32::try_from(stmt.execute(params![book_id, tag_id])?).unwrap_or(0),
            );
        }
    }
    tx.commit()?;
    Ok(removed)
}

/// 设置单本收藏；书籍必须存在（软删书也允许，恢复后标记仍在）。
pub fn set_book_favorite(
    conn: &Connection,
    book_id: &str,
    favorite: bool,
) -> Result<(), BackendError> {
    ensure_book_exists(conn, book_id)?;
    conn.execute(
        "UPDATE books SET is_favorite=?2 WHERE id=?1",
        params![book_id, if favorite { 1i64 } else { 0 }],
    )?;
    Ok(())
}

/// 批量设置收藏；返回实际命中行数（不存在的 id 静默跳过）。
pub fn set_books_favorite(
    conn: &Connection,
    book_ids: &[String],
    favorite: bool,
) -> Result<u32, BackendError> {
    let tx = conn.unchecked_transaction()?;
    let mut updated = 0u32;
    {
        let mut stmt = tx.prepare("UPDATE books SET is_favorite=?1 WHERE id=?2")?;
        for book_id in book_ids {
            updated = updated.saturating_add(
                u32::try_from(stmt.execute(params![if favorite { 1i64 } else { 0 }, book_id])?)
                    .unwrap_or(0),
            );
        }
    }
    tx.commit()?;
    Ok(updated)
}

/// 书库合集计数聚合结果（ADR-032 数据层）。
///
/// 不含任何 IPC 序列化契约；命令层 [`crate::commands::LibraryStats`] 负责
/// camelCase 输出。`series_id` 位于 `meta_json`（`StoredMeta.series_id`，JSON 键
/// `series_id`），因此聚合用 SQLite JSON1 的 `json_extract`，不做逐书解析。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibraryCounts {
    /// 未软删的书总数（含无合集的书）。
    pub total_books: u32,
    /// `series_id -> 章节数`；NULL / 空白 `series_id` 不进入映射。
    pub series_counts: BTreeMap<String, u32>,
    /// 仅 `source_type='local'` 的 `series_id -> 章节数`（安全模式口径）。
    pub local_series_counts: BTreeMap<String, u32>,
}

/// 书库合集计数（ADR-032）：一次分组聚合，不逐书 `symlink_metadata`、
/// 不解析 `meta_json`、不序列化 `BookInfo`。
///
/// 口径：`removed=0` 的每一行都计入 `total_books`；`series_id` 非空的行才进入
/// `series_counts`，其中 `source_type='local'` 同时进入 `local_series_counts`。
/// ADR-036：`json_valid` 守卫兜住损坏 / NULL 的 `meta_json`——坏行只计入总数，
/// 不进入合集映射，也不能让整条命令失败。
pub fn library_stats(conn: &Connection) -> Result<LibraryCounts, BackendError> {
    let mut stmt = conn.prepare(
        "SELECT source_type,
                json_extract(CASE WHEN json_valid(meta_json) THEN meta_json ELSE '{}' END,'$.series_id') AS sid,
                COUNT(*)
         FROM books
         WHERE removed=0
         GROUP BY source_type, sid",
    )?;
    let mut rows = stmt.query([])?;
    let mut counts = LibraryCounts::default();
    while let Some(row) = rows.next()? {
        let source_type: String = row.get(0)?;
        let sid: Option<String> = row.get(1)?;
        let chunk: i64 = row.get(2)?;
        let chunk = u32::try_from(chunk).unwrap_or(u32::MAX);
        counts.total_books = counts.total_books.saturating_add(chunk);
        // 与前端既有口径一致：空白 series_id 视为「无合集」，只计入 total。
        let Some(sid) = sid
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let series = counts.series_counts.entry(sid.clone()).or_insert(0);
        *series = series.saturating_add(chunk);
        if source_type == "local" {
            let local = counts.local_series_counts.entry(sid).or_insert(0);
            *local = local.saturating_add(chunk);
        }
    }
    Ok(counts)
}

/// ADR-034：「继续阅读」候选：最近打开、已开始且未读完的一本。
///
/// 与 `list_books` 的 `last_opened_at DESC` 口径一致，但在 SQL 层限幅到 1 行，
/// 避免为挑一本书而加载并序列化整个书库。`local_only` 供安全模式使用；
/// 同时间戳按 `id ASC` 确定性选择（旧前端依赖未定义行序）。
pub fn last_read_book(
    conn: &Connection,
    local_only: bool,
) -> Result<Option<BookRow>, BackendError> {
    let mut stmt = conn.prepare(
        "SELECT id, path, title, page_count, current_page, updated_at, scroll_pct, source_type, meta_json, format, last_opened_at, progress_rev, is_favorite
         FROM books
         WHERE removed=0
           AND current_page > 0
           AND current_page + 1 < page_count
           AND (?1 = 0 OR source_type = 'local')
         ORDER BY last_opened_at DESC, id ASC
         LIMIT 1",
    )?;
    let mut rows = stmt.query_map(params![i64::from(local_only)], row_to_book)?;
    match rows.next() {
        Some(row) => Ok(Some(row?)),
        None => Ok(None),
    }
}

/// 仪表盘计数（Issue #236）：一次 SQL 求未软删总数、在读数、已读完数与累计阅读页数。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DashboardCounts {
    pub total_books: u32,
    pub reading: u32,
    /// 已开始且翻到/越过最后一页的书（`page_count=0` 永不计入）。
    pub finished: u32,
    /// `reading_log.pages` 总和：全书库累计阅读页数，**包含软删书的历史**。
    pub total_pages_read: u64,
}

/// 仪表盘「最近在读」行：只含渲染所需字段，不解析 meta_json。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashboardSeriesRow {
    pub id: String,
    pub title: String,
    pub current_page: u32,
    pub page_count: u32,
}

/// 仪表盘聚合计数：与 `list_books(None)` 的 `removed=0` 口径一致，
/// 但不再把全表物化为 `BookRow`（Issue #236）。
pub fn dashboard_counts(conn: &Connection) -> Result<DashboardCounts, BackendError> {
    // 单次聚合同时求四个量，避免多次全表扫描（Issue #236）：
    // - reading / finished 是互补集合：`current_page+1` 与 `page_count` 比较；
    // - `page_count=0` 的行既不算在读也不算读完（页数未知，不能判定读毕）；
    // - total_pages_read 取整个 `reading_log`（不过滤 books.removed）：
    //   软删只隐藏书，历史阅读量仍属于用户，不能被悄悄抹掉。
    let (total, reading, finished, total_pages_read): (i64, i64, i64, i64) = conn.query_row(
        "SELECT COUNT(*),
                COALESCE(SUM(CASE WHEN current_page > 0 AND current_page + 1 < page_count THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN current_page > 0 AND page_count > 0 AND current_page + 1 >= page_count THEN 1 ELSE 0 END), 0),
                (SELECT COALESCE(SUM(pages), 0) FROM reading_log)
         FROM books
         WHERE removed=0",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    Ok(DashboardCounts {
        total_books: u32::try_from(total).unwrap_or(u32::MAX),
        reading: u32::try_from(reading).unwrap_or(u32::MAX),
        finished: u32::try_from(finished).unwrap_or(u32::MAX),
        total_pages_read: u64::try_from(total_pages_read.max(0)).unwrap_or(u64::MAX),
    })
}

/// 最近在读系列：`last_opened_at DESC, id ASC` 限 20 本；
/// 只读 id/title/current_page/page_count，不加载 path/meta_json（Issue #236）。
pub fn dashboard_series(conn: &Connection) -> Result<Vec<DashboardSeriesRow>, BackendError> {
    let mut stmt = conn.prepare(
        "SELECT id, title, current_page, page_count
         FROM books
         WHERE removed=0 AND current_page > 0
         ORDER BY last_opened_at DESC, id ASC
         LIMIT 20",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(DashboardSeriesRow {
            id: row.get(0)?,
            title: row.get(1)?,
            current_page: row.get::<_, i64>(2)?.max(0) as u32,
            page_count: row.get::<_, i64>(3)?.max(0) as u32,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 进度是否**真的**发生变化（比较两个被持久化的字段）。
///
/// `set_progress` 与 `set_progress_cas` **必须共用**这一判定：
/// 否则会出现"一边短路、一边不短路"，`progress_rev` 的
/// 「当且仅当进度变化才 +1」不变量随即失真。
///
/// 百分比用**位级**比较：写入值与读回值同为 IEEE754 double，往返精确；
/// 位比较也避免"极小差值"被误判成"没变"。
pub fn progress_changed(current_page: u32, current_pct: f64, new_page: u32, new_pct: f64) -> bool {
    current_page != new_page || current_pct.to_bits() != new_pct.to_bits()
}

/// CAS 条件进度写入的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgressOutcome {
    /// 已达到目标状态（可能写了一行，也可能本来就是这个状态）。
    /// `rev` 是**操作后**的版本号：真实写入时 +1；本来就是目标状态时不变。
    /// `page` / `updated_at` 是同一事务内读到的权威值，HTTP 层必须原样使用，
    /// **不得**在 CAS 之后二次读（中间可能有其它写者）。
    Applied {
        rev: i64,
        page: u32,
        updated_at: String,
    },
    /// 版本过期：`base_rev` 与库中当前版本不一致，**未写入任何东西**
    /// （含 `books` 与 `reading_log`）。三个字段都是冲突时库里的权威值。
    Conflict {
        current_page: u32,
        current_rev: i64,
        updated_at: String,
    },
    /// 书不存在**或已软删**（`removed=1`）。
    NotFound,
}

/// 设置进度并把"前进页数"计入当日 `reading_log`（只增不减，避免回翻刷榜）。
/// `pct`：条漫模式的滚动偏移百分比（0.0..1.0）；分页模式传 None（清为 -1）。
///
/// **no-op 短路（W2）**：被持久化的进度字段只有 `current_page` 与 `scroll_pct`。
/// 两者都没变时直接返回——不执行 UPDATE、不刷新 `updated_at`、不 bump `progress_rev`、
/// 不写 `reading_log`。桌面阅读器在分页模式下会每 500 ms 提交一次**相同**进度
/// （W1 实测 2.00 Hz），空转写既刷新 `updated_at` 又会让后续基于版本号的
/// 乐观并发抖动。
/// 行不存在时不短路，保留既有错误语义（`page=0` 静默命中 0 行、`page>0` 外键失败）。
pub fn set_progress(
    conn: &Connection,
    id: &str,
    page: u32,
    pct: Option<f64>,
) -> Result<(), BackendError> {
    set_progress_resolved(conn, id, pct, |_| Ok(page))
}

/// Resolve the target page after acquiring the SQLite write lock.
pub(crate) fn set_progress_resolved(
    conn: &Connection,
    id: &str,
    pct: Option<f64>,
    resolve: impl FnOnce(&Connection) -> Result<u32, BackendError>,
) -> Result<(), BackendError> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let page = resolve(&tx)?;
    let pct_val = pct.unwrap_or(-1.0).clamp(-1.0, 1.0);
    // 一次性读出两个被持久化的进度字段；行不存在时为 None。
    let prev: Option<(i64, f64)> = tx
        .query_row(
            "SELECT current_page, scroll_pct FROM books WHERE id=?1",
            params![id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)),
        )
        .ok();
    if let Some((prev_page, prev_pct)) = prev {
        if !progress_changed(prev_page.max(0) as u32, prev_pct, page, pct_val) {
            tx.commit()?;
            return Ok(());
        }
    }
    let prev_page = prev.map(|(p, _)| p.max(0) as u32).unwrap_or(0);
    let now = now_str();
    tx.execute(
        "UPDATE books SET current_page=?1, scroll_pct=?2, updated_at=?3,
            progress_rev=progress_rev+1
         WHERE id=?4",
        params![page as i64, pct_val, now, id],
    )?;
    if page > prev_page {
        let delta = (page - prev_page) as i64;
        let today = today_str();
        // reading_log 的唯一约束是表达式索引 (date, COALESCE(book_id,''))，
        // 不能用 (date, book_id) 作为 conflict target；无目标 UPSERT 对所有
        // 唯一冲突生效。页面只增不减，直接累加。
        tx.execute(
            "INSERT INTO reading_log(date, book_id, pages) VALUES (?1, ?2, ?3)
             ON CONFLICT DO UPDATE SET pages = reading_log.pages + excluded.pages",
            params![today, id, delta],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// 条件进度写入（CAS）：只有当库中进度版本仍等于 `base_rev` 时才写入。
///
/// 供未来的多端并发场景使用（桌面端与浏览器端同时写同一本书）。
/// 与 [`set_progress`] 的关系：
/// - 桌面端是单写者，**不需要** CAS，既有 `set_progress` 保持不变；
/// - 两条路径**共用** [`progress_changed`] 判定，保证 `progress_rev` 的
///   「当且仅当进度变化才 +1」不变量在两条路径上一致；
/// - 本函数**不做页码钳制**——与 `set_progress` 一致，钳制由调用方按
///   `clamp_reading_page` 语义完成（命令层既有做法）。
///
/// 事务用 **`BEGIN IMMEDIATE`**（不是 DEFERRED）：CAS 必须先读后写，
/// 而 DEFERRED 事务在 WAL 下从读锁升级到写锁时，若期间有别的连接提交，
/// 会返回 `SQLITE_BUSY_SNAPSHOT`——`busy_timeout` 对这种快照冲突**不重试**。
/// 仓库已有 `BEGIN IMMEDIATE` + 显式 `COMMIT`/`ROLLBACK` 的先例
/// （本文件的 `reading_log` 迁移段）。
pub fn set_progress_cas(
    conn: &Connection,
    id: &str,
    page: u32,
    pct: Option<f64>,
    base_rev: i64,
) -> Result<ProgressOutcome, BackendError> {
    let result = set_progress_cas_checked(conn, id, page, pct, base_rev, |_| {
        Ok::<_, BackendError>(None::<std::convert::Infallible>)
    })?;
    match result {
        Ok(outcome) => Ok(outcome),
        Err(never) => match never {},
    }
}

/// Run a caller's validation under the same SQLite write lock as CAS.
pub(crate) fn set_progress_cas_checked<E>(
    conn: &Connection,
    id: &str,
    page: u32,
    pct: Option<f64>,
    base_rev: i64,
    validate: impl FnOnce(&Connection) -> Result<Option<E>, BackendError>,
) -> Result<Result<ProgressOutcome, E>, BackendError> {
    let pct_val = pct.unwrap_or(-1.0).clamp(-1.0, 1.0);
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let outcome = (|| -> Result<Result<ProgressOutcome, E>, BackendError> {
        if let Some(error) = validate(conn)? {
            return Ok(Err(error));
        }
        let result = (|| -> Result<ProgressOutcome, BackendError> {
            // 在写锁内读出被确认的那一行：版本、页码、条漫百分比、时间戳、软删标记。
            // `removed=1` 与「行不存在」对 Web 必须是同一个结果——读取面
            // `get_active_book` 已经这样过滤；写入面若不一致，同一 id 会出现
            // 「GET 404 / PUT 200」的矛盾。
            let current: Option<(i64, f64, i64, String, i64)> = conn
                .query_row(
                    "SELECT current_page, scroll_pct, progress_rev, updated_at, removed
                 FROM books WHERE id=?1",
                    params![id],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, f64>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                        ))
                    },
                )
                .ok();
            let Some((cur_page, cur_pct, cur_rev, cur_updated_at, removed)) = current else {
                return Ok(ProgressOutcome::NotFound);
            };
            if removed != 0 {
                return Ok(ProgressOutcome::NotFound);
            }
            if cur_rev != base_rev {
                return Ok(ProgressOutcome::Conflict {
                    current_page: cur_page.max(0) as u32,
                    current_rev: cur_rev,
                    updated_at: cur_updated_at,
                });
            }
            let cur_page = cur_page.max(0) as u32;
            // 已经是目标状态：不写、不 bump rev，返回**库里现有的**权威值（幂等）。
            if !progress_changed(cur_page, cur_pct, page, pct_val) {
                return Ok(ProgressOutcome::Applied {
                    rev: cur_rev,
                    page: cur_page,
                    updated_at: cur_updated_at,
                });
            }
            // 条件更新：版本必须仍等于 base_rev。写锁在手，这一步在理论上必然命中；
            // `changes() == 0` 作为第二道防线，绝不静默覆盖。
            // 同一个 `now` 既写库也返回给 HTTP 层，避免响应与落库值不一致。
            let now = now_str();
            let updated = conn.execute(
                "UPDATE books SET current_page=?1, scroll_pct=?2, updated_at=?3,
                progress_rev=progress_rev+1
             WHERE id=?4 AND progress_rev=?5",
                params![page as i64, pct_val, now, id, base_rev],
            )?;
            if updated == 0 {
                return Ok(ProgressOutcome::Conflict {
                    current_page: cur_page,
                    current_rev: cur_rev,
                    updated_at: cur_updated_at,
                });
            }
            // reading_log 的增量必须由**被确认的那一行**算出来——
            // 不是客户端记忆，也不是另一次读。多端并发时算错就会重复计数。
            if page > cur_page {
                let delta = (page - cur_page) as i64;
                conn.execute(
                    "INSERT INTO reading_log(date, book_id, pages) VALUES (?1, ?2, ?3)
                 ON CONFLICT DO UPDATE SET pages = reading_log.pages + excluded.pages",
                    params![today_str(), id, delta],
                )?;
            }
            Ok(ProgressOutcome::Applied {
                rev: cur_rev + 1,
                page,
                updated_at: now,
            })
        })()?;
        Ok(Ok(result))
    })();
    match outcome {
        Ok(result) => match conn.execute_batch("COMMIT") {
            Ok(()) => Ok(result),
            Err(error) => {
                // COMMIT 失败（例如延迟外键约束）后事务仍可能处于活动状态；
                // 必须显式回滚，否则同一连接后续的 `BEGIN IMMEDIATE` 会一直失败。
                // 若事务其实已经结束，ROLLBACK 会返回「无活动事务」，这里忽略即可。
                let _ = conn.execute_batch("ROLLBACK");
                Err(error.into())
            }
        },
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

/// 记录「最近打开」（方案 C）：**只**写 `last_opened_at`。
///
/// 与 `set_progress` 是两条**独立**的写路径——打开漫画不得改动 `updated_at`、
/// `progress_rev`，也不得产生任何 `reading_log` 事件。
/// 行不存在时静默返回（不报错、不创建行）。
pub fn touch_opened(conn: &Connection, id: &str) -> Result<(), BackendError> {
    conn.execute(
        "UPDATE books SET last_opened_at=?2 WHERE id=?1",
        params![id, now_str()],
    )?;
    Ok(())
}

/// 只更新 `books.page_count`（PDF-2）：其余列一个都不动。
///
/// 用途：前端 PDF.js 解析出真实页数后回写（PDF 导入时页数留 0）。
/// 刻意**不**触碰 `id` / `path` / `format` / `current_page` / `scroll_pct` /
/// `updated_at`：页数变化不得影响阅读进度，也不得把书从书库里「改头换面」。
pub fn set_book_page_count(
    conn: &Connection,
    id: &str,
    page_count: u32,
) -> Result<(), BackendError> {
    let updated = conn.execute(
        "UPDATE books SET page_count=?2 WHERE id=?1",
        params![id, page_count as i64],
    )?;
    if updated == 0 {
        return Err(BackendError::Msg("书籍不存在".into()));
    }
    Ok(())
}

/// D4 first-open PDF backfill: only a PDF row whose count is still 0 adopts a
/// client-detected page count. Returns `true` when this call performed the
/// one-time write; a concurrent desktop rescan or reader wins exactly once.
pub fn set_book_page_count_if_zero(
    conn: &Connection,
    id: &str,
    page_count: u32,
) -> Result<bool, BackendError> {
    let updated = conn.execute(
        "UPDATE books SET page_count=?2 WHERE id=?1 AND page_count=0 AND format='pdf'",
        params![id, page_count as i64],
    )?;
    Ok(updated > 0)
}

/// 窗口起点（含当天）：days=1 → 只看今天；days=7 → 近 7 天。
fn cutoff_date(days: i64) -> String {
    let d = days.max(1) - 1;
    (Local::now() - chrono::Duration::days(d))
        .format("%Y-%m-%d")
        .to_string()
}

/// 全局逐日阅读页数（聚合所有书 + 旧的全局历史），日期升序。
pub fn heatmap(conn: &Connection, days: i64) -> Result<Vec<(String, u32)>, BackendError> {
    let cutoff = cutoff_date(days);
    let mut stmt = conn.prepare(
        "SELECT date, SUM(pages) FROM reading_log
         WHERE date >= ?1 GROUP BY date ORDER BY date DESC",
    )?;
    let rows = stmt.query_map(params![cutoff], |r| {
        let date: String = r.get(0)?;
        let pages: i64 = r.get(1)?;
        Ok((date, pages.max(0) as u32))
    })?;
    let mut out: Vec<(String, u32)> = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    out.reverse();
    Ok(out)
}

/// 逐日阅读页数：`book_id=None` 全局（含旧史），`Some(id)` 只看该书。日期升序。
pub fn reading_log_days(
    conn: &Connection,
    book_id: Option<&str>,
    days: i64,
) -> Result<Vec<(String, u32)>, BackendError> {
    let cutoff = cutoff_date(days);
    let map = |r: &rusqlite::Row<'_>| -> rusqlite::Result<(String, u32)> {
        let date: String = r.get(0)?;
        let pages: i64 = r.get(1)?;
        Ok((date, pages.max(0) as u32))
    };
    let mut out = match book_id {
        Some(b) => {
            let mut stmt = conn.prepare(
                "SELECT date, SUM(pages) FROM reading_log
                 WHERE book_id=?1 AND date>=?2 GROUP BY date ORDER BY date DESC",
            )?;
            let rows = stmt
                .query_map(params![b, cutoff], map)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        }
        None => {
            let mut stmt = conn.prepare(
                "SELECT date, SUM(pages) FROM reading_log
                 WHERE date>=?1 GROUP BY date ORDER BY date DESC",
            )?;
            let rows = stmt
                .query_map(params![cutoff], map)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        }
    };
    out.reverse();
    Ok(out)
}

/// 逐日逐书阅读页数（堆叠趋势用）；排除迁移来的 NULL 全局旧史。日期升序。
pub fn reading_by_book(
    conn: &Connection,
    days: i64,
) -> Result<Vec<(String, String, u32)>, BackendError> {
    let cutoff = cutoff_date(days);
    let mut stmt = conn.prepare(
        "SELECT date, book_id, SUM(pages) FROM reading_log
         WHERE date>=?1 AND book_id IS NOT NULL AND book_id<>''
         GROUP BY date, book_id ORDER BY date",
    )?;
    let rows = stmt.query_map(params![cutoff], |r| {
        let date: String = r.get(0)?;
        let book_id: String = r.get(1)?;
        let pages: i64 = r.get(2)?;
        Ok((date, book_id, pages.max(0) as u32))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn today_pages(conn: &Connection) -> Result<u32, BackendError> {
    let today = today_str();
    let v: i64 = conn.query_row(
        "SELECT COALESCE(SUM(pages), 0) FROM reading_log WHERE date=?1",
        params![today],
        |r| r.get(0),
    )?;
    Ok(v.max(0) as u32)
}

pub fn get_setting(conn: &Connection, k: &str) -> Result<Option<String>, BackendError> {
    Ok(conn
        .query_row("SELECT v FROM settings WHERE k=?1", params![k], |r| {
            r.get(0)
        })
        .optional()?)
}

pub fn set_setting(conn: &Connection, k: &str, v: &str) -> Result<(), BackendError> {
    conn.execute(
        "INSERT INTO settings(k, v) VALUES (?1, ?2)
         ON CONFLICT(k) DO UPDATE SET v=excluded.v",
        params![k, v],
    )?;
    Ok(())
}

/// Persist a related group of settings atomically. If any write fails, dropping
/// the transaction rolls back every earlier key in the group.
///
/// `BEGIN IMMEDIATE` takes the write lock up front: a deferred transaction would
/// first take a read snapshot and later upgrade, which can fail with `BUSY` (or
/// leave a half group in a multi-connection race) under WAL.
pub fn set_settings_atomic(
    conn: &Connection,
    pairs: &[(&str, String)],
) -> Result<(), BackendError> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    for (key, value) in pairs {
        set_setting(&tx, key, value)?;
    }
    tx.commit()?;
    Ok(())
}

/// Internal app metadata (not user settings): schema/compatibility markers.
pub fn get_meta(conn: &Connection, k: &str) -> Result<Option<String>, BackendError> {
    let value: Option<String> = conn
        .query_row("SELECT v FROM app_meta WHERE k=?1", params![k], |r| {
            r.get(0)
        })
        .ok();
    Ok(value)
}

pub fn set_meta(conn: &Connection, k: &str, v: &str) -> Result<(), BackendError> {
    conn.execute(
        "INSERT INTO app_meta(k, v) VALUES (?1, ?2)
         ON CONFLICT(k) DO UPDATE SET v=excluded.v",
        params![k, v],
    )?;
    Ok(())
}

// ---------- 书籍移除/删除（移除 ≠ 删除，两个独立动作） ----------

/// 移除（软删）：只从书库隐藏，源文件与阅读进度全部保留；重导入/重扫描自动恢复。
pub fn soft_remove_books(conn: &Connection, ids: &[String]) -> Result<usize, BackendError> {
    let tx = conn.unchecked_transaction()?;
    let mut n = 0;
    for id in ids {
        n += tx.execute("UPDATE books SET removed=1 WHERE id=?1", params![id])?;
    }
    tx.commit()?;
    Ok(n)
}

/// 删除（硬删）：级联清理该书全部记录（进度/页 OCR/批量任务/翻译缓存）。
/// 只清数据库；源文件与内存缓存由调用方处理。
pub fn hard_delete_books(conn: &Connection, ids: &[String]) -> Result<usize, BackendError> {
    let tx = conn.unchecked_transaction()?;
    let mut n = 0;
    for id in ids {
        // 外键 ON DELETE CASCADE 会清理 reading_log；显式 DELETE 兼容旧库。
        tx.execute("DELETE FROM reading_log WHERE book_id=?1", params![id])?;
        tx.execute("DELETE FROM books WHERE id=?1", params![id])?;
        n += 1;
    }
    tx.commit()?;
    Ok(n)
}

// ---------- 在线图片提纯：站点档案 / 用户规则 / 事件 ----------

use crate::online::filter::{
    FilterAction, FilterRule, FilterStats, RulePattern, RuleSource, SiteProfile,
};

fn rule_action_str(action: FilterAction) -> &'static str {
    match action {
        FilterAction::Block => "block",
        FilterAction::Allow => "allow",
    }
}

fn rule_source_str(source: RuleSource) -> &'static str {
    match source {
        RuleSource::User => "user",
        RuleSource::Learned => "learned",
        RuleSource::Imported => "imported",
    }
}

fn parse_action(value: &str) -> FilterAction {
    match value {
        "allow" => FilterAction::Allow,
        _ => FilterAction::Block,
    }
}

fn parse_source(value: &str) -> RuleSource {
    match value {
        "user" => RuleSource::User,
        "imported" => RuleSource::Imported,
        _ => RuleSource::Learned,
    }
}

/// 写入/更新站点档案（按 host 唯一）。
pub fn upsert_filter_profile(conn: &Connection, profile: &SiteProfile) -> Result<(), BackendError> {
    let host = profile.host.trim();
    if host.is_empty() {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO online_filter_profiles(
            host, main_selector, cdn_pattern, width_min, width_max, aspect_max, uses, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(host) DO UPDATE SET
            main_selector=excluded.main_selector,
            cdn_pattern=excluded.cdn_pattern,
            width_min=excluded.width_min,
            width_max=excluded.width_max,
            aspect_max=excluded.aspect_max,
            uses=excluded.uses,
            updated_at=excluded.updated_at",
        params![
            host,
            profile.main_selector,
            profile.cdn_pattern,
            profile.width_min.map(|v| v as i64),
            profile.width_max.map(|v| v as i64),
            profile.aspect_max.map(|v| v as f64),
            profile.uses as i64,
            if profile.updated_at.is_empty() {
                now_str()
            } else {
                profile.updated_at.clone()
            },
        ],
    )?;
    Ok(())
}

pub fn get_filter_profile(
    conn: &Connection,
    host: &str,
) -> Result<Option<SiteProfile>, BackendError> {
    let mut stmt = conn.prepare(
        "SELECT host, main_selector, cdn_pattern, width_min, width_max, aspect_max, uses, updated_at
         FROM online_filter_profiles WHERE host=?1",
    )?;
    let mut rows = stmt.query(params![host])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    Ok(Some(SiteProfile {
        host: row.get(0)?,
        main_selector: row.get(1)?,
        cdn_pattern: row.get(2)?,
        width_min: row.get::<_, Option<i64>>(3)?.map(|v| v.max(0) as u32),
        width_max: row.get::<_, Option<i64>>(4)?.map(|v| v.max(0) as u32),
        aspect_max: row.get::<_, Option<f64>>(5)?.map(|v| v as f32),
        uses: row.get::<_, i64>(6)?.max(0) as u64,
        updated_at: row.get(7)?,
    }))
}

pub fn list_filter_profiles(conn: &Connection) -> Result<Vec<SiteProfile>, BackendError> {
    let mut stmt = conn.prepare(
        "SELECT host, main_selector, cdn_pattern, width_min, width_max, aspect_max, uses, updated_at
         FROM online_filter_profiles ORDER BY updated_at DESC, host",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(SiteProfile {
            host: row.get(0)?,
            main_selector: row.get(1)?,
            cdn_pattern: row.get(2)?,
            width_min: row.get::<_, Option<i64>>(3)?.map(|v| v.max(0) as u32),
            width_max: row.get::<_, Option<i64>>(4)?.map(|v| v.max(0) as u32),
            aspect_max: row.get::<_, Option<f64>>(5)?.map(|v| v as f32),
            uses: row.get::<_, i64>(6)?.max(0) as u64,
            updated_at: row.get(7)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn row_to_filter_rule(row: &rusqlite::Row<'_>) -> rusqlite::Result<Option<FilterRule>> {
    let pattern_json: String = row.get(4)?;
    let Ok(pattern) = serde_json::from_str::<RulePattern>(&pattern_json) else {
        return Ok(None);
    };
    Ok(Some(FilterRule {
        id: row.get(0)?,
        host: row.get(1)?,
        action: parse_action(&row.get::<_, String>(2)?),
        source: parse_source(&row.get::<_, String>(3)?),
        pattern,
        reason: row.get(5)?,
        created_at: row.get(6)?,
        hits: row.get::<_, i64>(7)?.max(0) as u64,
    }))
}

pub fn list_filter_rules(conn: &Connection) -> Result<Vec<FilterRule>, BackendError> {
    let mut stmt = conn.prepare(
        "SELECT id, host, action, source, pattern_json, reason, created_at, hits
         FROM online_filter_rules ORDER BY created_at DESC, id",
    )?;
    let rows = stmt.query_map([], row_to_filter_rule)?;
    let mut out = Vec::new();
    for row in rows {
        if let Some(rule) = row? {
            out.push(rule);
        }
    }
    Ok(out)
}

pub fn rules_for_host(conn: &Connection, host: &str) -> Result<Vec<FilterRule>, BackendError> {
    let mut stmt = conn.prepare(
        "SELECT id, host, action, source, pattern_json, reason, created_at, hits
         FROM online_filter_rules WHERE host=?1 ORDER BY created_at DESC, id",
    )?;
    let rows = stmt.query_map(params![host], row_to_filter_rule)?;
    let mut out = Vec::new();
    for row in rows {
        if let Some(rule) = row? {
            out.push(rule);
        }
    }
    Ok(out)
}

pub fn upsert_filter_rule(conn: &Connection, rule: &FilterRule) -> Result<(), BackendError> {
    let pattern = serde_json::to_string(&rule.pattern)
        .map_err(|e| BackendError::Db(format!("过滤规则序列化失败：{e}")))?;
    conn.execute(
        "INSERT INTO online_filter_rules(
            id, host, action, source, pattern_json, reason, created_at, hits
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(id) DO UPDATE SET
            host=excluded.host, action=excluded.action, source=excluded.source,
            pattern_json=excluded.pattern_json, reason=excluded.reason,
            created_at=excluded.created_at, hits=excluded.hits",
        params![
            rule.id,
            rule.host,
            rule_action_str(rule.action),
            rule_source_str(rule.source),
            pattern,
            rule.reason,
            if rule.created_at.is_empty() {
                now_str()
            } else {
                rule.created_at.clone()
            },
            rule.hits as i64,
        ],
    )?;
    Ok(())
}

pub fn delete_filter_rule(conn: &Connection, id: &str) -> Result<(), BackendError> {
    conn.execute("DELETE FROM online_filter_rules WHERE id=?1", params![id])?;
    Ok(())
}

pub fn delete_filter_rules(conn: &Connection, ids: &[String]) -> Result<(), BackendError> {
    if ids.is_empty() {
        return Ok(());
    }
    for id in ids {
        delete_filter_rule(conn, id)?;
    }
    Ok(())
}

/// 重置本地自学习：规则、站点档案与事件全部清空（不影响书库/阅读进度）。
pub fn clear_filter_learning(conn: &Connection) -> Result<(), BackendError> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "DELETE FROM online_filter_rules;
         DELETE FROM online_filter_profiles;
         DELETE FROM online_filter_events;",
    )?;
    tx.commit()?;
    Ok(())
}

/// 记录一次过滤/恢复事件；URL 必须是已脱敏的 host+path。
#[allow(clippy::too_many_arguments)]
pub fn record_filter_event(
    conn: &Connection,
    host: &str,
    book_id: &str,
    url: &str,
    action: &str,
    reason: &str,
    width: Option<u32>,
    height: Option<u32>,
    sha256: Option<&str>,
) -> Result<(), BackendError> {
    conn.execute(
        "INSERT OR IGNORE INTO online_filter_events(
            host, book_id, url, action, reason, width, height, sha256, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            host,
            book_id,
            url,
            action,
            reason,
            width.map(|v| v as i64),
            height.map(|v| v as i64),
            sha256,
            now_str(),
        ],
    )?;
    conn.execute(
        "DELETE FROM online_filter_events WHERE id <= (
            SELECT MAX(id) FROM online_filter_events
         ) - 10000",
        [],
    )?;
    Ok(())
}

pub fn filter_stats(conn: &Connection) -> Result<FilterStats, BackendError> {
    let profiles: i64 = conn.query_row("SELECT COUNT(*) FROM online_filter_profiles", [], |r| {
        r.get(0)
    })?;
    let rules: i64 =
        conn.query_row("SELECT COUNT(*) FROM online_filter_rules", [], |r| r.get(0))?;
    let blocked: i64 = conn.query_row(
        "SELECT COUNT(*) FROM online_filter_events WHERE action='blocked'",
        [],
        |r| r.get(0),
    )?;
    let restored: i64 = conn.query_row(
        "SELECT COUNT(*) FROM online_filter_events WHERE action='restored'",
        [],
        |r| r.get(0),
    )?;
    let last_updated: Option<String> = conn
        .query_row(
            "SELECT MAX(t) FROM (
                SELECT MAX(updated_at) AS t FROM online_filter_profiles
                UNION ALL SELECT MAX(created_at) FROM online_filter_rules
                UNION ALL SELECT MAX(created_at) FROM online_filter_events
             )",
            [],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    Ok(FilterStats {
        site_profiles: profiles.max(0) as u32,
        rules: rules.max(0) as u32,
        blocked_total: blocked.max(0) as u64,
        restored_total: restored.max(0) as u64,
        last_updated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn mem() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        conn
    }

    /// Date relative to local today, so `reading_log_days(..., 30)` remains
    /// deterministic regardless of when the suite runs.
    fn test_day(days_ago: i64) -> String {
        (Local::now() - chrono::Duration::days(days_ago))
            .format("%Y-%m-%d")
            .to_string()
    }

    /// 唯一临时库路径（进程号 + 纳秒），测试结束连同 -wal/-shm 一起删除。
    fn unique_temp_db(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("系统时钟早于 UNIX_EPOCH")
            .as_nanos();
        std::env::temp_dir().join(format!("mr-db-{tag}-{}-{nanos}.db", std::process::id()))
    }

    fn cleanup_db_files(path: &Path) {
        for suffix in ["", "-wal", "-shm"] {
            let mut raw = path.as_os_str().to_owned();
            raw.push(suffix);
            let _ = std::fs::remove_file(PathBuf::from(raw));
        }
    }

    #[test]
    fn configure_sets_wal_busy_timeout_and_foreign_keys() {
        let path = unique_temp_db("config");
        {
            let conn = open(&path).expect("打开临时库");
            init_schema(&conn).expect("建表");
            let mode: String = conn
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap();
            assert_eq!(mode.to_ascii_lowercase(), "wal", "生产库必须落盘为 WAL");
            let busy: i64 = conn
                .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
                .unwrap();
            assert_eq!(busy, BUSY_TIMEOUT.as_millis() as i64);
            let fk: i64 = conn
                .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
                .unwrap();
            assert_eq!(fk, 1);
        }
        cleanup_db_files(&path);
    }

    #[test]
    fn readonly_open_sets_safe_pragmas_without_enabling_wal_or_writes() {
        let path = unique_temp_db("readonly");
        {
            let conn = Connection::open(&path).expect("创建只读测试库");
            conn.execute_batch("CREATE TABLE sample(value TEXT);")
                .expect("创建测试表");
        }

        {
            let conn = open_readonly(&path).expect("只读打开快照");
            assert!(conn.is_readonly("main").expect("读取只读标志"));
            let busy: i64 = conn
                .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
                .expect("读取 busy_timeout");
            assert_eq!(busy, BUSY_TIMEOUT.as_millis() as i64);
            let foreign_keys: i64 = conn
                .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
                .expect("读取 foreign_keys");
            assert_eq!(foreign_keys, 1);
            let query_only: i64 = conn
                .query_row("PRAGMA query_only", [], |row| row.get(0))
                .expect("读取 query_only");
            assert_eq!(query_only, 1);
            assert!(conn
                .execute("INSERT INTO sample(value) VALUES ('blocked')", [])
                .is_err());
            let journal_mode: String = conn
                .query_row("PRAGMA journal_mode", [], |row| row.get(0))
                .expect("读取 journal_mode");
            assert_eq!(journal_mode.to_ascii_lowercase(), "delete");
            assert!(!std::path::PathBuf::from(format!("{}-wal", path.display())).exists());
            assert!(!std::path::PathBuf::from(format!("{}-shm", path.display())).exists());
        }

        cleanup_db_files(&path);
    }

    #[test]
    fn atomic_settings_write_rolls_back_prior_keys_after_failure() {
        let conn = mem();
        set_setting(&conn, "theme", "dark").expect("seed previous value");
        conn.execute_batch(
            "CREATE TRIGGER reject_theme_update
             BEFORE UPDATE ON settings
             WHEN NEW.k = 'theme'
             BEGIN SELECT RAISE(ABORT, 'injected settings failure'); END;",
        )
        .expect("install failure trigger");

        let result = set_settings_atomic(
            &conn,
            &[
                ("feature_browser", "false".to_string()),
                ("theme", "light".to_string()),
            ],
        );

        assert!(result.is_err(), "injected write must fail");
        assert_eq!(
            get_setting(&conn, "feature_browser").unwrap(),
            None,
            "earlier inserts in the group must roll back"
        );
        assert_eq!(
            get_setting(&conn, "theme").unwrap().as_deref(),
            Some("dark")
        );
    }

    /// Issue #267：INSERT 触发失败时，同组内**先写入**的键也必须整体回滚；
    /// 否则设置页会落成「部分新、部分旧」的撕裂状态。
    #[test]
    fn set_settings_atomic_rolls_back_all_keys_on_failure() {
        let conn = mem();
        conn.execute_batch(
            "CREATE TRIGGER reject_boom_insert
             BEFORE INSERT ON settings
             WHEN NEW.k = 'boom'
             BEGIN SELECT RAISE(ABORT, 'injected settings failure'); END;",
        )
        .expect("install failure trigger");

        let result =
            set_settings_atomic(&conn, &[("a", "1".to_string()), ("boom", "x".to_string())]);

        assert!(result.is_err(), "injected insert must fail");
        assert_eq!(
            get_setting(&conn, "a").unwrap(),
            None,
            "the key written before the failure must roll back"
        );
        assert_eq!(get_setting(&conn, "boom").unwrap(), None);
    }

    #[test]
    fn setting_read_distinguishes_missing_key_from_database_error() {
        let conn = mem();
        assert_eq!(get_setting(&conn, "missing").unwrap(), None);

        let conn_without_settings = Connection::open_in_memory().unwrap();
        assert!(get_setting(&conn_without_settings, "missing").is_err());
    }

    #[test]
    fn path_identity_dedupes_platform_variants() {
        let conn = mem();
        upsert_book(&conn, "id", "C:/Books/A.cbz", "A", 1).unwrap();
        // 精确路径永远命中。
        assert_eq!(
            find_book_id_by_path(&conn, "C:/Books/A.cbz").unwrap(),
            Some("id".to_string())
        );
        #[cfg(windows)]
        {
            assert_eq!(
                find_book_id_by_path(&conn, r"c:\books\a.cbz").unwrap(),
                Some("id".to_string()),
                "Windows 分隔符/大小写变体必须复用同一本书"
            );
            assert_eq!(
                find_book_id_by_path(&conn, r"C:\BOOKS\A.cbz\").unwrap(),
                Some("id".to_string())
            );
        }
        #[cfg(not(windows))]
        {
            assert_eq!(
                find_book_id_by_path(&conn, r"C:\Books\A.cbz").unwrap(),
                None,
                "Unix 反斜杠是合法文件名字符，不能归一化"
            );
        }
        #[cfg(unix)]
        {
            assert_eq!(
                find_book_id_by_path(&conn, "C:/Books/A.cbz/").unwrap(),
                Some("id".to_string()),
                "Unix 尾部分隔符应忽略"
            );
        }
    }

    #[test]
    fn schema_version_is_recorded_and_wal_checkpoint_truncates() {
        let path = unique_temp_db("schema-version");
        {
            let conn = open(&path).expect("打开临时库");
            init_schema(&conn).expect("建表");
            assert_eq!(schema_version(&conn).unwrap(), SCHEMA_VERSION);
            upsert_book(&conn, "b1", "p/b1", "第一卷", 10).unwrap();
            set_progress(&conn, "b1", 3, None).unwrap();
            wal_checkpoint(&conn).expect("checkpoint");
            let wal = path.with_extension("db-wal");
            let len = std::fs::metadata(&wal).map(|meta| meta.len()).unwrap_or(0);
            assert_eq!(len, 0, "TRUNCATE 后 WAL 必须为空或已删除");
            // 幂等：重复 init 不降级，也不重复迁移。
            init_schema(&conn).expect("重复建表");
            assert_eq!(schema_version(&conn).unwrap(), SCHEMA_VERSION);
        }
        let conn = open(&path).expect("重开临时库");
        assert_eq!(get_book(&conn, "b1").unwrap().unwrap().current_page, 3);
        drop(conn);
        cleanup_db_files(&path);
    }

    #[test]
    fn quick_check_accepts_a_valid_database() {
        let conn = mem();
        assert!(quick_check(&conn).is_ok());
    }

    #[test]
    fn busy_timeout_lets_second_writer_wait_instead_of_failing() {
        let path = unique_temp_db("busy");
        {
            let setup = open(&path).expect("打开临时库");
            setup
                .execute_batch("CREATE TABLE busy_probe(id INTEGER PRIMARY KEY, v TEXT);")
                .unwrap();
        }
        let writer = open(&path).expect("打开持锁连接");
        writer
            .execute_batch("BEGIN IMMEDIATE; INSERT INTO busy_probe(v) VALUES('first');")
            .unwrap();

        let waiter_path = path.clone();
        let waiter = std::thread::spawn(move || {
            let conn = open(&waiter_path).expect("打开等待连接");
            let started = std::time::Instant::now();
            conn.execute("INSERT INTO busy_probe(v) VALUES('second')", [])
                .expect("busy_timeout 内应等待成功，而不是 database is locked");
            started.elapsed()
        });

        // 持锁 200ms，逼迫第二个连接进入 busy_timeout 等待。
        std::thread::sleep(Duration::from_millis(200));
        writer.execute_batch("COMMIT;").unwrap();
        let waited = waiter.join().expect("等待线程不应 panic");
        assert!(
            waited >= Duration::from_millis(100),
            "第二个写入应真实等待持锁事务，而非立即失败：{waited:?}"
        );
        let count: i64 = writer
            .query_row("SELECT COUNT(*) FROM busy_probe", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2, "两个连接的写入都必须落盘");
        drop(writer);
        cleanup_db_files(&path);
    }

    #[test]
    fn soft_remove_then_reimport_restores_progress() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "第一卷", 30).unwrap();
        set_progress(&conn, "b1", 12, None).unwrap();

        // 移除：列表不再显示，进度记录仍在。
        assert_eq!(soft_remove_books(&conn, &["b1".into()]).unwrap(), 1);
        assert!(list_books(&conn, None).unwrap().is_empty());
        assert_eq!(get_book(&conn, "b1").unwrap().unwrap().current_page, 12);

        // 重导入（同路径）：恢复且续读进度原样保留。
        upsert_book(&conn, "b1", "p/b1", "第一卷", 30).unwrap();
        let b = get_book(&conn, "b1").unwrap().unwrap();
        assert_eq!(b.current_page, 12);
        assert_eq!(list_books(&conn, None).unwrap().len(), 1);
    }

    #[test]
    fn reimport_shorter_local_book_clamps_progress_atomically_without_changing_history() {
        let conn = mem();
        upsert_book(&conn, "short", "p/book", "Book", 10).unwrap();
        set_progress(&conn, "short", 8, Some(0.75)).unwrap();
        let before = get_book(&conn, "short").unwrap().unwrap();
        let history = reading_log_days(&conn, Some("short"), 3650).unwrap();
        upsert_book(&conn, "short", "p/book", "Book", 2).unwrap();
        let after = get_book(&conn, "short").unwrap().unwrap();
        assert_eq!(after.current_page, 1);
        assert_eq!(after.scroll_pct, -1.0);
        assert_eq!(after.progress_rev, before.progress_rev + 1);
        assert_eq!(
            reading_log_days(&conn, Some("short"), 3650).unwrap(),
            history
        );
        assert!(matches!(
            set_progress_cas(&conn, "short", 0, None, before.progress_rev).unwrap(),
            ProgressOutcome::Conflict {
                current_page: 1,
                ..
            }
        ));
        upsert_book(&conn, "short", "p/book", "Book", 2).unwrap();
        assert_eq!(
            get_book(&conn, "short").unwrap().unwrap().progress_rev,
            after.progress_rev
        );
        upsert_book(&conn, "short", "p/book", "Book", 0).unwrap();
        let unknown = get_book(&conn, "short").unwrap().unwrap();
        assert_eq!(
            (unknown.current_page, unknown.progress_rev),
            (1, after.progress_rev)
        );
    }

    #[test]
    fn hard_delete_cascades_all_records() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "第一卷", 30).unwrap();
        set_progress(&conn, "b1", 5, None).unwrap();
        // 别的书不受影响。
        upsert_book(&conn, "b2", "p/b2", "第二卷", 10).unwrap();

        let n = hard_delete_books(&conn, &["b1".into()]).unwrap();
        assert_eq!(n, 1);
        assert!(get_book(&conn, "b1").unwrap().is_none());
        assert!(list_books(&conn, None)
            .unwrap()
            .iter()
            .all(|b| b.id == "b2"));
        // 阅读进度记录级联清理。
        assert_eq!(reading_log_days(&conn, Some("b1"), 7).unwrap().len(), 0);
    }

    #[test]
    fn reading_log_migration_preserves_history() {
        // 模拟旧版库:老形状 reading_log + 历史,init_schema 应迁移且数据保全。
        let older = test_day(2);
        let newer = test_day(1);
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE reading_log(date TEXT PRIMARY KEY, pages INTEGER NOT NULL DEFAULT 0);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reading_log(date, pages) VALUES (?1, 12), (?2, 30)",
            params![older, newer],
        )
        .unwrap();
        init_schema(&conn).unwrap();
        // 全局视图聚合旧史。
        let days = reading_log_days(&conn, None, 30).unwrap();
        assert_eq!(days, vec![(older, 12), (newer, 30)]);
        // 旧史无按书归属,按书视图为空。
        assert!(reading_log_days(&conn, Some("b1"), 30).unwrap().is_empty());
        // 堆叠趋势排除全局旧史。
        assert!(reading_by_book(&conn, 30).unwrap().is_empty());
    }

    #[test]
    fn reading_log_migration_recovers_legacy_after_crash() {
        // 模拟上次崩在 rename 之后：只剩 reading_log_legacy，没有新表。
        let day = test_day(1);
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE reading_log_legacy(
                 date TEXT PRIMARY KEY, pages INTEGER NOT NULL DEFAULT 0
             );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reading_log_legacy(date, pages) VALUES (?1, 7)",
            params![day],
        )
        .unwrap();
        init_schema(&conn).unwrap();
        assert_eq!(reading_log_days(&conn, None, 30).unwrap(), vec![(day, 7)]);
        assert!(!table_exists(&conn, "reading_log_legacy").unwrap());
    }

    #[test]
    fn reading_log_foreign_key_migration_backfills_and_drops_orphans() {
        let global_day = test_day(3);
        let book_day = test_day(2);
        let ghost_day = test_day(1);
        let later_day = test_day(0);
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "第一卷", 10).unwrap();
        // 回退成 0.17.0 之前的 reading_log 形态，模拟待迁移旧库。
        conn.execute_batch(
            "DROP INDEX idx_reading_log_book_date;
             ALTER TABLE reading_log RENAME TO reading_log_before_fk;
             CREATE TABLE reading_log(
                 date TEXT NOT NULL,
                 book_id TEXT NOT NULL DEFAULT '',
                 pages INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY(date, book_id)
             );
             DROP TABLE reading_log_before_fk;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO reading_log(date, book_id, pages) VALUES
                 (?1, '', 12),
                 (?2, 'b1', 5),
                 (?3, 'ghost', 3)",
            params![global_day.as_str(), book_day.as_str(), ghost_day.as_str()],
        )
        .unwrap();

        init_schema(&conn).unwrap();

        // 全局旧史迁为 NULL；孤儿 ghost 被丢弃；真实书保留。
        let global: Option<String> = conn
            .query_row(
                "SELECT book_id FROM reading_log WHERE date=?1",
                [global_day.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert!(global.is_none(), "book_id='' 必须迁移为 NULL");
        let orphan: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM reading_log WHERE book_id='ghost'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphan, 0, "不存在的 book_id 必须按孤儿清理");
        assert_eq!(
            reading_log_days(&conn, Some("b1"), 30).unwrap(),
            vec![(book_day.clone(), 5)]
        );

        // 可空外键真实生效：未知 book_id 写入被拒绝。
        assert!(conn
            .execute(
                "INSERT INTO reading_log(date, book_id, pages) VALUES (?1, 'ghost', 1)",
                [later_day.as_str()],
            )
            .is_err());
        // 表达式唯一索引覆盖全局 NULL 行（SQLite 普通唯一索引不会约束 NULL）。
        assert!(conn
            .execute(
                "INSERT INTO reading_log(date, book_id, pages) VALUES (?1, NULL, 1)",
                [global_day.as_str()],
            )
            .is_err());
        assert!(conn
            .execute(
                "INSERT INTO reading_log(date, book_id, pages) VALUES (?1, 'b1', 1)",
                [book_day.as_str()],
            )
            .is_err());
    }

    #[test]
    fn set_progress_rolls_back_when_reading_log_write_fails() {
        let conn = mem();
        // 不存在的书：books 更新命中 0 行，reading_log 插入被外键拒绝；
        // 整个事务必须回滚，不能留下孤儿阅读记录。
        assert!(set_progress(&conn, "missing", 5, None).is_err());
        assert_eq!(today_pages(&conn).unwrap(), 0);
        assert!(reading_log_days(&conn, Some("missing"), 7)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn reading_log_per_book_accounting() {
        let conn = mem();
        for id in ["b1", "b2"] {
            conn.execute(
                "INSERT INTO books(id, path, title) VALUES (?1, ?2, ?3)",
                params![id, format!("p/{id}"), id],
            )
            .unwrap();
        }
        set_progress(&conn, "b1", 5, None).unwrap();
        set_progress(&conn, "b1", 9, None).unwrap(); // b1 再 +4
        set_progress(&conn, "b2", 3, None).unwrap();
        set_progress(&conn, "b1", 2, None).unwrap(); // 回翻不计
        assert_eq!(today_pages(&conn).unwrap(), 12);
        assert_eq!(
            reading_log_days(&conn, Some("b1"), 1).unwrap(),
            vec![(today_str(), 9)]
        );
        assert_eq!(heatmap(&conn, 7).unwrap(), vec![(today_str(), 12)]);
        let by_book = reading_by_book(&conn, 7).unwrap();
        assert_eq!(by_book.len(), 2, "逐日逐书:两条(b1/b2),无全局行");
    }

    #[test]
    fn online_columns_migrate_and_roundtrip() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE books(
                id TEXT PRIMARY KEY, path TEXT NOT NULL UNIQUE, title TEXT NOT NULL,
                page_count INTEGER NOT NULL DEFAULT 0, current_page INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL DEFAULT ''
            );
            INSERT INTO books(id,path,title,page_count,current_page) VALUES('b1','p/b1','旧书',10,2);",
        )
        .unwrap();
        init_schema(&conn).unwrap();
        let old = get_book(&conn, "b1").unwrap().unwrap();
        assert_eq!(old.source_type, "local");
        assert_eq!(old.meta_json, "{}");

        let meta =
            r#"{"schema":1,"manifestHash":"h","fetchedAt":"t","pages":[{"url":"http://x/1.jpg"}]}"#;
        upsert_online_book(
            &conn,
            "o1",
            "http://x/list.json",
            "在线",
            3,
            "generic_manga",
            meta,
        )
        .unwrap();
        let row = get_book(&conn, "o1").unwrap().unwrap();
        assert_eq!(row.source_type, "generic_manga");
        assert_eq!(row.meta_json, meta);
        assert_eq!(row.page_count, 3);
    }

    #[test]
    fn online_upsert_restores_and_clamps_progress() {
        let conn = mem();
        upsert_online_book(&conn, "o1", "http://x/a", "A", 5, "generic_manga", "{}").unwrap();
        set_progress(&conn, "o1", 4, None).unwrap();
        soft_remove_books(&conn, &["o1".into()]).unwrap();
        upsert_online_book(&conn, "o1", "http://x/a", "A2", 2, "generic_manga", "{}").unwrap();
        let row = get_book(&conn, "o1").unwrap().unwrap();
        assert_eq!(row.title, "A2");
        assert_eq!(row.page_count, 2);
        assert_eq!(row.current_page, 1);
        assert_eq!(row.source_type, "generic_manga");
        assert!(list_books(&conn, None)
            .unwrap()
            .iter()
            .any(|b| b.id == "o1"));
    }

    #[test]
    fn online_upsert_unknown_page_count_preserves_progress_and_revision() {
        let conn = mem();
        upsert_online_book(&conn, "o1", "http://x/a", "A", 5, "generic_manga", "{}").unwrap();
        set_progress(&conn, "o1", 4, Some(0.5)).unwrap();
        let before: (i64, i64, String) = conn
            .query_row(
                "SELECT current_page, progress_rev, updated_at FROM books WHERE id='o1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        upsert_online_book(&conn, "o1", "http://x/a", "A", 0, "generic_manga", "{}").unwrap();
        let after: (i64, i64, String) = conn
            .query_row(
                "SELECT current_page, progress_rev, updated_at FROM books WHERE id='o1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(before, after);
    }

    fn online_meta(pages: &[(Option<u32>, Option<u32>)]) -> String {
        let pages: Vec<serde_json::Value> = pages
            .iter()
            .enumerate()
            .map(|(index, (width, height))| {
                let mut page = serde_json::json!({
                    "url": format!("https://example.com/{}.jpg", index + 1)
                });
                if let Some(width) = width {
                    page["width"] = serde_json::json!(width);
                }
                if let Some(height) = height {
                    page["height"] = serde_json::json!(height);
                }
                page
            })
            .collect();
        serde_json::json!({
            "schema": 1,
            "manifestHash": "h",
            "fetchedAt": "t",
            "pages": pages,
            "seriesId": "s1",
            "chapterIndex": 2,
            "filtered": [{"url": "https://example.com/ad.gif", "reason": "size"}]
        })
        .to_string()
    }

    fn parsed(meta_json: &str) -> serde_json::Value {
        serde_json::from_str(meta_json).unwrap()
    }

    #[test]
    fn merge_page_dimensions_fills_missing_and_preserves_everything_else() {
        let meta = online_meta(&[(None, None), (Some(10), Some(20))]);
        let merged = merge_page_dimensions(&meta, 0, 800, 12000).expect("filled");
        let value = parsed(&merged);
        assert_eq!(value["pages"][0]["width"], 800);
        assert_eq!(value["pages"][0]["height"], 12000);
        // 其它页与系列/过滤元数据原样保留。
        assert_eq!(value["pages"][1]["width"], 10);
        assert_eq!(value["pages"][1]["height"], 20);
        assert_eq!(value["seriesId"], "s1");
        assert_eq!(value["chapterIndex"], 2);
        assert_eq!(value["filtered"][0]["reason"], "size");
        assert_eq!(value["pages"][0]["url"], "https://example.com/1.jpg");
    }

    #[test]
    fn merge_page_dimensions_rejects_noops_and_invalid_input() {
        let meta = online_meta(&[(Some(800), Some(12000)), (None, None)]);
        assert!(
            merge_page_dimensions(&meta, 0, 800, 12000).is_none(),
            "same dims must not rewrite meta_json"
        );
        assert!(
            merge_page_dimensions(&meta, 9, 800, 12000).is_none(),
            "out-of-range index is a no-op"
        );
        assert!(
            merge_page_dimensions(&meta, 1, 0, 12000).is_none(),
            "zero width is not a real dimension"
        );
        assert!(
            merge_page_dimensions(&meta, 1, 800, 0).is_none(),
            "zero height is not a real dimension"
        );
        assert!(merge_page_dimensions("not json", 0, 800, 12000).is_none());
        assert!(merge_page_dimensions("{}", 0, 800, 12000).is_none());
    }

    #[test]
    fn update_online_page_dimensions_only_touches_meta_json() {
        let conn = mem();
        let meta = online_meta(&[(None, None), (Some(10), Some(20))]);
        upsert_online_book(
            &conn,
            "o1",
            "https://example.com/a",
            "A",
            2,
            "generic_manga",
            &meta,
        )
        .unwrap();
        set_progress(&conn, "o1", 1, Some(0.5)).unwrap();
        conn.execute(
            "UPDATE books SET last_opened_at='2026-01-02 03:04:05' WHERE id='o1'",
            [],
        )
        .unwrap();
        let before = get_book(&conn, "o1").unwrap().unwrap();

        let merged = update_online_page_dimensions(&conn, "o1", 0, 800, 12000)
            .unwrap()
            .expect("dimensions merged");
        assert_eq!(parsed(&merged)["pages"][0]["width"], 800);

        let after = get_book(&conn, "o1").unwrap().unwrap();
        assert_eq!(after.meta_json, merged);
        // 只改 meta_json：身份列、进度列、页数与时间戳全部保持。
        assert_eq!(after.last_opened_at, before.last_opened_at);
        assert_eq!(after.updated_at, before.updated_at);
        assert_eq!(after.progress_rev, before.progress_rev);
        assert_eq!(after.current_page, before.current_page);
        assert_eq!(after.scroll_pct.to_bits(), before.scroll_pct.to_bits());
        assert_eq!(after.page_count, before.page_count);
        assert_eq!(after.path, before.path);
        assert_eq!(after.title, before.title);
        assert_eq!(after.source_type, before.source_type);

        // 相同尺寸再写一次是无变化（不产生新的 meta_json）。
        assert_eq!(
            update_online_page_dimensions(&conn, "o1", 0, 800, 12000).unwrap(),
            None
        );
    }

    #[test]
    fn update_online_page_dimensions_skips_local_and_unknown_books() {
        let conn = mem();
        let meta = online_meta(&[(None, None)]);
        upsert_book(&conn, "local1", "p/local1", "Local", 1).unwrap();
        upsert_online_book(
            &conn,
            "o1",
            "https://example.com/a",
            "A",
            1,
            "generic_manga",
            &meta,
        )
        .unwrap();

        assert_eq!(
            update_online_page_dimensions(&conn, "local1", 0, 800, 12000).unwrap(),
            None
        );
        assert_eq!(
            get_book(&conn, "local1").unwrap().unwrap().meta_json,
            "{}",
            "local books must not have meta_json rewritten"
        );
        assert_eq!(
            update_online_page_dimensions(&conn, "missing", 0, 800, 12000).unwrap(),
            None
        );
    }

    #[test]
    fn online_cache_clear_candidates_respect_progress_and_inactivity() {
        let conn = mem();
        let cutoff = (Local::now() - chrono::Duration::days(30))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        let old = (Local::now() - chrono::Duration::days(40))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        let recent = (Local::now() - chrono::Duration::days(5))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        let insert = |id: &str,
                      source: &str,
                      pages: i64,
                      current: i64,
                      updated: &str,
                      opened: &str,
                      removed: i64| {
            conn.execute(
                "INSERT INTO books(id, path, title, page_count, current_page, updated_at,
                                   last_opened_at, source_type, removed)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    id,
                    format!("http://x/{id}"),
                    id,
                    pages,
                    current,
                    updated,
                    opened,
                    source,
                    removed
                ],
            )
            .unwrap();
        };
        // 已完成：即使刚打开也清理。
        insert("finished", "generic_manga", 10, 9, &recent, &recent, 0);
        // 超过 30 天未打开：保留未读完也可能清理。
        insert("stale", "generic_manga", 10, 2, &old, &old, 0);
        // 未读完且 30 天内打开：必须保留。
        insert("in-progress", "generic_manga", 10, 2, &recent, &recent, 0);
        // 本地书永不参与，即便已完成且很久没打开。
        insert("local-done", "local", 10, 9, &old, &old, 0);
        // 从未打开：以 updated_at 判定，旧的导入书可清理。
        insert("never-opened-old", "generic_manga", 10, 0, &old, "", 0);
        // 从未打开且最近导入：必须保留。
        insert("never-opened-new", "generic_manga", 10, 0, &recent, "", 0);
        // 软删书不参与。
        insert("removed-done", "generic_manga", 10, 9, &old, &old, 1);

        let keep = online_cache_clear_candidates(&conn, true, &cutoff).unwrap();
        assert_eq!(
            keep,
            vec!["finished", "never-opened-old", "stale"],
            "只清理已完成 / 超期未活动的在线书"
        );

        let all = online_cache_clear_candidates(&conn, false, &cutoff).unwrap();
        assert_eq!(
            all,
            vec![
                "finished",
                "in-progress",
                "never-opened-new",
                "never-opened-old",
                "stale"
            ],
            "显式全量清理覆盖全部未删除在线书，但排除本地书与软删书"
        );
    }

    #[test]
    fn clear_filter_learning_rolls_back_when_a_delete_fails() {
        let conn = mem();
        conn.execute_batch("INSERT INTO online_filter_rules(id, host, action, source, pattern_json, reason, created_at, hits) VALUES ('r', 'example.com', 'block', 'user', '{}', '', '', 0);
            CREATE TRIGGER reject_profile_delete BEFORE DELETE ON online_filter_profiles BEGIN SELECT RAISE(ABORT, 'injected'); END;
            INSERT INTO online_filter_profiles(host, uses, updated_at) VALUES ('example.com', 0, '');").unwrap();
        assert!(clear_filter_learning(&conn).is_err());
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM online_filter_rules", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn filter_profiles_rules_and_events_roundtrip() {
        let conn = mem();
        let profile = SiteProfile {
            host: "example.com".into(),
            main_selector: Some(".reader".into()),
            cdn_pattern: Some("https://example.com/ch#/#.jpg".into()),
            width_min: Some(700),
            width_max: Some(1000),
            aspect_max: Some(2.8),
            uses: 2,
            updated_at: "2026-10-23 10:00:00".into(),
        };
        upsert_filter_profile(&conn, &profile).unwrap();
        let loaded = get_filter_profile(&conn, "example.com").unwrap().unwrap();
        assert_eq!(loaded, profile);
        assert_eq!(list_filter_profiles(&conn).unwrap().len(), 1);

        let rule = FilterRule {
            id: "r1".into(),
            host: "example.com".into(),
            action: FilterAction::Block,
            source: RuleSource::User,
            pattern: RulePattern::UrlTemplate {
                template: "https://example.com/extras/#.png".into(),
            },
            reason: "user".into(),
            created_at: "2026-10-23 10:00:00".into(),
            hits: 0,
        };
        upsert_filter_rule(&conn, &rule).unwrap();
        assert_eq!(rules_for_host(&conn, "example.com").unwrap(), vec![rule]);

        record_filter_event(
            &conn,
            "example.com",
            "book",
            "https://example.com/extras/1.png",
            "blocked",
            "user",
            Some(800),
            Some(1200),
            None,
        )
        .unwrap();
        // 唯一索引：同一本书/URL/动作只计一次。
        record_filter_event(
            &conn,
            "example.com",
            "book",
            "https://example.com/extras/1.png",
            "blocked",
            "user",
            Some(800),
            Some(1200),
            None,
        )
        .unwrap();
        record_filter_event(
            &conn,
            "example.com",
            "book",
            "https://example.com/extras/1.png",
            "restored",
            "user",
            Some(800),
            Some(1200),
            None,
        )
        .unwrap();
        let stats = filter_stats(&conn).unwrap();
        assert_eq!(stats.site_profiles, 1);
        assert_eq!(stats.rules, 1);
        assert_eq!(stats.blocked_total, 1);
        assert_eq!(stats.restored_total, 1);
        assert!(stats.last_updated.is_some());

        clear_filter_learning(&conn).unwrap();
        let stats = filter_stats(&conn).unwrap();
        assert_eq!(stats.site_profiles, 0);
        assert_eq!(stats.rules, 0);
        assert_eq!(stats.blocked_total, 0);
    }

    // ---------- 无损重定位 ----------

    #[test]
    fn relocate_book_moves_id_and_keeps_progress_and_history() {
        let conn = mem();
        upsert_book(&conn, "old", "p/old", "第一卷", 30).unwrap();
        set_progress(&conn, "old", 15, Some(0.5)).unwrap();
        let history = reading_log_days(&conn, Some("old"), 7).unwrap();
        assert_eq!(history, vec![(today_str(), 15)]);

        let row = relocate_book(&conn, "old", "new", "q/新书.cbz", "新书", 30).unwrap();
        assert_eq!(row.id, "new");
        assert_eq!(row.path, "q/新书.cbz");
        assert_eq!(row.title, "新书");
        assert_eq!(row.current_page, 15, "重定位不得丢阅读进度");
        assert_eq!(row.scroll_pct, 0.5, "条漫滚动偏移同样保留");
        assert_eq!(row.source_type, "local");
        assert!(get_book(&conn, "old").unwrap().is_none(), "旧 id 必须消失");
        assert_eq!(
            reading_log_days(&conn, Some("new"), 7).unwrap(),
            history,
            "阅读历史必须随书迁移"
        );
        assert!(
            reading_log_days(&conn, Some("old"), 7).unwrap().is_empty(),
            "旧 id 的历史不得残留"
        );
    }

    #[test]
    fn relocate_book_merges_history_and_clamps_progress() {
        let conn = mem();
        upsert_book(&conn, "old", "p/old", "旧", 30).unwrap();
        set_progress(&conn, "old", 15, None).unwrap();
        // 目标 id 同日已有 3 页（测试仅在 FK 关闭时造这条“未来书”记录）：
        // 迁移会先更新 books id，再合并 reading_log，随后 FK 重新成立。
        conn.execute("PRAGMA foreign_keys=OFF", []).unwrap();
        conn.execute(
            "INSERT INTO reading_log(date, book_id, pages) VALUES (?1, 'new', 3)",
            params![today_str()],
        )
        .unwrap();
        conn.execute("PRAGMA foreign_keys=ON", []).unwrap();

        let row = relocate_book(&conn, "old", "new", "p/new", "新", 5).unwrap();
        assert_eq!(row.page_count, 5);
        assert_eq!(row.current_page, 4, "页数缩小时 current_page 必须被钳制");
        assert_eq!(
            reading_log_days(&conn, Some("new"), 7).unwrap(),
            vec![(today_str(), 18)],
            "同日冲突应合并为 SUM(existing, migrated)"
        );
        assert!(reading_log_days(&conn, Some("old"), 7).unwrap().is_empty());
    }

    #[test]
    fn relocate_book_rejects_unknown_id() {
        let conn = mem();
        assert!(relocate_book(&conn, "missing", "x", "p/x", "X", 3).is_err());
        // 失败事务不得留下半迁移的新行。
        assert!(get_book(&conn, "x").unwrap().is_none());
    }

    // ---------- 21-1：收藏 / 标签 / schema v4 ----------

    #[test]
    fn schema_v3_database_migrates_to_v4_without_data_loss() {
        let conn = Connection::open_in_memory().unwrap();
        configure(&conn).unwrap();
        conn.execute_batch(
            "CREATE TABLE books(
                id TEXT PRIMARY KEY, path TEXT NOT NULL UNIQUE, title TEXT NOT NULL,
                page_count INTEGER NOT NULL DEFAULT 0,
                current_page INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL DEFAULT '',
                removed INTEGER NOT NULL DEFAULT 0,
                scroll_pct REAL NOT NULL DEFAULT -1,
                source_type TEXT NOT NULL DEFAULT 'local',
                meta_json TEXT NOT NULL DEFAULT '{}',
                format TEXT NOT NULL DEFAULT 'image',
                last_opened_at TEXT NOT NULL DEFAULT '',
                progress_rev INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE reading_log(
                date TEXT NOT NULL,
                book_id TEXT REFERENCES books(id) ON DELETE CASCADE,
                pages INTEGER NOT NULL DEFAULT 0
            );
            CREATE UNIQUE INDEX idx_reading_log_book_date
                ON reading_log(date, COALESCE(book_id, ''));
            CREATE TABLE settings(k TEXT PRIMARY KEY, v TEXT NOT NULL DEFAULT '');
            INSERT INTO books(id, path, title, page_count, current_page)
                VALUES('b1', 'C:/lib/v3.cbz', 'V3 Book', 12, 4);
            INSERT INTO reading_log(date, book_id, pages) VALUES('2026-11-01', 'b1', 4);
            PRAGMA user_version = 3;",
        )
        .unwrap();

        init_schema(&conn).expect("v3 -> v4");
        assert_eq!(schema_version(&conn).unwrap(), SCHEMA_VERSION);
        assert_eq!(schema_version(&conn).unwrap(), 4);
        let favorite: i64 = conn
            .query_row("SELECT is_favorite FROM books WHERE id='b1'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(favorite, 0, "老行必须回落为未收藏");
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM books", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1,
            "迁移不得丢书"
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM reading_log", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1,
            "迁移不得丢阅读历史"
        );
        assert!(table_exists(&conn, "tags").unwrap());
        assert!(table_exists(&conn, "book_tags").unwrap());
        let index_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type='index' AND name IN ('idx_books_favorite', 'idx_book_tags_tag')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(index_count, 2, "收藏联合索引与标签反查索引必须存在");
        assert!(!get_book(&conn, "b1").unwrap().unwrap().is_favorite);
    }

    #[test]
    fn favorites_and_tags_roundtrip_filters_and_counts() {
        let conn = mem();
        upsert_book(&conn, "b1", "C:/lib/one.cbz", "One", 10).unwrap();
        upsert_book(&conn, "b2", "C:/lib/two.cbz", "Two", 10).unwrap();

        set_book_favorite(&conn, "b1", true).unwrap();
        assert!(get_book(&conn, "b1").unwrap().unwrap().is_favorite);
        assert!(!get_book(&conn, "b2").unwrap().unwrap().is_favorite);

        let reading = create_tag(&conn, "  Reading  ", Some("#aabbcc")).unwrap();
        assert_eq!(reading.name, "Reading", "标签名必须 trim");
        assert_eq!(reading.color, "#AABBCC", "颜色统一存大写");
        assert_eq!(reading.book_count, 0);
        let classic = create_tag(&conn, "Classic", None).unwrap();
        assert_eq!(classic.color, "");

        set_book_tags(&conn, "b1", &[reading.id, classic.id, classic.id]).unwrap();
        let map = tags_for_books(&conn, &["b1".to_string(), "b2".to_string()]).unwrap();
        assert_eq!(map.get("b1").map(Vec::len), Some(2), "重复 tagId 必须去重");
        assert!(!map.contains_key("b2"), "无标签书不进入映射");

        let tags = list_tags(&conn).unwrap();
        let reading_row = tags.iter().find(|tag| tag.id == reading.id).unwrap();
        assert_eq!(reading_row.book_count, 1, "未软删书计数");

        let favorite_page = list_books_page_desktop(
            &conn,
            &DesktopBooksQuery {
                query: None,
                cursor_timestamp: None,
                cursor_id: None,
                cursor_favorite: None,
                limit: 10,
                favorite_only: true,
                tag_id: None,
                sort: BooksSort::RecentOpened,
            },
        )
        .unwrap();
        assert_eq!(
            favorite_page
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            vec!["b1"],
            "仅看收藏必须只返回收藏书"
        );

        let tag_page = list_books_page_desktop(
            &conn,
            &DesktopBooksQuery {
                query: None,
                cursor_timestamp: None,
                cursor_id: None,
                cursor_favorite: None,
                limit: 10,
                favorite_only: false,
                tag_id: Some(classic.id),
                sort: BooksSort::FavoritesFirst,
            },
        )
        .unwrap();
        assert_eq!(
            tag_page
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            vec!["b1"],
            "标签筛选必须只返回关联书"
        );

        assert_eq!(
            batch_add_tag(&conn, &["b2".to_string()], reading.id).unwrap(),
            1
        );
        assert_eq!(
            batch_add_tag(&conn, &["b2".to_string()], reading.id).unwrap(),
            0
        );
        assert_eq!(
            list_tags(&conn)
                .unwrap()
                .into_iter()
                .find(|tag| tag.id == reading.id)
                .unwrap()
                .book_count,
            2
        );
        assert_eq!(
            batch_remove_tag(&conn, &["b1".to_string()], reading.id).unwrap(),
            1
        );
        delete_tag(&conn, classic.id).unwrap();
        let remaining = tags_for_books(&conn, &["b1".to_string()]).unwrap();
        assert!(!remaining.contains_key("b1"), "删除标签必须级联清关联");
    }

    #[test]
    fn tag_validation_returns_stable_error_codes() {
        let conn = mem();
        create_tag(&conn, "Reading", None).unwrap();
        let duplicate = create_tag(&conn, "  reading  ", None).unwrap_err();
        assert!(
            duplicate.to_string().contains("tag-already-exists"),
            "重名必须返回稳定码：{duplicate}"
        );
        for invalid in ["", "   ", &"x".repeat(33)] {
            let error = create_tag(&conn, invalid, None).unwrap_err();
            assert!(
                error.to_string().contains("tag-invalid-name"),
                "越界标签名必须返回 tag-invalid-name：{error}"
            );
        }
        let bad_color = create_tag(&conn, "Blue", Some("blue")).unwrap_err();
        assert!(
            bad_color.to_string().contains("tag-invalid-color"),
            "非法颜色必须被拒绝：{bad_color}"
        );
        create_tag(&conn, "Other", None).unwrap();
        let renamed = rename_tag(&conn, 1, "Favorites", Some("#38A8F8")).unwrap();
        assert_eq!(renamed.name, "Favorites");
        assert_eq!(renamed.color, "#38A8F8");
        let conflict = rename_tag(&conn, 1, "other", None).unwrap_err();
        assert!(conflict.to_string().contains("tag-already-exists"));
        let missing = delete_tag(&conn, 9999).unwrap_err();
        assert!(missing.to_string().contains("tag-not-found"));
    }

    #[test]
    fn relocate_book_preserves_favorite_and_tags() {
        let conn = mem();
        upsert_book(&conn, "old", "C:/lib/old.cbz", "Old", 30).unwrap();
        set_book_favorite(&conn, "old", true).unwrap();
        let one = create_tag(&conn, "One", None).unwrap();
        let two = create_tag(&conn, "Two", Some("#FDE68A")).unwrap();
        set_book_tags(&conn, "old", &[one.id, two.id]).unwrap();

        let row = relocate_book(&conn, "old", "new", "C:/lib/new.cbz", "New", 30).unwrap();
        assert!(row.is_favorite, "重定位后收藏必须保留");
        let tags = tags_for_books(&conn, &["new".to_string()]).unwrap();
        assert_eq!(
            tags.get("new").map(|list| list.len()),
            Some(2),
            "重定位后全部标签必须保留"
        );
        assert!(tags_for_books(&conn, &["old".to_string()])
            .unwrap()
            .is_empty());
        assert_eq!(
            list_tags(&conn)
                .unwrap()
                .iter()
                .find(|tag| tag.id == one.id)
                .unwrap()
                .book_count,
            1,
            "标签计数不得因重定位重复"
        );
    }

    #[test]
    fn favorites_first_cursor_pagination_has_no_gaps_or_duplicates() {
        let conn = mem();
        let id = |n: u8| format!("{:064x}", n);
        for (n, favorite, opened) in [
            (1u8, true, "2026-11-03 12:00:00"),
            (2, true, "2026-11-03 11:00:00"),
            (3, false, "2026-11-03 13:00:00"),
            (4, false, "2026-11-03 10:00:00"),
            (5, true, ""),
        ] {
            upsert_book(
                &conn,
                &id(n),
                &format!("C:/lib/{n}.cbz"),
                &format!("B{n}"),
                5,
            )
            .unwrap();
            conn.execute(
                "UPDATE books SET is_favorite=?2, last_opened_at=?3 WHERE id=?1",
                params![id(n), if favorite { 1i64 } else { 0 }, opened],
            )
            .unwrap();
        }
        let mut cursor: Option<(String, String, bool)> = None;
        let mut seen = Vec::new();
        loop {
            let query = DesktopBooksQuery {
                query: None,
                cursor_timestamp: cursor.as_ref().map(|value| value.0.as_str()),
                cursor_id: cursor.as_ref().map(|value| value.1.as_str()),
                cursor_favorite: cursor.as_ref().map(|value| value.2),
                limit: 2,
                favorite_only: false,
                tag_id: None,
                sort: BooksSort::FavoritesFirst,
            };
            let mut rows = list_books_page_desktop(&conn, &query).unwrap();
            let has_more = rows.len() > 2;
            rows.truncate(2);
            seen.extend(rows.iter().map(|row| row.id.clone()));
            if !has_more {
                break;
            }
            cursor = rows
                .last()
                .map(|row| (row.last_opened_at.clone(), row.id.clone(), row.is_favorite));
            assert!(cursor.is_some());
        }
        assert_eq!(
            seen,
            vec![id(1), id(2), id(5), id(3), id(4)],
            "收藏组按最近打开在前，非收藏组随后；翻页必须无重无漏"
        );
    }

    /// 页数未知（`page_count == 0`）时重定位**不得**清零页数与阅读进度。
    ///
    /// PDF 重定位恒传 `page_count = 0`（后端不解析 PDF 页数），
    /// 旧实现无条件写 `MIN(current_page, MAX(0-1,0))` = 0，
    /// 等于一次「文件搬家」就毁掉 PDF 的阅读位置（AGENTS.md §5）。
    #[test]
    fn relocate_book_keeps_progress_when_page_count_is_unknown() {
        let conn = mem();
        // Some(format) 分支：PDF 重定位。
        upsert_book_with_format(&conn, "old", "p/old.pdf", "旧 PDF", 42, BOOK_FORMAT_PDF).unwrap();
        set_progress(&conn, "old", 37, None).unwrap();

        let row = relocate_book_with_format(
            &conn,
            "old",
            "new",
            "q/新书.pdf",
            "新书",
            0,
            BOOK_FORMAT_PDF,
        )
        .unwrap();
        assert_eq!(row.page_count, 42, "页数未知时不得把 page_count 清零");
        assert_eq!(row.current_page, 37, "页数未知时不得把阅读进度清零");
        assert_eq!(row.format, BOOK_FORMAT_PDF);

        // None 分支：普通书重定位（页数同样未知）也必须保留进度。
        upsert_book(&conn, "b1", "p/b1", "普通书", 30).unwrap();
        set_progress(&conn, "b1", 12, None).unwrap();
        let row = relocate_book(&conn, "b1", "b2", "q/新书.cbz", "新书", 0).unwrap();
        assert_eq!(row.page_count, 30, "页数未知时不得把 page_count 清零");
        assert_eq!(row.current_page, 12, "页数未知时不得把阅读进度清零");
    }

    /// 页数已知时钳制语义保持不变（图片书 37 → 9）。
    #[test]
    fn relocate_book_still_clamps_progress_when_page_count_is_known() {
        let conn = mem();
        upsert_book(&conn, "old", "p/old", "旧书", 42).unwrap();
        set_progress(&conn, "old", 37, None).unwrap();

        let row = relocate_book(&conn, "old", "new", "q/新书.cbz", "新书", 10).unwrap();
        assert_eq!(row.page_count, 10, "页数已知时必须写入新页数");
        assert_eq!(row.current_page, 9, "页数缩小时 current_page 必须被钳制");

        // PDF 分支同样保持钳制语义。
        upsert_book_with_format(&conn, "p1", "p/p1.pdf", "旧 PDF", 42, BOOK_FORMAT_PDF).unwrap();
        set_progress(&conn, "p1", 37, None).unwrap();
        let row =
            relocate_book_with_format(&conn, "p1", "p2", "q/新书.pdf", "新书", 10, BOOK_FORMAT_PDF)
                .unwrap();
        assert_eq!(row.page_count, 10);
        assert_eq!(row.current_page, 9, "页数已知时仍必须钳制到最后一页");
    }

    /* ---------------- 跨版本数据兼容（升级 / 回滚安全性） ---------------- */

    /// 造一个「旧版本留下的」书库文件：books 缺列、reading_log 是 (date) 主键形态、
    /// 没有在线相关表、user_version = 1。
    fn legacy_library_file(path: &Path) {
        let conn = Connection::open(path).expect("创建旧库");
        conn.execute_batch(
            "CREATE TABLE books(
                 id TEXT PRIMARY KEY,
                 path TEXT NOT NULL UNIQUE,
                 title TEXT NOT NULL,
                 page_count INTEGER NOT NULL DEFAULT 0,
                 current_page INTEGER NOT NULL DEFAULT 0,
                 updated_at TEXT NOT NULL DEFAULT ''
             );
             CREATE TABLE reading_log(
                 date TEXT PRIMARY KEY,
                 pages INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE settings(k TEXT PRIMARY KEY, v TEXT NOT NULL DEFAULT '');
             CREATE TABLE app_meta(k TEXT PRIMARY KEY, v TEXT NOT NULL DEFAULT '');
             INSERT INTO books(id, path, title, page_count, current_page, updated_at)
                 VALUES('legacy-1', 'C:/Books/Legacy.cbz', '旧书', 12, 5, '2026-01-01');
             INSERT INTO reading_log(date, pages) VALUES('2026-01-01', 7);
             INSERT INTO settings(k, v) VALUES('theme', 'dark');
             PRAGMA user_version = 1;",
        )
        .expect("写入旧库结构");
    }

    /// 升级路径：旧库文件必须被**无损**升级到当前 schema。
    #[test]
    fn legacy_library_file_migrates_without_data_loss() {
        let path = unique_temp_db("legacy-upgrade");
        legacy_library_file(&path);
        {
            // 生产入口：open（并发加固）+ init_schema（迁移）。
            let conn = open(&path).expect("打开旧库");
            init_schema(&conn).expect("迁移旧库");
            assert_eq!(
                schema_version(&conn).unwrap(),
                SCHEMA_VERSION,
                "迁移后 user_version 必须等于当前 schema 版本"
            );
            let row = get_book(&conn, "legacy-1").unwrap().expect("旧书仍在");
            assert_eq!(row.path, "C:/Books/Legacy.cbz");
            assert_eq!(row.page_count, 12);
            assert_eq!(row.current_page, 5, "阅读进度不得在迁移中丢失");
            let removed: i64 = conn
                .query_row("SELECT removed FROM books WHERE id='legacy-1'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(removed, 0, "新增列必须取默认值");
            assert!((row.scroll_pct - (-1.0)).abs() < f64::EPSILON);
            assert_eq!(row.source_type, "local");
            assert_eq!(row.meta_json, "{}");
            assert_eq!(
                row.format, BOOK_FORMAT_IMAGE,
                "PDF-1 之前的老库必须按 image 处理"
            );
            // 旧 reading_log(date) 必须保留：迁移前没有 book_id 的历史落在
            // NULL 桶里（AGENTS.md §5：可空外键承载迁移前全局旧史）。
            let legacy_history: (Option<String>, i64) = conn
                .query_row(
                    "SELECT book_id, pages FROM reading_log WHERE date='2026-01-01'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(
                legacy_history,
                (None, 7),
                "旧阅读历史必须保留，且 book_id 保持 NULL（全局旧史桶）"
            );
            let global_days = reading_log_days(&conn, None, 3650).unwrap();
            assert!(
                global_days
                    .iter()
                    .any(|(date, pages)| date == "2026-01-01" && *pages == 7),
                "迁移前旧史必须仍能在全局统计里查到：{global_days:?}"
            );
            assert_eq!(
                get_setting(&conn, "theme").unwrap().as_deref(),
                Some("dark")
            );
            assert!(quick_check(&conn).is_ok(), "迁移后必须通过 quick_check");
            // 新增的唯一索引必须生效：(date, COALESCE(book_id,'')) 唯一。
            let dup = conn.execute(
                "INSERT INTO reading_log(date, book_id, pages) VALUES('2026-01-01', NULL, 1)",
                [],
            );
            assert!(dup.is_err(), "迁移后同日重复记录必须被唯一索引拒绝");
        }
        // 再次打开仍然是同一份数据（幂等迁移）。
        let conn = open(&path).expect("重开旧库");
        init_schema(&conn).expect("重复迁移");
        assert_eq!(schema_version(&conn).unwrap(), SCHEMA_VERSION);
        assert!(get_book(&conn, "legacy-1").unwrap().is_some());
        drop(conn);
        cleanup_db_files(&path);
    }

    /// 回滚安全性：库文件来自**更新的版本**时，旧版应用不得降级 schema，
    /// 也不得损坏数据（只读兼容，交由用户升级处理）。
    #[test]
    fn newer_schema_version_is_not_downgraded() {
        let path = unique_temp_db("future-version");
        {
            let conn = open(&path).expect("打开临时库");
            init_schema(&conn).expect("建表");
            upsert_book(&conn, "b1", "p/b1", "第一卷", 10).unwrap();
            conn.pragma_update(None, "user_version", SCHEMA_VERSION + 5)
                .unwrap();
        }
        {
            let conn = open(&path).expect("重开临时库");
            init_schema(&conn).expect("迁移");
            assert_eq!(
                schema_version(&conn).unwrap(),
                SCHEMA_VERSION + 5,
                "不得把更高版本的库降级写回旧 schema 版本"
            );
            assert!(
                get_book(&conn, "b1").unwrap().is_some(),
                "更高版本库里的书不得丢失"
            );
            assert!(quick_check(&conn).is_ok());
        }
        cleanup_db_files(&path);
    }

    /* ---------------- PDF-1：books.format（来源格式） ---------------- */

    /// 旧库（books 表没有 format 列）必须被增量迁移：
    /// 新列存在、旧行取默认值 image、进度与阅读历史一点不动。
    #[test]
    fn legacy_books_without_format_column_is_migrated_and_keeps_progress() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE books(
                id TEXT PRIMARY KEY,
                path TEXT NOT NULL UNIQUE,
                title TEXT NOT NULL,
                page_count INTEGER NOT NULL DEFAULT 0,
                current_page INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL DEFAULT ''
            );
            CREATE TABLE reading_log(
                date TEXT NOT NULL,
                book_id TEXT REFERENCES books(id) ON DELETE CASCADE,
                pages INTEGER NOT NULL DEFAULT 0
            );
            INSERT INTO books(id, path, title, page_count, current_page, updated_at)
                VALUES('legacy-1', 'C:/Books/Legacy.cbz', '旧书', 12, 5, '2026-01-01');
            INSERT INTO reading_log(date, book_id, pages) VALUES('2026-01-01', 'legacy-1', 7);
            PRAGMA user_version = 1;",
        )
        .unwrap();

        init_schema(&conn).expect("迁移旧库");

        // format 列必须被补上。
        let format_columns: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('books') WHERE name='format'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(format_columns, 1, "init_schema 必须为旧库补上 format 列");

        // 旧行按默认值读回，且原有字段一个都不能变。
        let row = get_book(&conn, "legacy-1").unwrap().expect("旧书仍在");
        assert_eq!(row.format, BOOK_FORMAT_IMAGE, "老库一律按 image 处理");
        assert_eq!(row.page_count, 12);
        assert_eq!(row.current_page, 5, "阅读进度不得在迁移中丢失");
        assert!((row.scroll_pct - (-1.0)).abs() < f64::EPSILON);
        assert_eq!(row.source_type, "local");
        assert_eq!(row.meta_json, "{}");
        assert_eq!(
            reading_log_days(&conn, Some("legacy-1"), 3650).unwrap(),
            vec![("2026-01-01".into(), 7)],
            "阅读历史不得受迁移影响"
        );
        assert_eq!(schema_version(&conn).unwrap(), SCHEMA_VERSION);
    }

    /// `upsert_book_with_format` 落库 format；冲突更新保留 format（不降级）。
    #[test]
    fn upsert_book_with_format_persists_format_on_insert_and_conflict() {
        let conn = mem();
        upsert_book_with_format(
            &conn,
            "p1",
            "C:/Books/Comic.pdf",
            "Comic",
            0,
            BOOK_FORMAT_PDF,
        )
        .unwrap();
        assert_eq!(
            get_book(&conn, "p1").unwrap().unwrap().format,
            BOOK_FORMAT_PDF,
            "PDF 书必须落库 format=pdf"
        );

        // 同 id/path 重导入（PDF 导入路径）：format 不得被静默降级成 image。
        upsert_book_with_format(
            &conn,
            "p1",
            "C:/Books/Comic.pdf",
            "Comic 修订",
            0,
            BOOK_FORMAT_PDF,
        )
        .unwrap();
        let row = get_book(&conn, "p1").unwrap().unwrap();
        assert_eq!(row.format, BOOK_FORMAT_PDF);
        assert_eq!(row.title, "Comic 修订");
    }

    /// 普通 `upsert_book` 固定写 image（图片书导入路径的既有语义）。
    #[test]
    fn plain_upsert_book_writes_image_format() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "第一卷", 10).unwrap();
        assert_eq!(
            get_book(&conn, "b1").unwrap().unwrap().format,
            BOOK_FORMAT_IMAGE
        );
        // 覆盖同一 id 时按 upsert_book 的语义写回 image；PDF 导入必须走
        // upsert_book_with_format，否则会被降级。
        upsert_book_with_format(
            &conn,
            "p1",
            "C:/Books/Comic.pdf",
            "Comic",
            0,
            BOOK_FORMAT_PDF,
        )
        .unwrap();
        upsert_book(&conn, "p1", "C:/Books/Comic.pdf", "Comic", 0).unwrap();
        assert_eq!(
            get_book(&conn, "p1").unwrap().unwrap().format,
            BOOK_FORMAT_IMAGE
        );
    }

    /// 列表与单本读取都必须带上 format（SELECT 列序与 row_to_book 一致）。
    #[test]
    fn list_books_exposes_format_column() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "第一卷", 10).unwrap();
        upsert_book_with_format(&conn, "p2", "p/b2.pdf", "第二卷", 0, BOOK_FORMAT_PDF).unwrap();
        let books = list_books(&conn, None).unwrap();
        assert_eq!(books.len(), 2);
        let formats: Vec<String> = books.iter().map(|b| b.format.clone()).collect();
        assert!(formats.contains(&BOOK_FORMAT_IMAGE.to_string()));
        assert!(formats.contains(&BOOK_FORMAT_PDF.to_string()));
    }

    /// 重定位不得重置 format（进度保留的同时，来源格式也要保留）。
    #[test]
    fn relocate_book_preserves_format() {
        let conn = mem();
        upsert_book_with_format(&conn, "old", "p/old.pdf", "旧书", 10, BOOK_FORMAT_PDF).unwrap();
        set_progress(&conn, "old", 3, None).unwrap();
        let row = relocate_book(&conn, "old", "new", "q/新书.pdf", "新书", 10).unwrap();
        assert_eq!(row.format, BOOK_FORMAT_PDF, "重定位不得重置 format");
        assert_eq!(row.current_page, 3, "重定位不得丢阅读进度");
    }

    /// 重定位到 PDF 时允许改写 format；进度与历史照旧保留。
    #[test]
    fn relocate_book_with_format_writes_new_format() {
        let conn = mem();
        upsert_book(&conn, "old", "p/old", "旧书", 10).unwrap();
        set_progress(&conn, "old", 4, None).unwrap();
        let row = relocate_book_with_format(
            &conn,
            "old",
            "new",
            "q/新书.pdf",
            "新书",
            10,
            BOOK_FORMAT_PDF,
        )
        .unwrap();
        assert_eq!(row.format, BOOK_FORMAT_PDF);
        assert_eq!(row.current_page, 4, "改写 format 不得丢阅读进度");
        assert_eq!(
            reading_log_days(&conn, Some("new"), 7).unwrap(),
            vec![(today_str(), 4)],
            "改写 format 不得丢阅读历史"
        );
    }

    /// schema 版本：21-1 起必须是 4；v1 库升级后 user_version 变成 4。
    #[test]
    fn schema_version_is_four_and_v1_database_is_upgraded() {
        assert_eq!(SCHEMA_VERSION, 4, "21-1 起 schema 版本必须是 4");
        let path = unique_temp_db("schema-v4");
        {
            let conn = open(&path).expect("打开临时库");
            conn.pragma_update(None, "user_version", 1).unwrap();
        }
        {
            let conn = open(&path).expect("重开临时库");
            init_schema(&conn).expect("迁移");
            assert_eq!(
                schema_version(&conn).unwrap(),
                4,
                "v1 库升级后 user_version 必须变成 4"
            );
            // 幂等：重复 init 不得改写版本。
            init_schema(&conn).expect("重复迁移");
            assert_eq!(schema_version(&conn).unwrap(), 4);
        }
        cleanup_db_files(&path);
    }

    /* ---------------- PDF-2：books.page_count 回写 ---------------- */

    /// `set_book_page_count` 只改 `page_count`：id / path / format / 进度 /
    /// 滚动偏移 / updated_at 一律保持原值（PDF-2：前端 PDF.js 解析出页数后回写）。
    #[test]
    fn set_book_page_count_only_touches_page_count() {
        let conn = mem();
        upsert_book_with_format(
            &conn,
            "p1",
            "C:/Books/Comic.pdf",
            "Comic",
            0,
            BOOK_FORMAT_PDF,
        )
        .unwrap();
        set_progress(&conn, "p1", 0, None).unwrap();
        // 固定 updated_at，便于断言「不被改动」。
        conn.execute(
            "UPDATE books SET updated_at='2026-01-01 00:00:00', scroll_pct=0.25 WHERE id='p1'",
            [],
        )
        .unwrap();

        let before = get_book(&conn, "p1").unwrap().expect("PDF 书存在");
        set_book_page_count(&conn, "p1", 42).unwrap();
        let after = get_book(&conn, "p1").unwrap().expect("PDF 书仍在");

        assert_eq!(after.page_count, 42, "页数必须被写入");
        assert_eq!(after.id, before.id, "id 不得改变");
        assert_eq!(after.path, before.path, "path 不得改变");
        assert_eq!(after.title, before.title, "title 不得改变");
        assert_eq!(after.format, before.format, "format 不得改变");
        assert_eq!(after.current_page, before.current_page, "阅读进度不得改变");
        assert_eq!(after.scroll_pct, before.scroll_pct, "滚动偏移不得改变");
        assert_eq!(after.updated_at, before.updated_at, "updated_at 不得改变");
        assert_eq!(after.source_type, before.source_type, "来源类型不得改变");

        // 不存在的书 → 报错，不静默成功。
        assert!(set_book_page_count(&conn, "missing", 3).is_err());
    }

    /// 页数回写不得影响阅读历史与其它书。
    #[test]
    fn set_book_page_count_does_not_touch_reading_history() {
        let conn = mem();
        upsert_book_with_format(&conn, "p1", "p/1.pdf", "一", 0, BOOK_FORMAT_PDF).unwrap();
        upsert_book(&conn, "b2", "p/b2", "二", 10).unwrap();
        set_progress(&conn, "p1", 0, None).unwrap();
        set_progress(&conn, "b2", 4, None).unwrap();

        set_book_page_count(&conn, "p1", 7).unwrap();

        assert_eq!(
            get_book(&conn, "p1").unwrap().unwrap().page_count,
            7,
            "PDF 页数必须落库"
        );
        assert_eq!(
            get_book(&conn, "b2").unwrap().unwrap().page_count,
            10,
            "其它书的页数不得被影响"
        );
        assert!(
            reading_log_days(&conn, Some("p1"), 7).unwrap().is_empty(),
            "页数回写不得凭空写出阅读历史"
        );
        assert_eq!(
            reading_log_days(&conn, Some("b2"), 7).unwrap(),
            vec![(today_str(), 4)],
            "其它书的阅读历史不得被影响"
        );
    }

    // ── W2：set_progress 的 no-op 短路回归 ──────────────────────────────
    //
    // 背景：桌面阅读器在分页模式下每 500 ms 提交一次相同进度（W1 实测 2.00 Hz）。
    // 短路要求"两个被持久化的进度字段都没变"时不写库。
    //
    // 断言主仪器是**哨兵时间戳**：`updated_at` 只可能被 `set_progress` 的 UPDATE
    // 改写，所以把它钉成一个不可能与真实时间相等的值，就能直接判定"有没有发生
    // UPDATE"。这比计数接口更可靠——`updated_at` 只有秒级精度，靠时间戳差分
    // 判"写没写"会漏判；而 rusqlite 0.31 也没有 `total_changes()`。

    const SENTINEL_TS: &str = "1999-01-01 00:00:00";

    /// 取书当前的 (current_page, scroll_pct, updated_at)。
    fn progress_row(conn: &Connection, id: &str) -> (i64, f64, String) {
        conn.query_row(
            "SELECT current_page, scroll_pct, updated_at FROM books WHERE id=?1",
            params![id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, f64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .expect("读取进度行")
    }

    /// 把 `updated_at` 钉成哨兵值；之后它若发生变化，即说明发生了 UPDATE。
    fn pin_timestamp(conn: &Connection, id: &str) {
        conn.execute(
            "UPDATE books SET updated_at=?2 WHERE id=?1",
            params![id, SENTINEL_TS],
        )
        .expect("钉住时间戳");
    }

    /// 某书的阅读历史累计页数。
    fn reading_log_total(conn: &Connection, id: &str) -> i64 {
        conn.query_row(
            "SELECT COALESCE(SUM(pages),0) FROM reading_log WHERE book_id=?1",
            params![id],
            |r| r.get::<_, i64>(0),
        )
        .expect("读取阅读历史")
    }

    /// T1：相同进度不重复写库。
    #[test]
    fn set_progress_does_not_write_when_nothing_changed() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "书", 30).unwrap();
        set_progress(&conn, "b1", 7, None).unwrap();
        let (page, pct, _) = progress_row(&conn, "b1");

        pin_timestamp(&conn, "b1");
        set_progress(&conn, "b1", 7, None).unwrap();
        set_progress(&conn, "b1", 7, None).unwrap();

        let (page2, pct2, updated_at2) = progress_row(&conn, "b1");
        assert_eq!(
            updated_at2, SENTINEL_TS,
            "相同进度不得写库（哨兵时间戳未被覆盖即证明没有 UPDATE）"
        );
        assert_eq!((page2, pct2), (page, pct), "进度值不得被改动");
    }

    /// T2：进度真的变化时照常写入。
    #[test]
    fn set_progress_writes_when_progress_changes() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "书", 30).unwrap();
        pin_timestamp(&conn, "b1");

        set_progress(&conn, "b1", 7, None).unwrap();

        let (page, pct, updated_at) = progress_row(&conn, "b1");
        assert_eq!(page, 7, "页码必须落库");
        assert_eq!(pct, -1.0, "分页模式必须把条漫百分比清为 -1");
        assert_ne!(updated_at, SENTINEL_TS, "真实变化必须写库并刷新 updated_at");
    }

    /// T3：`updated_at` 只在真实变化时更新（含"仅百分比变化"这一路）。
    #[test]
    fn set_progress_refreshes_timestamp_only_on_real_change() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "书", 30).unwrap();
        set_progress(&conn, "b1", 7, Some(0.25)).unwrap();

        // 同页、同百分比 → 不得写库。
        pin_timestamp(&conn, "b1");
        set_progress(&conn, "b1", 7, Some(0.25)).unwrap();
        assert_eq!(
            progress_row(&conn, "b1").2,
            SENTINEL_TS,
            "百分比未变时不得写库"
        );

        // 仅百分比变化 → 必须写库（页码不动）。
        set_progress(&conn, "b1", 7, Some(0.5)).unwrap();
        let (page, pct, updated_at) = progress_row(&conn, "b1");
        assert_eq!(page, 7, "页码不得被百分比写入改动");
        assert!((pct - 0.5).abs() < 1e-9, "百分比必须落库");
        assert_ne!(updated_at, SENTINEL_TS, "百分比变化必须写库");
    }

    /// T4：`reading_log` 语义保持不变（前进 +1 / 回翻 +0 / 重复 +0 / 跳页记差值）。
    #[test]
    fn set_progress_keeps_reading_log_semantics() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "书", 30).unwrap();

        set_progress(&conn, "b1", 1, None).unwrap();
        assert_eq!(reading_log_total(&conn, "b1"), 1, "前进一页必须记 +1");

        set_progress(&conn, "b1", 0, None).unwrap();
        assert_eq!(reading_log_total(&conn, "b1"), 1, "回翻不得计入历史");

        set_progress(&conn, "b1", 0, None).unwrap();
        assert_eq!(reading_log_total(&conn, "b1"), 1, "同页重复写不得计入历史");

        set_progress(&conn, "b1", 5, None).unwrap();
        assert_eq!(reading_log_total(&conn, "b1"), 6, "跳页必须记差值");
    }

    /// 行不存在时不得短路：既有分裂语义原样保留。
    #[test]
    fn set_progress_keeps_missing_book_semantics() {
        let conn = mem();
        // page=0：UPDATE 命中 0 行且不写历史 → 静默成功（既有行为）。
        set_progress(&conn, "missing", 0, None).unwrap();
        // page>0：reading_log 外键失败 → 报错（既有行为）。
        assert!(
            set_progress(&conn, "missing", 1, None).is_err(),
            "不存在的书 + page>0 必须报错"
        );
    }

    /// T6：SQLite 完整性正常。
    #[test]
    fn set_progress_keeps_database_integrity() {
        let path = unique_temp_db("noop-integrity");
        {
            let conn = open(&path).expect("打开临时库");
            init_schema(&conn).expect("建表");
            upsert_book(&conn, "b1", "p/b1", "书", 30).unwrap();
            for page in 0..6u32 {
                set_progress(&conn, "b1", page, None).unwrap();
                set_progress(&conn, "b1", page, None).unwrap();
            }
            let check: String = conn
                .query_row("PRAGMA quick_check", [], |r| r.get(0))
                .expect("quick_check");
            assert_eq!(check, "ok", "quick_check 必须通过");
        }
        cleanup_db_files(&path);
    }

    // ── W3（方案 C）：last_opened_at / progress_rev ──────────────────────

    /// v2 库（11 列）的 books 表结构，用于验证升级路径。
    const V2_BOOKS_SCHEMA: &str = "CREATE TABLE books(
        id TEXT PRIMARY KEY, path TEXT NOT NULL UNIQUE, title TEXT NOT NULL,
        page_count INTEGER NOT NULL DEFAULT 0, current_page INTEGER NOT NULL DEFAULT 0,
        updated_at TEXT NOT NULL DEFAULT '', removed INTEGER NOT NULL DEFAULT 0,
        scroll_pct REAL NOT NULL DEFAULT -1, source_type TEXT NOT NULL DEFAULT 'local',
        meta_json TEXT NOT NULL DEFAULT '{}', format TEXT NOT NULL DEFAULT 'image'
    );";

    /// 手工把某本书的三个时间/版本列设成确定值，避免秒级精度导致断言抖动。
    fn set_book_timestamps(conn: &Connection, id: &str, opened: &str, updated: &str, rev: i64) {
        conn.execute(
            "UPDATE books SET last_opened_at=?2, updated_at=?3, progress_rev=?4 WHERE id=?1",
            params![id, opened, updated, rev],
        )
        .expect("写入时间戳");
    }

    /// M-01：v2 库升级后，现有进度、阅读历史与书库数据必须**逐项不变**。
    #[test]
    fn w3_migration_preserves_progress_history_and_library() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "{V2_BOOKS_SCHEMA}
            CREATE TABLE reading_log(date TEXT NOT NULL, book_id TEXT, pages INTEGER NOT NULL DEFAULT 0);
            INSERT INTO books(id,path,title,page_count,current_page,updated_at,scroll_pct)
                VALUES('b1','p/b1','旧书',10,5,'2026-01-02 03:04:05',0.25);
            INSERT INTO reading_log(date,book_id,pages) VALUES('2026-01-02','b1',5);"
        ))
        .unwrap();
        init_schema(&conn).unwrap();

        let row = get_book(&conn, "b1").unwrap().unwrap();
        assert_eq!(row.current_page, 5, "页码必须保留");
        assert_eq!(row.scroll_pct, 0.25, "条漫百分比必须保留");
        assert_eq!(row.updated_at, "2026-01-02 03:04:05", "updated_at 必须保留");
        assert_eq!(row.page_count, 10, "页数必须保留");
        assert_eq!(row.title, "旧书", "书库数据必须保留");
        assert_eq!(reading_log_total(&conn, "b1"), 5, "阅读历史必须保留");
        assert_eq!(
            schema_version(&conn).unwrap(),
            SCHEMA_VERSION,
            "版本号必须推进到当前 schema（W3 之后为 4）"
        );
        assert_eq!(row.progress_rev, 0, "新列初始值必须是 0");
        assert_eq!(
            row.last_opened_at, "2026-01-02 03:04:05",
            "回填：last_opened_at 取自旧 updated_at"
        );
    }

    /// M-02：迁移幂等——重复 init_schema 不重复加列、不重复回填、版本号稳定。
    #[test]
    fn w3_migration_is_idempotent() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "书", 10).unwrap();
        set_book_timestamps(&conn, "b1", "2026-02-01 00:00:00", "2026-01-01 00:00:00", 0);

        init_schema(&conn).unwrap();
        init_schema(&conn).unwrap();

        let row = get_book(&conn, "b1").unwrap().unwrap();
        assert_eq!(
            row.last_opened_at, "2026-02-01 00:00:00",
            "第二次迁移不得覆盖已回填的值"
        );
        assert_eq!(
            schema_version(&conn).unwrap(),
            SCHEMA_VERSION,
            "版本号必须稳定在当前 schema（W3 之后为 4）"
        );
        let columns: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('books')
                 WHERE name='last_opened_at' OR name='progress_rev'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(columns, 2, "两列各只应存在一次");
    }

    /// M-07：打开书**不得**改动 updated_at / progress_rev，也不得产生阅读历史。
    #[test]
    fn w3_opened_does_not_touch_progress_or_history() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "书", 30).unwrap();
        set_progress(&conn, "b1", 7, None).unwrap();
        let before = get_book(&conn, "b1").unwrap().unwrap();
        let log_before = reading_log_total(&conn, "b1");
        // 钉住哨兵：时间戳只有秒级精度，同秒写入无法用"值不等"判定是否写过，
        // 因此改判"哨兵是否被覆盖"。
        set_book_timestamps(
            &conn,
            "b1",
            "1999-01-01 00:00:00",
            &before.updated_at,
            before.progress_rev,
        );

        touch_opened(&conn, "b1").unwrap();

        let after = get_book(&conn, "b1").unwrap().unwrap();
        assert_ne!(
            after.last_opened_at, "1999-01-01 00:00:00",
            "打开必须写 last_opened_at"
        );
        assert_eq!(
            after.updated_at, before.updated_at,
            "打开不得刷新 updated_at"
        );
        assert_eq!(
            after.progress_rev, before.progress_rev,
            "打开不得增加 progress_rev"
        );
        assert_eq!(after.current_page, before.current_page, "打开不得改动页码");
        assert_eq!(
            after.scroll_pct, before.scroll_pct,
            "打开不得改动条漫百分比"
        );
        assert_eq!(
            reading_log_total(&conn, "b1"),
            log_before,
            "打开不得产生阅读历史"
        );
    }

    /// M-06：进度变化时 updated_at 与 progress_rev 必须同步更新。
    #[test]
    fn w3_progress_change_bumps_rev_and_timestamp() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "书", 30).unwrap();
        set_progress(&conn, "b1", 3, None).unwrap();
        let first = get_book(&conn, "b1").unwrap().unwrap();
        assert_eq!(first.progress_rev, 1, "第一次进度变化后 rev 必须是 1");

        set_progress(&conn, "b1", 4, None).unwrap();
        let second = get_book(&conn, "b1").unwrap().unwrap();
        assert_eq!(second.progress_rev, 2, "再前进一页 rev 必须是 2");
        assert_eq!(second.current_page, 4);

        // 回翻也是进度变化 ⇒ 同样 +1（历史不记，但版本号要跟）
        set_progress(&conn, "b1", 2, None).unwrap();
        let third = get_book(&conn, "b1").unwrap().unwrap();
        assert_eq!(third.progress_rev, 3, "回翻同样是进度变化，rev 必须 +1");

        // 重复写同一页：no-op 短路 ⇒ rev 不动
        set_progress(&conn, "b1", 2, None).unwrap();
        let fourth = get_book(&conn, "b1").unwrap().unwrap();
        assert_eq!(fourth.progress_rev, 3, "相同进度不得增加 rev");
    }

    /// M-09：默认书库排序按「最近打开」。
    #[test]
    fn w3_default_sort_is_recent_opened() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "甲", 10).unwrap();
        upsert_book(&conn, "b2", "p/b2", "乙", 10).unwrap();
        set_book_timestamps(&conn, "b1", "2026-01-01 00:00:00", "2026-03-01 00:00:00", 9);
        set_book_timestamps(&conn, "b2", "2026-02-01 00:00:00", "2026-01-01 00:00:00", 1);

        let ids: Vec<String> = list_books(&conn, None)
            .unwrap()
            .into_iter()
            .map(|b| b.id)
            .collect();
        assert_eq!(
            ids,
            vec!["b2".to_string(), "b1".to_string()],
            "默认排序必须按 last_opened_at 倒序（最近打开），与 updated_at 无关"
        );
    }

    /// M-10：打开不存在的书必须静默无副作用。
    #[test]
    fn w3_touch_opened_on_missing_book_is_noop() {
        let conn = mem();
        touch_opened(&conn, "不存在").unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM books", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0, "不得凭空创建书行");
    }

    /// 扫描/重导入既有书时，两个时间戳都**不动**（否则一次扫描会让整库都像"最近打开"）。
    #[test]
    fn w3_upsert_existing_book_keeps_timestamps() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "书", 10).unwrap();
        set_book_timestamps(&conn, "b1", "2026-01-01 00:00:00", "2026-01-02 00:00:00", 4);

        upsert_book(&conn, "b1", "p/b1", "书", 12).unwrap();

        let row = get_book(&conn, "b1").unwrap().unwrap();
        assert_eq!(
            row.last_opened_at, "2026-01-01 00:00:00",
            "重导入不得改 last_opened_at"
        );
        assert_eq!(
            row.updated_at, "2026-01-02 00:00:00",
            "重导入不得改 updated_at"
        );
        assert_eq!(row.progress_rev, 4, "重导入不得改 progress_rev");
        assert_eq!(row.page_count, 12, "重导入仍应刷新页数");
    }

    /// 新书入库：有 last_opened_at、但 updated_at 为空（从未读过）。
    #[test]
    fn w3_new_book_has_opened_but_never_updated() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "书", 10).unwrap();
        let row = get_book(&conn, "b1").unwrap().unwrap();
        assert!(!row.last_opened_at.is_empty(), "新书必须有 last_opened_at");
        assert_eq!(row.updated_at, "", "从未读过的书不得有 updated_at");
        assert_eq!(row.progress_rev, 0);
    }

    // ── W4：CAS 条件进度写入 ──────────────────────────────────────────

    /// 钉住 `updated_at` 哨兵：秒级精度下无法用"值不等"判定"有没有写过"。
    fn pin_updated_at(conn: &Connection, id: &str) {
        conn.execute(
            "UPDATE books SET updated_at='1999-01-01 00:00:00' WHERE id=?1",
            params![id],
        )
        .expect("钉住时间戳");
    }

    /// W4：CAS 成功写入 ⇒ rev +1、`updated_at` 刷新、历史按前进量记录。
    #[test]
    fn cas_applies_and_bumps_rev() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "书", 30).unwrap();
        let base = get_book(&conn, "b1").unwrap().unwrap().progress_rev;

        let outcome = set_progress_cas(&conn, "b1", 5, None, base).unwrap();
        let row = get_book(&conn, "b1").unwrap().unwrap();
        assert_eq!(
            outcome,
            ProgressOutcome::Applied {
                rev: base + 1,
                page: 5,
                updated_at: row.updated_at.clone(),
            }
        );

        assert_eq!(row.current_page, 5, "页码必须落库");
        assert_eq!(row.progress_rev, base + 1, "进度变化必须 bump rev");
        assert_eq!(reading_log_total(&conn, "b1"), 5, "前进 5 页必须记 5");
    }

    /// W4：版本过期 ⇒ `books` / `reading_log` / `updated_at` / rev **逐项不变**。
    #[test]
    fn cas_conflict_leaves_everything_untouched() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "书", 30).unwrap();
        set_progress(&conn, "b1", 3, None).unwrap();
        let base = get_book(&conn, "b1").unwrap().unwrap().progress_rev;
        // 把库推到 base+1，客户端手里的 base 就过期了。
        set_progress(&conn, "b1", 4, None).unwrap();
        pin_updated_at(&conn, "b1");
        let log_before = reading_log_total(&conn, "b1");

        let outcome = set_progress_cas(&conn, "b1", 20, None, base).unwrap();
        assert_eq!(
            outcome,
            ProgressOutcome::Conflict {
                current_page: 4,
                current_rev: base + 1,
                updated_at: "1999-01-01 00:00:00".into(),
            }
        );

        let after = get_book(&conn, "b1").unwrap().unwrap();
        assert_eq!(after.current_page, 4, "冲突不得改动页码");
        assert_eq!(
            after.updated_at, "1999-01-01 00:00:00",
            "冲突不得刷新 updated_at"
        );
        assert_eq!(after.progress_rev, base + 1, "冲突不得增加 rev");
        assert_eq!(
            reading_log_total(&conn, "b1"),
            log_before,
            "冲突不得写阅读历史"
        );
    }

    /// W4：书不存在 ⇒ NotFound（不创建行、不写历史）。
    #[test]
    fn cas_reports_not_found() {
        let conn = mem();
        assert_eq!(
            set_progress_cas(&conn, "缺失", 1, None, 0).unwrap(),
            ProgressOutcome::NotFound
        );
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM books", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0, "不得凭空创建书行");
    }

    /// W4：同一个 base_rev 写两次 ⇒ 第二次必为冲突（绝不静默覆盖）。
    #[test]
    fn cas_same_base_rev_twice_second_is_conflict() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "书", 30).unwrap();
        let base = get_book(&conn, "b1").unwrap().unwrap().progress_rev;

        let applied = set_progress_cas(&conn, "b1", 3, None, base).unwrap();
        assert!(
            matches!(applied, ProgressOutcome::Applied { rev, page: 3, .. } if rev == base + 1),
            "第一次写入必须成功：{applied:?}"
        );
        let conflict = set_progress_cas(&conn, "b1", 9, None, base).unwrap();
        let ProgressOutcome::Conflict {
            current_page,
            current_rev,
            updated_at,
        } = conflict
        else {
            panic!("过期 base 必须冲突，绝不静默覆盖：{conflict:?}");
        };
        assert_eq!(current_page, 3);
        assert_eq!(current_rev, base + 1);
        assert!(!updated_at.is_empty());
        assert_eq!(get_book(&conn, "b1").unwrap().unwrap().current_page, 3);
    }

    /// W4：两个写者交替 ⇒ 历史增量之和 == 真实前进页数（**不重复计数**）。
    #[test]
    fn cas_two_writers_do_not_double_count() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "书", 30).unwrap();
        let base = get_book(&conn, "b1").unwrap().unwrap().progress_rev;

        // A 前进到 5。
        let applied = set_progress_cas(&conn, "b1", 5, None, base).unwrap();
        assert!(
            matches!(applied, ProgressOutcome::Applied { rev, page: 5, .. } if rev == base + 1),
            "A 必须成功：{applied:?}"
        );
        // B 拿着同一个 base 写 3 ⇒ 冲突，不写历史。
        assert!(matches!(
            set_progress_cas(&conn, "b1", 3, None, base).unwrap(),
            ProgressOutcome::Conflict { .. }
        ));
        // B 重新取版本后前进到 7 ⇒ 增量按**被确认的那一行**算：7 - 5 = 2。
        let b_base = get_book(&conn, "b1").unwrap().unwrap().progress_rev;
        let applied = set_progress_cas(&conn, "b1", 7, None, b_base).unwrap();
        assert!(
            matches!(applied, ProgressOutcome::Applied { rev, page: 7, .. } if rev == b_base + 1),
            "B 重新取版本后必须成功：{applied:?}"
        );
        assert_eq!(
            reading_log_total(&conn, "b1"),
            7,
            "两写者交替后历史必须等于真实前进页数，不能重复计数"
        );
    }

    /// W4：目标状态已达成 ⇒ 幂等返回，不写库、不 bump rev。
    #[test]
    fn cas_noop_does_not_write_or_bump_rev() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "书", 30).unwrap();
        set_progress(&conn, "b1", 4, None).unwrap();
        let rev = get_book(&conn, "b1").unwrap().unwrap().progress_rev;
        pin_updated_at(&conn, "b1");

        let outcome = set_progress_cas(&conn, "b1", 4, None, rev).unwrap();
        let ProgressOutcome::Applied {
            rev: noop_rev,
            page: noop_page,
            updated_at: noop_at,
        } = outcome
        else {
            panic!("已是目标状态必须幂等返回当前版本：{outcome:?}");
        };
        assert_eq!(noop_rev, rev, "no-op 必须返回当前版本");
        assert_eq!(noop_page, 4);
        assert_eq!(noop_at, "1999-01-01 00:00:00", "no-op 不得刷新 updated_at");
        let after = get_book(&conn, "b1").unwrap().unwrap();
        assert_eq!(after.updated_at, "1999-01-01 00:00:00", "no-op 不得写库");
        assert_eq!(after.progress_rev, rev, "no-op 不得 bump rev");
    }

    /// W4：并发写者 ⇒ 恰好一个成功、另一个冲突，**不得**出现 `SQLITE_BUSY_SNAPSHOT`。
    #[test]
    fn cas_concurrent_writers_conflict_instead_of_busy_snapshot() {
        let path = unique_temp_db("cas-race");
        {
            let conn = open(&path).expect("打开临时库");
            init_schema(&conn).expect("建表");
            upsert_book(&conn, "b1", "p/b1", "书", 30).unwrap();
        }
        let base = {
            let conn = open(&path).unwrap();
            get_book(&conn, "b1").unwrap().unwrap().progress_rev
        };

        // **串行**打开全部连接，再让线程并发执行 CAS 写入。
        //
        // 若让多个线程同时**首次**打开同一个文件，WAL 的 -shm 共享内存会互相踩：
        // 后开的连接可能因拿不到可写的 -shm 而被 SQLite **静默降级为只读**，
        // 随后的写入报 `attempt to write a readonly database`（SQLITE_READONLY）。
        // 那是**连接打开时机**的竞态，不是 CAS 的问题——失败轮里 CAS 逻辑根本没执行到。
        // 生产上应用只有一条连接（`DbSlot` 加锁串行访问），不存在这个竞态；
        // 但若将来引入连接池，池初始化必须串行完成 WAL 初始化。
        let _keeper = open(&path).expect("打开应用侧连接");
        let conn_a = open(&path).expect("打开写者 A");
        let conn_b = open(&path).expect("打开写者 B");

        let results: Vec<Result<ProgressOutcome, String>> = std::thread::scope(|scope| {
            let h1 = scope.spawn(move || {
                set_progress_cas(&conn_a, "b1", 5, None, base).map_err(|e| format!("{e:?}"))
            });
            let h2 = scope.spawn(move || {
                set_progress_cas(&conn_b, "b1", 6, None, base).map_err(|e| format!("{e:?}"))
            });
            vec![
                h1.join().expect("线程 A 结束"),
                h2.join().expect("线程 B 结束"),
            ]
        });

        let applied = results
            .iter()
            .filter(|r| matches!(r, Ok(ProgressOutcome::Applied { .. })))
            .count();
        let conflicts = results
            .iter()
            .filter(|r| matches!(r, Ok(ProgressOutcome::Conflict { .. })))
            .count();
        assert_eq!(applied, 1, "并发下必须恰好一个成功：{results:?}");
        assert_eq!(conflicts, 1, "另一个必须以冲突表达：{results:?}");
        assert!(
            results.iter().all(|r| r.is_ok()),
            "不得出现 SQLITE_BUSY_SNAPSHOT：{results:?}"
        );

        {
            let conn = open(&path).unwrap();
            let total = reading_log_total(&conn, "b1");
            assert!(
                total == 5 || total == 6,
                "历史必须是胜者的那一次增量，不得重复计数（实际 {total}）"
            );
        }
        cleanup_db_files(&path);
    }

    /// D3：软删书对 Web CAS 必须表现为「不存在」，且零写入。
    ///
    /// 读取面 `get_active_book` 过滤 `removed=0`；写入面若不过滤，
    /// 同一个书 id 会出现「GET 404 / PUT 200」的矛盾。
    #[test]
    fn cas_removed_book_is_not_found_and_writes_nothing() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "书", 30).unwrap();
        soft_remove_books(&conn, &["b1".to_string()]).unwrap();
        pin_updated_at(&conn, "b1");
        let before = get_book(&conn, "b1").unwrap().unwrap();
        let log_before = reading_log_total(&conn, "b1");

        let outcome = set_progress_cas(&conn, "b1", 5, None, before.progress_rev).unwrap();
        assert_eq!(
            outcome,
            ProgressOutcome::NotFound,
            "软删书不得通过 CAS 写入"
        );

        let after = get_book(&conn, "b1").unwrap().unwrap();
        assert_eq!(after.current_page, before.current_page, "软删书不得改进度");
        assert_eq!(
            after.progress_rev, before.progress_rev,
            "软删书不得 bump rev"
        );
        assert_eq!(
            after.updated_at, "1999-01-01 00:00:00",
            "软删书不得刷新 updated_at"
        );
        assert_eq!(
            reading_log_total(&conn, "b1"),
            log_before,
            "软删书不得写阅读历史"
        );
    }

    /// D3：`COMMIT` 失败必须回滚并释放事务；否则后续 `BEGIN IMMEDIATE` 永远失败。
    ///
    /// 用延迟外键 + `reading_log` 触发器在 COMMIT 阶段制造约束失败，
    /// 这是 SQLite 中少数能让 COMMIT 本身报错、但语句阶段不报错的确定性方法。
    #[test]
    fn cas_commit_failure_rolls_back_and_releases_lock() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "书", 30).unwrap();
        conn.execute_batch(
            "CREATE TABLE fk_parent(id INTEGER PRIMARY KEY);
             CREATE TABLE fk_child(
                 id INTEGER PRIMARY KEY,
                 parent_id INTEGER REFERENCES fk_parent(id) DEFERRABLE INITIALLY DEFERRED
             );
             CREATE TRIGGER fail_reading_log AFTER INSERT ON reading_log
             BEGIN
                 INSERT INTO fk_child(parent_id) VALUES (999);
             END;",
        )
        .unwrap();

        let base = get_book(&conn, "b1").unwrap().unwrap().progress_rev;
        let failed = set_progress_cas(&conn, "b1", 5, None, base);
        assert!(failed.is_err(), "COMMIT 失败必须返回错误：{failed:?}");

        // 事务必须已回滚：books 与 reading_log 都不留半成品。
        let row = get_book(&conn, "b1").unwrap().unwrap();
        assert_eq!(row.current_page, 0, "失败写入必须回滚页码");
        assert_eq!(row.progress_rev, base, "失败写入不得 bump rev");
        assert_eq!(
            reading_log_total(&conn, "b1"),
            0,
            "失败写入不得留下阅读历史"
        );

        // 同一连接必须还能开始新事务（证明没有悬挂的 BEGIN IMMEDIATE）。
        conn.execute_batch("DROP TRIGGER fail_reading_log").unwrap();
        let retry = set_progress_cas(&conn, "b1", 7, None, base).unwrap();
        assert!(
            matches!(retry, ProgressOutcome::Applied { .. }),
            "回滚后同一连接必须还能写入：{retry:?}"
        );
        assert_eq!(reading_log_total(&conn, "b1"), 7);
    }

    /// D3：CAS 必须一次返回**权威**的页码与 `updated_at`，供 200/409 响应直接使用。
    ///
    /// 若 HTTP 层在 CAS 之后二次读，中间插入的桌面写入会让
    /// `{rev: 8, page: 9, updatedAt: ...}` 自相矛盾；这里把返回值钉死。
    #[test]
    fn cas_returns_authoritative_page_and_updated_at() {
        let conn = mem();
        upsert_book(&conn, "b1", "p/b1", "书", 30).unwrap();
        let base = get_book(&conn, "b1").unwrap().unwrap().progress_rev;

        let outcome = set_progress_cas(&conn, "b1", 5, None, base).unwrap();
        let ProgressOutcome::Applied {
            rev,
            page,
            updated_at,
        } = outcome
        else {
            panic!("expected applied, got {outcome:?}");
        };
        assert_eq!(rev, base + 1);
        assert_eq!(page, 5);
        let row = get_book(&conn, "b1").unwrap().unwrap();
        assert_eq!(updated_at, row.updated_at, "返回的时间戳必须就是落库值");
        assert!(!updated_at.is_empty());

        // no-op：返回库里现有的权威值，不得伪造 base+1，也不得刷新时间戳。
        let noop = set_progress_cas(&conn, "b1", 5, None, rev).unwrap();
        let ProgressOutcome::Applied {
            rev: noop_rev,
            page: noop_page,
            updated_at: noop_at,
        } = noop
        else {
            panic!("expected noop applied, got {noop:?}");
        };
        assert_eq!(noop_rev, rev, "no-op 必须返回当前版本");
        assert_eq!(noop_page, 5);
        assert_eq!(noop_at, row.updated_at, "no-op 不得刷新 updated_at");

        // 冲突：返回冲突时库里的页码、版本与时间戳。
        let conflict = set_progress_cas(&conn, "b1", 9, None, base).unwrap();
        let ProgressOutcome::Conflict {
            current_page,
            current_rev,
            updated_at: conflict_at,
        } = conflict
        else {
            panic!("expected conflict, got {conflict:?}");
        };
        assert_eq!(current_page, 5);
        assert_eq!(current_rev, rev);
        assert_eq!(conflict_at, row.updated_at);
    }

    // ---------- 桌面书库分页（ADR-018 / Issue #227）----------

    fn books_window_id(seed: char) -> String {
        seed.to_string().repeat(64)
    }

    /// 经 `db::open` 打开的唯一临时库（WAL 落盘），返回路径以便收尾清理。
    fn books_window_db(tag: &str) -> (PathBuf, Connection) {
        let path = unique_temp_db(tag);
        let conn = open(&path).expect("打开临时库");
        init_schema(&conn).expect("建表");
        (path, conn)
    }

    fn books_window_insert(
        conn: &Connection,
        id: &str,
        title: &str,
        path: &str,
        last_opened_at: &str,
        removed: i64,
    ) {
        conn.execute(
            "INSERT INTO books(id, path, title, last_opened_at, removed)
             VALUES(?1,?2,?3,?4,?5)",
            params![id, path, title, last_opened_at, removed],
        )
        .expect("插入书目");
    }

    /// 混合时间戳（含空串）与软删书的固定夹具。
    fn books_window_seed(conn: &Connection) {
        books_window_insert(
            conn,
            &books_window_id('a'),
            "Alpha",
            "C:/lib/Alpha.zip",
            "2026-11-03 12:00:00",
            0,
        );
        books_window_insert(
            conn,
            &books_window_id('b'),
            "Beta",
            "C:/lib/secret/Beta.cbz",
            "2026-11-03 11:00:00",
            0,
        );
        books_window_insert(
            conn,
            &books_window_id('c'),
            "Gamma",
            "C:/lib/c.cbz",
            "2026-11-03 11:00:00",
            0,
        );
        books_window_insert(conn, &books_window_id('d'), "Delta", "C:/lib/d.cbz", "", 0);
        books_window_insert(conn, &books_window_id('e'), "Echo", "C:/lib/e.cbz", "", 0);
        books_window_insert(
            conn,
            &books_window_id('f'),
            "Removed",
            "C:/lib/f.cbz",
            "2026-11-04 09:00:00",
            1,
        );
    }

    /// 默认桌面分页查询（最近打开、无筛选），测试用。
    fn desktop_page<'a>(
        query: Option<&'a str>,
        cursor_ts: Option<&'a str>,
        cursor_id: Option<&'a str>,
        limit: u32,
    ) -> DesktopBooksQuery<'a> {
        DesktopBooksQuery {
            query,
            cursor_timestamp: cursor_ts,
            cursor_id,
            cursor_favorite: None,
            limit,
            favorite_only: false,
            tag_id: None,
            sort: BooksSort::RecentOpened,
        }
    }

    /// 模拟命令层：游标编解码 + 逐页翻页，收集全部 id。
    fn books_window_collect(conn: &Connection, query: Option<&str>, limit: u32) -> Vec<String> {
        let mut cursor: Option<String> = None;
        let mut seen = Vec::new();
        loop {
            let (cursor_ts, cursor_id) = match &cursor {
                Some(raw) => {
                    let (ts, id, _) = decode_book_cursor_full(raw).expect("游标必须可解码");
                    (Some(ts), Some(id))
                }
                None => (None, None),
            };
            let mut rows = list_books_page_desktop(
                conn,
                &desktop_page(query, cursor_ts.as_deref(), cursor_id.as_deref(), limit),
            )
            .expect("分页查询");
            let has_more = rows.len() > limit as usize;
            rows.truncate(limit as usize);
            for row in &rows {
                seen.push(row.id.clone());
            }
            if !has_more {
                break;
            }
            cursor = rows
                .last()
                .and_then(|row| encode_book_cursor(&row.last_opened_at, &row.id));
            assert!(cursor.is_some(), "末行必须能编码出下一页游标");
        }
        seen
    }

    #[test]
    fn books_window_first_page_orders_by_last_opened_at_desc() {
        let (path, conn) = books_window_db("books-window-first");
        books_window_seed(&conn);

        // limit=3 → 返回 limit+1=4 行，第 4 行仅供 has_more 判定。
        let rows =
            list_books_page_desktop(&conn, &desktop_page(None, None, None, 3)).expect("首页");
        assert_eq!(rows.len(), 4, "须多取一行用于判断 nextCursor");
        assert_eq!(
            rows.iter()
                .take(3)
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            vec![
                books_window_id('a').as_str(),
                books_window_id('b').as_str(),
                books_window_id('c').as_str()
            ],
            "last_opened_at DESC, id ASC；软删书不得出现"
        );
        cleanup_db_files(&path);
    }

    #[test]
    fn books_window_cursor_pagination_has_no_gaps_or_duplicates() {
        let (path, conn) = books_window_db("books-window-paging");
        books_window_seed(&conn);

        let all = books_window_collect(&conn, None, 2);
        assert_eq!(
            all,
            vec![
                books_window_id('a'),
                books_window_id('b'),
                books_window_id('c'),
                books_window_id('d'),
                books_window_id('e'),
            ],
            "跨非空→空时间戳边界逐页翻页必须无重无漏"
        );
        cleanup_db_files(&path);
    }

    #[test]
    fn books_window_empty_last_opened_at_boundary_is_stable() {
        let (path, conn) = books_window_db("books-window-empty");
        for seed in ['a', 'b', 'c', 'd'] {
            books_window_insert(
                &conn,
                &books_window_id(seed),
                &format!("Book {seed}"),
                &format!("C:/lib/{seed}.cbz"),
                "",
                0,
            );
        }
        let empty_only = books_window_collect(&conn, None, 1);
        assert_eq!(
            empty_only,
            vec![
                books_window_id('a'),
                books_window_id('b'),
                books_window_id('c'),
                books_window_id('d'),
            ],
            "全空时间戳区间须按 id ASC 稳定前进"
        );

        books_window_insert(
            &conn,
            &books_window_id('e'),
            "Opened",
            "C:/lib/e.cbz",
            "2026-11-03 10:00:00",
            0,
        );
        let mixed = books_window_collect(&conn, None, 2);
        assert_eq!(
            mixed,
            vec![
                books_window_id('e'),
                books_window_id('a'),
                books_window_id('b'),
                books_window_id('c'),
                books_window_id('d'),
            ],
            "非空行在前，翻页进入空时间戳区间不得漏行或重行"
        );
        cleanup_db_files(&path);
    }

    #[test]
    fn books_window_search_matches_title_and_path() {
        let (path, conn) = books_window_db("books-window-search");
        books_window_seed(&conn);

        let by_title = list_books_page_desktop(&conn, &desktop_page(Some("Alpha"), None, None, 10))
            .expect("title");
        assert_eq!(by_title.len(), 1);
        assert_eq!(by_title[0].id, books_window_id('a'));

        let by_path = list_books_page_desktop(&conn, &desktop_page(Some("secret"), None, None, 10))
            .expect("path");
        assert_eq!(by_path.len(), 1);
        assert_eq!(
            by_path[0].id,
            books_window_id('b'),
            "path 必须参与搜索（ADR-018：区别于 Web 的 title-only）"
        );

        let injection =
            list_books_page_desktop(&conn, &desktop_page(Some("' OR 1=1 --"), None, None, 10))
                .expect("injection");
        assert!(injection.is_empty(), "LIKE 参数化不得扩大结果集");
        cleanup_db_files(&path);
    }

    #[test]
    fn books_window_limit_probe_row_is_bounded() {
        let (path, conn) = books_window_db("books-window-limit");
        books_window_seed(&conn);

        let rows =
            list_books_page_desktop(&conn, &desktop_page(None, None, None, 100)).expect("大 limit");
        assert_eq!(rows.len(), 5, "无更多数据时不得凭空多出 probe 行");
        cleanup_db_files(&path);
    }

    #[test]
    fn books_window_invalid_cursor_decode_is_rejected() {
        for invalid in ["not-a-cursor", "", "AAAA", &"a".repeat(65), "===="] {
            assert!(
                decode_book_cursor(invalid).is_none(),
                "非法游标必须被拒绝：{invalid:?}"
            );
        }

        let raw = encode_book_cursor("2026-11-03 11:00:00", &books_window_id('b'))
            .expect("非空时间戳游标");
        assert!(raw.len() <= 64, "游标不得超过 64 字符");
        let (ts, id_back) = decode_book_cursor(&raw).expect("合法游标");
        assert_eq!(id_back, books_window_id('b'));
        assert!(!ts.is_empty());
        assert!(
            decode_book_cursor(&format!("{raw}==")).is_none(),
            "合法游标追加 padding 必须被 URL_SAFE_NO_PAD 拒绝"
        );

        let raw_empty = encode_book_cursor("", &books_window_id('d')).expect("空时间戳游标");
        assert!(raw_empty.len() <= 64);
        let (ts_empty, id_empty) = decode_book_cursor(&raw_empty).expect("空时间戳游标");
        assert_eq!(ts_empty, "", "空时间戳是真实状态，不得塌缩成 epoch");
        assert_eq!(id_empty, books_window_id('d'));
    }

    /// ADR-032 契约：合集计数由一次分组聚合产出，不逐书 stat / 解析 meta_json。
    /// 覆盖：同系列 local+online、无系列、空 series_id、软删排除。
    #[test]
    fn library_stats_groups_series_and_excludes_removed() {
        let path = unique_temp_db("library-stats");
        let series_meta =
            r#"{"schema":1,"manifestHash":"h","fetchedAt":"t","pages":[],"series_id":"series-1"}"#;
        {
            let conn = open(&path).expect("打开临时库");
            init_schema(&conn).expect("建表");
            // 同系列两本本地 + 一本在线。
            upsert_book(&conn, "l1", "p/l1", "本地一", 1).unwrap();
            upsert_book(&conn, "l2", "p/l2", "本地二", 1).unwrap();
            conn.execute(
                "UPDATE books SET meta_json=?1 WHERE id IN ('l1','l2')",
                params![series_meta],
            )
            .unwrap();
            upsert_online_book(
                &conn,
                "o1",
                "http://x/o1",
                "在线一",
                1,
                "generic_manga",
                series_meta,
            )
            .unwrap();
            // 无系列（meta_json 缺省 '{}'）与空 series_id：只计入 total。
            upsert_book(&conn, "solo", "p/solo", "单本", 1).unwrap();
            upsert_book(&conn, "blank", "p/blank", "空系列", 1).unwrap();
            conn.execute(
                "UPDATE books SET meta_json=?1 WHERE id='blank'",
                params![
                    r#"{"schema":1,"manifestHash":"h","fetchedAt":"t","pages":[],"series_id":""}"#
                ],
            )
            .unwrap();
            // 软删：必须整体排除（total 与两个映射都不计）。
            upsert_book(&conn, "gone", "p/gone", "已移除", 1).unwrap();
            conn.execute(
                "UPDATE books SET meta_json=?1 WHERE id='gone'",
                params![series_meta],
            )
            .unwrap();
            soft_remove_books(&conn, &["gone".to_string()]).unwrap();

            let stats = library_stats(&conn).expect("聚合");
            assert_eq!(stats.total_books, 5, "每本未删除书都计入 totalBooks");
            assert_eq!(
                stats.series_counts.get("series-1"),
                Some(&3),
                "local×2 + online×1 同系列合并计数"
            );
            assert_eq!(
                stats.local_series_counts.get("series-1"),
                Some(&2),
                "本地映射只含 source_type='local'"
            );
            assert_eq!(
                stats.series_counts.len(),
                1,
                "无系列与空 series_id 不得进入映射"
            );
            assert_eq!(stats.local_series_counts.len(), 1);
            assert!(
                !stats.series_counts.contains_key(""),
                "空 series_id 不是合法键"
            );
        }
        cleanup_db_files(&path);
    }

    /// ADR-036：损坏的 `meta_json` 不得让整条计数命令失败。
    /// 坏行只计入 `total_books`，不进入合集映射（与空 series_id 同口径）。
    #[test]
    fn library_stats_tolerates_malformed_meta_json() {
        let path = unique_temp_db("library-stats-bad-json");
        {
            let conn = open(&path).expect("打开临时库");
            init_schema(&conn).expect("建表");
            upsert_book(&conn, "ok", "p/ok", "正常", 1).unwrap();
            conn.execute(
                "UPDATE books SET meta_json=?1 WHERE id='ok'",
                params![r#"{"schema":1,"series_id":"series-ok"}"#],
            )
            .unwrap();
            upsert_book(&conn, "bad", "p/bad", "坏 JSON", 1).unwrap();
            conn.execute(
                "UPDATE books SET meta_json=?1 WHERE id='bad'",
                params![r#"{"schema":1,"series_id":"#],
            )
            .unwrap();

            let stats = library_stats(&conn).expect("坏 JSON 不得使聚合失败");
            assert_eq!(stats.total_books, 2, "坏 JSON 行仍计入总数");
            assert_eq!(
                stats.series_counts.get("series-ok"),
                Some(&1),
                "合法行的合集计数不受坏行影响"
            );
            assert_eq!(stats.series_counts.len(), 1, "坏行不得进入合集映射");
        }
        cleanup_db_files(&path);
    }

    /// ADR-034：继续阅读只取「最近打开、已开始且未读完」的一本；
    /// 已读完、未开始、软删与（local_only 时）在线书必须排除。
    #[test]
    fn last_read_picks_most_recent_unfinished_and_filters_removed_local() {
        let path = unique_temp_db("last-read");
        {
            let conn = open(&path).expect("打开临时库");
            init_schema(&conn).expect("建表");
            for (id, title) in [
                ("old", "旧"),
                ("new", "新"),
                ("done", "读完"),
                ("ns", "未开始"),
                ("gone", "已删"),
            ] {
                upsert_book(&conn, id, &format!("p/{id}"), title, 100).unwrap();
            }
            upsert_online_book(
                &conn,
                "online",
                "http://x/o",
                "在线",
                100,
                "generic_manga",
                "{}",
            )
            .unwrap();
            conn.execute(
                "UPDATE books SET current_page=10, last_opened_at='2026-11-01T00:00:00+08:00' WHERE id='old'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE books SET current_page=10, last_opened_at='2026-11-05T00:00:00+08:00' WHERE id='new'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE books SET current_page=10, last_opened_at='2026-11-06T00:00:00+08:00' WHERE id='online'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE books SET current_page=99, last_opened_at='2026-11-07T00:00:00+08:00' WHERE id='done'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE books SET last_opened_at='2026-11-07T00:00:00+08:00' WHERE id='ns'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE books SET current_page=10, last_opened_at='2026-11-08T00:00:00+08:00' WHERE id='gone'",
                [],
            )
            .unwrap();
            soft_remove_books(&conn, &["gone".to_string()]).unwrap();

            let all = last_read_book(&conn, false).unwrap().expect("应命中在线书");
            assert_eq!(all.id, "online", "全库口径取最近打开的未读完书");
            let local = last_read_book(&conn, true).unwrap().expect("应命中本地书");
            assert_eq!(local.id, "new", "local_only 排除在线书");
            assert_eq!(local.current_page, 10);

            // 平局时按 id 升序确定性选择（旧实现依赖未定义行序）。
            conn.execute(
                "UPDATE books SET current_page=10, last_opened_at='2026-11-05T00:00:00+08:00' WHERE id='old'",
                [],
            )
            .unwrap();
            let tie = last_read_book(&conn, true).unwrap().expect("平局候选");
            assert_eq!(tie.id, "new", "new < old，按 id ASC 取第一");
        }
        cleanup_db_files(&path);
    }

    /// 仪表盘聚合：一次 SQL 计数 + 限量系列，不再加载全表（Issue #236）。
    #[test]
    fn dashboard_aggregates_counts_and_series_without_full_table() {
        let path = unique_temp_db("dashboard-aggregate");
        {
            let conn = open(&path).expect("打开临时库");
            init_schema(&conn).expect("建表");
            let empty = dashboard_counts(&conn).expect("空库计数");
            assert_eq!((empty.total_books, empty.reading), (0, 0));
            assert_eq!(
                (empty.finished, empty.total_pages_read),
                (0, 0),
                "空库：无读完书、无累计页数"
            );
            assert!(dashboard_series(&conn).expect("空库系列").is_empty());

            for i in 0..25u32 {
                let id = format!("b{i:02}");
                upsert_book(&conn, &id, &format!("p/{id}"), &format!("书{i}"), 100).unwrap();
                conn.execute(
                    "UPDATE books SET current_page=10, last_opened_at=?1 WHERE id=?2",
                    params![format!("2026-11-{:02}T00:00:00+08:00", i + 1), id],
                )
                .unwrap();
            }
            // 读完：reading 排除、total 计入；last_opened_at 较早，不进前 20。
            upsert_book(&conn, "done", "p/done", "读完", 100).unwrap();
            conn.execute(
                "UPDATE books SET current_page=99, last_opened_at='2026-10-31T00:00:00+08:00' WHERE id='done'",
                [],
            )
            .unwrap();
            // 未开始：total 计入；reading 与 series 排除。
            upsert_book(&conn, "ns", "p/ns", "未开始", 100).unwrap();
            conn.execute(
                "UPDATE books SET last_opened_at='2026-12-02T00:00:00+08:00' WHERE id='ns'",
                [],
            )
            .unwrap();
            // 软删：全部排除。
            upsert_book(&conn, "gone", "p/gone", "已删", 100).unwrap();
            conn.execute(
                "UPDATE books SET current_page=10, last_opened_at='2026-12-03T00:00:00+08:00' WHERE id='gone'",
                [],
            )
            .unwrap();
            soft_remove_books(&conn, &["gone".to_string()]).unwrap();

            // 累计页数：reading_log 全量求和——软删书的阅读历史与旧版
            // NULL book_id 的全局历史都必须计入，不能被软删/迁移静默抹掉。
            conn.execute_batch(
                "INSERT INTO reading_log(date, book_id, pages) VALUES
                    ('2026-11-01', 'b00', 5),
                    ('2026-11-01', 'b01', 7),
                    ('2026-11-02', 'gone', 11),
                    ('2026-11-03', NULL, 9);",
            )
            .unwrap();

            let counts = dashboard_counts(&conn).expect("计数");
            assert_eq!(counts.total_books, 27, "25 在读 + 读完 + 未开始；软删排除");
            assert_eq!(counts.reading, 25, "只有已开始未读完计入 reading");
            assert_eq!(counts.finished, 1, "仅 done 已开始且到最后一页");
            assert_eq!(
                counts.total_pages_read,
                5 + 7 + 11 + 9,
                "累计页数含软删书历史与 NULL 全局旧史"
            );

            let series = dashboard_series(&conn).expect("系列");
            assert_eq!(series.len(), 20, "最多 20 本");
            assert_eq!(series[0].id, "b24", "最近打开优先");
            assert_eq!(series[19].id, "b05", "第 20 本为 b05");
            assert!(series.iter().all(|row| row.current_page > 0));
            assert!(series.iter().all(|row| row.id != "ns" && row.id != "gone"));
        }
        cleanup_db_files(&path);
    }

    /// 读完判定边界：`current_page == page_count-1` 才算读完；
    /// 未开始（`current_page=0`）与页数未知（`page_count=0`）永不算读完。
    #[test]
    fn dashboard_finished_excludes_unstarted_and_zero_page_books() {
        let conn = mem();
        // 已开始且停在最后一页：读完。
        upsert_book(&conn, "last", "p/last", "末页", 100).unwrap();
        // 已开始但还差一页：在读，未读完。
        upsert_book(&conn, "before", "p/before", "倒数第二页", 100).unwrap();
        // 单页书停在第一页（current_page=0）：视为未开始。
        upsert_book(&conn, "single", "p/single", "单页", 1).unwrap();
        // 页数未知：即使 current_page>0 也不能判定读完。
        upsert_book(&conn, "zero", "p/zero", "零页", 0).unwrap();
        upsert_book(&conn, "zero_started", "p/zero-started", "零页已开始", 0).unwrap();
        for (id, page) in [
            ("last", 99),
            ("before", 98),
            ("single", 0),
            ("zero", 0),
            ("zero_started", 5),
        ] {
            conn.execute(
                "UPDATE books SET current_page=?1 WHERE id=?2",
                params![page, id],
            )
            .unwrap();
        }

        let counts = dashboard_counts(&conn).expect("边界计数");
        assert_eq!(counts.total_books, 5);
        assert_eq!(counts.finished, 1, "只有 last 位于最后一页");
        assert_eq!(counts.reading, 1, "before 是唯一在读");
        assert_eq!(counts.total_pages_read, 0, "未写 reading_log 即 0");
    }
}
