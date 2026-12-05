//! Independent recovery, heartbeat watchdog and safe-mode backend.
//!
//! The recovery surface is a separate local Tauri WebView (`recovery.html`);
//! it stays usable while the main renderer is blocked. Every recovery action
//! is initiated by the user. This module never refreshes, restarts or enters
//! safe mode on its own.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{Local, SecondsFormat};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder};

use crate::diagnostics::display_route;
use crate::AppState;

const RECOVERY_LABEL: &str = "recovery";
const RECOVERY_PAGE: &str = "recovery.html";
/// 原生窗口标题只做中性兜底；实际语言由恢复窗前端按 `recovery.windowTitle`
/// 调用 `setTitle` 同步，避免无装饰窗口在非中文环境出现中文标题。
const RECOVERY_TITLE: &str = "Moyu";
const HEARTBEAT_STALE: Duration = Duration::from_secs(6);
const BOOT_GRACE: Duration = Duration::from_secs(12);
const WATCHDOG_TICK: Duration = Duration::from_secs(1);
/// 定时线程自身间隔突然变大（系统睡眠/唤醒、调试暂停）时，不能把这段
/// 时间算进“主线程无心跳”，否则唤醒后第一 tick 会误弹恢复窗。
const RESUME_GAP: Duration = Duration::from_secs(3);
const RAGE_COOLDOWN: Duration = Duration::from_secs(15);
const SAFE_MODE_FILE: &str = "safe-mode.json";
const BOOT_GUARD_FILE: &str = "crash-guard.json";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SafeModeState {
    pub active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activated_at: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecoveryTrigger {
    RageClick,
    HeartbeatTimeout,
    StartupFailures,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryContext {
    pub trigger: RecoveryTrigger,
    pub detail: String,
    pub detected_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_route: Option<String>,
    pub heartbeat_age_ms: u64,
    pub responsive: bool,
    pub safe_mode: SafeModeState,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RageClickPayload {
    #[serde(default)]
    pub count: u32,
    #[serde(default)]
    pub window_ms: u32,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub route: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BootGuard {
    #[serde(default = "default_clean")]
    clean: bool,
    #[serde(default)]
    failures: u32,
    #[serde(default)]
    last_launch_at: Option<String>,
}

fn default_clean() -> bool {
    true
}

impl Default for BootGuard {
    fn default() -> Self {
        Self {
            clean: true,
            failures: 0,
            last_launch_at: None,
        }
    }
}

pub struct ResilienceState {
    started: Instant,
    last_heartbeat: Mutex<Option<Instant>>,
    last_route: Mutex<Option<String>>,
    last_reader_mode: Mutex<Option<String>>,
    last_reader_page: Mutex<Option<u32>>,
    recovery_context: Mutex<Option<RecoveryContext>>,
    freeze_notified: AtomicBool,
    /// 最近一次**自动唤起**恢复窗的时间：纯记账，不参与冷却判定。
    last_notified: Mutex<Option<Instant>>,
    /// 最近一次用户**关闭**恢复窗的时间：冷却期的起点。
    /// 只有关闭的确实是"冻结通知窗"时才记录——关闭与冻结无关的窗口
    /// （例如启动提示）不得压制后续真实冻结的唤起。
    last_closed: Mutex<Option<Instant>>,
    rage_last: Mutex<Option<Instant>>,
}

/// 用户关闭恢复窗后，若主窗仍然冻结，至少间隔这么久才再次自动唤起。
const RECOVERY_REOPEN_COOLDOWN: Duration = Duration::from_secs(30);

/// 是否允许再次唤起恢复窗（纯函数，便于单测）。
///
/// 冷却期从**用户关闭**那一刻起算，而不是从"上次通知"起算：
/// 把两者混同会让"关闭与冻结无关的窗口"也把随后的真实冻结压进冷却，
/// 表现为恢复窗永不出现。
pub(crate) fn reopen_allowed(
    last_closed: Option<Instant>,
    now: Instant,
    cooldown: Duration,
) -> bool {
    match last_closed {
        None => true,
        Some(at) => now.duration_since(at) >= cooldown,
    }
}

/// 主窗恢复（心跳/最小化/唤醒）时清空通知状态：下次冻结可以立刻唤起，
/// 且不残留冷却期。
fn clear_freeze_notice(state: &ResilienceState) {
    state.freeze_notified.store(false, Ordering::SeqCst);
    *state.last_notified.lock() = None;
    *state.last_closed.lock() = None;
}

/// 判定是否应当自动唤起恢复窗，并按需更新通知状态。
///
/// 返回 true 表示调用方应当开窗。
///
/// - 冷却期内直接跳过：**不刷新**任何时间戳（否则冷却会被无限延长）。
/// - 原子状态更新独立求值，不被前一个条件的短路跳过。
pub(crate) fn maybe_notify_recovery(state: &ResilienceState, now: Instant) -> bool {
    let allowed = reopen_allowed(*state.last_closed.lock(), now, RECOVERY_REOPEN_COOLDOWN);
    if !allowed {
        return false;
    }
    // 原子取值 + 置位：单独求值，不与冷却判定写在同一个复合条件里。
    if state.freeze_notified.swap(true, Ordering::SeqCst) {
        return false;
    }
    *state.last_notified.lock() = Some(now);
    true
}

/// 记录"用户关闭了恢复窗"。
///
/// 只有当被关闭的确实是**冻结通知窗**时才进入冷却；关闭与冻结无关的窗口
/// 不设冷却，否则后续真实冻结会被误压进冷却期而永不唤起。
pub(crate) fn note_recovery_closed(state: &ResilienceState, now: Instant) {
    let was_notified = state.freeze_notified.swap(false, Ordering::SeqCst);
    if was_notified {
        *state.last_closed.lock() = Some(now);
    }
    *state.last_notified.lock() = None;
}

pub fn new_state() -> Arc<ResilienceState> {
    Arc::new(ResilienceState {
        started: Instant::now(),
        last_heartbeat: Mutex::new(None),
        last_route: Mutex::new(None),
        last_reader_mode: Mutex::new(None),
        last_reader_page: Mutex::new(None),
        recovery_context: Mutex::new(None),
        freeze_notified: AtomicBool::new(false),
        last_notified: Mutex::new(None),
        last_closed: Mutex::new(None),
        rage_last: Mutex::new(None),
    })
}

fn now_string() -> String {
    Local::now().to_rfc3339_opts(SecondsFormat::Secs, false)
}

fn mode_allowlist(raw: &str) -> Option<String> {
    match raw.trim() {
        "single" | "double" | "webtoon" => Some(raw.trim().to_string()),
        _ => None,
    }
}

fn normalize_safe_reason(raw: Option<&str>) -> String {
    match raw.map(str::trim) {
        Some("userRecovery") => "userRecovery".to_string(),
        Some("startupFailures") => "startupFailures".to_string(),
        _ => "manual".to_string(),
    }
}

fn safe_mode_path() -> Result<PathBuf, String> {
    Ok(crate::data_dir()?.join(SAFE_MODE_FILE))
}

/// Online entry points call this before touching the network. Safe mode is a
/// user-selected local-only session and must hold even if a stale UI path is
/// invoked directly.
pub(crate) async fn ensure_online_allowed() -> Result<(), String> {
    let result = tokio::task::spawn_blocking(|| {
        let path = safe_mode_path()?;
        ensure_online_allowed_at(&path)
    })
    .await;
    match result {
        Ok(Ok(())) => Ok(()),
        // 内核已经记录了日志，这里只把稳定错误码透出去。
        Ok(Err(error)) => Err(error),
        Err(error) => {
            crate::logging::log_error(
                "safe_mode",
                &format!("安全模式检查后台任务失败，已阻断在线功能：{error}"),
            );
            Err("安全模式状态不可读，已阻断在线功能（safe-mode-unavailable）".to_string())
        }
    }
}

/// 同步内核：路径可注入，便于单测覆盖「文件缺失 / 未激活 / 已激活 / 损坏」
/// 四条分支（正常启动必须放行，不能被误判成安全模式）。
fn ensure_online_allowed_at(path: &Path) -> Result<(), String> {
    match read_safe_mode_result(path) {
        Ok(state) if !state.active => Ok(()),
        Ok(_) => Err("安全模式保障中，在线与浏览器功能已暂停（web-access-safe-mode）".to_string()),
        Err(error) => {
            crate::logging::log_error(
                "safe_mode",
                &format!("安全模式状态不可读，按安全模式阻断在线功能：{error}"),
            );
            Err("安全模式状态不可读，已阻断在线功能（safe-mode-unavailable）".to_string())
        }
    }
}

fn boot_guard_path() -> Result<PathBuf, String> {
    Ok(crate::data_dir()?.join(BOOT_GUARD_FILE))
}

fn read_safe_mode_result(path: &Path) -> Result<SafeModeState, String> {
    match std::fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str::<SafeModeState>(&raw)
            .map_err(|err| format!("安全模式文件损坏：{err}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(SafeModeState::default()),
        Err(error) => Err(format!("无法读取安全模式文件：{error}")),
    }
}

fn read_safe_mode_at(path: &Path) -> SafeModeState {
    match read_safe_mode_result(path) {
        Ok(state) => state,
        Err(error) => {
            crate::logging::log_error("safe_mode", &error);
            SafeModeState {
                active: true,
                reason: Some("unreadable".into()),
                activated_at: Some(now_string()),
            }
        }
    }
}

fn read_safe_mode_from_disk() -> SafeModeState {
    match safe_mode_path() {
        Ok(path) => read_safe_mode_at(&path),
        Err(error) => {
            crate::logging::log_error("safe_mode", &error);
            SafeModeState {
                active: true,
                reason: Some("unreadable".into()),
                activated_at: Some(now_string()),
            }
        }
    }
}

/// Synchronous recovery/watchdog paths still keep disk access on Tokio's
/// blocking pool. These callers already run outside the async IPC executor.
fn read_safe_mode_on_blocking_pool() -> SafeModeState {
    tauri::async_runtime::block_on(tauri::async_runtime::spawn_blocking(
        read_safe_mode_from_disk,
    ))
    .unwrap_or_else(|error| {
        crate::logging::log_error(
            "safe_mode",
            &format!("安全模式检查后台任务失败（safe-mode-unavailable）：{error}"),
        );
        SafeModeState {
            active: true,
            reason: Some("unreadable".into()),
            activated_at: Some(now_string()),
        }
    })
}

fn atomic_write(path: &Path, data: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| format!("无法创建目录：{err}"))?;
    }
    let tmp = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_millis()
    ));
    {
        use std::io::Write as _;
        let mut file =
            std::fs::File::create(&tmp).map_err(|err| format!("无法创建临时文件：{err}"))?;
        file.write_all(data)
            .map_err(|err| format!("无法写入临时文件：{err}"))?;
        file.sync_all()
            .map_err(|err| format!("无法同步临时文件：{err}"))?;
    }
    if let Err(first) = std::fs::rename(&tmp, path) {
        // Windows 不能总是覆盖已存在文件；退化为删除后重命名。
        if let Err(remove) = std::fs::remove_file(path) {
            if remove.kind() != std::io::ErrorKind::NotFound {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("无法替换文件：{first}; {remove}"));
            }
        }
        std::fs::rename(&tmp, path).map_err(|err| {
            let _ = std::fs::remove_file(&tmp);
            format!("无法替换文件：{err}")
        })?;
    }
    Ok(())
}

fn write_safe_mode_at(path: &Path, state: &SafeModeState) -> Result<(), String> {
    let data =
        serde_json::to_vec_pretty(state).map_err(|err| format!("无法序列化安全模式：{err}"))?;
    atomic_write(path, &data).map_err(|err| format!("无法写入安全模式：{err}"))
}

fn read_boot_guard_at(path: &Path) -> BootGuard {
    // 首次启动没有文件：按干净状态处理。
    // 文件存在但读不出/解析失败：故障关闭，按一次未完成启动计数，
    // 让下一次 begin_launch 达到恢复提示阈值；不能让崩溃信号被静默清零。
    match std::fs::read_to_string(path) {
        Ok(raw) => match serde_json::from_str::<BootGuard>(&raw) {
            Ok(guard) => guard,
            Err(error) => {
                crate::logging::log_error(
                    "boot_guard",
                    &format!("启动守卫文件损坏，按未完成启动处理（boot-guard-corrupt）：{error}"),
                );
                unreadable_boot_guard()
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => BootGuard::default(),
        Err(error) => {
            crate::logging::log_error(
                "boot_guard",
                &format!("启动守卫文件不可读，按未完成启动处理（boot-guard-unreadable）：{error}"),
            );
            unreadable_boot_guard()
        }
    }
}

/// 守卫文件损坏/不可读时的故障关闭取值：至少累计一次未完成启动。
fn unreadable_boot_guard() -> BootGuard {
    BootGuard {
        clean: false,
        failures: 1,
        last_launch_at: None,
    }
}

fn write_boot_guard_at(path: &Path, guard: &BootGuard) -> Result<(), String> {
    let data =
        serde_json::to_vec_pretty(guard).map_err(|err| format!("无法序列化启动守卫：{err}"))?;
    atomic_write(path, &data).map_err(|err| format!("无法写入启动守卫：{err}"))
}

fn begin_launch_at(path: &Path) -> Result<u32, String> {
    let previous = read_boot_guard_at(path);
    let failures = if previous.clean {
        0
    } else {
        previous.failures.saturating_add(1)
    };
    write_boot_guard_at(
        path,
        &BootGuard {
            clean: false,
            failures,
            last_launch_at: Some(now_string()),
        },
    )?;
    Ok(failures)
}

fn mark_ready_at(path: &Path) -> Result<(), String> {
    write_boot_guard_at(
        path,
        &BootGuard {
            clean: true,
            failures: 0,
            last_launch_at: Some(now_string()),
        },
    )
}

fn declare_freeze(
    eligible: bool,
    has_heartbeat: bool,
    since_start: Duration,
    since_heartbeat: Duration,
) -> bool {
    if !eligible {
        return false;
    }
    if has_heartbeat {
        since_heartbeat >= HEARTBEAT_STALE
    } else {
        since_start >= BOOT_GRACE
    }
}

fn is_resume_gap(gap: Duration) -> bool {
    gap >= RESUME_GAP
}

/// 含 suspend 的单调时钟（Linux `CLOCK_BOOTTIME`）。
///
/// `Instant` 在 Linux 走 `CLOCK_MONOTONIC`，睡眠期间不前进；只靠它无法
/// 识别“唤醒后 WebView 还没恢复心跳”的瞬间，可能把睡眠前的旧心跳误判为
/// 冻结。非 Linux 返回 None，行为保持原样。
#[cfg(target_os = "linux")]
fn boot_time_now() -> Option<Duration> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime 只写入我们提供的 timespec。
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) };
    if rc != 0 || ts.tv_sec < 0 || !(0..1_000_000_000).contains(&ts.tv_nsec) {
        return None;
    }
    Some(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn boot_time_now() -> Option<Duration> {
    None
}

/// macOS 没有 `CLOCK_BOOTTIME`：用墙钟作为“包含睡眠”的补充时钟。
///
/// 合盖休眠唤醒后墙钟必然大幅前进；NTP 校准/手动改时也可能跳变。
/// 无论哪种情况，把首个 tick 当作 resume 并重置心跳都是安全方向——
/// 只会推迟一次冻结判定，绝不会在唤醒瞬间误弹恢复窗。
#[cfg(target_os = "macos")]
fn boot_time_now() -> Option<Duration> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
}

/// 任一时钟出现大跳跃都视为睡眠/调试暂停，而不是 UI 冻结。
fn resume_detected(monotonic_gap: Duration, boot_gap: Option<Duration>) -> bool {
    is_resume_gap(monotonic_gap) || boot_gap.is_some_and(is_resume_gap)
}

fn should_replace_main(main_exists: bool, responsive: bool) -> bool {
    !main_exists || !responsive
}

/// 窗口必须与某个显示器矩形有至少 64×64 像素的交集，才算“用户看得见”。
/// 显示器矩形是整个屏幕（物理像素）；窗口位置与尺寸同样取物理像素，
/// 因此多显示器不同 DPI 缩放下也无需换算。全部使用 i64 计算，避免
/// 副屏负坐标或超大分辨率下的整数溢出。
const MIN_VISIBLE_EDGE: i64 = 64;

fn rect_visible_on_any_monitor(
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    monitors: &[(i32, i32, u32, u32)],
) -> bool {
    if w == 0 || h == 0 {
        return false;
    }
    let win_x0 = x as i64;
    let win_y0 = y as i64;
    let win_x1 = win_x0 + w as i64;
    let win_y1 = win_y0 + h as i64;
    monitors.iter().any(|&(mx, my, mw, mh)| {
        if mw == 0 || mh == 0 {
            return false;
        }
        let mon_x0 = mx as i64;
        let mon_y0 = my as i64;
        let overlap_w = (win_x1.min(mon_x0 + mw as i64)) - win_x0.max(mon_x0);
        let overlap_h = (win_y1.min(mon_y0 + mh as i64)) - win_y0.max(mon_y0);
        overlap_w >= MIN_VISIBLE_EDGE && overlap_h >= MIN_VISIBLE_EDGE
    })
}

fn monitor_rects(monitors: &[tauri::Monitor]) -> Vec<(i32, i32, u32, u32)> {
    monitors
        .iter()
        .map(|monitor| {
            let position = monitor.position();
            let size = monitor.size();
            (position.x, position.y, size.width, size.height)
        })
        .collect()
}

/// 兜底：把完全跑到所有显示器可见区域之外的窗口拉回屏幕中央。
///
/// Wayland 合成器可能拒绝提供全局坐标（`available_monitors` /
/// `outer_position` 返回 Err）：此时安全降级为 `window.center()` 并返回
/// Ok，绝不 panic、绝不让恢复窗因坐标探测失败而打不开。
/// 显示器列表为空（远程会话/驱动异常，成功但无数据）时保持原状返回，
/// 不做无依据的居中。
fn ensure_window_on_screen(window: &tauri::WebviewWindow) -> Result<(), String> {
    let monitors = match window.available_monitors() {
        Ok(monitors) => monitors,
        Err(err) => {
            crate::logging::log_error(
                "window_guard",
                &format!(
                    "窗口 {} 无法读取显示器列表（{err}），Wayland 下属预期，降级为居中",
                    window.label()
                ),
            );
            let _ = window.center();
            return Ok(());
        }
    };
    if monitors.is_empty() {
        return Ok(());
    }
    let rects = monitor_rects(&monitors);
    let (position, size) = match (window.outer_position(), window.outer_size()) {
        (Ok(position), Ok(size)) => (position, size),
        (Err(err), _) | (Ok(_), Err(err)) => {
            crate::logging::log_error(
                "window_guard",
                &format!(
                    "窗口 {} 无法读取位置/尺寸（{err}），降级为居中",
                    window.label()
                ),
            );
            let _ = window.center();
            return Ok(());
        }
    };
    if rect_visible_on_any_monitor(position.x, position.y, size.width, size.height, &rects) {
        return Ok(());
    }
    crate::logging::log_error(
        "window_guard",
        &format!(
            "窗口 {} 不在任何显示器可见区域内（{}x{} @ {},{}），重新居中",
            window.label(),
            size.width,
            size.height,
            position.x,
            position.y
        ),
    );
    window
        .center()
        .map_err(|err| format!("窗口居中失败：{err}"))?;
    if let (Ok(after_pos), Ok(after_size)) = (window.outer_position(), window.outer_size()) {
        if !rect_visible_on_any_monitor(
            after_pos.x,
            after_pos.y,
            after_size.width,
            after_size.height,
            &rects,
        ) {
            crate::logging::log_error(
                "window_guard",
                &format!("窗口 {} 居中后仍不可见，等待用户手动移动", window.label()),
            );
        }
    }
    Ok(())
}

fn heartbeat_readiness(state: &ResilienceState) -> (Option<String>, u64, bool) {
    let last = *state.last_heartbeat.lock();
    let route = state.last_route.lock().clone();
    let reference = last.unwrap_or(state.started);
    let age = Instant::now()
        .saturating_duration_since(reference)
        .as_millis()
        .min(u64::MAX as u128) as u64;
    (
        route,
        age,
        last.is_some() && age < HEARTBEAT_STALE.as_millis() as u64,
    )
}

fn current_context(
    state: &ResilienceState,
    trigger: RecoveryTrigger,
    detail: String,
) -> RecoveryContext {
    let (last_route, heartbeat_age_ms, responsive) = heartbeat_readiness(state);
    let safe_mode = read_safe_mode_on_blocking_pool();
    RecoveryContext {
        trigger,
        detail,
        detected_at: now_string(),
        last_route,
        heartbeat_age_ms,
        responsive,
        safe_mode,
    }
}

fn emit_context(app: &AppHandle, context: &RecoveryContext) {
    let _ = app.emit_to(RECOVERY_LABEL, "mr-recovery-context", context);
}

/// D1b: a recovery surface or safe mode must never leave a Web Access listener
/// running. This stops it once and never starts it again automatically.
fn stop_web_access_blocking(app: &AppHandle, reason: crate::web_access::StopReason) {
    if let Some(runtime) = app.try_state::<Arc<crate::web_access::WebAccessRuntime>>() {
        let _ = tauri::async_runtime::block_on(runtime.stop(reason));
    }
}

fn open_recovery(
    app: &AppHandle,
    state: &ResilienceState,
    trigger: RecoveryTrigger,
    detail: String,
) -> Result<bool, String> {
    stop_web_access_blocking(app, crate::web_access::StopReason::Recovery);
    let context = current_context(state, trigger, detail);
    *state.recovery_context.lock() = Some(context.clone());

    if let Some(window) = app.get_webview_window(RECOVERY_LABEL) {
        window.show().map_err(|err| err.to_string())?;
        window.set_focus().map_err(|err| err.to_string())?;
        // 恢复窗可能是上次留在已断开的副屏上的隐藏窗口：先确认可见再推送现场。
        if let Err(err) = ensure_window_on_screen(&window) {
            crate::logging::log_error("recovery", &format!("恢复窗口位置校验失败：{err}"));
        }
        emit_context(app, &context);
        return Ok(false);
    }

    let window =
        WebviewWindowBuilder::new(app, RECOVERY_LABEL, WebviewUrl::App(RECOVERY_PAGE.into()))
            .title(RECOVERY_TITLE)
            .inner_size(620.0, 680.0)
            .min_inner_size(480.0, 560.0)
            .resizable(true)
            .decorations(false)
            .shadow(true)
            .center()
            .focused(true)
            .always_on_top(true)
            .build()
            .map_err(|err| format!("无法打开恢复窗口：{err}"))?;
    // builder.center() 只按当前/主显示器估算，副屏拓扑变化后仍可能越界。
    if let Err(err) = ensure_window_on_screen(&window) {
        crate::logging::log_error("recovery", &format!("恢复窗口位置校验失败：{err}"));
    }
    emit_context(app, &context);
    Ok(true)
}

/// A hidden (tray) or minimized main window is not a frozen renderer.
///
/// WebView2 throttles timers for background/hidden pages, so heartbeats may
/// legitimately stop for longer than [`HEARTBEAT_STALE`]. The watchdog must
/// grant a fresh grace window instead of opening the recovery window.
fn watchdog_exempt(minimized: bool, visible: bool) -> bool {
    minimized || !visible
}

/// Final watchdog verdict. Exemption (tray/minimize) dominates even when the
/// heartbeat is older than [`HEARTBEAT_STALE`]: a hidden WebView2 timer is
/// throttled by design, not frozen. Only a visible, non-minimized window may
/// open the recovery surface.
fn should_open_recovery(
    minimized: bool,
    visible: bool,
    has_heartbeat: bool,
    since_start: Duration,
    since_heartbeat: Duration,
) -> bool {
    !watchdog_exempt(minimized, visible)
        && declare_freeze(true, has_heartbeat, since_start, since_heartbeat)
}

fn spawn_watchdog(app: AppHandle, state: Arc<ResilienceState>) {
    let _ = std::thread::Builder::new()
        .name("mr-ui-watchdog".to_string())
        .spawn(move || {
            let mut last_tick = Instant::now();
            let mut last_boot = boot_time_now();
            loop {
                std::thread::sleep(WATCHDOG_TICK);
                let now = Instant::now();
                let gap = now.duration_since(last_tick);
                last_tick = now;
                let boot_now = boot_time_now();
                let boot_gap = match (last_boot, boot_now) {
                    (Some(before), Some(after)) => Some(after.saturating_sub(before)),
                    _ => None,
                };
                last_boot = boot_now;
                if resume_detected(gap, boot_gap) {
                    *state.last_heartbeat.lock() = Some(now);
                    clear_freeze_notice(state.as_ref());
                    continue;
                }
                let Some(main) = app.get_webview_window("main") else {
                    continue;
                };
                let minimized = main.is_minimized().unwrap_or(false);
                let visible = main.is_visible().unwrap_or(true);
                if watchdog_exempt(minimized, visible) {
                    // Being minimized is not a freeze. Restore grants a fresh grace
                    // window instead of immediately declaring the old timestamp stale.
                    *state.last_heartbeat.lock() = Some(Instant::now());
                    clear_freeze_notice(state.as_ref());
                    continue;
                }

                let last = *state.last_heartbeat.lock();
                let since_start = state.started.elapsed();
                let since_heartbeat = last.map(|instant| instant.elapsed()).unwrap_or(since_start);
                if !should_open_recovery(
                    minimized,
                    visible,
                    last.is_some(),
                    since_start,
                    since_heartbeat,
                ) {
                    continue;
                }
                // 用户关掉恢复窗后不要立刻弹回：冷却期内不再唤起；
                // 冷却结束且主窗仍未恢复时再唤起一次。判定与状态更新都在
                // maybe_notify_recovery 里完成：冷却期内不刷新任何时间戳，
                // 原子置位独立求值、不被短路跳过。
                if !maybe_notify_recovery(state.as_ref(), Instant::now()) {
                    continue;
                }

                if let Err(err) = open_recovery(
                    &app,
                    &state,
                    RecoveryTrigger::HeartbeatTimeout,
                    String::new(),
                ) {
                    crate::logging::log_error("watchdog", &format!("打开恢复窗口失败：{err}"));
                }
            }
        });
}

/// Called once from app setup. Counts unclean startup attempts, writes the
/// current in-flight marker, starts the watchdog, and only *prompts* after
/// repeated startup failures (never auto-enables safe mode).
pub fn initialize(app: &AppHandle, state: &Arc<ResilienceState>) -> Result<(), String> {
    let path = boot_guard_path()?;
    let launch_path = path.clone();
    let failures =
        match tauri::async_runtime::block_on(tauri::async_runtime::spawn_blocking(move || {
            begin_launch_at(&launch_path)
        })) {
            Ok(Ok(failures)) => failures,
            Ok(Err(err)) => {
                crate::logging::log_error("startup_guard", &format!("初始化启动守卫失败：{err}"));
                0
            }
            Err(err) => {
                crate::logging::log_error(
                    "startup_guard",
                    &format!("启动守卫后台任务失败（blocking-task-failed）：{err}"),
                );
                0
            }
        };
    crate::logging::log_error(
        "startup",
        &format!("应用启动；此前连续未完成启动次数：{failures}"),
    );

    spawn_watchdog(app.clone(), state.clone());

    let safe_mode = read_safe_mode_on_blocking_pool();
    if failures >= 2 && !safe_mode.active {
        let app = app.clone();
        let state = state.clone();
        let _ = std::thread::Builder::new()
            .name("mr-startup-recovery".to_string())
            .spawn(move || {
                std::thread::sleep(Duration::from_millis(1200));
                if let Err(err) = open_recovery(
                    &app,
                    &state,
                    RecoveryTrigger::StartupFailures,
                    failures.to_string(),
                ) {
                    crate::logging::log_error(
                        "startup_guard",
                        &format!("打开启动恢复提示失败：{err}"),
                    );
                }
            });
    }
    Ok(())
}

#[tauri::command]
pub fn heartbeat_ping(
    state: State<'_, Arc<ResilienceState>>,
    route: Option<String>,
    reader_mode: Option<String>,
    reader_page: Option<u32>,
) -> Result<(), String> {
    *state.last_heartbeat.lock() = Some(Instant::now());
    clear_freeze_notice(state.as_ref());
    if let Some(route) = route {
        *state.last_route.lock() = display_route(&route);
    }
    if let Some(mode) = reader_mode {
        *state.last_reader_mode.lock() = mode_allowlist(&mode);
    }
    if let Some(page) = reader_page {
        *state.last_reader_page.lock() = Some(page);
    }
    Ok(())
}

#[tauri::command]
pub fn resilience_report_rage_click(
    app: AppHandle,
    state: State<'_, Arc<ResilienceState>>,
    payload: RageClickPayload,
) -> Result<bool, String> {
    if payload.count < 5 || payload.window_ms > 1500 {
        return Ok(false);
    }
    let target = payload.target.trim();
    if target.len() > 256 {
        return Ok(false);
    }
    {
        let mut last = state.rage_last.lock();
        if last.is_some_and(|last| last.elapsed() < RAGE_COOLDOWN) {
            return Ok(false);
        }
        *last = Some(Instant::now());
    }
    if let Some(route) = display_route(&payload.route) {
        *state.last_route.lock() = Some(route);
    }
    // The target is deliberately not shown to the user: it is only a safe
    // tag/role signature and must never carry page text or filenames.
    let detail = format!("{} / {}ms", payload.count, payload.window_ms);
    let app = app.clone();
    let state = state.inner().clone();
    let count = payload.count;
    crate::logging::log_error(
        "recovery",
        &format!("检测到交互无响应（{count} 次点击）；正在打开独立恢复窗口"),
    );
    // Never build a second WebView synchronously inside a Tauri command: the
    // webview creation request needs the main event loop, which a synchronous
    // command is still occupying. Queue it and return so the recovery UI can
    // initialize while the main renderer remains frozen.
    std::thread::spawn(move || {
        match open_recovery(&app, &state, RecoveryTrigger::RageClick, detail) {
            Ok(_) => crate::logging::log_error("recovery", "独立恢复窗口已打开"),
            Err(err) => {
                crate::logging::log_error("recovery", &format!("打开独立恢复窗口失败：{err}"))
            }
        }
    });
    Ok(true)
}

#[tauri::command]
pub async fn get_recovery_context(
    app: AppHandle,
    state: State<'_, Arc<ResilienceState>>,
) -> Result<RecoveryContext, String> {
    let mut context = state
        .recovery_context
        .lock()
        .clone()
        .ok_or_else(|| "尚未记录恢复现场".to_string())?;
    let (_, heartbeat_age_ms, responsive) = heartbeat_readiness(&state);
    context.heartbeat_age_ms = heartbeat_age_ms;
    context.responsive = responsive;
    context.safe_mode = crate::commands::blocking(|| Ok(read_safe_mode_from_disk())).await?;
    *state.recovery_context.lock() = Some(context.clone());
    emit_context(&app, &context);
    Ok(context)
}

#[tauri::command]
pub async fn resilience_reload_main(
    app: AppHandle,
    state: State<'_, Arc<ResilienceState>>,
) -> Result<(), String> {
    let main = app.get_webview_window("main");
    let (_, _, responsive) = heartbeat_readiness(&state);
    if should_replace_main(main.is_some(), responsive) {
        crate::logging::log_error(
            "recovery",
            "主窗口缺失或无心跳；重建主窗口（不静默重启应用）",
        );
        return replace_main_window(app).await;
    }
    let main = main.expect("checked main exists");
    main.reload()
        .map_err(|err| format!("重载主窗口失败：{err}"))?;
    crate::logging::log_error("recovery", "用户选择了仅重载当前视图");
    Ok(())
}

/// A JS event loop can ignore a plain WebView reload. Destroying and rebuilding
/// the local main window is the only reliable escape when the renderer is in a
/// hard loop. The rebuilding thread sends a real result back so the recovery UI
/// never reports a fake success.
async fn replace_main_window(app: AppHandle) -> Result<(), String> {
    // 窗口创建必须让出命令线程/主事件循环；这里只确认重建任务已派出，
    // 真实结果由日志与恢复窗的目标探测确认，避免伪造“已重建”。
    std::thread::spawn(move || {
        if let Err(error) = rebuild_main_window(&app) {
            crate::logging::log_error("recovery", &format!("重建主窗口失败：{error}"));
        }
    });
    Ok(())
}

fn rebuild_main_window(app: &AppHandle) -> Result<(), String> {
    let existing = app.get_webview_window("main");
    let (url, scale, size, position, maximized, monitors) = if let Some(main) = existing.as_ref() {
        (
            main.url().ok(),
            main.scale_factor().unwrap_or(1.0),
            main.inner_size().ok(),
            main.outer_position().ok(),
            main.is_maximized().unwrap_or(false),
            main.available_monitors()
                .map(|list| monitor_rects(&list))
                .unwrap_or_default(),
        )
    } else {
        (
            None,
            1.0,
            None,
            None,
            false,
            app.available_monitors()
                .map(|list| monitor_rects(&list))
                .unwrap_or_default(),
        )
    };
    // 先从原窗口取出显示器拓扑：窗口一旦销毁，旧坐标就无从校验。
    // 原位置若已越界（副屏被拔掉/分辨率变化），宁可不设 position 让系统居中，
    // 也不要把它先放到屏幕外再 center，避免出现一闪而过的空白窗口。
    let safe_position = position.filter(|pos| {
        if monitors.is_empty() {
            return true;
        }
        let (width, height) = size
            .map(|size| (size.width, size.height))
            .unwrap_or((1200, 820));
        rect_visible_on_any_monitor(pos.x, pos.y, width, height, &monitors)
    });
    if position.is_some() && safe_position.is_none() {
        crate::logging::log_error(
            "recovery",
            "原主窗口位置已越界（显示器拓扑变化），交由系统重新居中",
        );
    }
    if let Some(main) = existing {
        main.destroy()
            .map_err(|err| format!("销毁卡死主窗口失败：{err}"))?;
    }
    // Let the native window and its label leave Tauri's registry.
    std::thread::sleep(Duration::from_millis(600));

    let target = match url {
        Some(url) => WebviewUrl::External(url),
        None => WebviewUrl::App("index.html".into()),
    };
    let mut builder = WebviewWindowBuilder::new(app, "main", target)
        .title("Moyu")
        .min_inner_size(900.0, 600.0)
        .decorations(false)
        .shadow(true)
        .resizable(true)
        .focused(true);
    if let Some(size) = size {
        builder = builder.inner_size(
            (size.width as f64 / scale).max(900.0),
            (size.height as f64 / scale).max(600.0),
        );
    } else {
        builder = builder.inner_size(1200.0, 820.0);
    }
    if maximized {
        builder = builder.maximized(true);
    } else if let Some(position) = safe_position {
        builder = builder.position(position.x as f64 / scale, position.y as f64 / scale);
    }
    let window = builder
        .build()
        .map_err(|err| format!("重建主窗口失败：{err}"))?;
    if let Err(err) = ensure_window_on_screen(&window) {
        crate::logging::log_error("recovery", &format!("主窗口位置校验失败：{err}"));
    }
    let _ = window.set_focus();
    crate::logging::log_error("recovery", "主窗口已重建，等待心跳恢复");
    Ok(())
}

#[tauri::command]
pub fn resilience_close_recovery(
    app: AppHandle,
    state: State<'_, Arc<ResilienceState>>,
) -> Result<(), String> {
    let window = app
        .get_webview_window(RECOVERY_LABEL)
        .ok_or_else(|| "恢复窗口已关闭".to_string())?;
    // 关闭的确实是冻结通知窗时才进入冷却；关闭与冻结无关的窗口不压制后续冻结。
    note_recovery_closed(state.as_ref(), Instant::now());
    window.close().map_err(|err| err.to_string())
}

#[tauri::command]
pub async fn get_safe_mode_state() -> Result<SafeModeState, String> {
    crate::commands::blocking(|| Ok(read_safe_mode_from_disk())).await
}

#[tauri::command]
pub async fn resilience_enable_safe_mode(
    app: AppHandle,
    reason: Option<String>,
) -> Result<SafeModeState, String> {
    let reason = normalize_safe_reason(reason.as_deref());
    let state = SafeModeState {
        active: true,
        reason: Some(reason.clone()),
        activated_at: Some(now_string()),
    };
    let persisted_state = state.clone();
    crate::commands::blocking(move || {
        let path = safe_mode_path().map_err(crate::source::BackendError::Msg)?;
        write_safe_mode_at(&path, &persisted_state).map_err(crate::source::BackendError::Msg)
    })
    .await?;
    crate::logging::log_error("safe_mode", &format!("用户启用安全模式：{reason}"));

    // D1b: safe mode closes Web Access before the browser/main window changes.
    // It is never restarted automatically when safe mode is later disabled.
    if let Some(runtime) = app.try_state::<Arc<crate::web_access::WebAccessRuntime>>() {
        let _ = runtime.stop(crate::web_access::StopReason::SafeMode).await;
    }
    if let Some(runtime) = app.try_state::<Arc<crate::web_access::CaDistributionRuntime>>() {
        runtime.stop().await;
    }

    if let Some(browser) = app.get_webview_window("browser") {
        let _ = browser.close();
    }
    let app_state = app.state::<Arc<AppState>>();
    app_state.cancel_handoff();
    app_state.invalidate_sources();

    let main = app.get_webview_window("main");
    let responsive = app
        .try_state::<Arc<ResilienceState>>()
        .map(|state| heartbeat_readiness(&state).2)
        .unwrap_or(false);
    if should_replace_main(main.is_some(), responsive) {
        // A frozen/missing renderer cannot process a plain reload. Recreate the
        // main WebView so the safe-mode startup policy is actually applied.
        match replace_main_window(app.clone()).await {
            Ok(()) => crate::logging::log_error("safe_mode", "已重建主窗口以应用安全模式"),
            Err(err) => crate::logging::log_error(
                "safe_mode",
                &format!("重建主窗口应用安全模式失败：{err}"),
            ),
        }
    } else if let Some(main) = main {
        if let Err(err) = main.reload() {
            crate::logging::log_error("safe_mode", &format!("重载主窗口失败：{err}"));
        }
    }
    if let Some(runtime) = app.try_state::<Arc<ResilienceState>>() {
        let runtime = runtime.inner().clone();
        if let Some(context) = runtime.recovery_context.lock().as_mut() {
            context.safe_mode = state.clone();
        }
        let updated = runtime.recovery_context.lock().as_ref().cloned();
        if let Some(context) = updated {
            emit_context(&app, &context);
        }
    }
    Ok(state)
}

#[tauri::command]
pub async fn resilience_disable_safe_mode(app: AppHandle) -> Result<SafeModeState, String> {
    let state = SafeModeState {
        active: false,
        reason: None,
        activated_at: None,
    };
    let persisted_state = state.clone();
    crate::commands::blocking(move || {
        let path = safe_mode_path().map_err(crate::source::BackendError::Msg)?;
        write_safe_mode_at(&path, &persisted_state).map_err(crate::source::BackendError::Msg)
    })
    .await?;
    crate::logging::log_error("safe_mode", "用户退出安全模式");
    if let Some(runtime) = app.try_state::<Arc<ResilienceState>>() {
        let runtime = runtime.inner().clone();
        if let Some(context) = runtime.recovery_context.lock().as_mut() {
            context.safe_mode = state.clone();
        }
        let updated = runtime.recovery_context.lock().as_ref().cloned();
        if let Some(context) = updated {
            emit_context(&app, &context);
        }
    }
    Ok(state)
}

#[tauri::command]
pub async fn resilience_mark_ready() -> Result<(), String> {
    crate::commands::blocking(move || {
        let path = boot_guard_path().map_err(crate::source::BackendError::Msg)?;
        mark_ready_at(&path).map_err(crate::source::BackendError::Msg)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "mr-resilience-{}-{tag}-{nanos}.json",
            std::process::id()
        ))
    }

    #[test]
    fn online_is_allowed_when_safe_mode_is_absent_or_inactive() {
        // 正常启动：没有 safe-mode.json，或文件写着 inactive，都必须放行。
        // 这两条是「在线直读被误判成安全模式」的回归防线。
        let missing = temp_path("safe-missing");
        assert!(ensure_online_allowed_at(&missing).is_ok());

        let inactive = temp_path("safe-inactive");
        std::fs::write(
            &inactive,
            br#"{"active":false,"reason":null,"activatedAt":null}"#,
        )
        .expect("write");
        assert!(ensure_online_allowed_at(&inactive).is_ok());

        let _ = std::fs::remove_file(&missing);
        let _ = std::fs::remove_file(&inactive);
    }

    #[test]
    fn online_is_blocked_when_safe_mode_is_active_or_unreadable() {
        let active = temp_path("safe-active");
        std::fs::write(
            &active,
            br#"{"active":true,"reason":"manual","activatedAt":"2026-11-09T00:00:00"}"#,
        )
        .expect("write");
        let err = ensure_online_allowed_at(&active).expect_err("must block");
        assert!(err.contains("web-access-safe-mode"), "{err}");

        // 损坏的状态文件按 fail-closed 阻断，但同样带稳定码。
        let corrupt = temp_path("safe-corrupt");
        std::fs::write(&corrupt, b"{ not json").expect("write");
        let err = ensure_online_allowed_at(&corrupt).expect_err("must block");
        assert!(err.contains("safe-mode-unavailable"), "{err}");

        let _ = std::fs::remove_file(&active);
        let _ = std::fs::remove_file(&corrupt);
    }

    #[test]
    fn watchdog_exempts_tray_and_minimized_windows() {
        // Tray residency (window.hide()) and minimize both stop heartbeats
        // because WebView2 throttles background timers.
        assert!(watchdog_exempt(false, false));
        assert!(watchdog_exempt(true, false));
        assert!(watchdog_exempt(true, true));
        // A visible, non-minimized window is still watched.
        assert!(!watchdog_exempt(false, true));
    }

    #[test]
    fn hidden_to_tray_is_exempt_even_after_a_stale_heartbeat() {
        // Regression: closing the main window hides it to the tray. WebView2
        // throttles timers, so the heartbeat legitimately stops longer than
        // HEARTBEAT_STALE. The watchdog must never open a recovery window while
        // the main window is hidden (is_visible == false) or minimized.
        let stale = HEARTBEAT_STALE + Duration::from_secs(30);
        let long_run = BOOT_GRACE + Duration::from_secs(120);
        assert!(!should_open_recovery(false, false, true, long_run, stale));
        assert!(!should_open_recovery(true, true, true, long_run, stale));
        // Sanity: a visible, non-minimized window with the same stale heartbeat
        // still opens the recovery surface.
        assert!(should_open_recovery(false, true, true, long_run, stale));
    }

    #[test]
    fn recovery_can_be_reopened_after_close_but_not_in_a_loop() {
        // 从未关闭过：允许立即唤起。
        let now = Instant::now();
        assert!(reopen_allowed(None, now, RECOVERY_REOPEN_COOLDOWN));
        // 刚被用户关闭：冷却期内不再弹回。
        assert!(!reopen_allowed(Some(now), now, RECOVERY_REOPEN_COOLDOWN));
        // 冷却结束后仍允许再次唤起——否则用户关掉就永远没有恢复入口。
        let after = now + RECOVERY_REOPEN_COOLDOWN;
        assert!(reopen_allowed(Some(now), after, RECOVERY_REOPEN_COOLDOWN));
    }

    #[test]
    fn closing_unrelated_recovery_window_does_not_suppress_next_freeze() {
        // 回归：此前"关闭恢复窗"会把"上次通知时间"写成关闭时刻，
        // 于是关闭与冻结无关的窗口也会把随后的真实冻结压进冷却期，
        // 表现为恢复窗永不出现（chaos:freeze-suite 超时）。
        let state = new_state();
        let now = Instant::now();
        // 关闭一个与冻结无关的窗口：此时 freeze_notified 仍为 false。
        note_recovery_closed(state.as_ref(), now);
        assert!(
            state.last_closed.lock().is_none(),
            "关闭无关窗口不得进入冷却期"
        );
        // 随后的真实冻结必须能立刻唤起恢复窗。
        assert!(
            maybe_notify_recovery(state.as_ref(), now + Duration::from_millis(10)),
            "关闭无关窗口后，真实冻结必须能立即唤起恢复窗"
        );
    }

    #[test]
    fn closing_freeze_notice_starts_cooldown_without_extending_it() {
        let state = new_state();
        let now = Instant::now();
        // 冻结通知窗已开 → 用户关闭 → 进入冷却。
        assert!(maybe_notify_recovery(state.as_ref(), now));
        note_recovery_closed(state.as_ref(), now);
        let closed_at = *state.last_closed.lock();
        assert!(closed_at.is_some(), "关闭冻结通知窗必须进入冷却期");

        // 冷却期内连续心跳：不得唤起，也**不得刷新任何时间戳**
        // （否则冷却会被无限延长，冻结再也不会唤起恢复窗）。
        for step in 1..=5 {
            let tick = now + Duration::from_millis(200 * step);
            assert!(
                !maybe_notify_recovery(state.as_ref(), tick),
                "冷却期内不得唤起恢复窗"
            );
            assert_eq!(
                *state.last_closed.lock(),
                closed_at,
                "冷却期内不得延长冷却时间"
            );
            assert!(
                state.last_notified.lock().is_none(),
                "冷却期内不得刷新通知时间"
            );
        }
    }

    #[test]
    fn cooldown_expires_so_recovery_can_be_reopened_again() {
        let state = new_state();
        let now = Instant::now();
        assert!(maybe_notify_recovery(state.as_ref(), now));
        note_recovery_closed(state.as_ref(), now);
        // 冷却期内不再唤起。
        assert!(!maybe_notify_recovery(
            state.as_ref(),
            now + Duration::from_secs(1)
        ));
        // 冷却到期后重新唤起（用户关掉仍保留恢复入口）。
        assert!(
            maybe_notify_recovery(
                state.as_ref(),
                now + RECOVERY_REOPEN_COOLDOWN + Duration::from_secs(1)
            ),
            "冷却结束后必须能再次唤起恢复窗"
        );
    }

    #[test]
    fn notify_flag_is_read_independently_from_the_cooldown_check() {
        let state = new_state();
        let now = Instant::now();
        assert!(maybe_notify_recovery(state.as_ref(), now));
        assert!(state.freeze_notified.load(Ordering::SeqCst));
        let notified_at = *state.last_notified.lock();
        // 已通知过时不再重复通知，且不得刷新通知时间。
        assert!(!maybe_notify_recovery(
            state.as_ref(),
            now + Duration::from_secs(1)
        ));
        assert_eq!(
            *state.last_notified.lock(),
            notified_at,
            "已通知过时不得刷新通知时间"
        );
    }

    #[test]
    fn heartbeat_clears_notice_state_so_next_freeze_is_immediate() {
        let state = new_state();
        let now = Instant::now();
        assert!(maybe_notify_recovery(state.as_ref(), now));
        note_recovery_closed(state.as_ref(), now);
        clear_freeze_notice(state.as_ref());
        assert!(!state.freeze_notified.load(Ordering::SeqCst));
        assert!(state.last_notified.lock().is_none());
        assert!(
            state.last_closed.lock().is_none(),
            "心跳恢复后不得残留冷却期"
        );
        assert!(
            maybe_notify_recovery(state.as_ref(), now + Duration::from_millis(10)),
            "心跳恢复后下一次冻结必须能立即唤起"
        );
    }

    #[test]
    fn rect_visibility_requires_64px_overlap() {
        let primary = [(0, 0, 1920, 1080)];
        let visible =
            |x: i32, y: i32, w: u32, h: u32| rect_visible_on_any_monitor(x, y, w, h, &primary);
        assert!(visible(100, 100, 800, 600));
        assert!(!visible(2000, 100, 800, 600));
        // 右边/下边只留 64px 算可见，63px 不算。
        assert!(visible(1920 - 64, 100, 800, 600));
        assert!(!visible(1920 - 63, 100, 800, 600));
        assert!(visible(100, 1080 - 64, 800, 600));
        assert!(!visible(100, 1080 - 63, 800, 600));
        // 完全盖住显示器也只算“可见”，不要求交集小于显示器。
        assert!(visible(-500, -500, 4000, 3000));
    }

    #[test]
    fn rect_visibility_handles_negative_and_multiple_monitors() {
        // 主屏左侧的副屏：坐标为负。
        let left_secondary = [(-1920, 0, 1920, 1080), (0, 0, 1920, 1080)];
        let on_secondary = |x: i32, y: i32, w: u32, h: u32| {
            rect_visible_on_any_monitor(x, y, w, h, &left_secondary)
        };
        assert!(on_secondary(-1800, 200, 800, 600));
        assert!(!on_secondary(-2100, 200, 100, 600));
        // 副屏在主屏上方：坐标同样为负。
        let above = [(0, -1080, 1920, 1080), (0, 0, 1920, 1080)];
        let on_above =
            |x: i32, y: i32, w: u32, h: u32| rect_visible_on_any_monitor(x, y, w, h, &above);
        assert!(on_above(200, -1000, 800, 600));
        assert!(!on_above(200, -1400, 800, 300));
        // 并排两屏的接缝：每侧各 32px 不算可见，单侧满 64px 才算。
        let side_by_side = [(0, 0, 1920, 1080), (1920, 0, 1920, 1080)];
        let on_pair =
            |x: i32, y: i32, w: u32, h: u32| rect_visible_on_any_monitor(x, y, w, h, &side_by_side);
        assert!(!on_pair(1920 - 32, 100, 64, 600));
        assert!(on_pair(1920 - 64, 100, 128, 600));
        assert!(on_pair(1950, 100, 800, 600));
    }

    #[test]
    fn rect_visibility_rejects_empty_geometry_and_avoids_overflow() {
        let no_monitors: [(i32, i32, u32, u32); 0] = [];
        let primary = [(0, 0, 1920, 1080)];
        let tiny_monitor = [(0, 0, 0, 1080)];
        assert!(!rect_visible_on_any_monitor(0, 0, 800, 600, &no_monitors));
        assert!(!rect_visible_on_any_monitor(0, 0, 0, 600, &primary));
        assert!(!rect_visible_on_any_monitor(0, 0, 800, 600, &tiny_monitor));
        // 高 DPI 副屏的远端坐标不能溢出 i32 边界导致误判为可见。
        let far = [(16000, 9000, 3840, 2160)];
        let on_far = |x: i32, y: i32, w: u32, h: u32| rect_visible_on_any_monitor(x, y, w, h, &far);
        assert!(on_far(16100, 9100, 800, 600));
        assert!(!on_far(i32::MAX, 9100, 800, 600));
    }

    #[test]
    fn boot_guard_ignores_first_launch_then_counts_unclean_attempts() {
        let path = temp_path("boot");
        assert_eq!(begin_launch_at(&path).unwrap(), 0);
        assert_eq!(begin_launch_at(&path).unwrap(), 1);
        assert_eq!(begin_launch_at(&path).unwrap(), 2);
        mark_ready_at(&path).unwrap();
        assert_eq!(begin_launch_at(&path).unwrap(), 0);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn corrupt_boot_guard_is_fail_closed_and_reaches_recovery_threshold() {
        let path = temp_path("boot-corrupt");
        std::fs::write(&path, "{not-json").unwrap();
        // 损坏文件按一次未完成启动计，begin_launch 后必须达到恢复提示阈值。
        assert!(
            begin_launch_at(&path).unwrap() >= 2,
            "损坏的启动守卫不得把崩溃计数清零"
        );
        assert_eq!(read_boot_guard_at(&path).failures, 2);
        assert!(!read_boot_guard_at(&path).clean);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn boot_guard_write_is_atomic_and_leaves_no_temp_files() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("mr-resilience-boot-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(BOOT_GUARD_FILE);
        let guard = BootGuard {
            clean: false,
            failures: 3,
            last_launch_at: Some("2026-11-09T00:00:00Z".to_string()),
        };
        write_boot_guard_at(&path, &guard).unwrap();
        let read_back = read_boot_guard_at(&path);
        assert!(!read_back.clean);
        assert_eq!(read_back.failures, 3);
        assert_eq!(read_back.last_launch_at, guard.last_launch_at);

        // 原子写用 tmp-* 过渡文件，成功后不得残留。
        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "残留临时文件：{leftovers:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn safe_mode_round_trips_and_unknown_reason_is_manual() {
        let path = temp_path("safe");
        let active = SafeModeState {
            active: true,
            reason: Some(normalize_safe_reason(Some("something"))),
            activated_at: Some(now_string()),
        };
        write_safe_mode_at(&path, &active).unwrap();
        assert_eq!(read_safe_mode_at(&path), active);
        assert_eq!(active.reason.as_deref(), Some("manual"));
        assert_eq!(
            normalize_safe_reason(Some("startupFailures")),
            "startupFailures"
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn corrupt_safe_mode_file_is_fail_closed() {
        let path = temp_path("safe-corrupt");
        std::fs::write(&path, "{not-json").unwrap();
        assert!(read_safe_mode_result(&path).is_err());
        let state = read_safe_mode_at(&path);
        assert!(state.active, "损坏文件必须按安全模式处理");
        assert_eq!(state.reason.as_deref(), Some("unreadable"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn resume_gap_and_missing_main_trigger_rebuild_not_freeze() {
        assert!(!is_resume_gap(Duration::from_secs(1)));
        assert!(is_resume_gap(Duration::from_secs(3)));
        // Linux CLOCK_BOOTTIME 跨 suspend 前进，而 Instant 不动：
        // 只要 boot 时钟跳跃就必须当作唤醒，不能弹恢复窗。
        assert!(resume_detected(
            Duration::from_secs(1),
            Some(Duration::from_secs(3600))
        ));
        assert!(!resume_detected(
            Duration::from_secs(1),
            Some(Duration::from_secs(1))
        ));
        assert!(!resume_detected(Duration::from_secs(1), None));
        assert!(!should_replace_main(true, true));
        assert!(should_replace_main(true, false));
        assert!(should_replace_main(false, false));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_wall_clock_is_available_for_resume_detection() {
        // 合盖唤醒时墙钟大步前进；`boot_time_now` 必须始终可读，
        // 否则看门狗会退回只看 Instant，可能漏掉唤醒或误判冻结。
        let first = boot_time_now().expect("macOS wall clock must be readable");
        std::thread::sleep(Duration::from_millis(5));
        let second = boot_time_now().expect("macOS wall clock must be readable");
        assert!(second >= first);
        assert!(resume_detected(
            Duration::from_secs(1),
            Some(second + Duration::from_secs(3600) - first)
        ));
    }

    #[test]
    fn freeze_requires_stale_heartbeat_or_initial_grace() {
        assert!(!declare_freeze(
            false,
            true,
            Duration::from_secs(60),
            Duration::from_secs(60)
        ));
        assert!(!declare_freeze(
            true,
            true,
            Duration::from_secs(60),
            Duration::from_millis(5_999)
        ));
        assert!(declare_freeze(
            true,
            true,
            Duration::from_secs(60),
            Duration::from_secs(6)
        ));
        assert!(!declare_freeze(
            true,
            false,
            Duration::from_secs(11),
            Duration::from_secs(11)
        ));
        assert!(declare_freeze(
            true,
            false,
            Duration::from_secs(12),
            Duration::from_secs(12)
        ));
    }

    #[test]
    fn safe_mode_serializes_camel_case_for_frontend() {
        let state = SafeModeState {
            active: true,
            reason: Some("userRecovery".into()),
            activated_at: Some("2026-10-23T10:00:00+08:00".into()),
        };
        let json = serde_json::to_string(&state).unwrap();
        assert!(json.contains("\"activatedAt\""));
        assert!(json.contains("\"active\":true"));
    }

    #[test]
    fn startup_failure_context_uses_heartbeat_age_and_safe_state() {
        let state = new_state();
        let context = current_context(&state, RecoveryTrigger::StartupFailures, "2".into());
        assert_eq!(context.trigger, RecoveryTrigger::StartupFailures);
        assert_eq!(context.detail, "2");
        assert!(!context.responsive);
        assert!(context.heartbeat_age_ms < HEARTBEAT_STALE.as_millis() as u64);
    }
}
