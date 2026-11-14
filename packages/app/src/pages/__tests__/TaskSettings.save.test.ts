import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { nextTick } from "vue";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";
import TaskSettings from "../settings/TaskSettings.vue";
import type { ScheduledTaskView } from "../../types";

const mocks = vi.hoisted(() => ({ list: vi.fn(), runs: vi.fn(), preview: vi.fn(), update: vi.fn() }));
vi.mock("../../api/bridge", () => ({ bridge: { tasks: mocks } }));
vi.mock("vue-router", () => ({ useRouter: () => ({ push: vi.fn() }) }));
vi.mock("../../stores/agent", () => ({
  useAgentStore: () => ({ list: [{ id: "a-1", name: "测试 Agent" }], visibleAgents: [{ id: "a-1", name: "测试 Agent" }] }),
}));
vi.mock("../../stores/chat", () => ({ useChatStore: () => ({ conversations: [] }) }));
vi.mock("../../stores/project", () => ({ useProjectStore: () => ({}), TASK_SCOPE: "__scheduled_tasks__" }));

function task(overrides: Partial<ScheduledTaskView> = {}): ScheduledTaskView {
  return {
    id: "t-1", name: "原任务", agent_id: "a-1", schedule_kind: "daily", schedule_data: '{"time":"09:00"}',
    prompt: "原提示词", target_conv_id: null, miss_policy: "skip", deliver_to_conv_id: null,
    preauth: "none", enabled: 1, next_run: "2099-01-01 09:00:00", last_run_at: "2026-11-12 09:00:00",
    created_at: "2026-11-11 00:00:00", updated_at: "2026-11-12 00:00:00", last_run: null,
    ...overrides,
  };
}

let wrapper: VueWrapper | undefined;
async function mountAndExpand() {
  wrapper = mount(TaskSettings);
  await flushPromises();
  await taskCard().trigger("click");
  await flushPromises();
}
function taskCard() { return wrapper!.findAll(".profile-card")[1]; }
function saveButton() { return wrapper!.find(".expand-panel .row-actions .btn-primary"); }
function nameInput() { return wrapper!.find<HTMLInputElement>('.expand-panel input[placeholder="每日进度汇报"]'); }
function promptInput() { return wrapper!.find<HTMLTextAreaElement>(".expand-panel .prompt-area"); }
function kindSelect() { return wrapper!.find<HTMLSelectElement>(".expand-panel .kind-select"); }
function atInput() { return wrapper!.find<HTMLInputElement>('.expand-panel input[type="datetime-local"]'); }

beforeEach(() => {
  vi.useFakeTimers();
  vi.resetAllMocks();
  mocks.list.mockResolvedValue([task()]);
  mocks.runs.mockResolvedValue([]);
  mocks.preview.mockResolvedValue([]);
  mocks.update.mockResolvedValue(undefined);
});
afterEach(() => {
  wrapper?.unmount();
  wrapper = undefined;
  vi.clearAllTimers();
  vi.useRealTimers();
});

describe("定时任务保存失败保留原配置与草稿", () => {
  it("拒绝保存后显示错误并保留名称、提示词和调度草稿，修正后可以重试", async () => {
    const reason = "一次性任务时间已过期，请选择未来时间";
    mocks.update.mockRejectedValueOnce(new Error(reason));
    await mountAndExpand();
    await nameInput().setValue("待保存名称");
    await promptInput().setValue("待保存提示词");
    await kindSelect().setValue("once");
    await atInput().setValue("2000-01-01T09:30");
    await saveButton().trigger("click");
    await flushPromises();

    expect(wrapper!.find(".eb-inline").text()).toBe(`保存失败: ${reason}`);
    expect(taskCard().classes()).toContain("expanded");
    expect(taskCard().find(".card-name").text()).toBe("原任务");
    expect(nameInput().element.value).toBe("待保存名称");
    expect(promptInput().element.value).toBe("待保存提示词");
    expect(kindSelect().element.value).toBe("once");
    expect(atInput().element.value).toBe("2000-01-01T09:30");
    expect((saveButton().element as HTMLButtonElement).disabled).toBe(false);
    expect(mocks.list).toHaveBeenCalledTimes(1);
    expect(mocks.update).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({
      id: "t-1", name: "待保存名称", prompt: "待保存提示词", schedule_kind: "once",
      schedule_data: '{"at":"2000-01-01 09:30:00"}',
    }));

    await atInput().setValue("2099-01-01T09:30");
    mocks.list.mockResolvedValue([task({
      name: "待保存名称", prompt: "待保存提示词", schedule_kind: "once",
      schedule_data: '{"at":"2099-01-01 09:30:00"}', next_run: "2099-01-01 09:30:00",
    })]);
    await saveButton().trigger("click");
    await flushPromises();
    expect(mocks.update).toHaveBeenNthCalledWith(2, expect.objectContaining({
      name: "待保存名称", prompt: "待保存提示词", schedule_kind: "once",
      schedule_data: '{"at":"2099-01-01 09:30:00"}',
    }));
    expect(mocks.update.mock.calls[1][0]).not.toHaveProperty("last_run_at");
    expect(mocks.list).toHaveBeenCalledTimes(2);
    expect(wrapper!.find(".expand-panel").exists()).toBe(false);
    expect(wrapper!.find(".eb-inline").exists()).toBe(false);
    expect(taskCard().find(".card-name").text()).toBe("待保存名称");
  });

  it("启用过期任务被拒绝后仍显示停用，重新读取后也不会显示已启用", async () => {
    const persisted = task({
      enabled: 0, schedule_kind: "once", schedule_data: '{"at":"2000-01-01 09:00:00"}', next_run: null,
    });
    mocks.list.mockImplementation(async () => [{ ...persisted }]);
    mocks.update.mockRejectedValueOnce(new Error("一次性任务时间已过期，请修改时间后启用"));
    await mountAndExpand();
    const enableButton = wrapper!.findAll(".expand-panel .row-actions button").find((button) => button.text() === "启用")!;
    await enableButton.trigger("click");
    await flushPromises();
    expect(mocks.update).toHaveBeenCalledExactlyOnceWith({ id: "t-1", enabled: 1 });
    expect(wrapper!.find(".eb-detail").text()).toContain("一次性任务时间已过期");
    expect(taskCard().classes()).toContain("expanded");
    expect(taskCard().find(".next-run").text()).toBe("已停用");
    expect(wrapper!.findAll(".expand-panel .row-actions button").some((button) => button.text() === "启用")).toBe(true);
    expect(mocks.list).toHaveBeenCalledTimes(1);

    await wrapper!.find(".eb-banner .eb-retry").trigger("click");
    await flushPromises();
    expect(mocks.list).toHaveBeenCalledTimes(2);
    expect(taskCard().find(".next-run").text()).toBe("已停用");
    expect(persisted.enabled).toBe(0);
  });

  it("等待保存响应时立即锁定，快速重复点击只提交一次", async () => {
    let resolve!: () => void;
    mocks.update.mockReturnValueOnce(new Promise<void>((done) => { resolve = done; }));
    await mountAndExpand();
    await nameInput().setValue("保存中名称");
    const button = saveButton().element as HTMLButtonElement;
    button.click();
    button.click();
    expect(mocks.update).toHaveBeenCalledTimes(1);
    await nextTick();
    expect(saveButton().text()).toBe("保存中…");
    expect((saveButton().element as HTMLButtonElement).disabled).toBe(true);
    expect(taskCard().classes()).toContain("expanded");
    expect(nameInput().element.value).toBe("保存中名称");
    expect(mocks.list).toHaveBeenCalledTimes(1);

    resolve();
    await flushPromises();
    expect(mocks.update).toHaveBeenCalledTimes(1);
    expect(mocks.list).toHaveBeenCalledTimes(2);
    expect(wrapper!.find(".expand-panel").exists()).toBe(false);
  });
});
