import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { mount, flushPromises, type VueWrapper } from "@vue/test-utils";
import { ref } from "vue";
import { invoke } from "@tauri-apps/api/core";
import ChatInput from "../ChatInput.vue";
import ChatMessages from "../ChatMessages.vue";
import { useChatStore } from "../../../stores/chat";
import { useAgentStore } from "../../../stores/agent";
import { useProjectStore } from "../../../stores/project";
import type { Agent, ContentBlock } from "../../../types";

const push = vi.hoisted(() => vi.fn());
vi.mock("vue-router", () => ({ useRouter: () => ({ push }) }));
vi.mock("../../../composables/useScrollFollow", () => ({
  useScrollFollow: () => ({ showScrollBtn: ref(false), autoFollow: ref(true), paginating: ref(false), scrollToBottom: vi.fn(), restoreForConversation: vi.fn() }),
}));
vi.mock("../../../composables/useTurnRail", () => ({ useTurnRail: () => ({ anchors: ref([]), loadAnchors: vi.fn() }) }));
vi.mock("../../../composables/useActiveTurn", () => ({
  useActiveTurn: () => ({ activeTurn: ref(null), turnOfMsg: ref(new Map()), refresh: vi.fn(), pin: vi.fn(), clearPin: vi.fn() }),
  THRESHOLD_PX: 200,
}));

const mockInvoke = vi.mocked(invoke);
const mounted: VueWrapper[] = [];
const configPath = "D:/fixture/agents/a1/agent.yaml";
const configFailure = {
  kind: "validation",
  message: `参数校验失败: Agent 配置加载失败：${configPath}（第 4 行，第 2 列）。YAML 格式无效，请修复后重试。`,
};

function conversation(id: string) {
  return { id, agent_id: "a1", title: id, pinned: false, created_at: "", updated_at: "", project_id: null };
}
function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}
function input() {
  const wrapper = mount(ChatInput);
  mounted.push(wrapper);
  return wrapper;
}
function messages() {
  const wrapper = mount(ChatMessages, { global: { stubs: { TurnRail: true } } });
  mounted.push(wrapper);
  return wrapper;
}

beforeEach(() => {
  setActivePinia(createPinia());
  mockInvoke.mockReset();
  push.mockClear();
  mockInvoke.mockImplementation(async (command) => {
    if (command === "send_message") throw configFailure;
    return [];
  });
  const chat = useChatStore();
  chat.conversations = [conversation("c1"), conversation("c2")];
  chat.activeConvId = "c1";
  useProjectStore().loaded = true;
  useAgentStore().list = [{
    id: "a1", name: "Agent", provider: "ollama", model: "fixture", config_dir: "D:/fallback/a1",
    config_issue: { kind: "parse", path: configPath, line: 4, column: 2, message: "YAML 格式无效，请修复后重试。" },
    system_prompt: "", base_url: null, temperature: 0.7, max_tokens: 4096, extra_params: {},
    sort_order: 0, cache_prompt: true, has_api_key: false, created_at: "", updated_at: "",
  } satisfies Agent];
});

afterEach(() => {
  mounted.splice(0).forEach((wrapper) => wrapper.unmount());
  useChatStore().clearSendTimeout();
});

describe("configuration-blocked chat input", () => {
  it("restores exact text, images, document bytes and references, then sends the restored documents", async () => {
    const chat = useChatStore();
    const wrapper = input();
    const text = "  检查这份文档\n第二行  ";
    chat.pendingImages = [{ name: "image.png", data: "aW1hZ2U=", mediaType: "image/png" }];
    chat.pendingFiles = [{ name: "report.pdf", data: "ZG9jdW1lbnQ=", size: 8 }];
    chat.pendingRefs = [{ refKind: "conversation", targetId: "c2", display: "参考会话" }];
    await wrapper.find("textarea").setValue(text);
    await wrapper.find(".btn-send").trigger("click");
    await flushPromises();

    expect(chat.lastErrorKind).toBe("agent.config");
    expect(chat.lastError).toContain("第 4 行，第 2 列");
    expect(chat.messages).toHaveLength(0);
    expect(chat.sending).toBe(false);
    expect(chat.draftText).toBe("");
    expect(chat.pendingFiles).toHaveLength(0);
    await wrapper.find(".config-recovery button").trigger("click");
    expect(chat.draftText).toBe(text);
    expect(chat.pendingImages[0]).toMatchObject({ name: "image.png", data: "aW1hZ2U=" });
    expect(chat.pendingFiles[0]).toEqual({ name: "report.pdf", data: "ZG9jdW1lbnQ=", size: 8 });
    expect(chat.pendingRefs[0].targetId).toBe("c2");
    expect(chat.configBlockedDraftCount).toBe(0);

    mockInvoke.mockResolvedValue(undefined);
    await wrapper.find(".btn-send").trigger("click");
    await flushPromises();
    const sends = mockInvoke.mock.calls.filter(([command]) => command === "send_message");
    const request = sends[1][1] as { input: { files: unknown; content_blocks: ContentBlock[] } };
    expect(request.input.files).toEqual([{ name: "report.pdf", data: "ZG9jdW1lbnQ=" }]);
    expect(request.input.content_blocks.filter((block) => block.type === "image")).toHaveLength(1);
    expect(request.input.content_blocks.filter((block) => block.type === "reference")).toHaveLength(1);
    expect(chat.configBlockedDraftCount).toBe(0);
  });

  it("a late failure never replaces newer text or attachments", async () => {
    const pending = deferred<string>();
    mockInvoke.mockImplementation(async (command) => command === "send_message" ? pending.promise : []);
    const chat = useChatStore();
    const wrapper = input();
    await wrapper.find("textarea").setValue("original");
    await wrapper.find(".btn-send").trigger("click");
    await wrapper.find("textarea").setValue("new draft");
    chat.pendingFiles = [{ name: "new.pdf", data: "bmV3", size: 3 }];
    pending.reject(configFailure);
    await flushPromises();
    expect(chat.draftText).toBe("new draft");
    expect(chat.pendingFiles[0].name).toBe("new.pdf");
    expect(wrapper.find(".config-recovery button").attributes("disabled")).toBeDefined();
    expect(chat.restoreConfigDraft()).toBe(false);
    expect(chat.configBlockedDraftCount).toBe(1);
    chat.draftText = "";
    chat.pendingFiles = [];
    expect(chat.restoreConfigDraft()).toBe(true);
    expect(chat.draftText).toBe("original");
  });

  it("a failure arriving after a conversation switch stays recoverable only in its original conversation", async () => {
    const pending = deferred<string>();
    mockInvoke.mockImplementation(async (command) => command === "send_message" ? pending.promise : []);
    const chat = useChatStore();
    const send = chat.sendMessage("for c1");
    chat.activeConvId = "c2";
    chat.draftText = "c2 draft";
    pending.reject(configFailure);
    await send;
    expect(chat.lastError).toBeNull();
    expect(chat.configBlockedDraftCount).toBe(0);
    expect(chat.restoreConfigDraft()).toBe(false);
    expect(chat.draftText).toBe("c2 draft");
    chat.activeConvId = "c1";
    expect(chat.configBlockedDraftCount).toBe(1);
    expect(chat.restoreConfigDraft()).toBe(false);
    chat.draftText = "";
    expect(chat.restoreConfigDraft()).toBe(true);
    expect(chat.draftText).toBe("for c1");
  });

  it("repeated blocked sends retain each input, even after dismissing the error", async () => {
    const chat = useChatStore();
    await chat.sendMessage("first");
    await chat.sendMessage("second");
    chat.clearConvError();
    const wrapper = input();
    expect(wrapper.find(".config-recovery").text()).toContain("2 条");
    expect(chat.restoreConfigDraft()).toBe(true);
    expect(chat.draftText).toBe("first");
    chat.draftText = "";
    expect(chat.restoreConfigDraft()).toBe(true);
    expect(chat.draftText).toBe("second");
    expect(chat.configBlockedDraftCount).toBe(0);
  });

  it.each(["网络错误", "其他错误中引用 Agent 配置加载失败 不应匹配"])("keeps ordinary failure behavior for %s", async (message) => {
    mockInvoke.mockRejectedValue({ kind: "validation", message: `参数校验失败: ${message}` });
    const chat = useChatStore();
    await chat.sendMessage("original");
    expect(chat.lastErrorKind).toBe("send_failed");
    expect(chat.lastFailedSend?.content).toBe("original");
    expect(chat.configBlockedDraftCount).toBe(0);
  });

  it("opens the trusted configuration path and does not offer the incomplete generic retry", async () => {
    const chat = useChatStore();
    await chat.sendMessage("original");
    const wrapper = messages();
    await flushPromises();
    const banner = wrapper.find(".chat-error-banner");
    expect(banner.text()).toContain("Agent 配置需要修复");
    expect(banner.text()).toContain(configPath);
    const actions = banner.findAll("button");
    expect(actions.map((button) => button.text())).not.toContain("重试");
    await actions.find((button) => button.text() === "打开 agent.yaml")!.trigger("click");
    await flushPromises();
    expect(mockInvoke).toHaveBeenCalledWith("open_path", { path: configPath });
  });

  it("shows a configuration-open failure without discarding the recovery input", async () => {
    const chat = useChatStore();
    await chat.sendMessage("original");
    mockInvoke.mockImplementation(async (command) => {
      if (command === "open_path") throw new Error("未找到默认编辑器");
      return [];
    });
    const wrapper = messages();
    await flushPromises();
    await wrapper.find(".chat-error-banner").findAll("button").find((button) => button.text() === "打开 agent.yaml")!.trigger("click");
    await flushPromises();
    expect(wrapper.text()).toContain("未找到默认编辑器");
    expect(chat.configBlockedDraftCount).toBe(1);
  });

  it("opens the blocked channel member configuration instead of the conversation coordinator", async () => {
    const chat = useChatStore();
    const agents = useAgentStore();
    const memberPath = "D:/config/member/agent.yaml";
    agents.list.push({ ...agents.list[0], id: "member", config_issue: null, config_dir: "D:/config/member" });
    chat.lastFailedSend = { content: "already saved", blocks: [] };
    chat.setConvError("c1", "消息已保存，成员配置需要修复。", "agent.config", "member");
    const wrapper = messages();
    await flushPromises();
    const banner = wrapper.find(".chat-error-banner");
    expect(banner.text()).not.toContain("未发送");
    expect(banner.findAll("button").map((button) => button.text())).not.toContain("重试");
    await banner.findAll("button").find((button) => button.text() === "打开 agent.yaml")!.trigger("click");
    await flushPromises();
    expect(mockInvoke).toHaveBeenCalledWith("open_path", { path: memberPath });
    expect(mockInvoke).not.toHaveBeenCalledWith("open_path", { path: configPath });
    expect(chat.configBlockedDraftCount).toBe(0);
  });

  it("falls back to Agent settings when the blocked member is unknown", async () => {
    const chat = useChatStore();
    chat.setConvError("c1", "消息已保存，成员配置需要修复。", "agent.config", "unknown-member");
    const wrapper = messages();
    await flushPromises();
    const banner = wrapper.find(".chat-error-banner");
    expect(banner.text()).not.toContain("打开 agent.yaml");
    await banner.findAll("button").find((button) => button.text() === "去检查配置")!.trigger("click");
    expect(push).toHaveBeenCalledWith("/settings/agents");
    expect(mockInvoke.mock.calls.some(([name]) => name === "open_path")).toBe(false);
  });

  it("releases retained snapshots when the store is reset", async () => {
    const chat = useChatStore();
    await chat.sendMessage("original");
    chat.reset();
    chat.activeConvId = "c1";
    expect(chat.configBlockedDraftCount).toBe(0);
    expect(chat.isConfigBlocked).toBe(false);
  });

  it("does not resurrect a retained draft or error when an IPC rejection arrives after reset", async () => {
    const pending = deferred<string>();
    mockInvoke.mockImplementation(async (command) => command === "send_message" ? pending.promise : []);
    const chat = useChatStore();
    const send = chat.sendMessage("before reset");
    chat.reset();
    pending.reject(configFailure);
    await send;
    chat.activeConvId = "c1";
    expect(chat.configBlockedDraftCount).toBe(0);
    expect(chat.lastError).toBeNull();
  });

  it("does not resurrect a retained draft or error after confirmed conversation deletion", async () => {
    vi.useFakeTimers();
    try {
      const pending = deferred<string>();
      mockInvoke.mockImplementation(async (command) => command === "send_message" ? pending.promise : []);
      const chat = useChatStore();
      chat.setConvError("c1", "older configuration failure", "agent.config");
      const send = chat.sendMessage("before delete");
      await chat.deleteConversation("c1");
      await vi.advanceTimersByTimeAsync(5000);
      expect(mockInvoke).toHaveBeenCalledWith("delete_conversation", { id: "c1" });
      pending.reject(configFailure);
      await send;
      chat.activeConvId = "c1";
      expect(chat.configBlockedDraftCount).toBe(0);
      expect(chat.lastError).toBeNull();
      expect(chat.isConfigBlocked).toBe(false);
      chat.clearSendTimeout();
    } finally {
      vi.useRealTimers();
    }
  });
});
