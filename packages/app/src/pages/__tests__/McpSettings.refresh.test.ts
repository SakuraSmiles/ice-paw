import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { defineComponent, h, KeepAlive, nextTick, ref } from "vue";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";
import McpSettings from "../settings/McpSettings.vue";
import type { McpServerSnapshot } from "../../types";

const mocks = vi.hoisted(() => ({ list: vi.fn(), listBuiltinTools: vi.fn(), checkNodejs: vi.fn() }));
vi.mock("../../api/bridge", () => ({ bridge: { mcp: mocks } }));

function server(status: McpServerSnapshot["status"] = "starting"): McpServerSnapshot {
  return {
    id: "s-1", name: "测试工具服务", description: "", command: "node", args: [], env: {},
    enabled: true, trust_level: "untrusted", scope: "global", runtime_kind: "system", transport: "stdio",
    url: null, headers: {}, status, tool_count: null, tools: null, error: null,
    created_at: "2026-11-13 00:00:00", updated_at: "2026-11-13 00:00:00",
  };
}
function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((ok) => { resolve = ok; });
  return { promise, resolve };
}

let wrapper: VueWrapper | undefined;
const visible = ref(true);
async function mountCached() {
  const Host = defineComponent({
    setup: () => () => h(KeepAlive, null, { default: () => visible.value ? h(McpSettings) : h("div", "其他页面") }),
  });
  wrapper = mount(Host, { attachTo: document.body });
  await flushPromises();
}
function nameInput() {
  return wrapper!.find<HTMLInputElement>('.expand-panel input[placeholder="例如：文件系统工具集"]');
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.resetAllMocks();
  visible.value = true;
  mocks.list.mockResolvedValue([server()]);
  mocks.listBuiltinTools.mockResolvedValue([]);
  mocks.checkNodejs.mockResolvedValue(true);
});
afterEach(() => {
  wrapper?.unmount();
  wrapper = undefined;
  document.body.innerHTML = "";
  vi.clearAllTimers();
  vi.useRealTimers();
});

describe("工具集后台刷新与缓存生命周期", () => {
  it("首次请求迟到时不会在已离开的缓存页面启动轮询，返回后恢复轮询", async () => {
    const pending = deferred<McpServerSnapshot[]>();
    mocks.list.mockReturnValueOnce(pending.promise);
    await mountCached();
    expect(wrapper!.find('[role="status"]').attributes("aria-label")).toBe("正在加载工具集");
    visible.value = false;
    await nextTick();
    pending.resolve([server()]);
    await flushPromises();
    await vi.advanceTimersByTimeAsync(6000);
    expect(mocks.list).toHaveBeenCalledTimes(1);
    expect(mocks.checkNodejs).not.toHaveBeenCalled();

    visible.value = true;
    await nextTick();
    await vi.advanceTimersByTimeAsync(2000);
    await flushPromises();
    expect(mocks.list).toHaveBeenCalledTimes(2);
  });

  it("超过缓存刷新间隔的请求迟到也不会重新启动隐藏页轮询", async () => {
    mocks.list.mockResolvedValueOnce([server("running")]);
    await mountCached();
    visible.value = false;
    await nextTick();
    await vi.advanceTimersByTimeAsync(31_000);
    const pending = deferred<McpServerSnapshot[]>();
    mocks.list.mockReturnValueOnce(pending.promise);
    visible.value = true;
    await nextTick();
    expect(mocks.list).toHaveBeenCalledTimes(2);
    expect(wrapper!.find('[role="progressbar"]').exists()).toBe(true);
    visible.value = false;
    await nextTick();
    pending.resolve([server()]);
    await flushPromises();
    await vi.advanceTimersByTimeAsync(6000);
    expect(mocks.list).toHaveBeenCalledTimes(2);
  });

  it("轮询刷新保留真实 McpForm 实例、输入焦点及草稿，缓存往返仍保留", async () => {
    await mountCached();
    const card = wrapper!.findAll(".mcp-card").find((item) => item.find(".card-name").text() === "测试工具服务")!;
    await card.trigger("click");
    await nameInput().setValue("未保存的工具服务名称");
    const input = nameInput().element;
    input.focus();
    input.setSelectionRange(1, 3);
    const pending = deferred<McpServerSnapshot[]>();
    mocks.list.mockReturnValueOnce(pending.promise);
    await vi.advanceTimersByTimeAsync(2000);
    await flushPromises();
    expect(wrapper!.find('[role="progressbar"]').exists()).toBe(true);
    expect(wrapper!.find('[role="status"]').exists()).toBe(false);
    expect(nameInput().element).toBe(input);
    expect(document.activeElement).toBe(input);
    expect([input.selectionStart, input.selectionEnd]).toEqual([1, 3]);
    pending.resolve([{ ...server("running"), name: "服务端的新名称" }]);
    await flushPromises();
    expect(wrapper!.find('[role="progressbar"]').exists()).toBe(false);
    expect(nameInput().element).toBe(input);
    expect(input.value).toBe("未保存的工具服务名称");
    expect(document.activeElement).toBe(input);

    visible.value = false;
    await nextTick();
    visible.value = true;
    await nextTick();
    expect(nameInput().element).toBe(input);
    expect(input.value).toBe("未保存的工具服务名称");
    await vi.advanceTimersByTimeAsync(6000);
    expect(mocks.list).toHaveBeenCalledTimes(2);
  });
});
