import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";
import { defineComponent, h, ref } from "vue";
import { createPinia, setActivePinia } from "pinia";
import ModalOverlay from "../ModalOverlay.vue";
import AgentPicker from "../../chat/AgentPicker.vue";
import { useAgentStore } from "../../../stores/agent";
import type { Agent } from "../../../types";

const mounted: VueWrapper[] = [];
let showModal: ReturnType<typeof vi.spyOn>;
let closeDialog: ReturnType<typeof vi.spyOn>;

function agent(id: string): Agent {
  return {
    id, name: id, provider: "ollama", model: "fixture", system_prompt: "", base_url: null,
    temperature: 0.7, max_tokens: 4096, extra_params: {}, sort_order: 0, cache_prompt: true,
    has_api_key: false, created_at: "2026-11-14 00:00:00", updated_at: "2026-11-14 00:00:00",
  };
}

beforeEach(() => {
  setActivePinia(createPinia());
  // HappyDOM 原生 API 只维护 open；这里验证调用和业务焦点，不模拟浏览器 Tab trap。
  showModal = vi.spyOn(HTMLDialogElement.prototype, "showModal");
  closeDialog = vi.spyOn(HTMLDialogElement.prototype, "close");
});

afterEach(() => {
  mounted.splice(0).forEach((wrapper) => wrapper.unmount());
  document.body.replaceChildren();
  showModal.mockRestore();
  closeDialog.mockRestore();
});

async function escape() {
  const event = new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true });
  (document.activeElement ?? window).dispatchEvent(event);
  await flushPromises();
  expect(event.defaultPrevented).toBe(true);
}

function pickerHost() {
  const visible = ref(false);
  const selected = vi.fn();
  // eslint-disable-next-line vue/one-component-per-file -- 选择器与嵌套模态用独立宿主覆盖真实开关行为。
  const host = defineComponent({
    setup: () => () => h("div", [
      h("button", { class: "opener", onClick: () => { visible.value = true; } }, "选择助手"),
      visible.value ? h(AgentPicker, { onClose: () => { visible.value = false; }, onSelect: selected }) : null,
    ]),
  });
  const wrapper = mount(host, { attachTo: document.body });
  mounted.push(wrapper);
  return { wrapper, selected };
}

describe("原生模态与 Agent 选择器键盘接线", () => {
  it.each([
    { ids: ["a", "b"], focus: ".picker-item", description: "有候选时首项" },
    { ids: [], focus: ".picker-close", description: "空列表时关闭按钮" },
  ])("$description 获焦，Esc 关闭后归还触发按钮且不选择 Agent", async ({ ids, focus }) => {
    useAgentStore().list = ids.map(agent);
    const { wrapper, selected } = pickerHost();
    const opener = wrapper.find<HTMLButtonElement>(".opener");
    opener.element.focus();
    await opener.trigger("click");
    const dialog = wrapper.find<HTMLDialogElement>("dialog");
    expect(showModal).toHaveBeenCalledOnce();
    expect(dialog.element.open).toBe(true);
    expect(dialog.attributes("aria-label")).toBe("选择 Agent");
    expect(document.activeElement).toBe(wrapper.find(focus).element);
    expect(wrapper.find(".picker-close").attributes("aria-label")).toBe("关闭 Agent 选择");

    await escape();
    expect(wrapper.find("dialog").exists()).toBe(false);
    expect(closeDialog).toHaveBeenCalledOnce();
    expect(document.activeElement).toBe(opener.element);
    expect(selected).not.toHaveBeenCalled();
  });

  it("原生 cancel 事件沿业务关闭入口处理，并归还焦点", async () => {
    useAgentStore().list = [agent("a")];
    const { wrapper, selected } = pickerHost();
    const opener = wrapper.find<HTMLButtonElement>(".opener");
    opener.element.focus();
    await opener.trigger("click");
    const event = new Event("cancel", { cancelable: true });
    wrapper.find("dialog").element.dispatchEvent(event);
    await flushPromises();
    expect(event.defaultPrevented).toBe(true);
    expect(wrapper.find("dialog").exists()).toBe(false);
    expect(document.activeElement).toBe(opener.element);
    expect(selected).not.toHaveBeenCalled();
  });

  it("嵌套模态每次 Esc 只关闭最上层，焦点逐层归还", async () => {
    useAgentStore().list = [agent("a")];
    const outerVisible = ref(false);
    const innerVisible = ref(false);
    const outerClosed = vi.fn(() => { outerVisible.value = false; });
    const innerClosed = vi.fn(() => { innerVisible.value = false; });
    // eslint-disable-next-line vue/one-component-per-file -- 独立宿主验证两个真实模态的嵌套生命周期。
    const host = defineComponent({
      setup: () => () => h("div", [
        h("button", { class: "outer-opener", onClick: () => { outerVisible.value = true; } }, "打开外层"),
        outerVisible.value ? h(ModalOverlay, { label: "外层确认", onClose: outerClosed }, {
          default: () => [
            h("button", { class: "inner-opener", onClick: () => { innerVisible.value = true; } }, "选择 Agent"),
            innerVisible.value ? h(AgentPicker, { onClose: innerClosed }) : null,
          ],
        }) : null,
      ]),
    });
    const wrapper = mount(host, { attachTo: document.body });
    mounted.push(wrapper);
    const outerOpener = wrapper.find<HTMLButtonElement>(".outer-opener");
    outerOpener.element.focus();
    await outerOpener.trigger("click");
    const innerOpener = wrapper.find<HTMLButtonElement>(".inner-opener");
    expect(document.activeElement).toBe(innerOpener.element);
    await innerOpener.trigger("click");
    expect(wrapper.findAll("dialog")).toHaveLength(2);
    expect(showModal).toHaveBeenCalledTimes(2);
    expect(document.activeElement).toBe(wrapper.find(".picker-item").element);

    await escape();
    expect(innerClosed).toHaveBeenCalledOnce();
    expect(outerClosed).not.toHaveBeenCalled();
    expect(wrapper.findAll("dialog")).toHaveLength(1);
    expect(document.activeElement).toBe(innerOpener.element);
    await escape();
    expect(outerClosed).toHaveBeenCalledOnce();
    expect(wrapper.find("dialog").exists()).toBe(false);
    expect(document.activeElement).toBe(outerOpener.element);
  });
});
