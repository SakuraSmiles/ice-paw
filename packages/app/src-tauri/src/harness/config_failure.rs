//! 已入账的消息因 Agent 配置错误未能起跑时，只通知状态，不伪造回合终态。

use tauri::{AppHandle, Emitter};

use crate::db::agent_file::AGENT_CONFIG_FAILURE_PREFIX;
use crate::error::AppError;
use crate::infra::protocol::ChatConfigBlockedPayload;

const EVENT: &str = "chat:config-blocked";

fn blocked_payload(
    conversation_id: &str,
    agent_id: &str,
    error: &AppError,
    context: &str,
) -> Option<ChatConfigBlockedPayload> {
    let AppError::Validation(message) = error else {
        return None;
    };
    if !message.starts_with(AGENT_CONFIG_FAILURE_PREFIX) {
        return None;
    }
    Some(ChatConfigBlockedPayload {
        conversation_id: conversation_id.into(),
        agent_id: agent_id.into(),
        message: format!("{context} {message}"),
    })
}

/// 只识别统一 YAML 加载器的安全错误，不把凭据、数据库等其他失败改成配置错误。
/// 消息已经保存：不更新消息、不标记已消费，也不取消或清理任何在途回合。
pub(crate) fn notify_config_blocked(
    app: &AppHandle,
    conversation_id: &str,
    agent_id: &str,
    error: &AppError,
    context: &str,
) {
    let Some(payload) = blocked_payload(conversation_id, agent_id, error, context) else {
        return;
    };
    if let Err(error) = app.emit(EVENT, payload) {
        tracing::warn!(target: "ice_paw.agent.config", conversation_id, agent_id,
            "发送 Agent 配置阻止运行的通知失败: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::agent_file::{AgentConfigIssue, AgentConfigIssueKind};

    fn configuration_error() -> AppError {
        AgentConfigIssue {
            kind: AgentConfigIssueKind::Parse,
            path: "managed/agents/broken/agent.yaml".into(),
            line: Some(4),
            column: Some(12),
            message: "YAML 格式或字段类型不正确。修复后重试。".into(),
        }
        .into_app_error()
    }

    #[test]
    fn only_the_exact_config_validation_envelope_is_notified() {
        assert!(blocked_payload("conv", "agent", &configuration_error(), "已保存").is_some());
        for error in [
            AppError::Validation("其他参数无效".into()),
            AppError::Validation(format!("其他错误包含 {AGENT_CONFIG_FAILURE_PREFIX}")),
            AppError::Internal(format!("{AGENT_CONFIG_FAILURE_PREFIX}内部错误")),
            AppError::Stronghold("凭据读取失败".into()),
            AppError::Cancelled,
        ] {
            assert!(blocked_payload("conv", "agent", &error, "已保存").is_none());
        }
    }

    #[test]
    fn blocked_payload_identifies_the_affected_agent_without_an_assistant_terminal_message() {
        let error = configuration_error();
        let context = "消息已保存并保留；本次续跑未开始。";
        let payload = blocked_payload("conversation-a", "broken", &error, context).unwrap();
        let json = serde_json::to_value(payload).unwrap();
        let AppError::Validation(message) = error else {
            unreachable!();
        };
        assert_eq!(
            json,
            serde_json::json!({
                "conversation_id": "conversation-a",
                "agent_id": "broken",
                "message": format!("{context} {message}"),
            })
        );
        assert_eq!(EVENT, "chat:config-blocked");
        assert!(!json["message"].as_str().unwrap().contains("未发送"));
        assert!(json.get("message_id").is_none());
        assert!(json.get("finish_reason").is_none());
    }

    #[test]
    fn inbox_and_channel_keep_their_own_saved_message_context() {
        let error = configuration_error();
        for context in [
            "来件已保存并保留在收件箱；该 Agent 本次未运行。",
            "频道消息已保留；本次跳过该 Agent。",
        ] {
            let payload = blocked_payload("conv", "affected", &error, context).unwrap();
            assert!(payload.message.starts_with(context));
            assert!(payload.message.contains("第 4 行，第 12 列"));
            assert_eq!(payload.agent_id, "affected");
        }
    }
}
