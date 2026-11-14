import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";
import TaskSettings from "../settings/TaskSettings.vue";
import type { ScheduledTaskView, TaskRun } from "../../types";

const mocks = vi.hoisted(() => ({ list: vi.fn(), runs: vi.fn(), preview: vi.fn() }));
vi.mock("../../api/bridge", () => ({ bridge: { tasks: mocks } }));
vi.mock("vue-router", () => ({ useRouter: () => ({ push: vi.fn() }) }));
vi.mock("../../stores/agent", () => ({
  useAgentStore: () => ({ list: [{ id: "a-1", name: "测试 Agent" }], visibleAgents: [{ id: "a-1", name: "测试 Agent" }] }),
}));
vi.mock("../../stores/chat", () => ({ useChatStore: () => ({ conversations: [] }) }));
vi.mock("../../stores/project", () => ({ useProjectStore: () => ({}), TASK_SCOPE: "__scheduled_tasks__" }));

const task: ScheduledTaskView = {
  id: "t-1", name: "原任务", agent_id: "a-1", schedule_kind: "daily", schedule_data: '{"time":"09:00"}',
  prompt: "原提示词", target_conv_id: null, miss_policy: "skip", deliver_to_conv_id: null,
  preauth: "none", enabled: 1, next_run: "2099-01-01 09:00:00", last_run_at: null,
  created_at: "2026-11-11 00:00:00", updated_at: "2026-11-12 00:00:00", last_run: null,
};
const running: TaskRun = {
  id: "r-1", task_id: task.id, conv_id: null, status: "running", summary: null, error: null,
  started_at: "2026-11-13 09:00:00", finished_at: null,
};

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((ok, fail) => { resolve = ok; reject = fail; });
  return { promise, resolve, reject };
}

let wrapper: VueWrapper | undefined;
function nameInput() {
  return wrapper!.find<HTMLInputElement>('.expand-panel input[placeholder="每日进度汇报"]');
}
async function mountAndEdit() {
  wrapper = mount(TaskSettings, { attachTo: document.body });
  await flushPromises();
  await wrapper.findAll(".profile-card")[1].trigger("click");
  await flushPromises();
  await nameInput().setValue("尚未保存的名称");
  nameInput().element.focus();
  nameInput().element.setSelectionRange(2, 4);
  return nameInput().element;
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.resetAllMocks();
  mocks.list.mockResolvedValue([task]);
  mocks.runs.mockResolvedValue([running]);
  mocks.preview.mockResolvedValue([]);
});
afterEach(() => {
  wrapper?.unmount();
  wrapper = undefined;
  document.body.innerHTML = "";
  vi.clearAllTimers();
  vi.useRealTimers();
});

describe("定时任务刷新保留编辑子树", () => {
  it("首次请求等待显示骨架，完成后展示列表", async () => {
    const pending = deferred<ScheduledTaskView[]>();
    mocks.list.mockReturnValueOnce(pending.promise);
    wrapper = mount(TaskSettings);
    await flushPromises();
    expect(wrapper.find('[role="status"]').attributes("aria-label")).toBe("正在加载定时任务");
    expect(wrapper.find('[role="progressbar"]').exists()).toBe(false);
    pending.resolve([task]);
    await flushPromises();
    expect(wrapper.find('[role="status"]').exists()).toBe(false);
    expect(wrapper.text()).toContain("原任务");
  });

  it("运行记录轮询刷新时保留同一输入框、焦点、选择范围和草稿", async () => {
    const input = await mountAndEdit();
    const pending = deferred<ScheduledTaskView[]>();
    mocks.list.mockReturnValueOnce(pending.promise);
    await vi.advanceTimersByTimeAsync(5000);
    await flushPromises();
    expect(mocks.list).toHaveBeenCalledTimes(2);
    expect(wrapper!.find('[role="progressbar"]').exists()).toBe(true);
    expect(wrapper!.find('[role="status"]').exists()).toBe(false);
    expect(nameInput().element).toBe(input);
    expect(document.activeElement).toBe(input);
    expect([input.selectionStart, input.selectionEnd]).toEqual([2, 4]);

    pending.resolve([{ ...task, name: "服务端的新名称" }]);
    await flushPromises();
    expect(wrapper!.find('[role="progressbar"]').exists()).toBe(false);
    expect(nameInput().element).toBe(input);
    expect(input.value).toBe("尚未保存的名称");
    expect(document.activeElement).toBe(input);
    expect(wrapper!.findAll(".profile-card")[1].find(".card-name").text()).toBe("服务端的新名称");
  });

  it("刷新失败与重试期间也不卸载已展开的编辑表单", async () => {
    const input = await mountAndEdit();
    mocks.list.mockRejectedValueOnce(new Error("数据库暂时繁忙"));
    await vi.advanceTimersByTimeAsync(5000);
    await flushPromises();
    expect(wrapper!.find(".eb-banner").text()).toContain("数据库暂时繁忙");
    expect(nameInput().element).toBe(input);
    expect(input.value).toBe("尚未保存的名称");
    const retry = deferred<ScheduledTaskView[]>();
    mocks.list.mockReturnValueOnce(retry.promise);
    await wrapper!.find(".eb-retry").trigger("click");
    expect(wrapper!.find('[role="progressbar"]').exists()).toBe(true);
    expect(nameInput().element).toBe(input);
    retry.resolve([task]);
    await flushPromises();
    expect(nameInput().element).toBe(input);
    expect(input.value).toBe("尚未保存的名称");
  });
});
