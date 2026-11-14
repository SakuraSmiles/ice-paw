import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";
import { open } from "@tauri-apps/plugin-dialog";
import AgentSettings from "../settings/AgentSettings.vue";
import AgentForm from "../../components/agent/AgentForm.vue";
import { useAgentStore } from "../../stores/agent";
import type { Agent, AgentConfigIssue, ModelProfile, ProviderInfo } from "../../types";

vi.mock("@tauri-apps/plugin-dialog", () => ({ open: vi.fn() }));
vi.mock("@tauri-apps/plugin-opener", () => ({ revealItemInDir: vi.fn() }));
vi.mock("vue-router", () => ({
  useRouter: () => ({ push: vi.fn(), replace: vi.fn() }),
  useRoute: () => ({ query: {} }),
}));
const mocks = vi.hoisted(() => ({
  list: vi.fn(), openPath: vi.fn(), update: vi.fn(), create: vi.fn(),
  setSystemPrompt: vi.fn(), setToolScopes: vi.fn(), setEnabledTools: vi.fn(),
}));

const providers: ProviderInfo[] = [{
  name: "openai", protocol: "openai", default_url: "https://api.openai.com/v1", alt_urls: [],
  label: "OpenAI", note: null, requires_key: true, requires_base_url: false,
  key_url: null, openai_url: "https://api.openai.com/v1", hidden: false, models: ["gpt-4o"],
}];
const profiles: ModelProfile[] = [{
  id: "mp-1", alias: "主模型", provider: "openai", model: "gpt-4o", base_url: null,
  sort_order: 0, created_at: "2026-11-13 00:00:00", updated_at: "2026-11-13 00:00:00", has_api_key: true,
}];
vi.mock("../../api/bridge", () => ({
  bridge: {
    agents: mocks,
    appInfo: { openPath: mocks.openPath },
    providers: { list: async () => providers },
    modelProfiles: { list: async () => profiles },
    preferences: { get: async () => ({}) },
    mcp: { listBuiltinTools: async () => [], list: async () => [] },
  },
}));

function agent(id: string, overrides: Partial<Agent> = {}): Agent {
  return {
    id, name: id === "bad" ? "待修复助手" : "正常助手", provider: "openai", model: "gpt-4o",
    system_prompt: "", base_url: null, temperature: 0.7, max_tokens: 16384, extra_params: {},
    sort_order: 0, cache_prompt: true, workspace_path: "D:/project-a", config_dir: `D:/config/${id}`,
    config_from_file: true, model_profile_id: "mp-1", has_api_key: true,
    created_at: "2026-11-13 00:00:00", updated_at: "2026-11-13 00:00:00", ...overrides,
  };
}
function issue(overrides: Partial<AgentConfigIssue> = {}): AgentConfigIssue {
  return {
    kind: "parse", path: "D:/actual-config/bad/agent.yaml", line: 4, column: 7,
    message: "配置格式无效，请检查 YAML 缩进。", ...overrides,
  };
}
function broken(value = issue()) { return agent("bad", { config_from_file: false, config_issue: value }); }

let wrapper: VueWrapper | undefined;
async function mountList() {
  wrapper = mount(AgentSettings, {
    global: { stubs: { EntityAvatar: true, ProviderIcon: true, KbDocumentList: true, teleport: true } },
  });
  await flushPromises();
}
function card(id: string) { return wrapper!.find(`[data-agent-card="${id}"]`); }
async function edit(id = "bad") { await card(id).trigger("click"); await flushPromises(); }
function form() { return wrapper!.findComponent(AgentForm); }
function nameInput() { return form().find<HTMLInputElement>(".identity-fields input.input"); }

beforeEach(() => {
  setActivePinia(createPinia());
  vi.clearAllMocks();
  mocks.list.mockReset().mockResolvedValue([agent("good"), broken()]);
  mocks.openPath.mockReset().mockResolvedValue(undefined);
  vi.mocked(open).mockResolvedValue("D:/draft-workspace");
});
afterEach(() => { wrapper?.unmount(); wrapper = undefined; });

describe("Agent 配置错误状态与只读修复入口", () => {
  it.each([
    { kind: "parse" as const, line: 4, column: 7, title: "配置解析失败" },
    { kind: "read" as const, line: null, column: null, title: "配置读取失败" },
  ])("$kind 错误只标记对应 Agent，显示原因、权威路径及可用位置", async ({ kind, line, column, title }) => {
    const configIssue = issue({ kind, line, column });
    mocks.list.mockResolvedValue([agent("good"), broken(configIssue)]);
    await mountList();
    expect(wrapper!.findAll("[data-agent-card]")).toHaveLength(2);
    expect(card("good").find(".card-tag-danger").exists()).toBe(false);
    expect(card("bad").find(".card-tag-danger").text()).toBe("配置不可用");
    await edit();
    expect(form().find(".config-issue-title").text()).toBe(title);
    expect(form().find(".config-issue").text()).toContain(configIssue.message);
    expect(form().find(".config-issue-path code").text()).toBe(configIssue.path);
    if (line !== null) expect(form().find(".config-issue-location").text()).toBe("位置：第 4 行，第 7 列");
    else expect(form().find(".config-issue-location").exists()).toBe(false);
    expect(form().find(".ws-badge").exists()).toBe(false);
    expect(form().text()).toContain("正在运行的回合不受影响");
    await form().find(".config-open-btn").trigger("click");
    await flushPromises();
    expect(mocks.openPath).toHaveBeenCalledExactlyOnceWith(configIssue.path);
    expect(card("bad").classes()).toContain("expanded");
    expect(mocks.update).not.toHaveBeenCalled();
  });

  it("重新加载只刷新配置状态，恢复后保留编辑实例、名称和工作区草稿", async () => {
    await mountList();
    await edit();
    const inputElement = nameInput().element;
    await nameInput().setValue("未保存名称");
    await form().find(".ws-btn[title='选择目录']").trigger("click");
    await flushPromises();
    let resolve!: (agents: Agent[]) => void;
    mocks.list.mockReturnValueOnce(new Promise<Agent[]>((done) => { resolve = done; }));
    await form().find(".config-reload-btn").trigger("click");
    expect(form().find(".config-reload-btn").text()).toBe("重新加载中…");
    expect(form().find(".config-reload-btn").attributes("disabled")).toBeDefined();
    resolve([agent("good"), agent("bad", { name: "已保存名称", workspace_path: "D:/backend-workspace", config_issue: null })]);
    await flushPromises();

    expect(nameInput().element).toBe(inputElement);
    expect(nameInput().element.value).toBe("未保存名称");
    expect(form().find<HTMLInputElement>(".workspace-input").element.value).toBe("D:/draft-workspace");
    expect(card("bad").classes()).toContain("expanded");
    expect(card("bad").find(".card-tag-danger").exists()).toBe(false);
    expect(form().find(".config-issue").exists()).toBe(false);
    expect(form().find(".ws-badge").text()).toBe("配置已加载");
    expect(form().emitted("saved")).toBeUndefined();
    for (const write of [mocks.update, mocks.create, mocks.setSystemPrompt, mocks.setToolScopes, mocks.setEnabledTools]) {
      expect(write).not.toHaveBeenCalled();
    }
  });

  it("修复不完整时保留错误并显示新行列，不覆盖草稿", async () => {
    await mountList();
    await edit();
    await nameInput().setValue("草稿名称");
    mocks.list.mockResolvedValueOnce([agent("good"), broken(issue({ line: 12, column: 2, message: "字段类型无效，请填写数字。" }))]);
    await form().find(".config-reload-btn").trigger("click");
    await flushPromises();
    expect(form().find(".config-issue-location").text()).toBe("位置：第 12 行，第 2 列");
    expect(form().find(".config-issue").text()).toContain("字段类型无效");
    expect(nameInput().element.value).toBe("草稿名称");
    expect(form().find(".ws-badge").exists()).toBe(false);
  });

  it("保存取得的新状态不会被此前慢重载的旧快照覆盖", async () => {
    await mountList();
    await edit();
    let resolveReload!: (agents: Agent[]) => void;
    mocks.list.mockReturnValueOnce(new Promise<Agent[]>((done) => { resolveReload = done; }));
    await form().find(".config-reload-btn").trigger("click");
    await nameInput().setValue("已修复名称");
    const saved = agent("bad", { name: "已修复名称", config_issue: null });
    mocks.update.mockResolvedValueOnce(saved);
    mocks.list.mockResolvedValue([agent("good"), saved]);
    await form().find(".btn-primary").trigger("click");
    await flushPromises();
    expect(mocks.update).toHaveBeenCalledWith(expect.objectContaining({ name: "已修复名称" }));
    expect(card("bad").find(".card-name").text()).toBe("已修复名称");
    expect(card("bad").find(".card-tag-danger").exists()).toBe(false);

    resolveReload([agent("good"), broken()]);
    await flushPromises();
    expect(card("bad").find(".card-name").text()).toBe("已修复名称");
    expect(card("bad").find(".card-tag-danger").exists()).toBe(false);
    expect(card("bad").classes()).not.toContain("expanded");
  });

  it("跨卡较新的重载优先，晚到的旧重载不回填旧状态", async () => {
    mocks.list.mockResolvedValue([agent("good", { config_issue: issue() }), broken()]);
    await mountList();
    await edit();
    let resolveOld!: (agents: Agent[]) => void;
    let resolveNew!: (agents: Agent[]) => void;
    mocks.list
      .mockReturnValueOnce(new Promise<Agent[]>((done) => { resolveOld = done; }))
      .mockReturnValueOnce(new Promise<Agent[]>((done) => { resolveNew = done; }));
    await form().find(".config-reload-btn").trigger("click");
    await edit("good");
    await form().find(".config-reload-btn").trigger("click");
    resolveNew([agent("good", { config_issue: null }), agent("bad", { config_issue: null })]);
    await flushPromises();
    resolveOld([agent("good", { config_issue: issue() }), broken()]);
    await flushPromises();
    expect(wrapper!.findAll(".card-tag-danger")).toHaveLength(0);
    expect(card("good").classes()).toContain("expanded");
  });

  it("其它入口更新列表后，旧重载不覆盖新列表", async () => {
    await mountList();
    await edit();
    let resolve!: (agents: Agent[]) => void;
    mocks.list.mockReturnValueOnce(new Promise<Agent[]>((done) => { resolve = done; }));
    await form().find(".config-reload-btn").trigger("click");
    useAgentStore().list = [agent("good"), agent("bad", { name: "其它入口的新名称", config_issue: null })];
    resolve([agent("good"), broken()]);
    await flushPromises();
    expect(card("bad").find(".card-name").text()).toBe("其它入口的新名称");
    expect(card("bad").find(".card-tag-danger").exists()).toBe(false);
  });

  it("重载请求失败保留原错误和草稿，显示原因并允许再次重载", async () => {
    await mountList();
    await edit();
    await nameInput().setValue("草稿名称");
    mocks.list.mockRejectedValueOnce(new Error("数据目录不可访问"));
    await form().find(".config-reload-btn").trigger("click");
    await flushPromises();
    expect(form().find(".field-hint.config-error").text()).toContain("数据目录不可访问");
    expect(form().find(".config-issue").exists()).toBe(true);
    expect(nameInput().element.value).toBe("草稿名称");
    expect(form().find(".config-reload-btn").attributes("disabled")).toBeUndefined();
    mocks.list.mockResolvedValueOnce([agent("good"), agent("bad", { config_issue: null })]);
    await form().find(".config-reload-btn").trigger("click");
    await flushPromises();
    expect(form().find(".field-hint.config-error").exists()).toBe(false);
    expect(form().find(".config-issue").exists()).toBe(false);
    expect(nameInput().element.value).toBe("草稿名称");
  });

  it("合法无文件 legacy 状态不显示配置错误", async () => {
    mocks.list.mockResolvedValue([agent("good", { config_from_file: false, config_issue: null })]);
    await mountList();
    expect(card("good").find(".card-tag-danger").exists()).toBe(false);
    await edit("good");
    expect(form().find(".config-issue").exists()).toBe(false);
    expect(form().find(".ws-badge").exists()).toBe(false);
    expect(form().text()).not.toContain("暂不能开始新回合");
  });
});
