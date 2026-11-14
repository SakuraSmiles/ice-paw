use super::{load, AgentConfigIssueKind};
use crate::db::models::{Agent, AgentFileConfig, AgentRow};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

struct ConfigDir(PathBuf);

impl ConfigDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("icepaw-agent-file-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }

    fn directory(&self) -> &str {
        self.0.to_str().unwrap()
    }

    fn file(&self) -> PathBuf {
        self.0.join("agent.yaml")
    }

    fn write(&self, content: impl AsRef<[u8]>) {
        std::fs::write(self.file(), content).unwrap();
    }
}

impl Drop for ConfigDir {
    fn drop(&mut self) {
        if self.0.is_absolute()
            && self
                .0
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("icepaw-agent-file-"))
            && self.0.canonicalize().ok().as_ref() == Some(&self.0)
        {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

fn row(id: &str, directory: Option<&Path>) -> AgentRow {
    AgentRow {
        id: id.into(),
        name: id.into(),
        provider: "mock".into(),
        model: "test".into(),
        system_prompt: "database prompt".into(),
        api_key_ref: id.into(),
        base_url: None,
        temperature: 0.7,
        max_tokens: 1024,
        extra_params: "{}".into(),
        sort_order: 0,
        cache_prompt: 0,
        max_history_messages: None,
        context_window: None,
        enabled_tools: None,
        tool_scopes: None,
        supports_vision: 0,
        description: String::new(),
        avatar: None,
        workspace_path: None,
        config_dir: directory.map(|path| path.to_string_lossy().into_owned()),
        model_profile_id: None,
        fallback_profile_ids: None,
        agent_kind: "standard".into(),
        created_at: "2026-11-13 00:00:00".into(),
        updated_at: "2026-11-13 00:00:00".into(),
    }
}

#[derive(Clone, Default)]
struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

impl Write for CapturedLogs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn absent_config_keeps_legacy_router_and_worker_compatible() {
    let root = ConfigDir::new();
    assert!(load(None).await.unwrap().is_none());
    assert!(load(Some(root.directory())).await.unwrap().is_none());
    let not_created = root.0.join("not-created");
    assert!(load(not_created.to_str()).await.unwrap().is_none());
    for kind in ["standard", "router", "ephemeral"] {
        let mut original = row(kind, Some(&root.0));
        original.agent_kind = kind.into();
        assert!(original.load_file_config().await.unwrap().is_none());
        let dto = Agent::from_row_with_file_config(original).await;
        assert!(!dto.config_from_file);
        assert!(dto.config_issue.is_none());
        assert_eq!(dto.system_prompt, "database prompt");
    }
}

#[tokio::test]
async fn syntax_error_is_not_an_absent_config_and_has_a_location() {
    let root = ConfigDir::new();
    root.write("system_prompt: hidden_prompt\ntool_scopes: [group:files\n");
    let issue = load(Some(root.directory())).await.unwrap_err();
    assert_eq!(issue.kind, AgentConfigIssueKind::Parse);
    assert_eq!(Path::new(&issue.path), root.file());
    assert!(issue.line.is_some_and(|line| line >= 2));
    assert!(issue.column.is_some_and(|column| column >= 1));
    assert!(!serde_json::to_string(&issue)
        .unwrap()
        .contains("hidden_prompt"));
}

#[tokio::test]
async fn type_error_preserves_safe_location_without_leaking_values_in_any_error_surface() {
    let root = ConfigDir::new();
    let secret = "sensitive_value_not_for_logs";
    root.write(format!("system_prompt: {secret}\nmax_tokens: {secret}\n"));
    let issue = load(Some(root.directory())).await.unwrap_err();
    assert_eq!(issue.kind, AgentConfigIssueKind::Parse);
    assert_eq!(issue.line, Some(2));
    assert!(issue.column.is_some_and(|column| column >= 1));
    let logs = CapturedLogs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter("off,ice_paw.agent.config=warn")
        .with_ansi(false)
        .without_time()
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || issue.log("broken-agent"));
    let logged = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(logged.contains("broken-agent"), "{logged}");
    assert!(logged.contains("agent.yaml"), "{logged}");
    let dto_json = serde_json::to_string(&issue).unwrap();
    let debug = format!("{issue:?}");
    let error = issue.into_app_error().to_string();
    assert!(error.contains("第 2 行"), "{error}");
    for surface in [logged, dto_json, debug, error] {
        assert!(!surface.contains(secret), "{surface}");
    }
}

#[tokio::test]
async fn invalid_utf8_and_directory_are_read_errors_not_defaults() {
    let root = ConfigDir::new();
    root.write([0xff, 0xfe, 0x80]);
    let issue = load(Some(root.directory())).await.unwrap_err();
    assert_eq!(issue.kind, AgentConfigIssueKind::Read);
    assert_eq!(issue.line, None);
    assert_eq!(issue.column, None);
    assert!(issue.message.contains("UTF-8"));

    std::fs::remove_file(root.file()).unwrap();
    std::fs::create_dir(root.file()).unwrap();
    let issue = load(Some(root.directory())).await.unwrap_err();
    assert_eq!(issue.kind, AgentConfigIssueKind::Read);
    assert_eq!(Path::new(&issue.path), root.file());
    assert!(issue.message.contains("目录"));
}

#[tokio::test]
async fn blank_and_comment_only_documents_keep_the_existing_yaml_contract() {
    let root = ConfigDir::new();
    for content in ["", " \n\n", "# configuration uses defaults\n", "{}\n"] {
        root.write(content);
        // 原行为的解析边界不变：旧 serde 接受的空文档仍接受，不能把损坏放宽为缺席。
        match serde_yaml::from_str::<AgentFileConfig>(content) {
            Ok(expected) => {
                let actual = load(Some(root.directory())).await.unwrap().unwrap();
                assert_eq!(
                    serde_json::to_value(actual).unwrap(),
                    serde_json::to_value(expected).unwrap()
                );
            }
            Err(_) => assert_eq!(
                load(Some(root.directory())).await.unwrap_err().kind,
                AgentConfigIssueKind::Parse
            ),
        }
    }
}

#[tokio::test]
async fn repaired_file_is_used_on_next_load_and_does_not_mutate_an_in_flight_snapshot() {
    let root = ConfigDir::new();
    root.write("system_prompt: first turn\ntool_max_rounds: 3\n");
    let snapshot = load(Some(root.directory())).await.unwrap().unwrap();
    root.write("tool_max_rounds: invalid\n");
    assert!(load(Some(root.directory())).await.is_err());
    assert_eq!(snapshot.system_prompt.as_deref(), Some("first turn"));
    assert_eq!(snapshot.tool_max_rounds, Some(3));

    root.write("system_prompt: repaired turn\ntool_max_rounds: 9\n");
    let repaired = load(Some(root.directory())).await.unwrap().unwrap();
    assert_eq!(repaired.system_prompt.as_deref(), Some("repaired turn"));
    assert_eq!(repaired.tool_max_rounds, Some(9));
    assert_eq!(snapshot.system_prompt.as_deref(), Some("first turn"));
    assert_eq!(snapshot.tool_max_rounds, Some(3));
}

#[tokio::test]
async fn one_bad_agent_keeps_list_dtos_available_without_hiding_its_error() {
    let broken = ConfigDir::new();
    let healthy = ConfigDir::new();
    broken.write("max_tokens: private_bad_scalar\n");
    healthy.write("system_prompt: healthy yaml prompt\nmax_tokens: 2048\n");
    let rows = [
        row("broken", Some(&broken.0)),
        row("healthy", Some(&healthy.0)),
        row("legacy", None),
    ];
    let mut list = Vec::new();
    for row in rows {
        list.push(Agent::from_row_with_file_config(row).await);
    }
    assert_eq!(list.len(), 3);
    assert!(list[0].config_issue.is_some());
    assert!(!list[0].config_from_file);
    assert_eq!(list[0].system_prompt, "database prompt");
    assert!(list[1].config_issue.is_none());
    assert!(list[1].config_from_file);
    assert_eq!(list[1].system_prompt, "healthy yaml prompt");
    assert_eq!(list[1].max_tokens, 2048);
    assert!(list[2].config_issue.is_none());
    assert!(!serde_json::to_string(&list)
        .unwrap()
        .contains("private_bad_scalar"));

    broken.write("system_prompt: fixed without restart\n");
    let repaired = Agent::from_row_with_file_config(row("broken", Some(&broken.0))).await;
    assert!(repaired.config_issue.is_none());
    assert!(repaired.config_from_file);
    assert_eq!(repaired.system_prompt, "fixed without restart");
}
