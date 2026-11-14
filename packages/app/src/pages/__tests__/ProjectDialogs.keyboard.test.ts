import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";
import { defineComponent, h, KeepAlive, nextTick, ref, type Component } from "vue";
import { createPinia, setActivePinia } from "pinia";
import { invoke } from "@tauri-apps/api/core";
import ProjectList from "../ProjectList.vue";
import ProjectSettings from "../project/ProjectSettings.vue";
import { useProjectStore } from "../../stores/project";
import type { Project } from "../../types";

const router = vi.hoisted(() => ({ push: vi.fn() }));
vi.mock("vue-router", () => ({
  useRouter: () => router,
  useRoute: () => ({ params: { id: "active" } }),
}));

const mockInvoke = vi.mocked(invoke);
const mounted: VueWrapper[] = [];
const pendingMutations = new Map<string, Promise<void>>();
let showModal: ReturnType<typeof vi.spyOn>;
let closeDialog: ReturnType<typeof vi.spyOn>;

function project(id: string, archived: boolean): Project {
  return {
    id, name: id === "active" ? "活跃项目" : "归档项目", description: "", icon: "folder", sort_order: 0,
    workspace_path: null, theme_color: null, archived, agents: [],
    created_at: "2026-11-14 00:00:00", updated_at: "2026-11-14 00:00:00",
  };
}

function deferred() {
  let resolve!: () => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<void>((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

beforeEach(() => {
  setActivePinia(createPinia());
  pendingMutations.clear();
  router.push.mockReset();
  const projects = [project("active", false), project("archived", true)];
  useProjectStore().list = projects;
  useProjectStore().loaded = true;
  mockInvoke.mockReset();
  mockInvoke.mockImplementation((async (command: string) => {
    if (pendingMutations.has(command)) return pendingMutations.get(command);
    switch (command) {
      case "list_projects": return projects;
      case "list_agents":
      case "list_all_conversations": return [];
      case "get_project_context": return { available: true, dir: "D:/fixture", project_md: "", conventions_md: "" };
      default: return;
    }
  }) as never);
  showModal = vi.spyOn(HTMLDialogElement.prototype, "showModal");
  closeDialog = vi.spyOn(HTMLDialogElement.prototype, "close");
});

afterEach(() => {
  mounted.splice(0).forEach((wrapper) => wrapper.unmount());
  document.body.replaceChildren();
  showModal.mockRestore();
  closeDialog.mockRestore();
});

type DialogKind = "list-archive" | "list-delete" | "settings-archive";
const cases = [
  { kind: "list-archive", title: "项目列表归档", page: ProjectList },
  { kind: "list-delete", title: "项目列表永久删除", page: ProjectList },
  { kind: "settings-archive", title: "项目设置归档", page: ProjectSettings },
] satisfies { kind: DialogKind; title: string; page: Component }[];

async function mountPage(page: Component) {
  const wrapper = mount(page, { attachTo: document.body });
  mounted.push(wrapper);
  await flushPromises();
  return wrapper;
}

async function openDialog(wrapper: VueWrapper, kind: DialogKind) {
  if (kind === "list-delete" && !wrapper.find(".archive-list").exists()) {
    await wrapper.find(".archive-header").trigger("click");
  }
  const opener = kind === "list-archive"
    ? wrapper.find<HTMLButtonElement>('button[title="归档项目"]')
    : kind === "list-delete"
      ? wrapper.find<HTMLButtonElement>(".archive-btn.danger")
      : wrapper.find<HTMLButtonElement>(".danger-zone button");
  opener.element.focus();
  await opener.trigger("click");
  await flushPromises();
  return opener;
}

async function escape() {
  const event = new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true });
  (document.activeElement ?? window).dispatchEvent(event);
  await flushPromises();
  expect(event.defaultPrevented).toBe(true);
}

function mutations() {
  return mockInvoke.mock.calls.filter(([command]) => command === "archive_project" || command === "permanent_delete_project");
}

describe("项目危险确认的键盘接线", () => {
  it.each(cases)("$title 首焦点为取消，Esc 关闭不触发写入并归还焦点", async ({ kind, page }) => {
    const wrapper = await mountPage(page);
    const opener = await openDialog(wrapper, kind);
    const dialog = wrapper.find<HTMLDialogElement>("dialog");
    const cancel = dialog.findAll("button").find((button) => button.text() === "取消")!;
    expect(showModal).toHaveBeenCalledOnce();
    expect(dialog.element.open).toBe(true);
    expect(document.activeElement).toBe(cancel.element);
    expect(dialog.attributes("aria-label")).toContain(kind === "list-delete" ? "永久删除" : "归档");
    expect(mutations()).toHaveLength(0);

    await escape();
    expect(wrapper.find("dialog").exists()).toBe(false);
    expect(closeDialog).toHaveBeenCalledOnce();
    expect(document.activeElement).toBe(opener.element);
    expect(mutations()).toHaveLength(0);
    expect(router.push).not.toHaveBeenCalled();
  });

  it.each([
    { kind: "list-delete" as const, page: ProjectList, command: "permanent_delete_project", confirmation: "确认永久删除" },
    { kind: "settings-archive" as const, page: ProjectSettings, command: "archive_project", confirmation: "确认归档" },
  ])("$kind 等待写入时 Esc、原生 cancel、取消按钮和遮罩都不能关闭", async ({ kind, page, command, confirmation }) => {
    const pending = deferred();
    pendingMutations.set(command, pending.promise);
    const wrapper = await mountPage(page);
    await openDialog(wrapper, kind);
    const dialog = wrapper.find<HTMLDialogElement>("dialog");
    await dialog.findAll("button").find((button) => button.text() === confirmation)!.trigger("click");
    await flushPromises();
    const cancel = dialog.findAll("button").find((button) => button.text() === "取消")!;
    expect(cancel.attributes("disabled")).toBeDefined();
    expect(mutations()).toHaveLength(1);
    await escape();
    const nativeCancel = new Event("cancel", { cancelable: true });
    dialog.element.dispatchEvent(nativeCancel);
    (cancel.element as HTMLButtonElement).click();
    await dialog.trigger("click");
    await flushPromises();
    expect(nativeCancel.defaultPrevented).toBe(true);
    expect(dialog.element.open).toBe(true);
    expect(wrapper.find("dialog").exists()).toBe(true);
    expect(closeDialog).not.toHaveBeenCalled();
    expect(mutations()).toHaveLength(1);

    pending.reject(new Error("fixture mutation failure"));
    await flushPromises();
  });

  it.each(cases)("$title 随缓存页停用关闭，返回不会重新打开或提交", async ({ kind, page }) => {
    const visible = ref(true);
    const host = defineComponent({
      setup: () => () => h(KeepAlive, null, { default: () => visible.value ? h(page) : null }),
    });
    const wrapper = mount(host, { attachTo: document.body });
    mounted.push(wrapper);
    await flushPromises();
    await openDialog(wrapper, kind);
    const dialog = wrapper.find<HTMLDialogElement>("dialog").element;
    expect(dialog.open).toBe(true);
    visible.value = false;
    await nextTick();
    await flushPromises();
    expect(dialog.open).toBe(false);
    expect(document.querySelector("dialog[open]")).toBeNull();
    expect(closeDialog).toHaveBeenCalled();
    visible.value = true;
    await nextTick();
    await flushPromises();
    expect(wrapper.find("dialog").exists()).toBe(false);
    expect(mutations()).toHaveLength(0);
    expect(router.push).not.toHaveBeenCalled();
  });
});
