//! 工具权限策略 — 路径白名单 + 用户确认授权
//!
//! Phase 1: 从 `tool_registry/authority.rs` 迁出，位于 `harness/` 顶层。
//!
//! 设计要点：
//! - `PathWhitelistConfig` 定义路径白名单配置
//! - `PathAuthSession` 跟踪「本会话已授权的路径/目录/工具」（跨轮持久，
//!   由 `AuthSessionRegistry` 按 conversation 管理）
//! - `AuthorizationDecision` 表达「直接放行 / 需要用户确认 / 拒绝」三态

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::harness::mcp::AuthorizationLevel;
use crate::infra::{auth_path, path_norm};

// =========================================================================
// PathWhitelistConfig — 路径白名单配置
// =========================================================================

/// 路径白名单配置
#[derive(Debug, Clone, Default)]
pub struct PathWhitelistConfig {
    /// 允许的路径列表（目录或文件，例如 `["~/workspace/", "/tmp/"]`）
    pub allowed_paths: Vec<String>,
}

/// 判断给定路径是否在白名单内
///
/// 规则：
/// - 白名单为空 → 全部拒绝（安全默认）
/// - 先解析目标与授权根的真实落点，再经 `path_norm::path_within` 比较组件。
///   不存在的文件解析已有父目录；无法确定真实位置时不免审批。
pub fn is_path_allowed(path: &str, config: &PathWhitelistConfig) -> bool {
    if config.allowed_paths.is_empty() {
        return false;
    }
    let Ok(target) = auth_path::resolve(Path::new(path)) else {
        return false;
    };
    config.allowed_paths.iter().any(|allowed| {
        auth_path::resolve(Path::new(allowed))
            .is_ok_and(|root| path_norm::path_within(&target, &root))
    })
}

// =========================================================================
// AuthorizationDecision — 授权决策
// =========================================================================

/// 授权决策结果
///
/// 由 `check_authorization_with_session()` 返回，调用方根据结果决定
/// 直接执行 / 弹窗 / 拒绝。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuthorizationDecision {
    /// 直接放行（路径在白名单 / 工具 Always）
    Allow,
    /// 需要用户在前端弹窗确认
    Confirm {
        /// 唯一请求 ID（用于匹配前端响应）
        request_id: String,
        /// 工具名
        tool_name: String,
        /// 待访问的路径
        file_path: String,
        /// 工具调用参数（JSON 字符串，便于前端展示）
        arguments: String,
        /// 触发原因（前端展示文案）
        reason: String,
    },
    /// 永久拒绝（保留：未来扩展）
    Deny { reason: String },
}

impl AuthorizationDecision {
    /// 是否直接放行
    pub fn is_allowed(&self) -> bool {
        matches!(self, AuthorizationDecision::Allow)
    }

    /// 是否需要前端弹窗
    pub fn needs_confirm(&self) -> bool {
        matches!(self, AuthorizationDecision::Confirm { .. })
    }
}

// =========================================================================
// PathAuthSession — 会话级分层授权记忆
// =========================================================================

/// 会话级分层授权记忆（#11；2026-09-03 起跨轮持久）
///
/// 跟踪「本会话运行期内已被用户 `Allow`」的授权，四档 grant：
/// 精确路径 / 目录（含子目录）/ 工具 / server，判定序 **tool > dir > path**
///（server 档独立判定，只覆盖外部 server 工具，见 [`PathAuthSession::is_server_authorized`]）。
/// 生命周期由 [`AuthSessionRegistry`] 按 conversation 管理：同一会话的
/// 多次回合共享同表（「允许此工具」跨轮兑现），会话删除时清、app 重启
/// 即清——**永不落盘、按会话隔离**；跨会话（跨 conversation / 跨重启）的
/// 持久授权属于 agent 配置域（配置提案系统），审批通道不得升级。
/// 定时任务的自动工具预授权通过独立的本轮句柄叠加，不进入此共享记忆。
#[derive(Debug, Clone, Default)]
pub struct PathAuthSession {
    inner: Arc<Mutex<AuthGrants>>,
    /// 调用方为本轮提供的工具预授权，不写入会话记忆；句柄释放即结束。
    turn_tool_grants: Arc<HashSet<String>>,
}

/// 四档授权集合（路径族存归一化形式；工具/server 存原样 id）
#[derive(Debug, Clone, Default)]
struct AuthGrants {
    /// 批准时的真实精确路径（auth_cache_key 归一，不随原链接改指向）
    paths: HashSet<String>,
    /// 批准时的真实目录（含子目录；不再按链接别名扩大授权）
    dirs: Vec<String>,
    /// 工具名（原样，工具名区分大小写）
    tools: HashSet<String>,
    /// 外部 server 配置 id（2026-09-11 ③ 第四档：整 server 全部工具本会话免问）
    servers: HashSet<String>,
}

impl PathAuthSession {
    /// 新建空会话
    pub fn new() -> Self {
        Self::default()
    }

    /// 共享用户手动批准的会话记忆，但替换本轮的自动预授权。
    /// registry 中的原句柄不受影响；本轮 mark_* 仍写回共享会话记忆。
    pub(crate) fn with_turn_tool_grants(&self, tools: HashSet<String>) -> Self {
        Self {
            inner: self.inner.clone(),
            turn_tool_grants: Arc::new(tools),
        }
    }

    /// 本次工具调用是否已被会话授权覆盖（判定序 tool > dir > path）
    pub async fn is_authorized(&self, path: &str, tool_name: &str) -> bool {
        if self.turn_tool_grants.contains(tool_name) {
            return true;
        }
        let grants = self.inner.lock().await;
        if grants.tools.contains(tool_name) {
            return true;
        }
        // 目录档：无路径（Confirm 级工具）时只有工具档能覆盖
        if !path.is_empty() {
            let Ok(target) = auth_path::resolve(Path::new(path)) else {
                return false;
            };
            if grants
                .dirs
                .iter()
                .any(|dir| path_norm::path_within(&target, Path::new(dir)))
            {
                return true;
            }
            if grants
                .paths
                .contains(&path_norm::auth_cache_key(&target.to_string_lossy()))
            {
                return true;
            }
        }
        false
    }

    /// 精确路径入账（「允许本次」档——同一路径再次访问不再弹）
    pub async fn mark_authorized(&self, path: &str) {
        let Ok(target) = auth_path::resolve(Path::new(path)) else {
            tracing::warn!(target: "ice_paw.tool_auth", path, "无法解析真实路径，仅批准本次调用，不保留路径授权");
            return;
        };
        let key = path_norm::auth_cache_key(&target.to_string_lossy());
        let mut grants = self.inner.lock().await;
        grants.paths.insert(key);
    }

    /// 目录档入账（「允许此目录」——含子目录，会话内免问）
    pub async fn mark_dir_authorized(&self, dir: &str) {
        let Ok(target) = auth_path::resolve(Path::new(dir)) else {
            tracing::warn!(target: "ice_paw.tool_auth", path = dir, "无法解析真实目录，不保留目录授权");
            return;
        };
        let key = path_norm::auth_cache_key(&target.to_string_lossy());
        let mut grants = self.inner.lock().await;
        if !grants.dirs.contains(&key) {
            grants.dirs.push(key);
        }
    }

    /// 工具档是否已覆盖（Confirm 级工具的扩围判定——**只看工具档**：
    /// 用户授权的目录/路径属文件域 grant，拿来静默放行 Confirm 级工具
    /// 属范围升级，用户没批过这个）
    pub async fn is_tool_authorized(&self, tool_name: &str) -> bool {
        self.turn_tool_grants.contains(tool_name)
            || self.inner.lock().await.tools.contains(tool_name)
    }

    /// 工具档入账（「允许此工具」——会话内该工具所有调用免问；
    /// Confirm 级工具唯一可用的扩围档）
    pub async fn mark_tool_authorized(&self, tool: &str) {
        let mut grants = self.inner.lock().await;
        grants.tools.insert(tool.to_string());
    }

    /// server 档是否已覆盖（2026-09-11 ③）：该外部 server 的全部工具本会话免问。
    ///
    /// 判定在 tool_executor 的 Confirm 臂做（此处不掺进 `is_authorized` 的
    /// 路径族判定序——server 档按 server id 独立键控，覆盖面 = 该 server 的
    /// 全部工具，与 path/dir 族不同轴）。
    pub async fn is_server_authorized(&self, server_id: &str) -> bool {
        self.inner.lock().await.servers.contains(server_id)
    }

    /// server 档入账（「此 Server（本会话）」——UE 类大工具集一次批准全覆盖）
    pub async fn mark_server_authorized(&self, server_id: &str) {
        let mut grants = self.inner.lock().await;
        grants.servers.insert(server_id.to_string());
    }

    /// 清空会话授权记忆；不改变调用方为在途回合提供的预授权快照。
    pub async fn clear(&self) {
        let mut grants = self.inner.lock().await;
        *grants = AuthGrants::default();
    }

    /// 会话记忆条目总数（不含本轮预授权，仅供测试 / 调试）
    #[cfg(test)]
    pub async fn len(&self) -> usize {
        let grants = self.inner.lock().await;
        grants.paths.len() + grants.dirs.len() + grants.tools.len() + grants.servers.len()
    }

    /// 是否为空
    #[cfg(test)]
    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }
}

// =========================================================================
// AuthSessionRegistry — 会话级授权记忆注册表（conv_id → PathAuthSession）
// =========================================================================

/// 会话级授权记忆注册表（Tauri managed state，生命周期 = app 进程内）。
///
/// `run_agent_turn` 经 [`Self::session_for`] 取该会话的授权记忆——同一
/// conversation 的多次回合共享同表，用户批过的「此工具/此目录」跨轮兑现。
/// 会话删除时 `remove`，app 重启即清（纯内存，永不落盘）。委派预授权
/// （delegate 工具）也经此处 seed 子会话的初始授权。
/// 模式仿 `ChatState`：std Mutex 短临界区 + 手写 Clone 同柄共享。
#[derive(Debug, Default)]
pub struct AuthSessionRegistry {
    inner: Arc<StdMutex<HashMap<String, PathAuthSession>>>,
}

impl AuthSessionRegistry {
    /// 创建空注册表
    pub fn new() -> Self {
        Self {
            inner: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, PathAuthSession>> {
        // 毒化恢复（同 ChatState）：全局状态不该因单次 panic 不可用
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 取或建该会话的授权记忆。
    ///
    /// `PathAuthSession` 本身是 `Arc<Mutex>` 句柄——返回 clone 与 map 内
    /// 共享同表，调用方无需回存。同会话并发单流由 `ChatState.start` 保证，
    /// 此处不存在并发写竞争窗口的放大。
    pub fn session_for(&self, conv_id: &str) -> PathAuthSession {
        self.lock().entry(conv_id.to_string()).or_default().clone()
    }

    /// 移除该会话的授权记忆（会话删除时调用；内存卫生——单会话 grants
    /// 是小集合，不清理也无泄漏之虞，但删除语义应彻底）
    pub fn remove(&self, conv_id: &str) {
        self.lock().remove(conv_id);
    }
}

impl Clone for AuthSessionRegistry {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

// =========================================================================
// check_authorization_with_session — 升级版授权判断
// =========================================================================

/// 检查工具授权，结合会话级分层授权记忆（#11）。
///
/// 决策逻辑：
/// - `Always` → `Allow`
/// - `Confirm` → 会话工具档已覆盖 → `Allow`；否则 `Confirm`
///   （「允许此工具」是 Confirm 级工具唯一可用的扩围档——路径/目录档
///   对其不生效，避免「授权过目录就静默放行高危工具」的范围升级）
/// - `PathWhitelist`:
///   - 路径在白名单 → `Allow`
///   - 会话三档任一覆盖（判定序 tool > dir > path）→ `Allow`
///   - 都不满足 → `Confirm`
pub async fn check_authorization_with_session(
    level: AuthorizationLevel,
    path: &str,
    config: &PathWhitelistConfig,
    tool_name: &str,
    tool_args: &str,
    session: &PathAuthSession,
) -> AuthorizationDecision {
    match level {
        AuthorizationLevel::Always => AuthorizationDecision::Allow,
        AuthorizationLevel::Confirm => {
            if session.is_tool_authorized(tool_name).await {
                AuthorizationDecision::Allow
            } else {
                AuthorizationDecision::Confirm {
                    request_id: Uuid::new_v4().to_string(),
                    tool_name: tool_name.to_string(),
                    file_path: path.to_string(),
                    arguments: tool_args.to_string(),
                    reason: "此工具需要用户确认授权".to_string(),
                }
            }
        }
        AuthorizationLevel::PathWhitelist => {
            if is_path_allowed(path, config) || session.is_authorized(path, tool_name).await {
                AuthorizationDecision::Allow
            } else {
                AuthorizationDecision::Confirm {
                    request_id: Uuid::new_v4().to_string(),
                    tool_name: tool_name.to_string(),
                    file_path: path.to_string(),
                    arguments: tool_args.to_string(),
                    reason: format!("路径 '{}' 不在白名单中，需要用户确认", path),
                }
            }
        }
    }
}

/// 非白名单路径的授权错误
pub fn path_not_whitelisted_error(tool: &str, path: &str) -> crate::error::AppError {
    crate::error::AppError::AuthorizationRequired {
        tool: tool.to_string(),
        reason: format!("路径 '{}' 不在白名单中", path),
    }
}

/// 检查工具授权（同步版本，旧 API）
///
/// 保留以确保与既有测试兼容；生产路径已改用 `check_authorization_with_session`。
pub fn check_authorization(
    level: AuthorizationLevel,
    path: &str,
    config: &PathWhitelistConfig,
    tool_name: &str,
) -> crate::error::AppResult<()> {
    match level {
        AuthorizationLevel::Always => Ok(()),
        AuthorizationLevel::PathWhitelist => {
            if is_path_allowed(path, config) {
                Ok(())
            } else {
                Err(path_not_whitelisted_error(tool_name, path))
            }
        }
        AuthorizationLevel::Confirm => Err(crate::error::AppError::AuthorizationRequired {
            tool: tool_name.to_string(),
            reason: "此工具需要用户确认授权（功能尚未实现）".into(),
        }),
    }
}

// =========================================================================
// 单测
// =========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn whitelist(paths: &[&str]) -> PathWhitelistConfig {
        PathWhitelistConfig {
            allowed_paths: paths.iter().map(|s| s.to_string()).collect(),
        }
    }

    // ----- 白名单逻辑 -----

    #[test]
    fn whitelist_allows() {
        let cfg = whitelist(&["/workspace/"]);
        assert!(is_path_allowed("/workspace/file.txt", &cfg));
    }

    #[test]
    fn whitelist_denies() {
        let cfg = whitelist(&["/workspace/"]);
        assert!(!is_path_allowed("/etc/passwd", &cfg));
    }

    #[test]
    fn whitelist_empty_denies_all() {
        let cfg = PathWhitelistConfig::default();
        assert!(!is_path_allowed("/any/path", &cfg));
        assert!(!is_path_allowed("/", &cfg));
    }

    #[test]
    fn whitelist_subpath() {
        let cfg = whitelist(&["/workspace/"]);
        assert!(is_path_allowed("/workspace/sub/inner.txt", &cfg));
        assert!(is_path_allowed("/workspace/sub/deep/file.rs", &cfg));
    }

    #[test]
    fn whitelist_exact_match() {
        let cfg = whitelist(&["/tmp/test.txt"]);
        assert!(is_path_allowed("/tmp/test.txt", &cfg));
        // 语义收紧（组件级成员判定）：.bak 是另一个文件，不再被字符串
        // 前缀连带放行——白名单项精确到文件就只覆盖该文件
        assert!(!is_path_allowed("/tmp/test.txt.bak", &cfg));
        assert!(!is_path_allowed("/tmp/test2.txt", &cfg));
    }

    #[test]
    fn whitelist_dotdot_traversal_rejected() {
        // 安全：`..` 词法消解后再判归属，字符串前缀骗不过白名单
        let cfg = whitelist(&["/workspace/"]);
        assert!(!is_path_allowed("/workspace/../../etc/passwd", &cfg));
        assert!(is_path_allowed("/workspace/sub/../file.txt", &cfg));
    }

    #[test]
    fn whitelist_curdir_and_trailing_slash() {
        let cfg = whitelist(&["/workspace/"]);
        assert!(is_path_allowed("/workspace/./sub/file.txt", &cfg));
        assert!(is_path_allowed("/workspace", &cfg)); // 根本身也在内
    }

    #[test]
    fn whitelist_partial_rejected() {
        let cfg = whitelist(&["/workspace/"]);
        assert!(!is_path_allowed("/workspace-secret/file.txt", &cfg));
    }

    // ----- 旧 check_authorization -----

    #[test]
    fn check_authorization_always_passes() {
        let cfg = PathWhitelistConfig::default();
        assert!(
            check_authorization(AuthorizationLevel::Always, "/etc/passwd", &cfg, "test").is_ok()
        );
    }

    #[test]
    fn check_authorization_whitelist_allowed() {
        let cfg = whitelist(&["/home/"]);
        assert!(check_authorization(
            AuthorizationLevel::PathWhitelist,
            "/home/doc.txt",
            &cfg,
            "read_file"
        )
        .is_ok());
    }

    #[test]
    fn check_authorization_whitelist_denied() {
        let cfg = whitelist(&["/home/"]);
        let result = check_authorization(
            AuthorizationLevel::PathWhitelist,
            "/etc/passwd",
            &cfg,
            "read_file",
        );
        assert!(result.is_err());
    }

    #[test]
    fn check_authorization_confirm_rejected() {
        let cfg = whitelist(&["/home/"]);
        let result = check_authorization(
            AuthorizationLevel::Confirm,
            "/home/doc.txt",
            &cfg,
            "some_tool",
        );
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("需要用户确认"));
    }

    // ----- A2-3 新增测试 -----

    #[tokio::test]
    async fn decision_always_allows() {
        let cfg = whitelist(&["/home/"]);
        let session = PathAuthSession::new();
        let d = check_authorization_with_session(
            AuthorizationLevel::Always,
            "/etc/passwd",
            &cfg,
            "list_directory",
            "{}",
            &session,
        )
        .await;
        assert!(d.is_allowed());
        assert!(!d.needs_confirm());
    }

    #[tokio::test]
    async fn decision_pathwhitelist_in_whitelist_allows() {
        let cfg = whitelist(&["/workspace/"]);
        let session = PathAuthSession::new();
        let d = check_authorization_with_session(
            AuthorizationLevel::PathWhitelist,
            "/workspace/file.txt",
            &cfg,
            "read_file",
            r#"{"path":"/workspace/file.txt"}"#,
            &session,
        )
        .await;
        assert!(d.is_allowed());
    }

    #[tokio::test]
    async fn decision_pathwhitelist_outside_whitelist_needs_confirm() {
        let cfg = whitelist(&["/workspace/"]);
        let session = PathAuthSession::new();
        let d = check_authorization_with_session(
            AuthorizationLevel::PathWhitelist,
            "/etc/passwd",
            &cfg,
            "read_file",
            r#"{"path":"/etc/passwd"}"#,
            &session,
        )
        .await;
        assert!(d.needs_confirm());
        match d {
            AuthorizationDecision::Confirm {
                tool_name,
                file_path,
                request_id,
                reason,
                ..
            } => {
                assert_eq!(tool_name, "read_file");
                assert_eq!(file_path, "/etc/passwd");
                assert!(!request_id.is_empty());
                assert!(reason.contains("不在白名单"));
            }
            _ => panic!("应为 Confirm"),
        }
    }

    #[tokio::test]
    async fn decision_confirm_level_always_needs_confirm() {
        let cfg = whitelist(&["/workspace/"]);
        let session = PathAuthSession::new();
        let d = check_authorization_with_session(
            AuthorizationLevel::Confirm,
            "/workspace/file.txt",
            &cfg,
            "some_tool",
            "{}",
            &session,
        )
        .await;
        assert!(d.needs_confirm());
        match d {
            AuthorizationDecision::Confirm { tool_name, .. } => {
                assert_eq!(tool_name, "some_tool");
            }
            _ => panic!("应为 Confirm"),
        }
    }

    #[tokio::test]
    async fn session_marks_path_authorized_then_allows() {
        let cfg = whitelist(&["/workspace/"]);
        let session = PathAuthSession::new();

        let d1 = check_authorization_with_session(
            AuthorizationLevel::PathWhitelist,
            "/tmp/foo.txt",
            &cfg,
            "read_file",
            r#"{"path":"/tmp/foo.txt"}"#,
            &session,
        )
        .await;
        assert!(d1.needs_confirm());

        session.mark_authorized("/tmp/foo.txt").await;

        let d2 = check_authorization_with_session(
            AuthorizationLevel::PathWhitelist,
            "/tmp/foo.txt",
            &cfg,
            "read_file",
            r#"{"path":"/tmp/foo.txt"}"#,
            &session,
        )
        .await;
        assert!(d2.is_allowed());

        assert_eq!(session.len().await, 1);

        let d3 = check_authorization_with_session(
            AuthorizationLevel::PathWhitelist,
            "/tmp/bar.txt",
            &cfg,
            "read_file",
            r#"{"path":"/tmp/bar.txt"}"#,
            &session,
        )
        .await;
        assert!(d3.needs_confirm());
    }

    #[tokio::test]
    async fn session_clear_removes_authorizations() {
        let session = PathAuthSession::new();
        session.mark_authorized("/a").await;
        session.mark_dir_authorized("/d").await;
        session.mark_tool_authorized("t").await;
        assert_eq!(session.len().await, 3);
        session.clear().await;
        assert_eq!(session.len().await, 0);
        assert!(!session.is_authorized("/a", "read_file").await);
        assert!(!session.is_authorized("/d/x", "read_file").await);
        assert!(!session.is_authorized("/any", "t").await);
    }

    #[tokio::test]
    async fn session_authorization_normalized() {
        // 归一缓存键：同一路径不同写法（./ 段、尾斜杠）不再重复弹窗
        let session = PathAuthSession::new();
        session.mark_authorized("/ws/./sub/../file.txt").await;
        assert!(session.is_authorized("/ws/file.txt", "read_file").await);
        assert!(session.is_authorized("/ws/file.txt/", "read_file").await);
        assert!(!session.is_authorized("/ws/other.txt", "read_file").await);
    }

    #[tokio::test]
    async fn directory_links_cannot_borrow_workspace_alias_grants() {
        use crate::infra::auth_path::test_support::TestTree;
        let mut tree = TestTree::new();
        let workspace = tree.dir("workspace");
        let outside = tree.dir("outside");
        let link = tree.link_dir("workspace/link", &outside);
        tree.file("outside/existing.txt");
        let workspace_config = PathWhitelistConfig {
            allowed_paths: vec![workspace.to_string_lossy().into_owned()],
        };
        let outside_config = PathWhitelistConfig {
            allowed_paths: vec![outside.to_string_lossy().into_owned()],
        };
        let session = PathAuthSession::new();
        session
            .mark_dir_authorized(&workspace.to_string_lossy())
            .await;
        for name in ["existing.txt", "new/deep/file.txt"] {
            let request = link.join(name).to_string_lossy().into_owned();
            assert!(!is_path_allowed(&request, &workspace_config));
            assert!(!session.is_authorized(&request, "write_file").await);
            assert!(is_path_allowed(&request, &outside_config));
        }
        session
            .mark_dir_authorized(&outside.to_string_lossy())
            .await;
        assert!(
            session
                .is_authorized(&link.join("new.txt").to_string_lossy(), "write_file")
                .await
        );
    }

    #[tokio::test]
    async fn approving_link_paths_records_the_actual_location() {
        use crate::infra::auth_path::test_support::TestTree;
        let mut tree = TestTree::new();
        tree.dir("workspace");
        let outside = tree.dir("outside");
        let link = tree.link_dir("workspace/link", &outside);
        let session = PathAuthSession::new();
        session
            .mark_authorized(&link.join("new.txt").to_string_lossy())
            .await;
        assert!(
            session
                .is_authorized(&outside.join("new.txt").to_string_lossy(), "write_file")
                .await
        );
        assert!(
            !session
                .is_authorized(&outside.join("other.txt").to_string_lossy(), "write_file")
                .await
        );
        session.mark_dir_authorized(&link.to_string_lossy()).await;
        assert!(
            session
                .is_authorized(&outside.join("other.txt").to_string_lossy(), "write_file")
                .await
        );
        assert!(
            !session
                .is_authorized(
                    &tree.path("workspace/unrelated.txt").to_string_lossy(),
                    "write_file"
                )
                .await
        );
        let changed = tree.dir("another-outside");
        tree.unlink_dir("workspace/link");
        tree.link_dir("workspace/link", &changed);
        assert!(
            !session
                .is_authorized(&link.join("new.txt").to_string_lossy(), "write_file")
                .await
        );
        assert!(
            !session
                .is_authorized(&link.join("other.txt").to_string_lossy(), "write_file")
                .await
        );
        assert!(
            session
                .is_authorized(&outside.join("new.txt").to_string_lossy(), "write_file")
                .await
        );
    }

    #[tokio::test]
    async fn unresolvable_paths_neither_match_nor_create_path_grants() {
        use crate::infra::auth_path::test_support::TestTree;
        let tree = TestTree::new();
        tree.file("not-a-directory");
        let impossible = tree
            .path("not-a-directory/child.txt")
            .to_string_lossy()
            .into_owned();
        let config = PathWhitelistConfig {
            allowed_paths: vec![tree.root.to_string_lossy().into_owned()],
        };
        assert!(!is_path_allowed(&impossible, &config));
        let session = PathAuthSession::new();
        session.mark_authorized(&impossible).await;
        session.mark_dir_authorized(&impossible).await;
        assert!(session.is_empty().await);
        assert!(!session.is_authorized(&impossible, "write_file").await);
        session.mark_tool_authorized("write_file").await;
        assert!(session.is_authorized(&impossible, "write_file").await);
    }

    #[tokio::test]
    async fn turn_tool_grants_are_local_and_replaced_instead_of_accumulated() {
        let registry = AuthSessionRegistry::new();
        let base = registry.session_for("task");
        let all = base.with_turn_tool_grants(HashSet::from([
            "run_command".to_string(),
            "external_tool".to_string(),
        ]));
        assert!(all.is_tool_authorized("external_tool").await);
        assert!(all.is_authorized("/outside/file", "external_tool").await);
        assert!(!base.is_tool_authorized("run_command").await);
        assert!(
            !registry
                .session_for("task")
                .is_tool_authorized("run_command")
                .await
        );
        assert!(
            !registry
                .session_for("other")
                .is_tool_authorized("run_command")
                .await
        );

        let commands = all.with_turn_tool_grants(HashSet::from(["run_command".to_string()]));
        assert!(commands.is_tool_authorized("run_command").await);
        assert!(!commands.is_tool_authorized("external_tool").await);
        let none = commands.with_turn_tool_grants(HashSet::new());
        assert!(!none.is_tool_authorized("run_command").await);
        assert!(!none.is_authorized("/outside/file", "external_tool").await);
        assert!(base.is_empty().await, "自动预授权从不写入会话记忆");
    }

    #[tokio::test]
    async fn turn_tool_grants_keep_live_manual_path_directory_tool_and_server_grants() {
        let base = PathAuthSession::new();
        base.mark_authorized("/manual/file").await;
        base.mark_dir_authorized("/manual/dir").await;
        base.mark_tool_authorized("manual_tool").await;
        base.mark_server_authorized("manual_server").await;
        let turn = base.with_turn_tool_grants(HashSet::from(["run_command".to_string()]));
        assert!(turn.is_authorized("/manual/file", "read_file").await);
        assert!(
            turn.is_authorized("/manual/dir/sub/file", "write_file")
                .await
        );
        assert!(turn.is_tool_authorized("manual_tool").await);
        assert!(turn.is_server_authorized("manual_server").await);

        // 同名手动授权与自动授权重叠时，也不能在下一轮一并丢掉。
        turn.mark_tool_authorized("run_command").await;
        turn.mark_authorized("/new-manual-file").await;
        base.mark_server_authorized("new-manual-server").await;
        assert!(turn.is_server_authorized("new-manual-server").await);
        drop(turn);
        let next = base.with_turn_tool_grants(HashSet::new());
        assert!(next.is_tool_authorized("run_command").await);
        assert!(next.is_authorized("/new-manual-file", "read_file").await);
        assert!(
            next.is_authorized("/manual/dir/sub/file", "write_file")
                .await
        );
        assert!(next.is_server_authorized("manual_server").await);
    }

    #[tokio::test]
    async fn session_clone_shares_state() {
        let session1 = PathAuthSession::new();
        let session2 = session1.clone();
        session1.mark_authorized("/shared").await;
        assert!(session2.is_authorized("/shared", "read_file").await);
    }

    // ----- AuthSessionRegistry：会话级记忆跨轮持久 + 会话隔离 + 删除清理 -----

    #[tokio::test]
    async fn registry_same_conv_shares_grants_across_turns() {
        // 两次 session_for（= 两个回合）拿到同表：第一回合批的工具档第二回合仍免问
        let registry = AuthSessionRegistry::new();
        registry
            .session_for("conv-1")
            .mark_tool_authorized("run_command")
            .await;
        let turn2 = registry.session_for("conv-1");
        assert!(turn2.is_tool_authorized("run_command").await);
    }

    #[tokio::test]
    async fn registry_isolates_conversations() {
        // A 会话的授权不进 B 会话（跨会话持久授权属配置提案域，审批通道不得升级）
        let registry = AuthSessionRegistry::new();
        registry
            .session_for("conv-a")
            .mark_tool_authorized("run_command")
            .await;
        assert!(
            !registry
                .session_for("conv-b")
                .is_tool_authorized("run_command")
                .await
        );
    }

    #[tokio::test]
    async fn registry_remove_resets_session() {
        // 会话删除 → 记忆清零（重新 session_for 得全新空表）
        let registry = AuthSessionRegistry::new();
        registry
            .session_for("conv-1")
            .mark_dir_authorized("/ws")
            .await;
        registry.remove("conv-1");
        assert!(
            !registry
                .session_for("conv-1")
                .is_authorized("/ws/a.txt", "write_file")
                .await
        );
    }

    // ----- #11 分层授权记忆：三档 grant + 判定序 -----

    #[tokio::test]
    async fn dir_grant_covers_subpaths_not_siblings() {
        let session = PathAuthSession::new();
        session.mark_dir_authorized("/ws/project").await;
        assert!(session.is_authorized("/ws/project", "write_file").await);
        assert!(
            session
                .is_authorized("/ws/project/sub/deep/a.txt", "write_file")
                .await
        );
        // 归一化成员判定：./ 与尾斜杠写法同样覆盖
        assert!(
            session
                .is_authorized("/ws/project/./x/../b.txt", "write_file")
                .await
        );
        // 兄弟目录与上级不覆盖
        assert!(
            !session
                .is_authorized("/ws/project-other/a.txt", "write_file")
                .await
        );
        assert!(!session.is_authorized("/ws/a.txt", "write_file").await);
        // 目录档不覆盖其它工具的无路径调用
        assert!(!session.is_authorized("", "run_command").await);
    }

    #[tokio::test]
    async fn tool_grant_covers_any_path_this_tool_only() {
        let session = PathAuthSession::new();
        session.mark_tool_authorized("read_file").await;
        assert!(session.is_authorized("/etc/passwd", "read_file").await);
        assert!(session.is_authorized("", "read_file").await);
        // 其它工具不沾光
        assert!(!session.is_authorized("/etc/passwd", "write_file").await);
    }

    #[tokio::test]
    async fn confirm_level_tool_grant_skips_prompt() {
        // Confirm 级工具：会话工具档已覆盖 → 直接 Allow
        let cfg = whitelist(&["/workspace/"]);
        let session = PathAuthSession::new();
        session.mark_tool_authorized("run_command").await;
        let d = check_authorization_with_session(
            AuthorizationLevel::Confirm,
            "",
            &cfg,
            "run_command",
            r#"{"cmd":"ls"}"#,
            &session,
        )
        .await;
        assert!(d.is_allowed());
    }

    #[tokio::test]
    async fn confirm_level_ignores_path_and_dir_grants() {
        // 范围升级防线：文件域 grant（path/dir）不得静默放行 Confirm 级工具
        let cfg = whitelist(&["/workspace/"]);
        let session = PathAuthSession::new();
        session.mark_authorized("/workspace/run.sh").await;
        session.mark_dir_authorized("/workspace").await;
        let d = check_authorization_with_session(
            AuthorizationLevel::Confirm,
            "/workspace/run.sh",
            &cfg,
            "run_command",
            r#"{"path":"/workspace/run.sh"}"#,
            &session,
        )
        .await;
        assert!(d.needs_confirm());
    }

    #[tokio::test]
    async fn pathwhitelist_tool_grant_allows_outside_whitelist() {
        // 工具档优先级最高：白名单外路径也免问（用户显式批过此工具）
        let cfg = whitelist(&["/workspace/"]);
        let session = PathAuthSession::new();
        session.mark_tool_authorized("read_file").await;
        let d = check_authorization_with_session(
            AuthorizationLevel::PathWhitelist,
            "/etc/passwd",
            &cfg,
            "read_file",
            r#"{"path":"/etc/passwd"}"#,
            &session,
        )
        .await;
        assert!(d.is_allowed());
    }

    #[tokio::test]
    async fn pathwhitelist_dir_grant_allows_inside() {
        // 目录档：会话内授权目录下（含子目录）免问——连续审批的核心减负
        let cfg = whitelist(&["/workspace/"]);
        let session = PathAuthSession::new();
        session.mark_dir_authorized("/ws/proj").await;
        let d = check_authorization_with_session(
            AuthorizationLevel::PathWhitelist,
            "/ws/proj/src/main.rs",
            &cfg,
            "write_file",
            r#"{"path":"/ws/proj/src/main.rs"}"#,
            &session,
        )
        .await;
        assert!(d.is_allowed());
    }

    // ----- ③ server 档（2026-09-11 第四档）：按 server id 键控、不掺路径族 -----

    #[tokio::test]
    async fn server_grant_covers_only_its_own_server() {
        let session = PathAuthSession::new();
        session.mark_server_authorized("srv-ue").await;
        assert!(session.is_server_authorized("srv-ue").await);
        // 其它 server / 工具档 / 路径族都不沾光
        assert!(!session.is_server_authorized("srv-other").await);
        assert!(!session.is_tool_authorized("t1_spawn_actor").await);
        assert!(!session.is_authorized("/any/path", "t1_spawn_actor").await);
    }

    #[tokio::test]
    async fn server_grant_survives_across_turns_via_registry() {
        // 与 registry_same_conv_shares_grants_across_turns 同柄语义：UE 30 工具
        // 第一回合批 server 档，第二回合仍免问
        let registry = AuthSessionRegistry::new();
        registry
            .session_for("conv-ue")
            .mark_server_authorized("srv-ue")
            .await;
        let turn2 = registry.session_for("conv-ue");
        assert!(turn2.is_server_authorized("srv-ue").await);
        // 会话隔离照旧
        assert!(
            !registry
                .session_for("conv-b")
                .is_server_authorized("srv-ue")
                .await
        );
    }

    #[tokio::test]
    async fn server_grant_cleared_with_session() {
        let session = PathAuthSession::new();
        session.mark_server_authorized("srv-ue").await;
        session.clear().await;
        assert!(!session.is_server_authorized("srv-ue").await);
    }

    #[tokio::test]
    async fn decision_confirm_includes_arguments() {
        let cfg = PathWhitelistConfig::default();
        let session = PathAuthSession::new();
        let args = r#"{"path":"/etc/passwd","max_bytes":2048}"#;
        let d = check_authorization_with_session(
            AuthorizationLevel::PathWhitelist,
            "/etc/passwd",
            &cfg,
            "read_file",
            args,
            &session,
        )
        .await;
        match d {
            AuthorizationDecision::Confirm { arguments, .. } => {
                assert_eq!(arguments, args);
            }
            _ => panic!("应为 Confirm"),
        }
    }

    #[test]
    fn decision_is_allowed_helpers() {
        assert!(AuthorizationDecision::Allow.is_allowed());
        assert!(!AuthorizationDecision::Allow.needs_confirm());
        let c = AuthorizationDecision::Confirm {
            request_id: "x".into(),
            tool_name: "t".into(),
            file_path: "/p".into(),
            arguments: "{}".into(),
            reason: "r".into(),
        };
        assert!(!c.is_allowed());
        assert!(c.needs_confirm());
    }
}
