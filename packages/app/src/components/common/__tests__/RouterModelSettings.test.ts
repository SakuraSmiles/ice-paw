import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { defineComponent, ref } from "vue";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";
import RouterModelSettings from "../RouterModelSettings.vue";
import GroupedSelect from "../GroupedSelect.vue";
import { bridge } from "../../../api/bridge";
import type { ModelProfile, ProjectRouterConfig } from "../../../types";

const push = vi.fn();
vi.mock("vue-router", () => ({ useRouter: () => ({ push }) }));
const models: ModelProfile[] = ["one", "two"].map((id) => ({ id, alias: id === "one" ? "默认模型" : "项目模型",
  provider: "mock", model: id, has_api_key: true, sort_order: 0, created_at: "", updated_at: "" }));
const inherited: ProjectRouterConfig = { project_profile_id: null, global_profile_id: "one", effective_profile_id: "one", source: "global" };
const wrappers: VueWrapper[] = [];
function keep<T extends VueWrapper>(w: T): T { wrappers.push(w); return w; }
function choose(w: VueWrapper, id: string) { w.getComponent(GroupedSelect).vm.$emit("update:modelValue", id); }
function action(w: VueWrapper, text: string) { return w.findAll("button").find((b) => b.text() === text)!; }
function deferred<T>() { let resolve!: (value: T) => void; let reject!: (reason: Error) => void;
  const promise = new Promise<T>((ok, fail) => { resolve = ok; reject = fail; }); return { promise, resolve, reject }; }

beforeEach(() => {
  push.mockReset();
  vi.spyOn(bridge.modelProfiles, "list").mockResolvedValue(models);
  vi.spyOn(bridge.preferences, "get").mockResolvedValue({ router_model_profile_id: "one" });
  vi.spyOn(bridge.preferences, "set").mockResolvedValue();
  vi.spyOn(bridge.projects, "getRouterConfig").mockResolvedValue(inherited);
  vi.spyOn(bridge.projects, "setRouterModelProfile").mockImplementation(async (_pid, id) => ({ ...inherited,
    project_profile_id: id, effective_profile_id: id ?? "one", source: id ? "project" : "global" }));
});
afterEach(() => { wrappers.splice(0).forEach((w) => w.unmount()); vi.restoreAllMocks(); });

describe("Router model configuration", () => {
  it("shows inherited source, keeps selection as draft, cancel rolls back and save sends only the profile reference", async () => {
    const w = keep(mount(RouterModelSettings, { props: { projectId: "project" } }));
    await flushPromises();
    expect(w.get("input").attributes("aria-label")).toBe("项目 Router 模型配置");
    expect(w.text()).toContain("当前频道配置：默认模型 · 系统默认");
    expect(w.getComponent(GroupedSelect).props("modelValue")).toBe("");
    choose(w, "two");
    await flushPromises();
    expect(bridge.projects.setRouterModelProfile).not.toHaveBeenCalled();
    await action(w, "取消").trigger("click");
    expect(w.getComponent(GroupedSelect).props("modelValue")).toBe("");
    choose(w, "two");
    await flushPromises();
    await action(w, "保存").trigger("click");
    await flushPromises();
    expect(bridge.projects.setRouterModelProfile).toHaveBeenCalledExactlyOnceWith("project", "two");
    expect(w.text()).toContain("当前频道配置：项目模型 · 项目指定");
    expect(w.text()).toContain("已保存");
    expect(w.find(".router-actions").exists()).toBe(false);
  });

  it("preserves failed drafts and blocks duplicate save while IPC is pending", async () => {
    const pending = deferred<ProjectRouterConfig>();
    vi.mocked(bridge.projects.setRouterModelProfile).mockReturnValueOnce(pending.promise);
    const w = keep(mount(RouterModelSettings, { props: { projectId: "project" } }));
    await flushPromises();
    choose(w, "two");
    await flushPromises();
    const save = action(w, "保存");
    await save.trigger("click");
    await save.trigger("click");
    expect(bridge.projects.setRouterModelProfile).toHaveBeenCalledTimes(1);
    expect(w.text()).toContain("保存中…");
    pending.reject(new Error("模型配置不可用，请重新选择"));
    await flushPromises();
    expect(w.text()).toContain("Router 模型保存失败");
    expect(w.getComponent(GroupedSelect).props("modelValue")).toBe("two");
    expect(w.text()).toContain("当前频道配置：默认模型 · 系统默认");
    await action(w, "保存").trigger("click");
    await flushPromises();
    expect(bridge.projects.setRouterModelProfile).toHaveBeenCalledTimes(2);
    expect(w.text()).toContain("已保存");
  });

  it("global selection is explicit and clears with null, without writing project config", async () => {
    const w = keep(mount(RouterModelSettings));
    await flushPromises();
    expect(w.get("input").attributes("aria-label")).toBe("系统默认 Router 模型配置");
    choose(w, "");
    await flushPromises();
    expect(bridge.preferences.set).not.toHaveBeenCalled();
    await action(w, "保存").trigger("click");
    await flushPromises();
    expect(bridge.preferences.set).toHaveBeenCalledExactlyOnceWith("router_model_profile_id", null);
    expect(bridge.projects.setRouterModelProfile).not.toHaveBeenCalled();
  });

  it("retains a missing reference visibly and guides empty projects without forcing agent creation", async () => {
    vi.mocked(bridge.projects.getRouterConfig).mockResolvedValue({ project_profile_id: "gone", global_profile_id: null,
      effective_profile_id: null, source: "none" });
    vi.mocked(bridge.modelProfiles.list).mockResolvedValue([]);
    const w = keep(mount(RouterModelSettings, { props: { projectId: "empty" } }));
    await flushPromises();
    expect(w.getComponent(GroupedSelect).props("modelValue")).toBe("gone");
    expect(w.text()).toContain("引用的配置已删除");
    expect(w.text()).toContain("当前没有可用的 Router 模型");
    expect(w.text()).toContain("先到模型设置添加配置");
    await action(w, "管理 Agent").trigger("click");
    expect(push).toHaveBeenCalledWith("/settings/agents");
    choose(w, "");
    await flushPromises();
    await action(w, "保存").trigger("click");
    expect(bridge.projects.setRouterModelProfile).toHaveBeenCalledWith("empty", null);
  });

  it("read failures have a retry and never claim the model directory is empty", async () => {
    vi.mocked(bridge.modelProfiles.list).mockRejectedValueOnce(new Error("读取失败，请重试"));
    const w = keep(mount(RouterModelSettings));
    await flushPromises();
    expect(w.text()).toContain("Router 模型加载失败");
    expect(w.text()).not.toContain("还没有模型配置");
    expect(w.findComponent(GroupedSelect).exists()).toBe(false);
    await action(w, "重试").trigger("click");
    await flushPromises();
    expect(w.getComponent(GroupedSelect).props("modelValue")).toBe("one");
  });

  it("keeps unsaved selection when returning to a cached page and refreshes inherited source", async () => {
    const visible = ref(true);
    const Host = defineComponent({ components: { RouterModelSettings }, setup: () => ({ visible }),
      template: '<KeepAlive><RouterModelSettings v-if="visible" project-id="project" /></KeepAlive>' });
    const host = keep(mount(Host));
    await flushPromises();
    choose(host, "two");
    await flushPromises();
    visible.value = false;
    await flushPromises();
    vi.mocked(bridge.projects.getRouterConfig).mockResolvedValue({ ...inherited, source: "member" });
    visible.value = true;
    await flushPromises();
    expect(host.getComponent(GroupedSelect).props("modelValue")).toBe("two");
    expect(host.text()).toContain("当前频道配置：默认模型 · 可用成员");
    expect(bridge.projects.setRouterModelProfile).not.toHaveBeenCalled();
  });

  it("a save or read from an earlier project cannot overwrite the newly selected project", async () => {
    const pending = deferred<ProjectRouterConfig>();
    vi.mocked(bridge.projects.setRouterModelProfile).mockReturnValueOnce(pending.promise);
    const w = keep(mount(RouterModelSettings, { props: { projectId: "a" } }));
    await flushPromises();
    choose(w, "two");
    await flushPromises();
    await action(w, "保存").trigger("click");
    await w.setProps({ projectId: "b" });
    await flushPromises();
    pending.resolve({ ...inherited, project_profile_id: "two", source: "project" });
    await flushPromises();
    expect(w.getComponent(GroupedSelect).props("modelValue")).toBe("");
    expect(w.text()).not.toContain("已保存");
  });
});
