import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { mount, flushPromises, type VueWrapper } from "@vue/test-utils";
import { defineComponent, h, KeepAlive, nextTick, ref } from "vue";
import { invoke } from "@tauri-apps/api/core";
import draggable from "vuedraggable";
import GeneralSettings from "../settings/GeneralSettings.vue";
import Combobox from "../../components/common/Combobox.vue";
import { loadModelProfiles } from "../../composables/useModelProfiles";
import { loadProviders } from "../../composables/useProviders";
import type { ModelProfile, UserPreferences } from "../../types";

type VisionResult = { latency_ms: number; sample: string };
function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

const mockInvoke = vi.mocked(invoke);
const testVision = vi.fn<(id: string) => Promise<VisionResult>>();
const mounted: VueWrapper[] = [];
let prefs: UserPreferences;
const profiles: ModelProfile[] = ["a", "b", "c"].map((id) => ({
  id, alias: `模型 ${id}`, provider: "ollama", model: id, base_url: "http://localhost:11434/v1",
  sort_order: 0, created_at: "2026-11-14 00:00:00", updated_at: "2026-11-14 00:00:00", has_api_key: false,
}));

beforeEach(async () => {
  prefs = { vision_profile_ids: ["a", "b"] };
  testVision.mockReset();
  testVision.mockImplementation(async (id) => ({ latency_ms: 10, sample: `结果 ${id}` }));
  mockInvoke.mockReset();
  mockInvoke.mockImplementation((async (command: string, args?: Record<string, unknown>) => {
    switch (command) {
      case "get_preferences": return { ...prefs };
      case "list_model_profiles": return profiles.map((profile) => ({ ...profile }));
      case "list_providers": return [];
      case "get_data_dir": return "D:/fixture/data";
      case "set_preference": {
        if (args?.key === "vision_profile_ids") prefs.vision_profile_ids = JSON.parse(args.value as string);
        return;
      }
      case "test_model_profile_vision": return testVision(args!.profileId as string);
      default: return;
    }
  }) as never);
  await Promise.all([loadModelProfiles(true), loadProviders(true)]);
});

afterEach(() => { mounted.splice(0).forEach((wrapper) => wrapper.unmount()); });

async function mountPage() {
  const wrapper = mount(GeneralSettings);
  mounted.push(wrapper);
  await flushPromises();
  return wrapper;
}

function row(wrapper: VueWrapper, id: string) {
  const entry = wrapper.findAll(".vision-entry").find((item) => item.findComponent(Combobox).props("modelValue") === id);
  expect(entry, `模型 ${id} 应在视觉链中`).toBeDefined();
  return entry!;
}

async function startTest(wrapper: VueWrapper, id: string) {
  await row(wrapper, id).find("button.btn").trigger("click");
  await flushPromises();
}

async function replace(wrapper: VueWrapper, from: string, to: string) {
  row(wrapper, from).findComponent(Combobox).vm.$emit("update:modelValue", to);
  await flushPromises();
}

async function remove(wrapper: VueWrapper, id: string) {
  await row(wrapper, id).find('button[title="移除此引用"]').trigger("click");
  await flushPromises();
}

async function append(wrapper: VueWrapper, id: string) {
  await wrapper.find(".vision-add-fallback").trigger("click");
  await replace(wrapper, "", id);
}

async function reorder(wrapper: VueWrapper, ids: string[]) {
  const chain = wrapper.findComponent(draggable);
  chain.vm.$emit("start");
  // 原生拖放由 Sortable 处理；使用真实 draggable 的 modelValue 事件验证链变更语义。
  chain.vm.$emit("update:modelValue", ids);
  chain.vm.$emit("end");
  await flushPromises();
}

async function cachedPage() {
  const visible = ref(true);
  const host = defineComponent({
    setup: () => () => h(KeepAlive, null, {
      default: () => visible.value ? h(GeneralSettings) : null,
    }),
  });
  const wrapper = mount(host);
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

describe("视觉模型测试结果按配置身份归属", () => {
  it("已完成的成功与失败反馈随模型调序，移除前一行不串到后一行", async () => {
    testVision.mockImplementation(async (id) => {
      if (id === "b") throw new Error("模型 b 不支持视觉");
      return { latency_ms: 12, sample: "模型 a 的成功结果" };
    });
    const wrapper = await mountPage();
    await startTest(wrapper, "a");
    await startTest(wrapper, "b");
    await reorder(wrapper, ["b", "a"]);
    expect(row(wrapper, "b").find(".test-fail-text").text()).toContain("模型 b 不支持视觉");
    expect(row(wrapper, "a").find(".test-ok-text").text()).toContain("模型 a 的成功结果");
    expect(mockInvoke).toHaveBeenCalledWith("set_preference", { key: "vision_profile_ids", value: '["b","a"]' });
    await remove(wrapper, "b");
    expect(row(wrapper, "a").find(".test-ok-text").text()).toContain("模型 a 的成功结果");
    expect(wrapper.find(".test-fail-text").exists()).toBe(false);
  });

  it("测试途中调序，迟到结果仍回到发起测试的模型", async () => {
    const pending = deferred<VisionResult>();
    testVision.mockReturnValueOnce(pending.promise);
    const wrapper = await mountPage();
    await startTest(wrapper, "a");
    await reorder(wrapper, ["b", "a"]);
    expect(row(wrapper, "a").find("button.btn").text()).toBe("测试中…");
    expect(row(wrapper, "b").find("button.btn").text()).toBe("测试");
    pending.resolve({ latency_ms: 25, sample: "原模型 a" });
    await flushPromises();
    expect(row(wrapper, "a").find(".test-ok-text").text()).toContain("原模型 a");
    expect(row(wrapper, "b").find(".test-result").exists()).toBe(false);
  });

  it("替换测试中的模型后，旧结果不出现在新模型或其它行上", async () => {
    const pending = deferred<VisionResult>();
    testVision.mockReturnValueOnce(pending.promise);
    const wrapper = await mountPage();
    await startTest(wrapper, "a");
    await replace(wrapper, "a", "c");
    pending.resolve({ latency_ms: 30, sample: "旧 a 结果" });
    await flushPromises();
    expect(wrapper.find(".test-result").exists()).toBe(false);
    expect(row(wrapper, "c").find("button.btn").attributes("disabled")).toBeUndefined();
    await startTest(wrapper, "c");
    expect(row(wrapper, "c").find(".test-ok-text").text()).toContain("结果 c");
  });

  it("移除已测试模型后重新添加，不恢复此前测试结果", async () => {
    const wrapper = await mountPage();
    await startTest(wrapper, "a");
    await remove(wrapper, "a");
    await append(wrapper, "a");
    expect(row(wrapper, "a").find(".test-result").exists()).toBe(false);
    expect(row(wrapper, "a").find("button.btn").text()).toBe("测试");
  });

  it.each(["resolve", "reject"] as const)("同 ID 移除后重测，旧请求 %s 不覆盖新结果", async (outcome) => {
    const older = deferred<VisionResult>();
    const newer = deferred<VisionResult>();
    testVision.mockReturnValueOnce(older.promise).mockReturnValueOnce(newer.promise);
    const wrapper = await mountPage();
    await startTest(wrapper, "a");
    await remove(wrapper, "a");
    await append(wrapper, "a");
    await startTest(wrapper, "a");
    newer.resolve({ latency_ms: 15, sample: "新的 a 结果" });
    await flushPromises();
    if (outcome === "resolve") older.resolve({ latency_ms: 99, sample: "旧的 a 结果" });
    else older.reject(new Error("旧的 a 错误"));
    await flushPromises();
    expect(testVision).toHaveBeenCalledTimes(2);
    expect(row(wrapper, "a").find(".test-ok-text").text()).toContain("新的 a 结果");
    expect(wrapper.text()).not.toContain("旧的 a");
    expect(row(wrapper, "b").find(".test-result").exists()).toBe(false);
  });

  it("缓存页离开后收到的结果失效，返回时可重新测试", async () => {
    const pending = deferred<VisionResult>();
    testVision.mockReturnValueOnce(pending.promise);
    const { wrapper, show } = await cachedPage();
    await startTest(wrapper, "a");
    await show(false);
    pending.resolve({ latency_ms: 99, sample: "隐藏页旧结果" });
    await flushPromises();
    await show(true);
    expect(row(wrapper, "a").find(".test-result").exists()).toBe(false);
    expect(row(wrapper, "a").find("button.btn").attributes("disabled")).toBeUndefined();
    await startTest(wrapper, "a");
    expect(row(wrapper, "a").find(".test-ok-text").text()).toContain("结果 a");
  });

  it("缓存返回后同模型的新测试不被离开前仍在途的请求覆盖", async () => {
    const pending = deferred<VisionResult>();
    testVision.mockReturnValueOnce(pending.promise);
    const { wrapper, show } = await cachedPage();
    await startTest(wrapper, "a");
    await show(false);
    await show(true);
    await startTest(wrapper, "a");
    pending.reject(new Error("离开前的旧错误"));
    await flushPromises();
    expect(row(wrapper, "a").find(".test-ok-text").text()).toContain("结果 a");
    expect(wrapper.text()).not.toContain("离开前的旧错误");
  });
});
