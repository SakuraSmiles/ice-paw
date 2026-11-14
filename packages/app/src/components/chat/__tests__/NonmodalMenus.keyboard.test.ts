import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { defineComponent, h, nextTick, ref } from "vue";
import { mount, flushPromises, type VueWrapper } from "@vue/test-utils";
import MoreMenu from "../../common/MoreMenu.vue";
import ProjectSwitcher from "../ProjectSwitcher.vue";
import TaskQuickEntry from "../TaskQuickEntry.vue";
import { useEscapeStack } from "../../../composables/useEscapeStack";
import type { Project, RecentTaskRun } from "../../../types";

const mocks = vi.hoisted(() => ({ push: vi.fn(), list: vi.fn(), recentRuns: vi.fn() }));
vi.mock("vue-router", () => ({ useRouter: () => ({ push: mocks.push }) }));
vi.mock("../../../api/bridge", () => ({ bridge: { tasks: mocks } }));
vi.mock("@tauri-apps/plugin-notification", () => ({
  isPermissionGranted: async () => true, requestPermission: async () => "granted", sendNotification: vi.fn(),
}));

const wrappers: VueWrapper[] = [];
const extraElements: HTMLElement[] = [];
const items = [
  { label: "编辑", value: "edit" },
  { label: "删除", value: "delete", danger: true, confirmText: "确认删除？" },
];
const project: Project = {
  id: "p1", name: "项目一", description: "", icon: "folder", sort_order: 0, workspace_path: null,
  theme_color: null, archived: false, created_at: "", updated_at: "",
};
const run: RecentTaskRun = {
  run_id: "r1", task_id: "t1", task_name: "日报", status: "done", error: null, summary: "已完成",
  started_at: "2026-11-14 00:00:00", finished_at: "2026-11-14 00:01:00",
};
function mountMore() {
  const wrapper = mount(MoreMenu, { props: { items }, attachTo: document.body });
  wrappers.push(wrapper);
  return wrapper;
}
function mountProject(collapsed = false) {
  const wrapper = mount(ProjectSwitcher, {
    props: { projects: [project], currentProjectName: project.name, scopeProjectId: project.id, collapsed },
    attachTo: document.body,
  });
  wrappers.push(wrapper);
  return wrapper;
}
async function mountTask() {
  const wrapper = mount(TaskQuickEntry, { attachTo: document.body });
  wrappers.push(wrapper);
  await flushPromises();
  return wrapper;
}
function outsideButton() {
  const button = document.createElement("button");
  button.textContent = "outside";
  document.body.append(button);
  extraElements.push(button);
  return button;
}
async function escape() {
  window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
  await nextTick();
}
beforeEach(() => {
  vi.clearAllMocks();
  mocks.list.mockResolvedValue([]);
  mocks.recentRuns.mockResolvedValue([run]);
});
afterEach(() => {
  wrappers.splice(0).forEach((wrapper) => wrapper.unmount());
  extraElements.splice(0).forEach((element) => element.remove());
  vi.useRealTimers();
});

describe("MoreMenu keyboard access", () => {
  it("opens on ArrowDown, moves with arrows/Home/End, and lets Tab leave", async () => {
    const wrapper = mountMore();
    const trigger = wrapper.find<HTMLButtonElement>(".more-btn");
    trigger.element.focus();
    await trigger.trigger("keydown", { key: "ArrowDown" });
    const buttons = wrapper.findAll<HTMLButtonElement>(".more-item");
    expect(document.activeElement).toBe(buttons[0].element);
    expect(trigger.attributes("aria-expanded")).toBe("true");
    await buttons[0].trigger("keydown", { key: "End" });
    expect(document.activeElement).toBe(buttons[1].element);
    await buttons[1].trigger("keydown", { key: "ArrowDown" });
    expect(document.activeElement).toBe(buttons[0].element);
    await buttons[0].trigger("keydown", { key: "ArrowUp" });
    expect(document.activeElement).toBe(buttons[1].element);
    await buttons[1].trigger("keydown", { key: "Home" });
    expect(document.activeElement).toBe(buttons[0].element);
    const tab = new KeyboardEvent("keydown", { key: "Tab", bubbles: true, cancelable: true });
    buttons[0].element.dispatchEvent(tab);
    expect(tab.defaultPrevented).toBe(false);
    const outside = outsideButton();
    outside.focus();
    await nextTick();
    expect(wrapper.find(".more-menu").exists()).toBe(false);
    expect(document.activeElement).toBe(outside);
  });

  it("requires two activations to delete and Escape first cancels the armed confirmation", async () => {
    const wrapper = mountMore();
    const trigger = wrapper.find<HTMLButtonElement>(".more-btn");
    await trigger.trigger("keydown", { key: "ArrowUp" });
    expect(document.activeElement).toBe(wrapper.findAll(".more-item")[1].element);
    // 原生按钮的 Enter/Space 产生 click；组件不另加 keydown 激活以免执行两次。
    (document.activeElement as HTMLButtonElement).click();
    await nextTick();
    expect(wrapper.emitted("select")).toBeUndefined();
    expect(document.activeElement).toBe(wrapper.find(".confirm-yes").element);
    await escape();
    expect(wrapper.find(".confirm-row").exists()).toBe(false);
    expect(wrapper.find(".more-menu").exists()).toBe(true);
    expect(document.activeElement).toBe(wrapper.findAll(".more-item")[1].element);
    await escape();
    expect(wrapper.find(".more-menu").exists()).toBe(false);
    expect(document.activeElement).toBe(trigger.element);
    await trigger.trigger("keydown", { key: "ArrowUp" });
    (document.activeElement as HTMLButtonElement).click();
    await nextTick();
    (document.activeElement as HTMLButtonElement).click();
    await nextTick();
    expect(wrapper.emitted("select")).toEqual([["delete"]]);
  });

  it("disarms confirmation on focus departure and does not reclaim outside click focus", async () => {
    const wrapper = mountMore();
    await wrapper.find(".more-btn").trigger("keydown", { key: "ArrowUp" });
    (document.activeElement as HTMLButtonElement).click();
    await nextTick();
    wrapper.find<HTMLButtonElement>(".more-item").element.focus();
    await nextTick();
    expect(wrapper.find(".confirm-row").exists()).toBe(false);
    const outside = outsideButton();
    outside.focus();
    outside.click();
    await nextTick();
    expect(document.activeElement).toBe(outside);
    expect(wrapper.find(".more-menu").exists()).toBe(false);
  });

  it("lets only the active top Escape layer close", async () => {
    const wrapper = mountMore();
    await wrapper.find(".more-btn").trigger("click");
    const topOpen = ref(true);
    const topClose = vi.fn(() => { topOpen.value = false; });
    const top = mount(defineComponent({ setup() { useEscapeStack(topClose, () => topOpen.value); return () => h("div"); } }));
    wrappers.push(top);
    await escape();
    expect(topClose).toHaveBeenCalledOnce();
    expect(wrapper.find(".more-menu").exists()).toBe(true);
    await escape();
    expect(wrapper.find(".more-menu").exists()).toBe(false);
  });
});

describe("ProjectSwitcher keyboard access", () => {
  it("focuses the current project on opening and supports End/Home/Escape", async () => {
    const wrapper = mountProject();
    const trigger = wrapper.find<HTMLButtonElement>('[title="切换项目空间"]');
    trigger.element.focus();
    await trigger.trigger("click");
    expect(document.activeElement).toBe(wrapper.find(".switcher-item.active").element);
    await wrapper.find(".switcher-menu").trigger("keydown", { key: "Home" });
    expect(document.activeElement).toBe(wrapper.findAll(".switcher-item")[0].element);
    await wrapper.find(".switcher-menu").trigger("keydown", { key: "End" });
    expect(document.activeElement).toBe(wrapper.findAll(".switcher-item")[2].element);
    await escape();
    expect(wrapper.find(".switcher-menu").attributes("inert")).toBeDefined();
    expect(document.activeElement).toBe(trigger.element);
  });

  it("Escape cancels nested creation first, then closes the menu and restores its trigger", async () => {
    const wrapper = mountProject(true);
    const trigger = wrapper.find<HTMLButtonElement>(".switcher-rail-btn");
    await trigger.trigger("keydown", { key: "ArrowDown" });
    const create = wrapper.find<HTMLButtonElement>('.menu-action-btn[title="快速新建项目"]');
    expect(document.activeElement).toBe(create.element);
    create.element.click();
    await nextTick();
    const input = wrapper.find<HTMLInputElement>(".create-input");
    expect(document.activeElement).toBe(input.element);
    const home = new KeyboardEvent("keydown", { key: "Home", bubbles: true, cancelable: true });
    input.element.dispatchEvent(home);
    expect(home.defaultPrevented).toBe(false);
    await input.setValue("draft");
    await escape();
    expect(wrapper.find(".create-input").exists()).toBe(false);
    expect(wrapper.find(".switcher-menu").classes()).toContain("open");
    expect(document.activeElement).toBe(create.element);
    await escape();
    expect(wrapper.find(".switcher-menu").classes()).not.toContain("open");
    expect(document.activeElement).toBe(trigger.element);
    expect(wrapper.emitted("create")).toBeUndefined();
  });

  it("returns from inline creation to its create button and does not trap Tab", async () => {
    const wrapper = mountProject();
    await wrapper.find('[title="快速新建项目"]').trigger("click");
    expect(document.activeElement).toBe(wrapper.find(".create-input").element);
    await escape();
    expect(document.activeElement).toBe(wrapper.find('[title="快速新建项目"]').element);
    await wrapper.find('[title="切换项目空间"]').trigger("keydown", { key: "ArrowDown" });
    const outside = outsideButton();
    const tab = new KeyboardEvent("keydown", { key: "Tab", bubbles: true, cancelable: true });
    document.activeElement!.dispatchEvent(tab);
    expect(tab.defaultPrevented).toBe(false);
    outside.focus();
    await nextTick();
    expect(wrapper.find(".switcher-menu").classes()).not.toContain("open");
    expect(document.activeElement).toBe(outside);
  });

  it("retains inline creation and its draft when Tab or a pointer moves outside", async () => {
    const wrapper = mountProject();
    await wrapper.find('[title="快速新建项目"]').trigger("click");
    const input = wrapper.find<HTMLInputElement>(".create-input");
    await input.setValue("未保存的项目名");
    const outside = outsideButton();
    const tab = new KeyboardEvent("keydown", { key: "Tab", bubbles: true, cancelable: true });
    input.element.dispatchEvent(tab);
    expect(tab.defaultPrevented).toBe(false);
    outside.focus();
    await nextTick();
    expect(wrapper.find<HTMLInputElement>(".create-input").element.value).toBe("未保存的项目名");
    expect(document.activeElement).toBe(outside);
    input.element.focus();
    outside.focus();
    outside.click();
    await nextTick();
    expect(wrapper.find<HTMLInputElement>(".create-input").element.value).toBe("未保存的项目名");
    expect(document.activeElement).toBe(outside);
    expect(wrapper.emitted("create")).toBeUndefined();
    await escape();
    expect(wrapper.find(".create-input").exists()).toBe(false);
    expect(document.activeElement).toBe(wrapper.find('[title="快速新建项目"]').element);
  });
});

describe("TaskQuickEntry keyboard access", () => {
  it("shows recent records on focus, supports arrow entry, and Escape closes without reopening", async () => {
    const wrapper = await mountTask();
    const trigger = wrapper.find<HTMLButtonElement>(".entry-line");
    expect(wrapper.find(".entry-pop").attributes("inert")).toBeDefined();
    trigger.element.focus();
    await nextTick();
    expect(wrapper.find(".entry-pop").classes()).toContain("open");
    await trigger.trigger("keydown", { key: "ArrowDown" });
    expect(document.activeElement).toBe(wrapper.find(".pop-row").element);
    await wrapper.find(".pop-row").trigger("keydown", { key: "End" });
    expect(document.activeElement).toBe(wrapper.find(".pop-manage").element);
    await escape();
    expect(wrapper.find(".entry-pop").classes()).not.toContain("open");
    expect(wrapper.find(".entry-pop").attributes("inert")).toBeDefined();
    expect(document.activeElement).toBe(trigger.element);
    expect(mocks.push).not.toHaveBeenCalled();
  });

  it("lets Tab leave and keeps the existing click shortcut to task settings", async () => {
    const wrapper = await mountTask();
    const trigger = wrapper.find<HTMLButtonElement>(".entry-line");
    trigger.element.focus();
    await nextTick();
    const tab = new KeyboardEvent("keydown", { key: "Tab", bubbles: true, cancelable: true });
    trigger.element.dispatchEvent(tab);
    expect(tab.defaultPrevented).toBe(false);
    const outside = outsideButton();
    outside.focus();
    await nextTick();
    expect(wrapper.find(".entry-pop").classes()).not.toContain("open");
    expect(document.activeElement).toBe(outside);
    await trigger.trigger("click");
    expect(mocks.push).toHaveBeenCalledExactlyOnceWith("/settings/tasks");
  });

  it("retains pointer hover and does not steal focus from an outside click", async () => {
    const wrapper = await mountTask();
    await wrapper.find(".task-entry").trigger("mouseenter");
    expect(wrapper.find(".entry-pop").classes()).toContain("open");
    await wrapper.find(".task-entry").trigger("mouseleave");
    expect(wrapper.find(".entry-pop").classes()).not.toContain("open");
    await wrapper.find(".task-entry").trigger("mouseenter");
    const outside = outsideButton();
    outside.focus();
    outside.click();
    await nextTick();
    expect(wrapper.find(".entry-pop").classes()).not.toContain("open");
    expect(document.activeElement).toBe(outside);
  });

  it("keeps the panel interactive while the pointer crosses into its floating descendants", async () => {
    const wrapper = await mountTask();
    const entry = wrapper.find(".task-entry");
    await entry.trigger("mouseenter");
    const record = wrapper.find(".pop-row");
    // 浮层与透明桥同属入口后代；穿过入口边缘进入它们不算离开整个入口。
    await entry.trigger("mouseleave", { relatedTarget: record.element });
    expect(wrapper.find(".entry-pop").classes()).toContain("open");
    expect(wrapper.find(".entry-pop").attributes("inert")).toBeUndefined();
    await record.trigger("click");
    expect(mocks.push).toHaveBeenCalledExactlyOnceWith("/settings/tasks");
    expect(wrapper.find(".entry-pop").classes()).not.toContain("open");
  });

  it("stops consuming Escape when polling removes the last task record", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    const wrapper = await mountTask();
    wrapper.find<HTMLButtonElement>(".entry-line").element.focus();
    await nextTick();
    expect(wrapper.find(".entry-pop").classes()).toContain("open");
    mocks.recentRuns.mockResolvedValue([]);
    await vi.advanceTimersByTimeAsync(30_000);
    await flushPromises();
    expect(wrapper.find(".task-entry").exists()).toBe(false);
    const event = new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true });
    window.dispatchEvent(event);
    expect(event.defaultPrevented).toBe(false);
  });
});
