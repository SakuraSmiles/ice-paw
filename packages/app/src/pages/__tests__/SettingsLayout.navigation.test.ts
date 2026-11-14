import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { defineComponent, h, onActivated, onDeactivated, ref, type Component } from "vue";
import { createMemoryHistory, createRouter, type Router } from "vue-router";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";
import { invoke } from "@tauri-apps/api/core";
import SettingsLayout from "../settings/SettingsLayout.vue";
import { settingsPage } from "../../router/settingsPage";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn().mockResolvedValue(undefined) }));

type Key = "general" | "models" | "agents";
type PageModule = { default: Component };
const keys: Key[] = ["general", "models", "agents"];
const loaders = {
  general: vi.fn<() => Promise<PageModule>>(),
  models: vi.fn<() => Promise<PageModule>>(),
  agents: vi.fn<() => Promise<PageModule>>(),
};
const mounts: Record<Key, number> = { general: 0, models: 0, agents: 0 };
const activations: Record<Key, number> = { general: 0, models: 0, agents: 0 };
const deactivations: Record<Key, number> = { general: 0, models: 0, agents: 0 };
const modules = {} as Record<Key, PageModule>;

function page(key: Key) {
  return defineComponent({
    name: `TestSettings_${key}`,
    setup() {
      const instance = ++mounts[key];
      const draft = ref(`${key} 初始内容`);
      onActivated(() => { activations[key]++; });
      onDeactivated(() => { deactivations[key]++; });
      return () => h("section", { class: `loaded-${key}`, "data-instance": instance }, [
        h("input", {
          class: "page-draft", value: draft.value,
          onInput: (event: Event) => { draft.value = (event.target as HTMLInputElement).value; },
        }),
      ]);
    },
  });
}
function deferred() {
  let resolve!: (value: PageModule) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<PageModule>((ok, fail) => { resolve = ok; reject = fail; });
  return { promise, resolve, reject };
}

let wrapper: VueWrapper | undefined;
let router: Router;
async function mountSettings(initial = "/settings/general") {
  // 外层模拟 AppLayout 的路由级 KeepAlive；内层直接使用真实 SettingsLayout。
  const shell = { template: '<router-view v-slot="{ Component }"><Transition mode="out-in"><KeepAlive><component :is="Component" /></KeepAlive></Transition></router-view>' };
  router = createRouter({
    history: createMemoryHistory(),
    routes: [{
      path: "/", component: shell,
      children: [
        { path: "", name: "Home", component: { template: '<div class="chat-placeholder">聊天</div>' } },
        {
          path: "settings", component: SettingsLayout,
          children: keys.map((key) => ({
            path: key,
            name: `Settings${key[0].toUpperCase()}${key.slice(1)}`,
            component: settingsPage(key, key, loaders[key]),
          })),
        },
      ],
    }],
  });
  router.onError(() => { /* 导航失败由真实布局反馈；测试不重复输出路由警告。 */ });
  await router.push(initial);
  await router.isReady();
  wrapper = mount({ template: "<router-view />" }, { global: { plugins: [router] } });
  await flushPromises();
}
function menu(key: Key) { return wrapper!.find(`[data-nav-key="${key}"]`); }
async function select(key: Key) {
  await menu(key).trigger("click");
  await flushPromises();
}
function draft() { return wrapper!.find<HTMLInputElement>(".page-draft"); }

beforeEach(() => {
  vi.useFakeTimers();
  vi.resetAllMocks();
  vi.mocked(invoke).mockResolvedValue(undefined);
  for (const key of keys) {
    mounts[key] = 0;
    activations[key] = 0;
    deactivations[key] = 0;
    modules[key] = { default: page(key) };
    loaders[key].mockResolvedValue(modules[key]);
  }
});
afterEach(async () => {
  wrapper?.unmount();
  wrapper = undefined;
  await flushPromises();
  vi.clearAllTimers();
  vi.useRealTimers();
});

describe("设置导航与异步内容独立", () => {
  it("异步内容首次挂载收到一次 activated，缓存切走和返回各触发一次对应生命周期", async () => {
    const pending = deferred();
    loaders.general.mockReturnValueOnce(pending.promise);
    await mountSettings();
    expect(mounts.general).toBe(0);
    expect(activations.general).toBe(0);
    pending.resolve(modules.general);
    await flushPromises();
    expect(mounts.general).toBe(1);
    expect(activations.general).toBe(1);
    expect(deactivations.general).toBe(0);

    await select("models");
    expect(deactivations.general).toBe(1);
    expect(activations.models).toBe(1);
    await select("general");
    expect(mounts.general).toBe(1);
    expect(activations.general).toBe(2);
    expect(deactivations.general).toBe(1);
    expect(deactivations.models).toBe(1);

    await router.push("/");
    await flushPromises();
    expect(deactivations.general).toBe(2);
    await router.push("/settings/general");
    await flushPromises();
    expect(activations.general).toBe(3);
    expect(mounts.general).toBe(1);
  });

  it("首次内容未加载也能立即切页，迟到模块只缓存且不挂载隐藏表单", async () => {
    const pending = deferred();
    loaders.general.mockReturnValueOnce(pending.promise);
    await mountSettings();
    expect(router.currentRoute.value.path).toBe("/settings/general");
    expect(wrapper!.find(".settings-page-skeleton").exists()).toBe(true);
    await select("models");
    expect(router.currentRoute.value.path).toBe("/settings/models");
    expect(menu("models").attributes("aria-current")).toBe("page");
    expect(wrapper!.find(".loaded-models").exists()).toBe(true);
    pending.resolve(modules.general);
    await flushPromises();
    expect(router.currentRoute.value.path).toBe("/settings/models");
    expect(mounts.general).toBe(0);
    expect(wrapper!.find(".loaded-general").exists()).toBe(false);
    await select("general");
    expect(mounts.general).toBe(1);
    expect(loaders.general).toHaveBeenCalledTimes(1);
    expect(wrapper!.find(".loaded-general").exists()).toBe(true);
  });

  it("模块失败在内容区重试，不锁菜单；返回失败页后重试成功", async () => {
    loaders.models.mockRejectedValueOnce(new Error("网络模块失败 private-api-key"));
    await mountSettings();
    await select("models");
    expect(router.currentRoute.value.path).toBe("/settings/models");
    expect(wrapper!.find(".eb-title").text()).toBe("页面未能加载");
    expect(wrapper!.find(".settings-content").classes()).not.toContain("is-faded");
    await select("agents");
    expect(wrapper!.find(".loaded-agents").exists()).toBe(true);
    await select("models");
    expect(loaders.models).toHaveBeenCalledTimes(1);
    await wrapper!.find(".eb-retry").trigger("click");
    await flushPromises();
    expect(loaders.models).toHaveBeenCalledTimes(2);
    expect(wrapper!.find(".loaded-models").exists()).toBe(true);
    expect(wrapper!.find(".eb-banner").exists()).toBe(false);
    await select("general");
    expect(wrapper!.find(".loaded-general").exists()).toBe(true);
  });

  it("同一事件循环快速 A/B/A 点击由最后的 A 决定，迟到 B 不覆盖", async () => {
    const a = deferred();
    const b = deferred();
    loaders.models.mockReturnValueOnce(a.promise);
    loaders.agents.mockReturnValueOnce(b.promise);
    await mountSettings();
    (menu("models").element as HTMLButtonElement).click();
    (menu("agents").element as HTMLButtonElement).click();
    (menu("models").element as HTMLButtonElement).click();
    await flushPromises();
    expect(router.currentRoute.value.path).toBe("/settings/models");
    expect(menu("models").classes()).toContain("active");
    expect(menu("agents").classes()).not.toContain("active");
    b.resolve(modules.agents);
    a.resolve(modules.models);
    await flushPromises();
    expect(router.currentRoute.value.path).toBe("/settings/models");
    expect(wrapper!.find(".loaded-models").exists()).toBe(true);
    expect(wrapper!.find(".loaded-agents").exists()).toBe(false);
    expect(mounts.agents).toBe(0);
  });

  it("切回当前菜单可以取消同一事件循环中尚未提交的其他导航", async () => {
    await mountSettings();
    (menu("models").element as HTMLButtonElement).click();
    (menu("general").element as HTMLButtonElement).click();
    await flushPromises();
    expect(router.currentRoute.value.path).toBe("/settings/general");
    expect(menu("general").attributes("aria-current")).toBe("page");
    expect(wrapper!.find(".loaded-general").exists()).toBe(true);
    expect(mounts.models).toBe(0);
  });

  it("离开设置后旧加载完成不拉回页面，也不首次挂载隐藏内容", async () => {
    const pending = deferred();
    loaders.models.mockReturnValueOnce(pending.promise);
    await mountSettings();
    await select("models");
    await router.push("/");
    await flushPromises();
    pending.resolve(modules.models);
    await flushPromises();
    await vi.advanceTimersByTimeAsync(10000);
    expect(router.currentRoute.value.path).toBe("/");
    expect(wrapper!.find(".chat-placeholder").exists()).toBe(true);
    expect(mounts.models).toBe(0);
    await router.push("/settings/models");
    await flushPromises();
    expect(wrapper!.find(".loaded-models").exists()).toBe(true);
    expect(loaders.models).toHaveBeenCalledTimes(1);
    expect(mounts.models).toBe(1);
  });

  it("query 变化、切设置分类和离开设置后返回都复用草稿实例", async () => {
    await mountSettings();
    await draft().setValue("尚未保存的草稿");
    await router.push("/settings/general?edit=private-agent-id");
    await flushPromises();
    expect(draft().element.value).toBe("尚未保存的草稿");
    expect(mounts.general).toBe(1);
    await select("models");
    await select("general");
    expect(draft().element.value).toBe("尚未保存的草稿");
    await router.push("/");
    await flushPromises();
    await router.push("/settings/general");
    await flushPromises();
    expect(draft().element.value).toBe("尚未保存的草稿");
    expect(mounts.general).toBe(1);
    expect(loaders.general).toHaveBeenCalledTimes(1);
  });

  it("五秒慢提示不终止请求且不阻塞切换，返回后仍使用已完成模块", async () => {
    const pending = deferred();
    loaders.models.mockReturnValueOnce(pending.promise);
    await mountSettings();
    await select("models");
    await vi.advanceTimersByTimeAsync(4999);
    expect(wrapper!.find(".load-hint").exists()).toBe(false);
    await vi.advanceTimersByTimeAsync(1);
    expect(wrapper!.find(".load-hint").text()).toContain("可以继续切换其他设置");
    expect(wrapper!.find(".eb-banner").exists()).toBe(false);
    await select("agents");
    expect(router.currentRoute.value.path).toBe("/settings/agents");
    pending.resolve(modules.models);
    await flushPromises();
    expect(mounts.models).toBe(0);
    await select("models");
    expect(wrapper!.find(".loaded-models").exists()).toBe(true);
    expect(loaders.models).toHaveBeenCalledTimes(1);
  });

  it("导航拒绝保留当前页面并允许后续选择，日志不包含 query 或错误原文", async () => {
    await mountSettings("/settings/general?key=private-query-key");
    router.beforeEach((to) => {
      if (to.path === "/settings/models") throw new Error("private-route-error-api-key");
    });
    await select("models");
    expect(router.currentRoute.value.path).toBe("/settings/general");
    expect(menu("general").classes()).toContain("active");
    expect(wrapper!.find(".loaded-general").exists()).toBe(true);
    expect(wrapper!.find(".eb-title").text()).toBe("页面未能切换");
    loaders.agents.mockRejectedValueOnce(new Error("private-module-error-api-key"));
    await select("agents");
    expect(router.currentRoute.value.path).toBe("/settings/agents");
    expect(wrapper!.find(".eb-title").text()).toBe("页面未能加载");

    const calls = vi.mocked(invoke).mock.calls;
    expect(calls.length).toBeGreaterThanOrEqual(3);
    for (const [command, payload] of calls) {
      expect(command).toBe("report_ui_navigation");
      expect(payload).toEqual({ input: {
        page: expect.stringMatching(/^settings(?:_(general|models|agents))?$/),
        phase: expect.stringMatching(/^(load|route)$/),
        outcome: expect.stringMatching(/^(loaded|failed|slow)$/),
        duration_ms: expect.any(Number),
      } });
    }
    expect(JSON.stringify(calls)).not.toContain("private-");
    expect(wrapper!.text()).not.toContain("private-");
  });
});
