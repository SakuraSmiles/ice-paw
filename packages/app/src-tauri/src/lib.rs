#![warn(clippy::all)]
// edit_docx 的 oneOf 操作 schema（mcp/docx_tool.rs，14 个操作逐个展开）超
// serde_json::json! 宏默认递归上限 128——宏展开纯编译期数据，抬到 256 无运行时影响。
#![recursion_limit = "256"]

//! IcePaw Tauri 应用入口
//!
//! 模块组装：
//! - `error`     —— 统一错误类型
//! - `db`        —— sqlx 连接池与 migrations
//! - `crypto`    —— stronghold wrapper
//! - `commands`  —— 暴露给前端的 invoke 入口
//! - `context`   —— L2 Context 层（W1.1 建壳占位）
//! - `harness`   —— L2 Harness 层（W2.x 逐步填充）
//! - `infra`     —— L0/L1 基础设施层（W1.1 建壳占位）
//! - `loop`      —— L2 Loop 层占位（raw identifier `r#loop`）
//!
//! **W2.3 起**：`llm/` 目录已删除（provider / tool_registry / chat_state 全部迁入 `harness/`）。
//!
//! 启动顺序（setup）：
//!   1. 初始化 tracing（stdout + 磁盘日志）
//!   2. 启动数据库连接池 + 跑迁移
//!   3. 启动 stronghold（snapshot 落到 app_data_dir）
//!   4. 注册全部 commands

pub mod commands;
pub mod context;
pub mod crypto;
pub mod db;
pub mod error;
pub mod harness;
pub mod infra;
pub mod logging;
pub mod platform;

use std::sync::Arc;

use tauri::Manager;

use harness::mcp::McpRegistry;

/// 应用入口
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // boot 计时锚点（治看不见）：setup 段各节点有日志时间戳可查，但 exe 加载 →
    // 插件初始化 → WebView2 环境创建（冷启动白屏的真凶段）发生在日志第一行
    // 之前完全不可见。此 Instant 从进程最早点起算，setup 开始/结束各打一次
    // 总耗时，下次启动慢日志直接指出是哪一段。
    let boot_start = std::time::Instant::now();

    // boot 时刻（UTC，与 session_events.created_at 的 datetime('now') 同格式同语义）：
    // sweep 后台化后的「进程边界」——只补记本进程启动前遗留的未闭合 turn，结构上
    // 排除误杀刚开的新 turn（见 setup 2b）。取于进程最早期，本进程内新事件必然晚于它。
    let boot_at = chrono::Utc::now()
        .naive_utc()
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();

    // WebView2 磁盘缓存瘦身（2026-09-09 生产实案：EBWebView 膨胀到 606MB——Cache
    // 343MB + Code Cache 199MB，Chromium 磁盘缓存默认上限 ≈ 磁盘容量 1/3，大盘上
    // 几百 MB 且淘汰懒散；WebView2 初始化加载巨型 profile = 冷启动白屏「未响应」
    // 的真凶，且发生在 index.html 骨架之前、骨架结构上覆盖不到）。必须跑在
    // WebView2 启动**之前**——启动后 Cache 文件被 msedgewebview2 进程持有锁死。
    let mut context = tauri::generate_context!();
    #[cfg(windows)]
    prune_webview_cache_on_version_change(&context);

    // 主题底色秒窗（2026-10-27 感官升级）：窗口纯色底色按用户主题标记定色——
    // run 前改 config（此刻尚无 AppHandle，app_data_dir 按 Tauri 同规则手动拼：
    // data_dir()/identifier）。标记缺失（首启/旧版本升级）= 浅色（首启默认浅
    // 拍板；升级用户的首次会有一次浅窗→深 splash 跳变，useTheme 挂载自愈补写
    // 标记后不再复现）。色值 = 对应主题 splash 底色（136-400ms 纯色窗与 splash
    // 落位零跳变；来源见 index.html 例外位注释）。
    {
        let bg = theme_window_bg(context.config().identifier.as_str());
        if let Some(win) = context.config_mut().app.windows.first_mut() {
            win.background_color = Some(bg);
        }
    }

    // 窗口尺寸/位置预置（0.9.12 生产实案「小黑窗→实际尺寸跳变」根治，2026-10-29）：
    // window-state 插件的 restore 在 on_window_ready（窗口已按 config 默认尺寸
    // 显示**之后**）才应用保存值 = 可见跳变。run 前预读插件状态文件把保存的
    // 尺寸/位置/最大化写进 config——创建即最终形态，restore 变幂等确认。
    // 手解插件私有 JSON 的四个字段（格式漂移/解析失败静默跳过回退现状）。
    {
        let state_file = dirs::data_dir().map(|d| {
            d.join(context.config().identifier.as_str())
                .join(".window-state.json")
        });
        if let Some(parsed) = state_file.as_deref().and_then(parse_saved_window_state) {
            if let Some(win) = context.config_mut().app.windows.first_mut() {
                if let Some(w) = parsed.width {
                    win.width = w.max(900.0);
                }
                if let Some(h) = parsed.height {
                    win.height = h.max(600.0);
                }
                if let Some(x) = parsed.x {
                    win.x = Some(x);
                }
                if let Some(y) = parsed.y {
                    win.y = Some(y);
                }
                win.maximized = parsed.maximized;
            }
        }
    }

    let mut builder = tauri::Builder::default();
    // 单实例：点审批 toast / 双击 exe 拉起第二进程时拦截并前置主实例（防双开）。
    // 必须最先注册——晚注册则第二实例可能在拦截生效前已起窗。
    #[cfg(desktop)]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            harness::approval_toast::focus_main_window(app);
        }));
    }
    builder = builder
        // 仅保留 opener 业务插件
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        // 系统通知：审批请求后台提醒（发送侧在前端事件层 utils/systemNotify，按失焦判定）
        .plugin(tauri_plugin_notification::init())
        // 窗口状态记忆（尺寸/位置/最大化跨启动保持）：restore 发生在插件加载阶段，
        // 早于 setup —— setup 里的「首启动态默认尺寸」只在无保存状态时生效。
        .plugin(
            tauri_plugin_window_state::Builder::default()
                // 感官升级批 3（2026-10-27 双标题栏生产实案）：**装饰态不进
                // 「窗口状态记忆」**——窗口装饰由 tauri.conf 的 decorations:false
                // 唯一决定（自绘 TitleBar 承接）。插件默认 StateFlags::all() 含
                // DECORATIONS，历史装饰窗时代状态文件里存的 decorated=true 会在
                // 启动恢复时 set_decorations(true) 盖掉配置 → 系统栏+自绘栏双开。
                // 其余位（SIZE/POSITION/MAXIMIZED/VISIBLE/FULLSCREEN）维持默认。
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::SIZE
                        | tauri_plugin_window_state::StateFlags::POSITION
                        | tauri_plugin_window_state::StateFlags::MAXIMIZED
                        | tauri_plugin_window_state::StateFlags::VISIBLE
                        | tauri_plugin_window_state::StateFlags::FULLSCREEN,
                )
                .build(),
        )
        // 聊天全局状态（CancellationToken 注册表）。屏幕通道写令牌的活性回收
        //（§4.3）共用本注册表：同柄 Clone 注入，is_streaming 只读查询。
        .manage({
            let cs = harness::chat_state::ChatState::new();
            harness::mcp::screen::channel::global().set_liveness(cs.clone());
            cs
        })
        // REQ-XC-010: AgentCmd trait 抽象注入
        .manage::<Option<std::sync::Arc<dyn commands::agent_cmd::AgentCmd>>>(None)
        // Phase 2: 全局 MCP 工具注册表（外部 Server 管理器改在 setup 内注入，见下）。
        .manage(Arc::new(McpRegistry::with_builtin()))
        // session-events Phase 2A：读路径路由缓存（事件日志转新会话主读路径）。
        .manage(harness::read_route::ReadRouteRegistry::new())
        // 注：原 `tauri_plugin_stronghold::Builder::new(...).build()` 注册已移除。
        //
        // 理由（参见 dev2 评审方案 §3.2）：
        //   1. 前端 0 处使用 plugin JS API（已 grep 确认无
        //      `@tauri-apps/plugin-stronghold` 依赖）。
        //   2. plugin 的 `Builder::build()` 在 setup 阶段**不**自动创建
        //      Stronghold 实例，只 `app.manage(StrongholdCollection::default())`
        //      + 注册 password hash fn —— 当前事实上是死权限 +
        //      `capabilities/default.json` 中的 `stronghold:default` 死权限。
        //   3. Rust 侧由 `crypto::init` 自己维护一份 `Stronghold`，snapshot
        //      落盘到 `app_data_dir/stronghold.hold`，不依赖 plugin wrapper。
        //
        // 移除后攻击面减小，Phase 2 接 OS keyring 不依赖 plugin。
        // `tauri-plugin-stronghold` crate 依赖保留（`crypto::init` 仍借用其
        // `stronghold::Stronghold` 类型 wrapper）。
        // 全部 commands 注册
        .invoke_handler(tauri::generate_handler![
            commands::agent_cmd::list_agents,
            commands::agent_cmd::create_agent,
            commands::agent_cmd::update_agent,
            commands::agent_cmd::rotate_agent_api_key,
            commands::agent_cmd::delete_agent,
            commands::agent_yaml::get_agent_yaml_fields,
            commands::agent_yaml::set_agent_yaml_field,
            commands::agent_yaml::set_agent_system_prompt,
            commands::agent_yaml::set_agent_word_profile,
            commands::agent_yaml::set_agent_enabled_tools,
            commands::agent_yaml::set_agent_tool_scopes,
            commands::conversation_cmd::list_all_conversations,
            commands::conversation_cmd::list_conversations,
            commands::conversation_cmd::create_conversation,
            commands::conversation_cmd::rename_conversation,
            commands::conversation_cmd::pin_conversation,
            commands::conversation_cmd::delete_conversation,
            commands::conversation_cmd::update_conversation_tools_override,
            commands::conversation_cmd::export_session_trajectory,
            commands::conversation_cmd::list_session_events,
            commands::conversation_cmd::list_turn_anchors,
            commands::conversation_cmd::trajectory_turn_offset,
            commands::conversation_cmd::get_session_plan,
            commands::conversation_cmd::reconcile_session,
            commands::conversation_cmd::get_read_route_status,
            commands::message_cmd::list_messages,
            commands::message_cmd::list_messages_by_turns,
            commands::message_cmd::create_message,
            // MA-3 收件箱（跨会话通讯）
            commands::channel_cmd::ensure_channel,
            commands::channel_cmd::get_channel,
            commands::inbox_cmd::list_inbox,
            commands::inbox_cmd::list_inbox_counts,
            commands::inbox_cmd::set_inbox_policy,
            commands::inbox_cmd::respond_inbox_item,
            commands::inbox_cmd::set_conversation_auto_approve,
            commands::worker_cmd::get_worker_profile,
            commands::worker_cmd::promote_worker,
            commands::channel_cmd::get_project_router_config,
            commands::channel_cmd::set_project_router_model_profile,
            commands::task_cmd::list_scheduled_tasks,
            commands::task_cmd::create_scheduled_task,
            commands::task_cmd::update_scheduled_task,
            commands::task_cmd::delete_scheduled_task,
            commands::task_cmd::run_scheduled_task_now,
            commands::task_cmd::list_task_runs,
            commands::task_cmd::list_recent_task_runs,
            commands::task_cmd::preview_schedule,
            commands::chat_cmd::send_message,
            commands::chat_cmd::stop_generation,
            commands::chat_cmd::is_conversation_streaming,
            commands::chat_cmd::respond_config_proposal,
            commands::chat_cmd::respond_tool_auth,
            commands::chat_cmd::respond_ask_user,
            commands::chat_cmd::notify_approval,
            commands::preferences_cmd::get_preferences,
            commands::preferences_cmd::set_preference,
            commands::preferences_cmd::test_vision_config,
            commands::preferences_cmd::set_theme_marker,
            commands::model_profile_cmd::list_model_profiles,
            commands::model_profile_cmd::create_model_profile,
            commands::model_profile_cmd::update_model_profile,
            commands::model_profile_cmd::rotate_model_profile_key,
            commands::model_profile_cmd::delete_model_profile,
            commands::model_profile_cmd::test_model_profile_vision,
            commands::mcp_cmd::list_mcp_servers,
            commands::mcp_cmd::create_mcp_server,
            commands::mcp_cmd::update_mcp_server,
            commands::mcp_cmd::delete_mcp_server,
            commands::mcp_cmd::retry_mcp_server,
            commands::mcp_cmd::set_mcp_enabled,
            commands::mcp_cmd::check_nodejs,
            commands::mcp_cmd::list_builtin_tools,
            commands::kb_cmd::list_kb,
            commands::kb_cmd::create_kb,
            commands::kb_cmd::update_kb,
            commands::kb_cmd::delete_kb,
            commands::kb_cmd::reindex_kb,
            commands::kb_cmd::list_kb_documents,
            commands::kb_cmd::get_kb_stats,
            commands::kb_cmd::test_embedding_config,
            commands::kb_cmd::rebuild_all_embeddings,
            commands::log_cmd::get_logs,
            commands::log_cmd::get_data_dir,
            commands::log_cmd::open_data_dir,
            commands::log_cmd::report_ui_navigation,
            commands::app_cmd::get_app_info,
            commands::app_cmd::open_path,
            commands::provider_cmd::list_providers,
            commands::provider_cmd::test_provider_connection,
            commands::provider_cmd::test_agent_model_chain,
            // 屏幕共享通道（批次④ 步骤 1：开/关 + 状态拉取）
            commands::screen_cmd::screen_channel_open,
            commands::screen_cmd::screen_channel_stop,
            commands::screen_cmd::get_screen_channel_state,
            commands::screen_cmd::screen_channel_pause,
            commands::screen_cmd::screen_channel_resume,
            commands::screen_cmd::screen_channel_grant,
            commands::screen_cmd::screen_channel_detach,
            commands::screen_cmd::screen_channel_cycle_hud_monitor,
            commands::screen_cmd::screen_hud_set_form,
            // 项目管理
            commands::project_cmd::list_projects,
            commands::project_cmd::create_project,
            commands::project_cmd::update_project,
            commands::project_cmd::delete_project,
            commands::project_cmd::reorder_projects,
            commands::project_cmd::set_project_agents,
            commands::project_cmd::add_project_agent,
            commands::project_cmd::remove_project_agent,
            commands::project_cmd::list_conversations_by_project,
            commands::project_cmd::move_conversation_to_project,
            commands::project_cmd::archive_project,
            commands::project_cmd::unarchive_project,
            commands::project_cmd::permanent_delete_project,
            commands::project_cmd::get_project_context,
            commands::project_cmd::set_project_context,
            commands::project_cmd::open_project_context_dir,
            // MA-2 项目台账 / 项目轨迹 / 概览（纯只读派生）
            commands::project_cmd::list_project_tasks,
            commands::project_cmd::list_project_events,
            commands::project_cmd::get_project_overview,
        ])
        // 启动逻辑（move：闭包捕获 boot_at/boot_start，非 move 借用不满足 'static）
        .setup(move |app| {
            let handle = app.handle().clone();

            // 批次④ 步骤 2：屏幕通道状态广播器——gate 路径的令牌/队列变化
            // （不经命令层）由此 emit 到 HUD/主窗（channel::bump 内调用）。
            harness::mcp::screen::channel::global().set_broadcaster(handle.clone());

            // 0) 初始化日志（stdout + 文件 daily 轮转，非阻塞写）+ panic hook。
            //    LogGuard 托管到 app state；启动失败立即退出前显式排空。
            match logging::init(&handle) {
                Ok(guard) => {
                    handle.manage(guard);
                }
                Err(e) => eprintln!("[ice_paw] logging init failed: {e}"),
            }

            // boot 锚点 1：setup 前段 = exe 加载 + 插件初始化 + WebView2 环境创建
            // （窗口已可见但 index.html 未加载 = 白屏段）。这段慢 = WebView2/profile
            // 层问题（缓存膨胀/杀毒扫描/冷盘），与 setup 内逻辑无关。
            tracing::info!(
                target: "ice_paw",
                "boot 锚点：setup 前段（exe + 插件 + WebView2 初始化）耗时 {}ms",
                boot_start.elapsed().as_millis()
            );

            // 窗口可见性策略（2026-10-27 感官升级·启动时序第一步重定）：
            // 主窗 visible=true + backgroundColor=splash 深底——窗口在创建后
            // ~0.2-0.4s 即刻出现（品牌底色空窗，tao WM_ERASEBKGND + WebView2
            // DefaultBackgroundColor 双面同色零白闪），webview 并行加载，
            // splash 内联 HTML 落位即演出。旧 visible=false「迟到但完整」策略
            // 是白屏根治期的产物（窗口出现前无任何反馈）；前置代价 = setup 主线
            // 程同步段（stronghold+DB ~1.5s）期间窗口不可拖动（<5s 无「未响应」
            // 标签，splash 动画在 webview 独立进程照常播放）——异步化 boot 列为
            // 后续候选。下方 10s 兜底 show 保留（幂等；前端 JS 挂死时保险）。
            {
                let win_handle = handle.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                    if let Some(win) = win_handle.get_webview_window("main") {
                        let _ = win.show();
                    }
                });
            }

            // 0b) 首启动态默认窗口尺寸：固定 1200×800 在 1440p 上只占工作区
            //     47%（显小），在 1080p 上又已占 63%。按窗口所在屏工作区比例计算并
            //     夹紧：宽 66%∈[1200,1680]，高 72%∈[760,1000]，再各自不超工作区-40
            //     （小屏收敛防溢出）。仅首启生效：以 window-state 插件状态文件不存在
            //     为「首启」判据（restore 发生在插件加载阶段，早于本 setup——存在状态
            //     时窗口已被恢复为用户尺寸，此处不再介入；之后跨启动完全尊重用户选择）。
            let has_window_state = handle
                .path()
                .app_config_dir()
                .map(|d| d.join(tauri_plugin_window_state::DEFAULT_FILENAME).exists())
                .unwrap_or(false);
            if !has_window_state {
                if let Some(win) = app.get_webview_window("main") {
                    // `hwnd()` 是 Tauri 的 Windows-only API（CI 在 ubuntu 编译裸调用即 E0599）。
                    // 非 Windows：platform 层 Hwnd=() 且工作区恒 None → 跳过动态尺寸，
                    // 保留 tauri.conf 默认尺寸。
                    #[cfg(windows)]
                    let hwnd = win.hwnd().ok().map(|h| h.0).unwrap_or(std::ptr::null_mut());
                    #[cfg(not(windows))]
                    let hwnd = ();
                    if let Some(work) = platform::primary_monitor_work_area(hwnd) {
                        // 工作区是物理像素；窗口 API 用逻辑尺寸，按窗口缩放换算。
                        let scale = win.scale_factor().unwrap_or(1.0);
                        let work_w = (work.right - work.left) as f64 / scale;
                        let work_h = (work.bottom - work.top) as f64 / scale;
                        let w = (work_w * 0.66).clamp(1200.0, 1680.0).min((work_w - 40.0).max(900.0));
                        let h = (work_h * 0.72).clamp(760.0, 1000.0).min((work_h - 40.0).max(600.0));
                        let _ = win.set_size(tauri::LogicalSize::new(w, h));
                        let cx = (work.left as f64 / scale + (work_w - w) / 2.0).max(0.0);
                        let cy = (work.top as f64 / scale + (work_h - h) / 2.0).max(0.0);
                        let _ = win.set_position(tauri::LogicalPosition::new(cx, cy));
                    }
                }
            }

            // 1) stronghold（同步初始化）
            if let Err(e) = crypto::init(&handle) {
                eprintln!("[ice_paw] stronghold init failed: {e}");
                return Err(Box::new(e) as Box<dyn std::error::Error + Send + Sync>);
            }

            // 2) 数据库（async，需 block_on）
            let pool = match tauri::async_runtime::block_on(async {
                db::init_pool(&handle).await
            }) {
                Ok(p) => p,
                Err(e) => {
                    tracing::error!(target: "ice_paw.boot", error = %e, "数据库或 Agent 配置初始化失败，停止启动");
                    logging::shutdown(&handle);
                    eprintln!("[ice_paw] db init failed: {e}");
                    return Err(Box::new(e) as Box<dyn std::error::Error + Send + Sync>);
                }
            };
            tracing::info!(
                target: "ice_paw",
                "数据库连接池就绪，最大连接数 = {}",
                pool.size()
            );

            // 2a) 图片外置目录初始化（U2-1）：<app_data_dir>/images——必须先于任何
            //     offload / hydrate 调用（写路径 update_content_blocks、读路径 repo
            //     水合、下方 boot 存量迁移 sweep 都依赖此 OnceLock；未初始化时两者
            //     都是恒等 no-op，内联 base64 兜底，零数据风险）。
            if let Ok(data_dir) = crate::logging::data_dir(&handle) {
                crate::infra::image_store::init(&data_dir);
            } else {
                tracing::warn!(
                    target: "ice_paw.image_store",
                    "解析 app_data_dir 失败，图片外置禁用（内联兜底）"
                );
            }

            // 2b) + 2b-2) boot 自愈两件（崩溃扫尾 + 旧会话 backfill）——后台化：
            //      纯增量幂等扫尾，不阻塞首屏任何读路径（晚 1-2 秒完成无感）。
            //      曾在主线程 block_on 跑，大库上把 setup 拖长 → 窗口已显示而
            //      主线程冻结卡住 WebView 渲染 = 冷启动长时间白屏（2026-09-07
            //      生产反馈根治批；MCP boot / KB watcher 已是 spawn 先例）。
            //      sweep 带 boot_at 时间上界：与「用户立刻发消息开新 turn」并发
            //      时结构排除误杀（find_open_turns 只扫 created_at < boot_at）。
            {
                let sweep_pool = pool.clone();
                tauri::async_runtime::spawn(async move {
                    let swept =
                        harness::event_log::sweep_interrupted_turns(&sweep_pool, &boot_at).await;
                    if swept > 0 {
                        tracing::info!(
                            target: "ice_paw",
                            "崩溃自愈：补记 {swept} 个中断 turn 的 turn_ended(interrupted)"
                        );
                    }

                    // 旧会话事件 backfill（Phase 2B 前置，幂等、纯增量）：零事件
                    // 旧会话反向合成 session_events → 对账零 diff → read_route
                    // 自动路由 Derive。不碰 messages 行、不碰真实事件；就算合成
                    // 有错 → reconcile diff → 自动回退 Legacy（安全网）。
                    let bf = harness::backfill::backfill_legacy_sessions(&sweep_pool).await;
                    if bf.backfilled > 0 || bf.failed > 0 {
                        tracing::info!(
                            target: "ice_paw.backfill",
                            sessions = bf.backfilled,
                            events = bf.events_written,
                            bytes = bf.payload_bytes,
                            failed = bf.failed,
                            epoch_rows = bf.epoch_rows,
                            "旧会话事件 backfill 完成"
                        );
                    }

                    // 图片外置存量迁移（U2-1 DB 膨胀治理）：内联 base64 图片 →
                    // 文件指针。逐行幂等、崩溃安全，失败保留内联（下次 boot 重试）。
                    let img = db::repo::message::offload_all_images(&sweep_pool).await;
                    if img.offloaded > 0 || img.failed > 0 {
                        tracing::info!(
                            target: "ice_paw.image_store",
                            scanned = img.scanned,
                            offloaded = img.offloaded,
                            unchanged = img.unchanged,
                            failed = img.failed,
                            "图片外置存量迁移完成"
                        );
                    }
                });
            }

            // 3) A2-3: 安装工具授权响应全局监听器（前端 chat:tool-auth-response）
            let auth_registry = harness::tool_executor::ToolAuthRegistry::new();
            auth_registry.install_listener(
                &handle,
                "chat:tool-auth-response".to_string(),
                "[tool_auth] 收到未知 request_id 的授权响应（可能已超时）".to_string(),
                "[tool_auth] 授权响应解析失败".to_string(),
            );
            handle.manage(auth_registry);

            // 3a) L0: 会话级授权记忆注册表（conv_id → PathAuthSession，跨轮持久，
            //      app 进程内生命周期；委派预授权 seed 也走此处）
            handle.manage(harness::authority::AuthSessionRegistry::new());

            // 3b) 安装配置提案响应全局监听器（前端 chat:config-proposal-response）
            let proposal_registry = harness::proposal_registry::ProposalRegistry::new();
            proposal_registry.install_listener(
                &handle,
                "chat:config-proposal-response".to_string(),
                "[mgmt] 收到未知 request_id 的提案响应（可能已超时）".to_string(),
                "[mgmt] 提案响应解析失败".to_string(),
            );
            handle.manage(proposal_registry);

            // 3d) 用户选择（ask_user）响应注册表——无事件监听（前端走 invoke
            //     命令 respond_ask_user 直调 respond，Tauri v2 前端→后端唯一通道）
            handle.manage(harness::oneshot_registry::AskUserRegistry::new());

            // 3c) 会话事件通知总线（轨迹 live v2）：订阅 event_log 的 append 广播，
            //     转 Tauri event 推给前端——前端按 conversation_id 过滤后用已载
            //     max_seq 游标拉增量（list_after），替代纯轮询的固定延迟。
            //     事件在 append 落库成功后才广播，通知到达时行必可查，无竞态。
            {
                use tauri::Emitter;
                let mut rx = harness::event_log::event_bus().subscribe();
                let emit_handle = handle.clone();
                tauri::async_runtime::spawn(async move {
                    loop {
                        // Lagged（容量 256 内消费不过来丢帧）不算致命：跳过继续收，
                        // 只有 Closed（全部发送端放下）才退出。旧写法 while let Ok
                        // 把 Lagged 当 Err 永久退出循环，session:event-appended 全局
                        // 停发到重启（2026-09-04 质检 Q4；前端有 5s 轮询兜底但 live
                        // 增量退化为轮询）。
                        match rx.recv().await {
                            Ok(note) => {
                                let _ = emit_handle.emit("session:event-appended", note);
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                tracing::warn!(
                                    target: "ice_paw.event_bus",
                                    "事件通知转发落后丢帧（live 增量由前端 5s 轮询兜底），继续接收"
                                );
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                });
            }

            // 3d) MA-3 收件箱排空观察者：accept 会话的 turn_ended 广播 → 等静默
            //     → pending 非空且配额未尽 → 消费下一条（链式排空）。零侵入
            //     loop 退出路径（与 3c 同一广播源的独立订阅）。必须在 3c 之后
            //     无依赖，独立 spawn 保证 lagged 互不传染。
            harness::inbox::spawn_drain_watcher(handle.clone());

            // 3e) 频道 v1 回合结束观察者：频道回合的 turn_ended 广播 → 等静默
            //     → sender sweep → 抢占检查/接力检查（成员终文 @ 解析）。
            //     与 3c/3d 同一广播源的独立订阅，lagged 互不传染。
            harness::channel::spawn_channel_watcher(handle.clone());

            // 3f) Steer 1v1 回合结束观察者：1v1 回合的 turn_ended 广播 → 等静默
            //     → 查积压 → 消费最旧一条（pre_materialized 新回合）。
            //     与 3c/3d/3e 同一广播源的独立订阅，lagged 互不传染。
            harness::steer::spawn_steer_watcher(handle.clone());

            // 3f-b) Steer boot 扫尾（W1 ③）：进程死亡/重启会把物化后未消费的
            //     steer 消息 B 搁在流里（turn_ended watcher 不再触发、前端
            //     「排队中」角标随重启清零）。boot 扫一遍有未消费锚点的 1v1
            //     会话逐个消费自愈——marker 记账下幂等，正常 boot 零命中零
            //     成本。后台化 + 失败仅 warn 不阻塞启动。
            harness::steer::spawn_boot_sweep(handle.clone(), pool.clone());

            // 3g) 频道 v1 存量补建（成员就位即自动建，2026-09-16）：boot 扫
            //     活跃项目，「有成员无活频道」自动 ensure（与成员写路径的
            //     ensure_channel_auto 同源，幂等）。后台化 + 失败仅 warn 不阻塞
            //     启动；归档项目不碰——搁置数据不静默长出新会话行，恢复归档后
            //     下次 boot 或成员变更自然会建。
            let pool_for_channel = pool.clone();
            tauri::async_runtime::spawn(async move {
                let projects = match db::repo::project::list(&pool_for_channel).await {
                    Ok(rows) => rows,
                    Err(e) => {
                        tracing::warn!(
                            target: "ice_paw.channel",
                            "存量补建：加载项目列表失败（本次跳过）: {e}"
                        );
                        return;
                    }
                };
                for p in projects.into_iter().filter(|p| !p.archived) {
                    commands::channel_cmd::ensure_channel_auto(&pool_for_channel, &p.id).await;
                }
            });

            // 3h) DB 空间回收（W3）：U2-1 图片外置后物理文件从未收缩（free 页
            //     滞留）。boot 按阈值一次性 VACUUM——free 占比 ≥25% 且 ≥64MB
            //     才值得跑；正常库幂等零成本，失败仅 warn 下次启动重试。
            let vacuum_pool = pool.clone();
            tauri::async_runtime::spawn(async move {
                db::space::boot_vacuum_sweep(vacuum_pool).await;
            });

            // 3i) 定时任务（0.9.3）：调度主循环（60s tick）+ boot 错过扫尾
            //     （按任务级 miss_policy 补跑一次/顺延留痕）。同一任务跨入口互斥，
            //     定时扫描循环内串行（设计真相源 docs/scheduled-tasks-design.md）。
            harness::scheduler::spawn_scheduler(handle.clone(), pool.clone());
            harness::scheduler::spawn_boot_sweep(handle.clone(), pool.clone());

            // 3j) 会话级全自动开关（migration 58）：boot 种子——授权热路径读
            //     内存注册表（全局单例），DB 是持久层非查询层。
            let aa_pool = pool.clone();
            tauri::async_runtime::spawn(async move {
                harness::auto_approve::global().seed_from_db(&aa_pool).await;
            });

            // 3k) 临时 worker 退役扫尾（Router 化批 P1-5）：超龄 ephemeral 行退役
            //     为 expired 墓碑（行/会话/事件全保留——物理删除会 CASCADE 抹掉
            //     审计，永不走）。幂等，正常 boot 零命中零成本。
            let retire_pool = pool.clone();
            tauri::async_runtime::spawn(async move {
                if let Err(e) = commands::worker_cmd::retire_expired_workers(&retire_pool).await {
                    tracing::warn!(target: "ice_paw.worker", "boot 退役扫尾失败（下次启动重试）: {e}");
                }
            });

            // 4) REQ-XC-010: 注入 AgentCmd trait object (生产实现 SqlAgentCmd)
            // 覆盖 builder 阶段注入的 None 占位。
            let sql_agent_cmd: std::sync::Arc<dyn commands::agent_cmd::AgentCmd> =
                std::sync::Arc::new(commands::agent_cmd::SqlAgentCmd::new(
                    handle.clone(),
                    pool.clone(),
                ));
            handle.manage(sql_agent_cmd);

            // 4b) ModelProfile（模型配置实体，Phase 1）：注入 trait object。
            // 视觉读取/语义检索经它取凭据；agent 链路 Phase 2 接入。
            let sql_model_profile_cmd: std::sync::Arc<
                dyn commands::model_profile_cmd::ModelProfileCmd,
            > = std::sync::Arc::new(commands::model_profile_cmd::SqlModelProfileCmd::new(
                handle.clone(),
                pool.clone(),
            ));
            handle.manage(sql_model_profile_cmd);

            // 5) Phase 2: 种子默认 MCP Server + 启动已启用的外部 MCP Server
            // 注入 McpServerManager（携带 AppHandle —— spawn 前从 Stronghold 水合凭据需要）。
            handle.manage(Arc::new(harness::mcp::McpServerManager::new_with_handle(handle.clone())));
            let mcp_registry: Arc<McpRegistry> = handle.state::<Arc<McpRegistry>>().inner().clone();
            let mcp_manager: Arc<harness::mcp::McpServerManager> =
                handle.state::<Arc<harness::mcp::McpServerManager>>().inner().clone();
            // 后台启动 MCP Server（不阻塞应用启动）
            let boot_registry = mcp_registry.clone();
            let boot_manager = mcp_manager.clone();
            let boot_pool = pool.clone();
            let boot_app = handle.clone();
            tauri::async_runtime::spawn(async move {
                // 2026-10-08 P1：存量 env/headers 明文外置到 Stronghold 槽位
                //（幂等行级收编；须先于 server 启动——spawn 即需实值。失败 warn
                // 下次启动重放，实值留在 DB 期间走兼容直用路径）
                harness::mcp::server_secrets::migrate_plaintext_rows(&boot_app, &boot_pool).await;
                if let Err(e) = db::repo::mcp_server::seed_defaults(&boot_pool).await {
                    tracing::warn!(target: "ice_paw.mcp", "种子默认 MCP Server 失败: {e}");
                }
                let configs = match db::repo::mcp_server::list_all(&boot_pool).await {
                    Ok(c) => c,
                    Err(e) => {
                        tracing::warn!(target: "ice_paw.mcp", "加载 MCP Server 配置失败: {e}");
                        return;
                    }
                };

                let boot_ws = std::env::temp_dir().to_string_lossy().to_string();
                let futures: Vec<_> = configs.iter().filter(|c| c.enabled).map(|cfg| {
                    let cfg = cfg.clone();
                    let registry = boot_registry.clone();
                    let manager = boot_manager.clone();
                    let ws = boot_ws.clone();
                    async move {
                        let workspace = if cfg.scope == "per_agent" { Some(ws.as_str()) } else { None };
                        tracing::info!(
                            target: "ice_paw.mcp",
                            "启动 MCP Server '{}' (scope={})",
                            cfg.name, cfg.scope,
                        );
                        if let Err(e) = manager.start_server(&cfg, workspace, &registry).await {
                            tracing::warn!(
                                target: "ice_paw.mcp",
                                "MCP Server '{}' 启动失败: {}",
                                cfg.name, e,
                            );
                        }
                    }
                }).collect();
                futures::future::join_all(futures).await;
                tracing::info!(target: "ice_paw.mcp", "所有 MCP Server 启动完成");
            });

            // 5b) 旧模型配置 → ModelProfile 实体迁移（ModelProfile Phase 1，幂等）。
            //     轻（1 读 + ≤5 行写 + Stronghold 槽位），同步跑保证「迁移完成」
            //     先于 KB watcher 首扫（watcher 即消费 embedding 引用配置）；
            //     失败 warn 不阻塞（读侧回落旧格式，下次启动重放）。
            tauri::async_runtime::block_on(async {
                harness::legacy_model_migration::migrate_legacy_model_prefs(&handle, &pool).await;
            });

            // 5c) 存量 agent 模型配置 → ModelProfile 实体（Phase 2 存量抽离，
            //     一次性）。同配置（厂商+模型+端点+Key）合并为一个实体多 agent
            //     共引；幂等标记跑过即不再扫（未来手动新建的 agent 保持手动形态）；
            //     失败 warn 下次重放收敛（agent 手动形态照常可用）。
            tauri::async_runtime::block_on(async {
                harness::agent_profile_migration::migrate_agent_models(&handle, &pool).await;
            });

            // 6) RAG: 启动知识库 watcher 管理器（运行时可增删监听 + 首次全量索引）。
            //    KbWatcherManager 注入 Tauri State，供 agent_cmd 在 create/update/delete
            //    时对账（运行期新建 agent 的 KB 目录不再需要重启即可被监听）。
            //    后台运行，失败仅 warn，不阻止应用启动。
            let pool_for_kb = pool.clone();
            let handle_for_kb = handle.clone();
            tauri::async_runtime::spawn(async move {
                let wm = match harness::kb::watcher_manager::KbWatcherManager::new(
                    pool_for_kb.clone(),
                    // AppHandle 通道：embedding 引用链（ModelProfile Phase 1）解
                    // Stronghold key 用——须在 migrate_legacy_model_prefs 落引用键
                    // 之后启动（首扫即消费新配置）。
                    Some(handle_for_kb.clone()),
                )
                {
                    Ok(w) => Arc::new(w),
                    Err(e) => {
                        tracing::warn!(target: "ice_paw.kb", "KbWatcherManager 创建失败: {e}");
                        return;
                    }
                };
                handle_for_kb.manage(wm.clone());

                // 先确保约定 KB 行存在（global + 各 agent），失败仅 warn 继续用现有 KB。
                if let Err(e) = harness::kb::ensure::ensure_default_kbs(&pool_for_kb).await {
                    tracing::warn!(target: "ice_paw.kb", "ensure 约定 KB 失败（继续用现有 KB）: {e}");
                }
                let kbs = match db::repo::kb::list_all(&pool_for_kb).await {
                    Ok(c) => c,
                    Err(e) => {
                        tracing::warn!(target: "ice_paw.kb", "加载 KB 列表失败: {e}");
                        return;
                    }
                };
                for kb in kbs.into_iter().filter(|k| k.enabled) {
                    wm.add_watch(kb.id, kb.directory);
                }
                tracing::info!(target: "ice_paw.kb", "KB watcher 管理器启动完成");
            });

            // 共享模板目录（D17）：安装包模板资产落盘 <app_data_dir>/templates/。
            // 幂等、不覆盖用户改动；write_docx 解析链 = workspace templates/ →
            // 此目录 → 内置档位（失败仅 warn，内置档位仍可用）。
            if let Ok(data_dir) = crate::logging::data_dir(&handle) {
                let tpl_dir = data_dir.join("templates");
                match harness::doc::shared_templates::ensure_shared_templates(&tpl_dir) {
                    Ok(0) => {}
                    Ok(n) => {
                        tracing::info!(target: "ice_paw.doc", "共享模板落盘 {n} 份: {}", tpl_dir.display());
                    }
                    Err(e) => {
                        tracing::warn!(target: "ice_paw.doc", "共享模板落盘失败（内置档位仍可用）: {e}");
                    }
                }
            }

            let _ = pool;

            // boot 锚点 2：setup 全链完成。锚点 1 → 2 之差 = setup 内逻辑耗时
            // （Stronghold/迁移/注册表等），与 WebView2 层问题二分定位。
            tracing::info!(
                target: "ice_paw",
                "boot 锚点：setup 完成，进程 boot 总耗时 {}ms",
                boot_start.elapsed().as_millis()
            );
            Ok(())
        });

    // U1-1：WebView2 环境创建失败时 tauri 在 Ready 分支 panic（app.rs:1425
    // "Failed to setup app"），发生在我们的 setup 闭包**之前**（tauri 的 setup()
    // 先建窗、后跑 app.setup 闭包）——logging/panic hook 均未就绪，用户只见
    // 「程序已停止工作」+ 零日志。catch_unwind 兜住 → 可读错误对话框 + 兜底
    // 日志 + 明确退出码。（release profile panic=unwind 已开，catch_unwind 有效；
    // build 阶段失败走 Err 分支，同样兜住。）
    let identifier = context.config().identifier.clone();
    // 退出时机缓存清理挂点（prune_boot_check 的 deferred 执行侧）：RunEvent::Exit
    // 时 WebView2 进程已关、缓存文件无锁，判定+rename 都在此刻做（启动路径零阻塞）。
    #[cfg(windows)]
    let prune_root = std::env::var("LOCALAPPDATA").ok().map(|la| {
        std::path::PathBuf::from(la)
            .join(&identifier)
            .join("EBWebView")
    });
    let run_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
        || -> Result<(), tauri::Error> {
            let app = builder.build(context)?;
            #[cfg(windows)]
            let root_for_exit = prune_root.clone();
            #[cfg(windows)]
            app.run(move |_handle, event| {
                if matches!(event, tauri::RunEvent::Exit) {
                    if let Some(root) = root_for_exit.as_deref() {
                        prune_on_exit(root, 2000);
                    }
                }
            });
            #[cfg(not(windows))]
            app.run(|_handle, _event| {});
            Ok(())
        },
    ));
    match run_result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            fatal_boot_error(&identifier, &format!("应用构建失败: {e}"));
            std::process::exit(1);
        }
        Err(payload) => {
            fatal_boot_error(&identifier, &panic_payload_to_string(payload.as_ref()));
            std::process::exit(1);
        }
    }
}

/// 从 `catch_unwind` 的 panic payload 提取可读消息（覆盖最常见的 &str / String）。
fn panic_payload_to_string(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

/// 主题底色秒窗：读主题标记 → 返回窗口纯色底色（十六进制 RGB）。
///
/// 标记缺失（首启 / 旧版本升级首启）= 浅色（首启默认浅拍板）。数据目录拼接
/// 与 Tauri app_data_dir 同规则（data_dir()/identifier——此刻无 AppHandle，
/// 用 dirs crate 手动拼；Windows=%APPDATA%，mac=~/Library/Application Support，
/// linux=~/.local/share，与 Tauri/ dirs 完全一致）。色值 = 对应主题 splash
/// 底色（index.html 例外位注释同源：浅 #FAFBFC / 深 #14181F——2026-10-28 与 app 基底归一）。
fn theme_window_bg(identifier: &str) -> tauri::utils::config::Color {
    // 恒深底（0.9.11 生产实案「首启白窗长时间未响应」观感修复，2026-10-29）：
    // 窗口底色只在 WebView2 首帧前可见（常态 <1s；版本升级清缓存后冷启动数秒）。
    // 浅色主题返回白底会让冷启动呈现白屏窗（用户极力避免的形态）；splash 演出
    // 本就恒深底（黑场开场语义），窗口底与它同值 #14181F——冷启动深底 → splash
    // 深底无缝连续，浅色 app 在演出退场后到达。主题标记保留读取位（identifier
    // 参数），未来若做浅色 splash 再分叉。
    let _ = identifier;
    // 2026-10-28 基底归一：#14181F = app gray-900（原 #0B1116 DSH 黑场值退役；splash --sp-bg 同步）
    tauri::utils::config::Color(0x14, 0x18, 0x1F, 0xFF)
}

/// window-state 插件保存的 main 窗口状态（手解四个字段；格式漂移防御 = 解析
/// 失败返回 None 静默回退默认尺寸）。
struct SavedWindowState {
    width: Option<f64>,
    height: Option<f64>,
    x: Option<f64>,
    y: Option<f64>,
    maximized: bool,
}

fn parse_saved_window_state(path: &std::path::Path) -> Option<SavedWindowState> {
    let raw = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let main = v.get("main")?;
    let f = |k: &str| main.get(k).and_then(|x| x.as_f64());
    Some(SavedWindowState {
        width: f("width"),
        height: f("height"),
        x: f("x"),
        y: f("y"),
        maximized: main
            .get("maximized")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
    })
}

/// 启动期致命错误统一出口：三段式可读文案 + 兜底日志 +（Windows）原生对话框。
///
/// 此路径也可能先于 tracing 初始化，兜底日志必须独立同步写入。
/// Windows 历史兜底文件在 LOCALAPPDATA，正式运行日志在 APPDATA，不移动旧入口。
fn fatal_boot_error(identifier: &str, raw: &str) {
    let msg = boot_error_message(raw);

    #[cfg(windows)]
    {
        let mut msg = msg;
        if let Err(e) = write_boot_panic_log(identifier, &msg) {
            eprintln!("[ice_paw] 启动错误日志写入失败: {e}\n{msg}");
            msg.push_str(&format!(
                "\n\n启动错误日志未能保存：{e}。请复制本窗口的技术细节用于排查。"
            ));
        }
        show_fatal_error_dialog(&msg);
    }
    #[cfg(not(windows))]
    {
        let _ = identifier;
        eprintln!("[ice_paw] 启动失败: {msg}");
    }
}

/// 仅剥离框架已知的错误包装，避免路径或错误正文中的关键词触发错误归因。
fn boot_error_cause(mut raw: &str) -> &str {
    const WRAPPERS: &[&str] = &[
        "应用构建失败: ",
        "Failed to setup app: ",
        "error encountered during setup hook: ",
        "runtime error: ",
        "failed to create webview: ",
        "参数校验失败: ",
    ];
    loop {
        match WRAPPERS.iter().find_map(|prefix| raw.strip_prefix(prefix)) {
            Some(rest) => raw = rest,
            None => return raw,
        }
    }
}

fn boot_error_message(raw: &str) -> String {
    let cause = boot_error_cause(raw);
    let guidance = if cause.starts_with(db::migration_guard::NEWER_DATABASE_PREFIX) {
        "发生了什么：数据库版本过新，IcePaw 已停止启动。\n\
         为什么：此数据库已由更新版本升级，当前程序不支持其结构。\n\
         怎么办：使用最近升级此数据库的对应版本或更新版本；保留现有数据，不要删除或改写迁移记录。"
    } else if cause.starts_with(db::migration_guard::HISTORY_MISMATCH_PREFIX) {
        "发生了什么：数据库迁移记录不兼容，IcePaw 已停止启动。\n\
         为什么：迁移历史或校验值与当前程序不一致，具体原因见下方技术细节。\n\
         怎么办：保留数据库和现有迁移记录，核对所用应用版本；不要自行改写校验值或删除记录，请提供技术细节和日志排查。"
    } else if cause.starts_with(db::migration_guard::CHECK_FAILED_PREFIX) {
        "发生了什么：数据库迁移检查未完成，IcePaw 已停止启动。\n\
         为什么：无法读取或验证数据库迁移记录，具体原因见下方技术细节。\n\
         怎么办：按具体错误检查磁盘空间、磁盘连接及数据目录权限，处理后重启；若仍失败，请保留数据和日志用于排查。"
    } else if cause.starts_with("数据库迁移错误: ") {
        "发生了什么：数据库迁移执行失败，IcePaw 已停止启动。\n\
         为什么：执行或提交数据库迁移时发生错误，具体原因见下方技术细节。\n\
         怎么办：保留数据库和迁移记录，按具体错误检查磁盘及权限；处理后使用当前或更新版本重试，若仍失败，请提供技术细节和日志排查。"
    } else if cause.starts_with(db::agent_config::MIGRATION_FAILURE_PREFIX) {
        "发生了什么：Agent 配置迁移未完成，IcePaw 已停止启动。\n\
         为什么：配置迁移的文件准备或目录登记失败，具体原因见下方技术细节。\n\
         怎么办：按具体错误检查目录权限、磁盘连接或冲突文件；原配置已保留，处理后重新启动，只会重试未完成的 Agent。"
    } else if cause == "Could not find the webview runtime, make sure it is installed" {
        "发生了什么：IcePaw 无法创建应用界面。\n\
         为什么：系统未找到 WebView2 运行时。\n\
         怎么办：安装 Microsoft Edge WebView2 运行时（developer.microsoft.com/microsoft-edge/webview2）后重启应用。"
    } else if cause.starts_with("WebView2 error: ") {
        "发生了什么：IcePaw 无法创建应用界面。\n\
         为什么：WebView2 报告初始化错误，具体原因见下方技术细节。\n\
         怎么办：按具体错误检查 WebView2 运行时及数据目录权限；运行时缺失或损坏时修复安装，然后重启应用。"
    } else {
        "发生了什么：IcePaw 启动失败。\n\
         为什么：启动过程中发生错误，具体原因见下方技术细节。\n\
         怎么办：根据技术细节和启动日志处理对应问题后重试；若仍失败，请保留错误信息用于排查。"
    };
    format!("{guidance}\n\n技术细节：\n{raw}")
}

/// 兜底日志：写 `{LOCALAPPDATA}/{identifier}/logs/ice-paw.boot-panic.log`（append）。
/// tracing 未就绪时仍可用；同步完成后再退出，不依赖进程析构排空队列。
#[cfg(windows)]
fn write_boot_panic_log(identifier: &str, msg: &str) -> std::io::Result<()> {
    use std::io::Write;

    let local = std::env::var_os("LOCALAPPDATA")
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "LOCALAPPDATA 不可用"))?;
    let dir = std::path::PathBuf::from(local)
        .join(identifier)
        .join("logs");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("ice-paw.boot-panic.log");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(
        file,
        "{}\n{msg}\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
    )?;
    file.sync_all()
}

/// Windows 原生错误对话框（MessageBoxW）。空 hwnd = 归属桌面，桌面应用在无窗口
/// 时也可弹（这正是 WebView2 建窗失败的场景——本就没有窗口可挂）。
#[cfg(windows)]
fn show_fatal_error_dialog(msg: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

    let title: Vec<u16> = "IcePaw 启动失败"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let text: Vec<u16> = msg.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: 两个 PCWSTR 均指向以 NUL 结尾的本地 Vec（生命周期覆盖调用全程）；
    // hwnd 传 null 使消息框以桌面为父。
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

// =========================================================================
// WebView2 磁盘缓存瘦身（版本升级时一次性，run() 最早期执行）
// =========================================================================

/// 版本变化 → 删除 WebView2 的 HTTP 磁盘缓存（Default/Cache）与 V8 代码缓存
/// （Default/Code Cache）。这两目录是纯派生缓存（不含 Cookies/登录态/Local
/// Storage 等用户数据，那些不碰），删了由 WebView2 按需重建。
///
/// 为什么按「版本变化」触发：发版后前端资产 hash 全变，旧缓存条目整体变垃圾；
/// 而版本不变时缓存仍有命中价值（同一资产二次加载免读盘）——只在升级后首启清
/// 一次，日常启动零开销（一次读小标记文件）。
///
/// 增长上限另由 tauri.conf `additionalBrowserArgs --disk-cache-size=50MB` 封顶
/// （Chromium 默认 ≈ 磁盘 1/3，大盘上几百 MB 淘汰懒散 = 本实案 606MB 的成因）。
#[cfg(windows)]
fn prune_webview_cache_on_version_change(context: &tauri::Context) {
    use std::path::PathBuf;

    let Some(version) = context.config().version.as_ref() else {
        return;
    };
    let version = version.to_string();
    let Ok(local_app) = std::env::var("LOCALAPPDATA") else {
        return;
    };
    let root: PathBuf = PathBuf::from(local_app)
        .join(&context.config().identifier)
        .join("EBWebView");
    prune_boot_check(&root, &version);
}

/// 启动路径（同步段，必须亚毫秒）：版本变化时**只登记待清理**（写 pending +
/// 更新 marker），判定与清理全部推迟到退出时机（WebView2 已关、缓存文件无锁）。
/// 另 spawn 后台线程收编历史 .old-* 残留目录（WebView2 不认识这些名字，无锁可删）。
/// ——历史形态「窗口创建前同步判定+rename+删」是 0.9.11/12 生产实案启动卡顿的
/// 组成源；「必须跑在 WebView2 前」的旧约束只对**删除**（unlink 需
/// FILE_SHARE_DELETE）成立，rename 与退出时机组合解除该约束（2026-10-29）。
#[cfg(windows)]
fn prune_boot_check(root: &std::path::Path, version: &str) {
    let marker = root.join(".webview-cache-gen");
    let pending = root.join(".webview-cache-prune-pending");

    if std::fs::read_to_string(&marker).ok().as_deref() == Some(version) {
        return; // 同版本且已处理：亚毫秒快路径
    }
    eprintln!("[ice_paw] 版本变化（{version}），登记缓存清理（退出时机执行，本次启动零阻塞）");
    let _ = std::fs::write(&pending, version);
    let _ = std::fs::write(&marker, version);

    // 收编历史 .old-* 残留（上次退出时 rename 出的目录，删除被 detach 线程/
    // 崩溃打断）——无锁目录，后台线程删不阻塞任何路径。
    let profile = root.join("Default");
    let mut stale: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&profile) {
        for e in rd.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("Cache.old-") || name.starts_with("Code Cache.old-") {
                stale.push(e.path());
            }
        }
    }
    if !stale.is_empty() {
        std::thread::spawn(move || {
            for p in stale {
                if let Err(e) = std::fs::remove_dir_all(&p) {
                    eprintln!(
                        "[ice_paw] WebView2 缓存残留删除失败（{}）: {e}",
                        p.display()
                    );
                }
            }
        });
    }
}

/// 退出时机清理（WebView2 已关，无文件锁）：pending 在场才干活——两级判定
///（浅层子项数 → 超阈递归精算）确认膨胀（>256MB）才 rename 让位（同盘改名
/// 毫秒级；真删交下次启动的后台收编线程）。未超阈 = 保留热启动：Code Cache
/// 是编译缓存（性能资产，vendor 分包跨版本命中），0.6.15 的 606MB 巨型 profile
/// 防线由阈值兜住（--disk-cache-size=50MB 封顶 HTTP 缓存后膨胀本已罕见）。
#[cfg(windows)]
fn prune_on_exit(root: &std::path::Path, entry_hint: usize) {
    let pending = root.join(".webview-cache-prune-pending");
    if !pending.is_file() {
        return;
    }
    let _ = std::fs::remove_file(&pending);

    let profile = root.join("Default");
    const PRUNE_THRESHOLD: u64 = 256 * 1024 * 1024;
    let mut top_entries = 0usize;
    for sub in ["Cache", "Code Cache"] {
        if let Ok(rd) = std::fs::read_dir(profile.join(sub)) {
            top_entries += rd.count();
        }
    }
    let mut total: u64 = 0;
    if top_entries >= entry_hint {
        for sub in ["Cache", "Code Cache"] {
            total += dir_size_on_disk(&profile.join(sub));
        }
    }
    if top_entries < entry_hint || total < PRUNE_THRESHOLD {
        eprintln!(
            "[ice_paw] 退出清理：缓存未超膨胀阈（一级子项 {top_entries} / {} MB）——保留热启动",
            total / (1024 * 1024)
        );
        return;
    }

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut renamed = 0usize;
    for sub in ["Cache", "Code Cache"] {
        let dir = profile.join(sub);
        if !dir.is_dir() {
            continue;
        }
        match std::fs::rename(&dir, profile.join(format!("{sub}.old-{stamp}"))) {
            Ok(()) => renamed += 1,
            Err(e) => {
                // 退出时机理论无锁；失败（杀毒/句柄残留）仅记日志——膨胀防线交
                // 下次退出重试（pending 已删，但下个版本变化会再登记；真膨胀
                // 场景 disk-cache-size 上限仍在兜底增长）
                eprintln!("[ice_paw] 退出清理 rename 失败（{sub}）: {e}");
            }
        }
    }
    eprintln!(
        "[ice_paw] 退出清理：缓存合计 {} MB 超阈，{renamed} 个目录已让位（删除由下次启动后台收编）",
        total / (1024 * 1024)
    );
}

/// 目录磁盘占用（递归求和；缺失目录 = 0）。浅遍历求和只为阈值判定，容错优先。
#[cfg(windows)]
fn dir_size_on_disk(dir: &std::path::Path) -> u64 {
    let mut stack = vec![dir.to_path_buf()];
    let mut total: u64 = 0;
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            match e.file_type() {
                Ok(ft) if ft.is_dir() => stack.push(e.path()),
                Ok(_) => total += e.metadata().map(|m| m.len()).unwrap_or(0),
                Err(_) => {}
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    #[test]
    fn database_guard_boot_errors_preserve_details_and_specific_recovery() {
        use super::db::migration_guard::{
            CHECK_FAILED_PREFIX, HISTORY_MISMATCH_PREFIX, NEWER_DATABASE_PREFIX,
        };

        for (prefix, expected, action) in [
            (
                NEWER_DATABASE_PREFIX,
                "数据库版本过新",
                "对应版本或更新版本",
            ),
            (
                HISTORY_MISMATCH_PREFIX,
                "数据库迁移记录不兼容",
                "不要自行改写校验值或删除记录",
            ),
            (
                CHECK_FAILED_PREFIX,
                "数据库迁移检查未完成",
                "磁盘空间、磁盘连接及数据目录权限",
            ),
        ] {
            let detail = format!("{prefix}D:/WebView2/ice-paw.db: migration 72");
            let validation = super::error::AppError::Validation(detail.clone()).to_string();
            for raw in [
                detail,
                validation.clone(),
                format!("应用构建失败: error encountered during setup hook: {validation}"),
                format!("Failed to setup app: error encountered during setup hook: {validation}"),
            ] {
                let msg = super::boot_error_message(&raw);
                let (guidance, technical) = msg.split_once("\n\n技术细节：\n").unwrap();
                assert!(guidance.contains(expected), "{guidance}");
                assert!(guidance.contains(action), "{guidance}");
                assert!(guidance.contains("停止启动"));
                assert!(!guidance.contains("WebView2"));
                assert_eq!(technical, raw);
            }
        }
    }

    #[test]
    fn database_migration_execution_failure_keeps_recovery_guidance_neutral() {
        let failure = super::error::AppError::Migrate(sqlx::migrate::MigrateError::Execute(
            sqlx::Error::Protocol("disk full".into()),
        ))
        .to_string();
        for raw in [
            failure.clone(),
            format!("应用构建失败: error encountered during setup hook: {failure}"),
        ] {
            let msg = super::boot_error_message(&raw);
            let (guidance, technical) = msg.split_once("\n\n技术细节：\n").unwrap();
            assert!(guidance.contains("数据库迁移执行失败"));
            assert!(guidance.contains("执行或提交数据库迁移时发生错误"));
            assert!(!guidance.contains("部分迁移可能已完成"));
            assert!(guidance.contains("保留数据库和迁移记录"));
            assert!(guidance.contains("当前或更新版本重试"));
            assert!(!guidance.contains("未修改"));
            assert!(!guidance.contains("零写入"));
            assert_eq!(technical, raw);
        }
    }

    #[test]
    fn migration_boot_error_preserves_reason_without_webview_misattribution() {
        let detail = format!(
            "{}Agent a1：D:/WebView2/agents/a1/agent.yaml 已存在且与旧配置不同",
            super::db::agent_config::MIGRATION_FAILURE_PREFIX
        );
        for raw in [
            detail.clone(),
            format!("应用构建失败: error encountered during setup hook: 参数校验失败: {detail}"),
            format!(
                "Failed to setup app: error encountered during setup hook: 参数校验失败: {detail}"
            ),
        ] {
            let msg = super::boot_error_message(&raw);
            let (guidance, technical) = msg.split_once("\n\n技术细节：\n").unwrap();
            assert!(guidance.contains("Agent 配置迁移未完成"));
            assert!(guidance.contains("只会重试未完成的 Agent"));
            assert!(!guidance.contains("WebView2"));
            assert_eq!(technical, raw);
        }
    }

    #[test]
    fn boot_error_keywords_in_paths_do_not_determine_cause() {
        for raw in [
            "Failed to setup app: IO error: D:/WebView2/config permission denied",
            "runtime error: failed to create webview: IO error: permission denied",
            "IO error: D:/Agent 配置迁移未完成：/data.db access denied",
            "IO error: D:/数据库版本过新：/data.db access denied",
            "IO error: D:/数据库迁移记录不兼容：/data.db access denied",
            "IO error: D:/数据库迁移检查失败：/data.db access denied",
            "IO error: D:/数据库迁移错误: /data.db access denied",
            "unknown panic payload",
        ] {
            let msg = super::boot_error_message(raw);
            let guidance = msg.split_once("\n\n技术细节：\n").unwrap().0;
            assert!(guidance.starts_with("发生了什么：IcePaw 启动失败。"));
            assert!(!guidance.contains("WebView2"));
        }
    }

    #[test]
    fn known_webview_boot_errors_retain_specific_guidance() {
        let missing = super::boot_error_message(
            "Failed to setup app: runtime error: Could not find the webview runtime, make sure it is installed",
        );
        assert!(missing.contains("系统未找到 WebView2 运行时"));
        let component = super::boot_error_message(
            "runtime error: failed to create webview: WebView2 error: access denied",
        );
        assert!(component.contains("WebView2 报告初始化错误"));
        assert!(!component.contains("系统未找到"));
    }

    // U1-1：panic payload 提取覆盖最常见的两种形态（&str 字面量 / String 格式化）。
    #[test]
    fn panic_payload_to_string_extracts_str_and_string() {
        let p = std::panic::catch_unwind(|| panic!("boom")).unwrap_err();
        assert_eq!(super::panic_payload_to_string(p.as_ref()), "boom");
        let p = std::panic::catch_unwind(|| panic!("code {}", 42)).unwrap_err();
        assert_eq!(super::panic_payload_to_string(p.as_ref()), "code 42");
    }

    // prune 三段式（boot_check 登记 / on_exit 两分支判定清理）在 tmp 目录验证
    //（真实 EBWebView 布局缩样）：启动路径只登记零清理；退出时未超阈保留热启动、
    // 超阈 rename 让位。
    #[cfg(windows)]
    #[test]
    fn prune_boot_registers_and_exit_threshold_decides() {
        use std::fs;
        let root = std::env::temp_dir().join(format!("icepaw_prune_{}", uuid::Uuid::new_v4()));
        // root 语义 = EBWebView 目录本身；tmp 下缩样真实布局
        let webview = root.join("EBWebView");
        let profile = webview.join("Default");
        fs::create_dir_all(profile.join("Cache/Cache_Data")).unwrap();
        fs::create_dir_all(profile.join("Code Cache/Code Cache")).unwrap();
        fs::write(profile.join("Cache/Cache_Data/f_000001"), vec![0u8; 1024]).unwrap();
        fs::write(profile.join("Code Cache/Code Cache/abc"), vec![0u8; 512]).unwrap();
        // 用户数据目录（Cookies 等）必须不碰
        fs::write(profile.join("Cookies"), b"user-data").unwrap();

        let marker = webview.join(".webview-cache-gen");
        let pending = webview.join(".webview-cache-prune-pending");

        // 1) 启动：版本变化 → 只登记（pending + marker），缓存零动作
        super::prune_boot_check(&webview, "1.0.0");
        assert!(
            profile.join("Cache/Cache_Data/f_000001").exists(),
            "启动路径不得动缓存"
        );
        assert!(pending.exists(), "版本变化须登记 pending");
        assert_eq!(fs::read_to_string(&marker).unwrap(), "1.0.0");

        // 2) 退出（未超阈：一级子项少）→ 保留热启动 + pending 消费
        super::prune_on_exit(&webview, usize::MAX);
        assert!(
            profile.join("Cache/Cache_Data/f_000001").exists(),
            "未超阈不得清（热启动）"
        );
        assert!(profile.join("Cookies").exists(), "用户数据不得被清");
        assert!(!pending.exists(), "退出后 pending 须消费");

        // 3) 退出无 pending → no-op（缓存条目保留）
        super::prune_on_exit(&webview, 1);
        assert!(
            profile.join("Cache/Cache_Data/f_000001").exists(),
            "无 pending 不得动"
        );

        // 4) 再登记 + 退出超阈但字节未超（hint=1 触发精算，内容 < 256MB）→ 保留
        super::prune_boot_check(&webview, "2.0.0");
        super::prune_on_exit(&webview, 1);
        assert!(
            profile.join("Cache/Cache_Data/f_000001").exists(),
            "字节未超 256MB 不得清"
        );

        // 5) 超阈且超字节（稀疏文件：逻辑大小 257MB，零盘占用）→ rename 让位
        fs::write(profile.join("Cache/Cache_Data/f_000002"), b"").unwrap();
        let f = fs::File::options()
            .write(true)
            .open(profile.join("Cache/Cache_Data/f_000002"))
            .unwrap();
        f.set_len(257 * 1024 * 1024).unwrap();
        drop(f);
        super::prune_boot_check(&webview, "3.0.0");
        super::prune_on_exit(&webview, 1);
        assert!(!profile.join("Cache").exists(), "超阈超字节 → 让位");
        assert!(!profile.join("Code Cache").exists());
        assert!(profile.join("Cookies").exists(), "用户数据不得被清");
        // 让位出的 .old-* 目录在场（删除由下次启动的后台收编线程负责）
        let olds = fs::read_dir(&profile)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".old-"))
            .count();
        assert!(olds >= 1, "rename 让位目录须在场");
        assert_eq!(fs::read_to_string(&marker).unwrap(), "3.0.0");

        let _ = fs::remove_dir_all(&root);
    }
}
