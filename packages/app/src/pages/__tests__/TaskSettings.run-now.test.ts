import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { nextTick } from "vue";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";
import TaskSettings from "../settings/TaskSettings.vue";
import type { ScheduledTaskView } from "../../types";

const mocks = vi.hoisted(() => ({ list: vi.fn(), runs: vi.fn(), preview: vi.fn(), runNow: vi.fn() }));
vi.mock("../../api/bridge", () => ({ bridge: { tasks: mocks } }));
vi.mock("vue-router", () => ({ useRouter: () => ({ push: vi.fn() }) }));
vi.mock("../../stores/agent", () => ({ useAgentStore: () => ({ list: [], visibleAgents: [] }) }));
vi.mock("../../stores/chat", () => ({ useChatStore: () => ({ conversations: [] }) }));
vi.mock("../../stores/project", () => ({ useProjectStore: () => ({}), TASK_SCOPE: "__scheduled_tasks__" }));

function task(id: string): ScheduledTaskView {
  return {
    id, name: `任务 ${id}`, agent_id: "a-1", schedule_kind: "daily", schedule_data: '{"time":"09:00"}',
    prompt: "报告当前时间", target_conv_id: null, miss_policy: "skip", deliver_to_conv_id: null,
    preauth: "none", enabled: 1, next_run: null, last_run_at: null,
    created_at: "2026-11-13 00:00:00", updated_at: "2026-11-13 00:00:00", last_run: null,
  };
}

function deferred() {
  let resolve!: () => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<void>((ok, fail) => { resolve = ok; reject = fail; });
  return { promise, resolve, reject };
}

let wrapper: VueWrapper | undefined;
async function mountTasks() {
  wrapper = mount(TaskSettings);
  await flushPromises();
}
async function expand(id: string) {
  const card = wrapper!.findAll(".profile-card").find((item) => item.find(".card-name").text() === `任务 ${id}`)!;
  await card.trigger("click");
  await flushPromises();
}
function runButton() {
  return wrapper!.findAll(".expand-panel .row-actions button")
    .find((button) => ["立即运行", "发起中…", "已发起…"].includes(button.text()))!;
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.resetAllMocks();
  mocks.list.mockResolvedValue([task("t-1"), task("t-2")]);
  mocks.runs.mockResolvedValue([]);
  mocks.preview.mockResolvedValue([]);
  mocks.runNow.mockResolvedValue(undefined);
});
afterEach(() => {
  wrapper?.unmount();
  wrapper = undefined;
  vi.clearAllTimers();
  vi.useRealTimers();
});

describe("定时任务立即运行防重复提交", () => {
  it("IPC 未返回时同步锁定同一任务，快速重复点击只提交一次", async () => {
    const pending = deferred();
    mocks.runNow.mockReturnValueOnce(pending.promise);
    await mountTasks();
    await expand("t-1");
    const button = runButton().element as HTMLButtonElement;
    // 同一事件循环内连续点击，第二次发生时 DOM 的 disabled 尚未刷新。
    button.click();
    button.click();
    expect(mocks.runNow).toHaveBeenCalledExactlyOnceWith("t-1");
    await nextTick();
    expect(runButton().text()).toBe("发起中…");
    expect((runButton().element as HTMLButtonElement).disabled).toBe(true);
    await vi.advanceTimersByTimeAsync(5000);
    expect(runButton().text()).toBe("发起中…");

    pending.resolve();
    await flushPromises();
    expect(runButton().text()).toBe("已发起…");
    expect((runButton().element as HTMLButtonElement).disabled).toBe(true);
    await vi.advanceTimersByTimeAsync(4000);
    await flushPromises();
    expect(runButton().text()).toBe("立即运行");
    expect((runButton().element as HTMLButtonElement).disabled).toBe(false);
    expect(mocks.runNow).toHaveBeenCalledTimes(1);
  });

  it.each(["任务正在运行，请稍后重试", "创建任务会话失败"])("拒绝：%s，显示原因并立即恢复重试", async (reason) => {
    const pending = deferred();
    mocks.runNow.mockReturnValueOnce(pending.promise);
    await mountTasks();
    await expand("t-1");
    await runButton().trigger("click");
    pending.reject(new Error(reason));
    await flushPromises();
    expect(wrapper!.find(".eb-inline").text()).toBe(`发起失败: ${reason}`);
    expect(runButton().text()).toBe("立即运行");
    expect((runButton().element as HTMLButtonElement).disabled).toBe(false);

    await runButton().trigger("click");
    await flushPromises();
    expect(mocks.runNow).toHaveBeenCalledTimes(2);
    expect(wrapper!.find(".eb-inline").exists()).toBe(false);
    expect(runButton().text()).toBe("已发起…");
  });

  it("不同任务的提交中和短暂成功态相互独立", async () => {
    const first = deferred();
    const second = deferred();
    mocks.runNow.mockImplementation((id: string) => id === "t-1" ? first.promise : second.promise);
    await mountTasks();
    await expand("t-1");
    await runButton().trigger("click");
    await expand("t-2");
    expect(runButton().text()).toBe("立即运行");
    expect((runButton().element as HTMLButtonElement).disabled).toBe(false);
    await runButton().trigger("click");
    expect(mocks.runNow.mock.calls).toEqual([["t-1"], ["t-2"]]);

    first.resolve();
    await flushPromises();
    expect(runButton().text()).toBe("发起中…");
    await vi.advanceTimersByTimeAsync(1000);
    second.resolve();
    await flushPromises();
    expect(runButton().text()).toBe("已发起…");
    await vi.advanceTimersByTimeAsync(3000);
    await flushPromises();
    expect(runButton().text()).toBe("已发起…");
    await expand("t-1");
    expect(runButton().text()).toBe("立即运行");
    await expand("t-2");
    expect(runButton().text()).toBe("已发起…");
  });

  it.each([false, true])("卸载后不触发立即运行的延时刷新（IPC 已返回=%s）", async (accepted) => {
    const pending = deferred();
    mocks.runNow.mockReturnValueOnce(pending.promise);
    await mountTasks();
    await expand("t-1");
    await runButton().trigger("click");
    if (accepted) {
      pending.resolve();
      await flushPromises();
    }
    wrapper!.unmount();
    wrapper = undefined;
    pending.resolve();
    await flushPromises();
    await vi.advanceTimersByTimeAsync(15000);
    expect(mocks.list).toHaveBeenCalledTimes(1);
    expect(mocks.runs).toHaveBeenCalledExactlyOnceWith("t-1", 20);
  });
});
