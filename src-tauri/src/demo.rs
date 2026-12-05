//! Built-in, copyright-free demo comic.
//!
//! The archive is generated at runtime from artwork already shipped in
//! `public/demo/art` (also embedded into the binary so the desktop app does not
//! depend on the frontend `dist/` at runtime). It lives in a single controlled
//! app-data path so the library can read it, the LAN reader can serve it, and
//! deleting the demo book can never touch any other file.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tauri::State;

use crate::state::AppState;

pub(crate) const DEMO_FILE_NAME: &str = "moyu-demo-sample.cbz";
pub(crate) const DEMO_TITLE: &str = "Moyu Demo Comic";

const DEMO_PAGES: [(&str, &[u8]); 7] = [
    (
        "001-europa-01.webp",
        include_bytes!("../../public/demo/art/europa-01.webp"),
    ),
    (
        "002-europa-02.webp",
        include_bytes!("../../public/demo/art/europa-02.webp"),
    ),
    (
        "003-europa-03.webp",
        include_bytes!("../../public/demo/art/europa-03.webp"),
    ),
    (
        "004-europa-04.webp",
        include_bytes!("../../public/demo/art/europa-04.webp"),
    ),
    (
        "005-sky-page.webp",
        include_bytes!("../../public/demo/art/sky-page.webp"),
    ),
    (
        "006-library-wide.webp",
        include_bytes!("../../public/demo/art/library.webp"),
    ),
    (
        "007-europa-cover.webp",
        include_bytes!("../../public/demo/art/europa-cover.webp"),
    ),
];

pub(crate) fn sample_path(data_root: &Path) -> PathBuf {
    data_root.join("downloads").join(DEMO_FILE_NAME)
}

pub(crate) fn is_demo_sample_path(canon: &Path, data_root: &Path) -> bool {
    // A same-named directory must never inherit the file-only allowlist.
    if !canon.is_file() {
        return false;
    }
    let candidate = sample_path(data_root);
    // 演示书路径本身必须是普通文件：若它是符号链接，canonicalize 会把
    // 任意目标文件误当成白名单内的演示书，从而绕过删除/读取边界。
    match std::fs::symlink_metadata(&candidate) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {}
        _ => return false,
    }
    match (
        std::fs::canonicalize(&candidate),
        std::fs::canonicalize(canon),
    ) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

pub(crate) fn build_archive() -> Result<Vec<u8>, String> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .unix_permissions(0o644);
    for (name, bytes) in DEMO_PAGES {
        writer
            .start_file(name, options)
            .map_err(|e| format!("演示漫画打包失败：{e}"))?;
        writer
            .write_all(bytes)
            .map_err(|e| format!("演示漫画打包失败：{e}"))?;
    }
    let cursor = writer
        .finish()
        .map_err(|e| format!("演示漫画打包失败：{e}"))?;
    Ok(cursor.into_inner())
}

fn write_archive(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建演示漫画目录失败：{e}"))?;
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.is_dir() {
            return Err("演示漫画目标被目录占用，拒绝覆盖".to_string());
        }
        // A symlink at the controlled path must never be followed.
        std::fs::remove_file(path).map_err(|e| format!("清理旧演示漫画失败：{e}"))?;
    }
    let bytes = build_archive()?;
    let temp = path.with_file_name(format!(".{DEMO_FILE_NAME}.tmp-{}", std::process::id()));
    std::fs::write(&temp, bytes).map_err(|e| format!("写入演示漫画失败：{e}"))?;
    if path.exists() {
        std::fs::remove_file(path).map_err(|e| format!("替换演示漫画失败：{e}"))?;
    }
    std::fs::rename(&temp, path).map_err(|e| {
        let _ = std::fs::remove_file(&temp);
        format!("落盘演示漫画失败：{e}")
    })
}

pub(crate) fn import_demo_at(data_root: &Path, db_path: &Path) -> Result<crate::BookInfo, String> {
    let path = sample_path(data_root);
    if !path.is_file() {
        write_archive(&path)?;
    }
    let conn = crate::db::open(db_path).map_err(|e| e.to_string())?;
    crate::db::init_schema(&conn).map_err(|e| e.to_string())?;
    match crate::commands::scan_single_book_with_title(&conn, &path, Some(DEMO_TITLE)) {
        Ok(book) => Ok(book),
        Err(first) => {
            // The only file we may rewrite is our own controlled demo archive.
            write_archive(&path)?;
            crate::commands::scan_single_book_with_title(&conn, &path, Some(DEMO_TITLE))
                .map_err(|e| format!("{first} / {e}（demo-import-failed）"))
        }
    }
}

#[tauri::command]
pub async fn import_demo_book(state: State<'_, Arc<AppState>>) -> Result<crate::BookInfo, String> {
    let st = state.inner().clone();
    let data_root = crate::data_dir().map_err(|e| format!("{e}（demo-import-failed）"))?;
    let db_path = st.db_path();
    let book = tokio::task::spawn_blocking(move || import_demo_at(&data_root, &db_path))
        .await
        .map_err(|_| "后台任务失败（blocking-task-failed）".to_string())?
        .map_err(|e| format!("{e}（demo-import-failed）"))?;
    st.invalidate_refreshed_books(std::slice::from_ref(&book.id));
    Ok(book)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("mr-demo-{}-{tag}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn sample_path_is_inside_controlled_downloads_dir() {
        let root = Path::new("C:/appdata");
        let path = sample_path(root);
        assert!(path.ends_with(Path::new("downloads").join(DEMO_FILE_NAME)));
    }

    #[test]
    fn only_the_exact_demo_file_is_allowlisted() {
        let root = temp_root("allow");
        let downloads = root.join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let demo = downloads.join(DEMO_FILE_NAME);
        let other = downloads.join("another.cbz");
        std::fs::write(&demo, b"demo").unwrap();
        std::fs::write(&other, b"other").unwrap();
        assert!(is_demo_sample_path(&demo.canonicalize().unwrap(), &root));
        assert!(!is_demo_sample_path(&other.canonicalize().unwrap(), &root));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn directory_with_demo_name_is_not_allowlisted() {
        let root = temp_root("allow-dir");
        let downloads = root.join("downloads");
        let fake = downloads.join(DEMO_FILE_NAME);
        std::fs::create_dir_all(&fake).unwrap();
        std::fs::write(fake.join("payload.bin"), b"x").unwrap();
        assert!(!is_demo_sample_path(&fake.canonicalize().unwrap(), &root));
        std::fs::remove_dir_all(root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_demo_path_does_not_allowlist_its_target() {
        let root = temp_root("allow-link");
        let downloads = root.join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let outside = root.join("outside.cbz");
        std::fs::write(&outside, b"outside").unwrap();
        std::os::unix::fs::symlink(&outside, downloads.join(DEMO_FILE_NAME)).unwrap();
        assert!(!is_demo_sample_path(
            &outside.canonicalize().unwrap(),
            &root
        ));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn archive_contains_seven_pages_and_one_wide_page() {
        let bytes = build_archive().unwrap();
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        assert_eq!(zip.len(), 7);
        let names: Vec<String> = (0..zip.len())
            .map(|i| zip.by_index(i).unwrap().name().unwrap().to_string())
            .collect();
        assert!(names.iter().any(|n| n.contains("library-wide")));
        assert!(names.iter().any(|n| n.contains("europa-01")));
    }

    #[test]
    fn import_is_idempotent_and_reuses_the_same_book_row() {
        let root = temp_root("import");
        let db_path = root.join("library.db");
        let first = import_demo_at(&root, &db_path).unwrap();
        let second = import_demo_at(&root, &db_path).unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(first.page_count, 7);
        assert!(sample_path(&root).is_file());
        let conn = crate::db::open(&db_path).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM books", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1, "重复导入不得新增书库行");
        assert_eq!(
            crate::db::get_book(&conn, &first.id)
                .unwrap()
                .unwrap()
                .page_count,
            7
        );
        std::fs::remove_dir_all(root).ok();
    }
}
