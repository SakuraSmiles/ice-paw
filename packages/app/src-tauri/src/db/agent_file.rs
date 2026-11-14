//! Agent 行为配置的统一读侧：合法缺席与损坏分开，任何调用方都不得把错误当默认值。

use std::path::Path;

use serde::Serialize;

use super::models::AgentFileConfig;
use crate::error::AppError;

#[cfg(test)]
mod tests;

pub const AGENT_CONFIG_FAILURE_PREFIX: &str = "Agent 配置加载失败：";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentConfigIssueKind {
    Read,
    Parse,
}

/// 可安全送到界面和日志；不保存解析器错误正文，后者可能包含 YAML 中的秘密值。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentConfigIssue {
    pub kind: AgentConfigIssueKind,
    pub path: String,
    pub line: Option<usize>,
    pub column: Option<usize>,
    pub message: String,
}

impl AgentConfigIssue {
    pub fn log(&self, agent_id: &str) {
        tracing::warn!(target: "ice_paw.agent.config", agent_id,
            kind = ?self.kind, path = %self.path, line = ?self.line, column = ?self.column,
            "Agent 配置加载失败，新回合不会使用数据库值继续执行");
    }

    pub fn into_app_error(self) -> AppError {
        let location = match (self.line, self.column) {
            (Some(line), Some(column)) => format!("（第 {line} 行，第 {column} 列）"),
            (Some(line), None) => format!("（第 {line} 行）"),
            _ => String::new(),
        };
        AppError::Validation(format!(
            "{AGENT_CONFIG_FAILURE_PREFIX}{} 文件：{}{}",
            self.message, self.path, location,
        ))
    }
}

/// None / NotFound 保持 DB-only、router、worker 和旧 Agent 的兼容语义。
/// 使用异步文件读取，不在运行时线程同步访问磁盘；每次调用重新读取，修好即恢复。
pub async fn load(config_dir: Option<&str>) -> Result<Option<AgentFileConfig>, AgentConfigIssue> {
    let Some(dir) = config_dir else {
        return Ok(None);
    };
    let path = Path::new(dir).join("agent.yaml");
    let content = match tokio::fs::read_to_string(&path).await {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            let is_directory = tokio::fs::metadata(&path)
                .await
                .is_ok_and(|metadata| metadata.is_dir());
            let reason = if is_directory {
                "agent.yaml 当前是目录，需要改为 UTF-8 配置文件"
            } else {
                match error.kind() {
                    std::io::ErrorKind::PermissionDenied => "文件读取权限不足",
                    std::io::ErrorKind::InvalidData => "文件编码无效，须使用 UTF-8",
                    _ => "无法读取配置文件，请检查文件类型、访问权限与存储位置",
                }
            };
            return Err(AgentConfigIssue {
                kind: AgentConfigIssueKind::Read,
                path: path.to_string_lossy().into_owned(),
                line: None,
                column: None,
                message: format!("{reason}。修复后重新加载配置或重试任务，无需重启软件。"),
            });
        }
    };
    serde_yaml::from_str(&content)
        .map(Some)
        .map_err(|error| {
            let location = error.location();
            AgentConfigIssue {
                kind: AgentConfigIssueKind::Parse,
                path: path.to_string_lossy().into_owned(),
                line: location.as_ref().map(|location| location.line()),
                column: location.as_ref().map(|location| location.column()),
                message: "YAML 格式或字段类型不正确。请打开 agent.yaml 修正后重新加载配置或重试任务，无需重启软件。".into(),
            }
        })
}
