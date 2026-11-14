import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { defineComponent, h, KeepAlive, nextTick, reactive, ref } from "vue";
import { mount, type VueWrapper } from "@vue/test-utils";
import ChatPage from "../ChatPage.vue";
import MarkdownRenderer from "../../components/chat/MarkdownRenderer.vue";
import { liveRenderFrozen } from "../../utils/liveFreeze";

const chat = reactive({ activeConvId: "c-1", openTrajectoryNext: false });
vi.mock("../../stores/chat", () => ({ useChatStore: () => chat }));
vi.mock("@tauri-apps/plugin-opener", () => ({ openUrl: vi.fn() }));

let wrapper: VueWrapper | undefined;
let hidden = false;
const showChat = ref(true);
const content = ref("初始内容");
let chatMounts = 0;
const OtherPage = { render: () => h("div", { class: "other-page" }, "设置页") };
const ChatMessages = defineComponent({
  setup() {
    chatMounts++;
    return () => h(MarkdownRenderer, { content: content.value, streaming: true });
  },
});

function mountChat() {
  wrapper = mount(() => h(KeepAlive, null, { default: () => showChat.value ? h(ChatPage) : h(OtherPage) }), {
    global: {
      stubs: {
        ChatHeader: true, ChatMessages, ChatInput: true, ChatWelcome: true,
        AuthRequestCard: true, AskUserCard: true, TaskPanel: true, TrajectoryView: true,
      },
    },
  });
}
async function visibility(value: boolean) {
  hidden = value;
  document.dispatchEvent(new Event("visibilitychange"));
  await nextTick();
}
async function switchPage(chatVisible: boolean) {
  showChat.value = chatVisible;
  await nextTick();
}

beforeEach(() => {
  hidden = false;
  showChat.value = true;
  content.value = "初始内容";
  chat.activeConvId = "c-1";
  chat.openTrajectoryNext = false;
  chatMounts = 0;
  liveRenderFrozen.value = false;
  vi.spyOn(document, "hidden", "get").mockImplementation(() => hidden);
});
afterEach(() => {
  wrapper?.unmount();
  wrapper = undefined;
  liveRenderFrozen.value = false;
  vi.restoreAllMocks();
});

describe("聊天页冻结原因独立于窗口可见性", () => {
  it("离开聊天后窗口隐藏再恢复仍冻结，回到缓存的聊天页才补渲最新内容", async () => {
    mountChat();
    const markdown = wrapper!.findComponent(MarkdownRenderer);
    expect(markdown.text()).toBe("初始内容");
    expect(liveRenderFrozen.value).toBe(false);
    await switchPage(false);
    expect(wrapper!.find(".other-page").exists()).toBe(true);
    expect(liveRenderFrozen.value).toBe(true);
    await visibility(true);
    await visibility(false);
    expect(liveRenderFrozen.value).toBe(true);
    content.value = "隐藏期间继续生成";
    chat.activeConvId = "c-2";
    await nextTick();
    expect(liveRenderFrozen.value).toBe(true);
    expect(markdown.text()).toBe("初始内容");

    await switchPage(true);
    expect(chatMounts).toBe(1);
    expect(liveRenderFrozen.value).toBe(false);
    expect(wrapper!.find(".markdown-body").text()).toBe("隐藏期间继续生成");
  });

  it("首次挂载在隐藏窗口中不渲染正文，可见后才解冻", async () => {
    hidden = true;
    mountChat();
    expect(liveRenderFrozen.value).toBe(true);
    expect(wrapper!.find(".markdown-body").text()).toBe("");
    await visibility(false);
    expect(liveRenderFrozen.value).toBe(false);
    expect(wrapper!.find(".markdown-body").text()).toBe("初始内容");
  });

  it("返回聊天时窗口仍隐藏，页面激活不会解除窗口冻结", async () => {
    mountChat();
    await switchPage(false);
    await visibility(true);
    await switchPage(true);
    expect(liveRenderFrozen.value).toBe(true);
    await visibility(false);
    expect(liveRenderFrozen.value).toBe(false);
  });

  it("轨迹标签在窗口恢复和页面重新激活后仍冻结，切回对话才解冻", async () => {
    mountChat();
    await wrapper!.find('[data-tab="trajectory"]').trigger("click");
    expect(liveRenderFrozen.value).toBe(true);
    await visibility(true);
    await visibility(false);
    expect(liveRenderFrozen.value).toBe(true);
    await switchPage(false);
    await switchPage(true);
    expect(wrapper!.find('[data-tab="trajectory"]').attributes("aria-selected")).toBe("true");
    expect(liveRenderFrozen.value).toBe(true);
    await wrapper!.find('[data-tab="chat"]').trigger("click");
    expect(liveRenderFrozen.value).toBe(false);
  });

  it("完整卸载后清除冻结状态与可见性监听", async () => {
    const remove = vi.spyOn(document, "removeEventListener");
    mountChat();
    await switchPage(false);
    expect(liveRenderFrozen.value).toBe(true);
    wrapper!.unmount();
    wrapper = undefined;
    expect(remove).toHaveBeenCalledWith("visibilitychange", expect.any(Function));
    expect(liveRenderFrozen.value).toBe(false);
    await visibility(true);
    expect(liveRenderFrozen.value).toBe(false);
  });
});
