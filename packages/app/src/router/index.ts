// 路由配置
//
// 使用 HTML5 History 模式（Tauri 内嵌 WebView 支持 history 模式）

import { createRouter, createWebHistory } from "vue-router";
import type { RouteRecordRaw } from "vue-router";
import SettingsLayout from "../pages/settings/SettingsLayout.vue";
import { settingsPage } from "./settingsPage";

// 路由表
const routes: RouteRecordRaw[] = [
  {
    path: "/",
    component: () => import("../components/layout/AppLayout.vue"),
    children: [
      {
        path: "",
        name: "Home",
        component: () => import("../pages/ChatPage.vue"),
      },
      {
        path: "projects",
        name: "Projects",
        component: () => import("../pages/ProjectList.vue"),
        meta: { title: "项目" },
      },
      {
        // 项目详情（MA-2）：概览·任务台账 / 项目轨迹 / 设置 三 tab
        path: "projects/:id",
        component: () => import("../pages/project/ProjectDetailLayout.vue"),
        children: [
          {
            path: "",
            redirect: { name: "ProjectOverviewTab" },
          },
          {
            path: "overview",
            name: "ProjectOverviewTab",
            component: () => import("../pages/project/ProjectOverview.vue"),
            meta: { title: "项目概览" },
          },
          {
            path: "timeline",
            name: "ProjectTimelineTab",
            component: () => import("../pages/project/ProjectTimelineTab.vue"),
            meta: { title: "项目轨迹" },
          },
          {
            path: "settings",
            name: "ProjectSettingsTab",
            component: () => import("../pages/project/ProjectSettings.vue"),
            meta: { title: "项目设置" },
          },
        ],
      },
      {
        path: "settings",
        component: SettingsLayout,
        children: [
          {
            path: "",
            redirect: { name: "SettingsGeneral" },
          },
          {
            path: "general",
            name: "SettingsGeneral",
            component: settingsPage("general", "通用设置", () => import("../pages/settings/GeneralSettings.vue")),
            meta: { title: "通用设置" },
          },
          {
            // 模型配置（ModelProfile Phase 1）：实体列表 + 视觉/语义检索引用
            path: "models",
            name: "SettingsModels",
            component: settingsPage("models", "模型", () => import("../pages/settings/ModelSettings.vue")),
            meta: { title: "模型" },
          },
          {
            path: "agents",
            name: "SettingsAgents",
            component: settingsPage("agents", "智能体", () => import("../pages/settings/AgentSettings.vue")),
            meta: { title: "智能体" },
          },
          {
            path: "mcp",
            name: "SettingsMcp",
            component: settingsPage("mcp", "工具集", () => import("../pages/settings/McpSettings.vue")),
            meta: { title: "工具集" },
          },
          {
            path: "kb",
            name: "SettingsKb",
            component: settingsPage("kb", "知识库", () => import("../pages/settings/KbSettings.vue")),
            meta: { title: "全局知识库" },
          },
          {
            // 定时任务（0.9.3）：到点自动跑一个完整 agent 回合——列表/表单/执行日志
            path: "tasks",
            name: "SettingsTasks",
            component: settingsPage("tasks", "定时任务", () => import("../pages/settings/TaskSettings.vue")),
            meta: { title: "定时任务" },
          },
          {
            path: "logs",
            name: "SettingsLogs",
            component: settingsPage("logs", "运行日志", () => import("../pages/settings/LogSettings.vue")),
            meta: { title: "运行日志" },
          },
          {
            path: "about",
            name: "SettingsAbout",
            component: settingsPage("about", "关于", () => import("../pages/settings/AboutSettings.vue")),
            meta: { title: "关于" },
          },
        ],
      },
    ],
  },
  // 批次④ 步骤 2：屏幕共享工具窗（顶层路由，不走 AppLayout——无侧栏/无会话
  // 语境；窗口由 Rust 侧随通道开/关建/毁，见 harness/mcp/screen/hud.rs）
  {
    path: "/screen-hud",
    name: "ScreenHud",
    component: () => import("../pages/screen/ScreenHud.vue"),
  },
  {
    path: "/screen-frame",
    name: "ScreenFrame",
    component: () => import("../pages/screen/ScreenFrame.vue"),
  },
  // 通配兜底
  {
    path: "/:pathMatch(.*)*",
    redirect: "/",
  },
];

// 创建 router 实例
const router = createRouter({
  history: createWebHistory(),
  routes,
});

// 全局后置钩子：更新页面标题
router.afterEach((to) => {
  const title = (to.meta?.title as string | undefined) ?? "IcePaw";
  document.title = `${title} | IcePaw`;
});

export default router;
