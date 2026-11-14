//! 日志查看相关 Tauri Commands
//!
//! - `get_logs(line_count)`   tail 当前日志文件最近 N 行
//! - `get_data_dir()`         返回 app 数据目录路径
//! - `open_data_dir()`        用文件管理器打开数据目录
//! - `report_ui_navigation`   固定词表的设置页导航观测（不接收用户内容）

use serde::Deserialize;
use tauri::AppHandle;

use crate::error::{AppError, AppResult};
use crate::logging;

/// 默认拉取行数 & 上限（防止前端误传超大值导致整文件读爆内存）
const DEFAULT_LINES: usize = 500;
const MAX_LINES: usize = 5000;

/// 耗时只用于定位卡顿；后台挂起或异常数值最多记为 1 小时。
const MAX_NAVIGATION_DURATION_MS: u64 = 3_600_000;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum NavigationPage {
    Settings,
    SettingsGeneral,
    SettingsModels,
    SettingsAgents,
    SettingsMcp,
    SettingsKb,
    SettingsTasks,
    SettingsLogs,
    SettingsAbout,
}

impl NavigationPage {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::SettingsGeneral => "settings_general",
            Self::SettingsModels => "settings_models",
            Self::SettingsAgents => "settings_agents",
            Self::SettingsMcp => "settings_mcp",
            Self::SettingsKb => "settings_kb",
            Self::SettingsTasks => "settings_tasks",
            Self::SettingsLogs => "settings_logs",
            Self::SettingsAbout => "settings_about",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum NavigationPhase {
    Load,
    Route,
}

impl NavigationPhase {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Load => "load",
            Self::Route => "route",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum NavigationOutcome {
    Loaded,
    Failed,
    Slow,
}

impl NavigationOutcome {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Loaded => "loaded",
            Self::Failed => "failed",
            Self::Slow => "slow",
        }
    }
}

/// 不接受错误原文、URL、路由参数或用户内容，避免前端日志成为内容外泄入口。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiNavigationReport {
    page: NavigationPage,
    phase: NavigationPhase,
    outcome: NavigationOutcome,
    duration_ms: u64,
}

fn emit_navigation_report(input: &UiNavigationReport) {
    let page = input.page.as_str();
    let phase = input.phase.as_str();
    let outcome = input.outcome.as_str();
    let duration_ms = input.duration_ms.min(MAX_NAVIGATION_DURATION_MS);
    match input.outcome {
        NavigationOutcome::Loaded => tracing::info!(
            target: "ice_paw.ui.navigation", page, phase, outcome, duration_ms,
            "设置页面导航记录"
        ),
        NavigationOutcome::Slow => tracing::warn!(
            target: "ice_paw.ui.navigation", page, phase, outcome, duration_ms,
            "设置页面导航缓慢"
        ),
        NavigationOutcome::Failed => tracing::error!(
            target: "ice_paw.ui.navigation", page, phase, outcome, duration_ms,
            "设置页面导航失败"
        ),
    }
}

/// 前端仅在首次加载成功、异常或超时观测时调用；通过既有非阻塞生产日志落盘。
#[tauri::command]
pub async fn report_ui_navigation(input: UiNavigationReport) -> AppResult<()> {
    emit_navigation_report(&input);
    Ok(())
}

/// tail 当前日志文件最近 `line_count` 行。
///
/// 文件读取为阻塞 IO，丢到 `spawn_blocking` 避免占用异步运行时线程。
#[tauri::command]
pub async fn get_logs(app: AppHandle, line_count: Option<usize>) -> AppResult<Vec<String>> {
    let n = line_count.unwrap_or(DEFAULT_LINES).clamp(1, MAX_LINES);
    let dir = logging::log_dir(&app)?;
    let path = logging::current_log_path(&dir).ok_or_else(|| AppError::NotFound {
        resource: "log_file",
        id: dir.display().to_string(),
    })?;

    tauri::async_runtime::spawn_blocking(move || logging::tail_lines(&path, n))
        .await
        .map_err(|e| AppError::Internal(format!("读日志任务失败: {e}")))?
}

/// 返回 app 数据目录路径（前端「数据目录」行展示）。
#[tauri::command]
pub async fn get_data_dir(app: AppHandle) -> AppResult<String> {
    Ok(logging::data_dir(&app)?.display().to_string())
}

/// 用系统文件管理器打开数据目录。
///
/// 走后端 opener Rust API（不经前端 IPC 权限门控），打包后也能用。
#[tauri::command]
pub async fn open_data_dir(app: AppHandle) -> AppResult<()> {
    let dir = logging::data_dir(&app)?;
    tauri_plugin_opener::open_path(&dir, None::<&str>)
        .map_err(|e| AppError::Internal(format!("打开数据目录失败: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use serde_json::{json, Value};

    use super::*;

    fn payload() -> Value {
        json!({
            "page": "settings_general",
            "phase": "load",
            "outcome": "loaded",
            "duration_ms": 42,
        })
    }

    #[test]
    fn navigation_reports_accept_only_the_documented_vocabulary() {
        for page in [
            "settings",
            "settings_general",
            "settings_models",
            "settings_agents",
            "settings_mcp",
            "settings_kb",
            "settings_tasks",
            "settings_logs",
            "settings_about",
        ] {
            for phase in ["load", "route"] {
                for outcome in ["loaded", "failed", "slow"] {
                    let mut input = payload();
                    input["page"] = json!(page);
                    input["phase"] = json!(phase);
                    input["outcome"] = json!(outcome);
                    let parsed: UiNavigationReport = serde_json::from_value(input).unwrap();
                    assert_eq!(parsed.page.as_str(), page);
                    assert_eq!(parsed.phase.as_str(), phase);
                    assert_eq!(parsed.outcome.as_str(), outcome);
                }
            }
        }
        for (field, value) in [
            ("page", json!("/settings/general?private=value")),
            ("phase", json!("arbitrary-phase")),
            ("outcome", json!("arbitrary-error")),
            ("duration_ms", json!(-1)),
            ("duration_ms", json!(1.5)),
            ("duration_ms", json!("42")),
            ("duration_ms", Value::Null),
        ] {
            let mut input = payload();
            input[field] = value;
            assert!(serde_json::from_value::<UiNavigationReport>(input).is_err());
        }
    }

    #[test]
    fn navigation_reports_reject_extra_content_and_require_all_fields() {
        for field in ["message", "url", "error", "user_content"] {
            let mut input = payload();
            input[field] = json!("private fixture content");
            assert!(serde_json::from_value::<UiNavigationReport>(input).is_err());
        }
        for field in ["page", "phase", "outcome", "duration_ms"] {
            let mut input = payload();
            input.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<UiNavigationReport>(input).is_err());
        }
    }

    #[derive(Clone, Default)]
    struct LogBuffer(Arc<Mutex<Vec<u8>>>);

    impl Write for LogBuffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn navigation_logs_use_the_correct_level_and_cap_duration_before_emitting() {
        let buffer = LogBuffer::default();
        let captured = buffer.0.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_target(true)
            .with_writer(move || buffer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            for (outcome, duration) in [
                ("loaded", 0),
                ("loaded", 42),
                ("slow", MAX_NAVIGATION_DURATION_MS),
                ("slow", MAX_NAVIGATION_DURATION_MS + 1),
                ("failed", u64::MAX),
            ] {
                let mut input = payload();
                input["outcome"] = json!(outcome);
                input["duration_ms"] = json!(duration);
                emit_navigation_report(&serde_json::from_value(input).unwrap());
            }
        });
        let output = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        let lines: Vec<_> = output.lines().collect();
        assert_eq!(lines.len(), 5);
        for (line, level) in lines.iter().zip(["INFO", "INFO", "WARN", "WARN", "ERROR"]) {
            assert!(line.contains(level), "{line}");
            assert!(line.contains("ice_paw.ui.navigation"), "{line}");
            assert!(line.contains("page=\"settings_general\""), "{line}");
            assert!(line.contains("phase=\"load\""), "{line}");
        }
        assert!(lines[0].contains("duration_ms=0"));
        assert!(lines[1].contains("duration_ms=42"));
        for line in &lines[2..] {
            assert!(line.contains("duration_ms=3600000"), "{line}");
        }
        assert!(!output.contains(&u64::MAX.to_string()));
        assert!(!output.contains("3600001"));
    }
}
