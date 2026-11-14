import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { mount, flushPromises, type VueWrapper } from "@vue/test-utils";
import { defineComponent, h, KeepAlive, nextTick, ref, type Component } from "vue";
import { createPinia } from "pinia";
import draggable from "vuedraggable";
import { invoke } from "@tauri-apps/api/core";
import GeneralSettings from "../settings/GeneralSettings.vue";
import ModelSettings from "../settings/ModelSettings.vue";
import LogSettings from "../settings/LogSettings.vue";
import Combobox from "../../components/common/Combobox.vue";
import { loadModelProfiles } from "../../composables/useModelProfiles";
import { loadProviders } from "../../composables/useProviders";
import type { ModelProfile, UserPreferences } from "../../types";

const mockInvoke = vi.mocked(invoke);
const mounted: VueWrapper[] = [];

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

function profile(id: string): ModelProfile {
  return {
    id, alias: id, provider: "ollama", model: "fixture", base_url: "http://localhost:11434/v1",
    sort_order: 0, created_at: "2026-01-01 00:00:00", updated_at: "2026-01-01 00:00:00",
    has_api_key: true, last_health: null, last_health_detail: null, last_health_at: null,
  };
}

let prefs: UserPreferences;
let profiles: ModelProfile[];
let nextPrefs: Promise<UserPreferences> | null;
let nextProfiles: Promise<ModelProfile[]> | null;
let nextLogs: Promise<string[]> | null;

beforeEach(async () => {
  prefs = { default_workspace_path: "D:/fixture", vision_profile_ids: ["p1"] };
  profiles = [profile("p1"), profile("p2")];
  nextPrefs = null;
  nextProfiles = null;
  nextLogs = null;
  mockInvoke.mockReset();
  mockInvoke.mockImplementation((async (command: string, args?: Record<string, unknown>) => {
    switch (command) {
      case "get_preferences": {
        const pending = nextPrefs;
        nextPrefs = null;
        return pending ?? { ...prefs };
      }
      case "list_model_profiles": {
        const pending = nextProfiles;
        nextProfiles = null;
        return pending ?? profiles.map((entry) => ({ ...entry }));
      }
      case "list_providers": return [{
        name: "ollama", label: "Ollama", protocol: "openai", models: ["fixture"],
        requires_key: false, requires_base_url: true, default_url: "", alt_urls: [], hidden: false,
        note: null, key_url: null, openai_url: null,
      }];
      case "list_agents": return [];
      case "get_data_dir": return "D:/fixture/data";
      case "set_preference": return undefined;
      case "update_model_profile": {
        const input = args!.input as Partial<ModelProfile> & { id: string };
        const found = profiles.find((entry) => entry.id === input.id)!;
        Object.assign(found, input);
        return { ...found };
      }
      case "create_model_profile": {
        const created = { ...profile("created"), ...(args!.input as Partial<ModelProfile>) };
        profiles.push(created);
        return created;
      }
      case "get_logs": {
        const pending = nextLogs;
        nextLogs = null;
        return pending ?? ["initial log"];
      }
      default: return undefined;
    }
  }) as never);
  await Promise.all([loadProviders(true), loadModelProfiles(true)]);
  mockInvoke.mockClear();
});

afterEach(() => {
  mounted.splice(0).forEach((wrapper) => wrapper.unmount());
});

async function cachedPage(page: Component) {
  const visible = ref(true);
  // eslint-disable-next-line vue/one-component-per-file -- 缓存往返测试需要占位页与宿主两个组件。
  const other = defineComponent({ render: () => h("div", "other page") });
  // eslint-disable-next-line vue/one-component-per-file -- 测试宿主用于触发真实 KeepAlive 生命周期。
  const host = defineComponent({
    setup: () => () => h(KeepAlive, null, { default: () => h(visible.value ? page : other) }),
  });
  const wrapper = mount(host, { global: { plugins: [createPinia()] } });
  mounted.push(wrapper);
  await flushPromises();
  return {
    wrapper,
    async show(value: boolean) {
      visible.value = value;
      await nextTick();
      await flushPromises();
    },
  };
}

describe("settings cached refresh", () => {
  it.each([
    ["general", GeneralSettings],
    ["models", ModelSettings],
  ] as const)("%s first activation does not duplicate its mounted preference request", async (_, page) => {
    const { wrapper } = await cachedPage(page);
    expect(mockInvoke.mock.calls.filter(([command]) => command === "get_preferences")).toHaveLength(1);
    expect(wrapper.find('[role="progressbar"]').exists()).toBe(false);
  });

  it("general keeps existing content and a newer immediate save when an older refresh resolves", async () => {
    const { wrapper, show } = await cachedPage(GeneralSettings);
    await show(false);
    const refresh = deferred<UserPreferences>();
    nextPrefs = refresh.promise;
    await show(true);
    expect(wrapper.find('[role="progressbar"]').exists()).toBe(true);
    expect(wrapper.findAll(".ds-section")).toHaveLength(4);
    expect(wrapper.find(".loading-state").exists()).toBe(false);

    wrapper.findAllComponents(Combobox)[0].vm.$emit("update:modelValue", "p2");
    await flushPromises();
    expect(mockInvoke).toHaveBeenCalledWith("set_preference", {
      key: "vision_profile_ids", value: '["p2"]',
    });
    refresh.resolve({ ...prefs, vision_profile_ids: ["p1"] });
    await flushPromises();

    expect(wrapper.findAllComponents(Combobox)[0].props("modelValue")).toBe("p2");
    expect(wrapper.find('[role="progressbar"]').exists()).toBe(false);
  });

  it("general does not replace the chain while its reorder gesture is active", async () => {
    const { wrapper, show } = await cachedPage(GeneralSettings);
    await show(false);
    const refresh = deferred<UserPreferences>();
    nextPrefs = refresh.promise;
    await show(true);
    wrapper.findComponent(draggable).vm.$emit("start");
    refresh.resolve({ ...prefs, vision_profile_ids: ["p2"] });
    await flushPromises();
    expect(wrapper.findAllComponents(Combobox)[0].props("modelValue")).toBe("p1");
    wrapper.findComponent(draggable).vm.$emit("end");
    await flushPromises();
  });

  it("model refresh merges new profiles while preserving a missing editing row and its draft", async () => {
    const { wrapper, show } = await cachedPage(ModelSettings);
    await show(false);
    const refresh = deferred<ModelProfile[]>();
    nextProfiles = refresh.promise;
    await show(true);
    expect(wrapper.find('[role="progressbar"]').exists()).toBe(true);
    const card = wrapper.findAll(".profile-card").filter((row) => !row.classes().includes("new-card"))[0];
    await card.trigger("click");
    await card.findAll('input[type="text"]')[0].setValue("Unsaved draft");

    refresh.resolve([profile("new profile")]);
    await flushPromises();

    expect((card.findAll('input[type="text"]')[0].element as HTMLInputElement).value).toBe("Unsaved draft");
    expect(wrapper.findAll(".profile-card")).toHaveLength(3);
    expect(wrapper.text()).toContain("new profile");
    expect(wrapper.find('[role="progressbar"]').exists()).toBe(false);
  });

  it("model activation does not invalidate the reload following a successful creation", async () => {
    const { wrapper, show } = await cachedPage(ModelSettings);
    const createCard = wrapper.find(".new-card");
    await createCard.trigger("click");
    const fields = createCard.findAll('input[type="text"]');
    await fields[0].setValue("Created while leaving");
    await fields[fields.length - 1].setValue("http://localhost:11434/v1");
    const reload = deferred<ModelProfile[]>();
    nextProfiles = reload.promise;
    await createCard.findAll("button").find((button) => button.text() === "创建")!.trigger("click");
    await flushPromises();
    expect(mockInvoke.mock.calls.some(([command]) => command === "create_model_profile")).toBe(true);
    const requests = mockInvoke.mock.calls.filter(([command]) => command === "list_model_profiles").length;
    await show(false);
    await show(true);
    expect(mockInvoke.mock.calls.filter(([command]) => command === "list_model_profiles")).toHaveLength(requests);
    reload.resolve(profiles.map((entry) => ({ ...entry })));
    await flushPromises();

    expect(wrapper.text()).toContain("Created while leaving");
    expect(wrapper.findAll(".profile-card")).toHaveLength(4);
  });

  it("model refresh cannot replace a save that completed after the read began", async () => {
    const { wrapper, show } = await cachedPage(ModelSettings);
    await show(false);
    const stale = profiles.map((entry) => ({ ...entry }));
    const refresh = deferred<ModelProfile[]>();
    nextProfiles = refresh.promise;
    await show(true);
    const card = wrapper.findAll(".profile-card").filter((row) => !row.classes().includes("new-card"))[0];
    await card.trigger("click");
    await card.findAll('input[type="text"]')[0].setValue("Saved later");
    await card.findAll("button").find((button) => button.text() === "保存")!.trigger("click");
    await flushPromises();
    refresh.resolve(stale);
    await flushPromises();

    expect(card.find(".card-name").text()).toBe("Saved later");
    expect(card.find("input").exists()).toBe(false);
    expect(wrapper.find('[role="progressbar"]').exists()).toBe(false);
  });

  it("logs refresh on cached activation, keeping prior logs visible if the refresh fails", async () => {
    const { wrapper, show } = await cachedPage(LogSettings);
    expect(mockInvoke.mock.calls.filter(([command]) => command === "get_logs")).toHaveLength(1);
    await show(false);
    const refresh = deferred<string[]>();
    nextLogs = refresh.promise;
    await show(true);
    expect(wrapper.find('[role="progressbar"]').exists()).toBe(true);
    expect(wrapper.find(".log-body").text()).toContain("initial log");
    refresh.reject(new Error("read failed"));
    await flushPromises();

    expect(wrapper.find(".log-body").text()).toContain("initial log");
    expect(wrapper.text()).toContain("读取日志失败");
    expect(wrapper.find('[role="progressbar"]').exists()).toBe(false);
  });

  it("logs ignore a response from a previous activation after the newer refresh completed", async () => {
    const { wrapper, show } = await cachedPage(LogSettings);
    await show(false);
    const older = deferred<string[]>();
    nextLogs = older.promise;
    await show(true);
    await show(false);
    const newer = deferred<string[]>();
    nextLogs = newer.promise;
    await show(true);
    newer.resolve(["newest log"]);
    await flushPromises();
    older.resolve(["stale log"]);
    await flushPromises();

    expect(wrapper.find(".log-body").text()).toContain("newest log");
    expect(wrapper.find(".log-body").text()).not.toContain("stale log");
    expect(wrapper.find('[role="progressbar"]').exists()).toBe(false);
  });
});
