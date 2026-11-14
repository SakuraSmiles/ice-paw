import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { ref } from "vue";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";
import ChatHeader from "../ChatHeader.vue";
import ChatInput from "../ChatInput.vue";
import ChatMessages from "../ChatMessages.vue";
import ChannelNotice from "../ChannelNotice.vue";
import DelegationCard from "../DelegationCard.vue";
import { useChatStore } from "../../../stores/chat";
import { useAgentStore } from "../../../stores/agent";
import { useChannel } from "../../../composables/useChannel";
import { bridge } from "../../../api/bridge";
import type { Agent, Conversation, Message, RouterDecisionPayload, SessionEvent } from "../../../types";

const routerPush = vi.hoisted(() => vi.fn());
vi.mock("vue-router", () => ({ useRouter: () => ({ push: routerPush, currentRoute: ref({ name: "Home", path: "/", fullPath: "/" }) }) }));
vi.mock("../MarkdownRenderer.vue", () => ({ default: { props: ["content", "streaming"], template: "<div class='md'>{{ content }}</div>" } }));
vi.mock("../TurnRail.vue", () => ({ default: { template: "<div />" } }));
vi.mock("../../../composables/useScrollFollow", () => ({ useScrollFollow: () => ({
  showScrollBtn: ref(false), autoFollow: ref(true), paginating: ref(false), scrollToBottom: vi.fn(), restoreForConversation: vi.fn(),
}) }));
vi.mock("../../../composables/useTurnRail", () => ({ useTurnRail: () => ({ anchors: ref([]), loadAnchors: vi.fn() }) }));
vi.mock("../../../composables/useActiveTurn", () => ({ useActiveTurn: () => ({
  activeTurn: ref(null), turnOfMsg: ref(new Map()), refresh: vi.fn(), pin: vi.fn(), clearPin: vi.fn(),
}), THRESHOLD_PX: 200 }));
vi.mock("../../../composables/useThinkingTimer", () => ({ useThinkingTimer: () => ({ thinkingElapsed: ref("") }) }));

const wrappers: VueWrapper[] = [];
function keep<T extends VueWrapper>(wrapper: T): T { wrappers.push(wrapper); return wrapper; }
function conversation(id: string, extra: Partial<Conversation> = {}): Conversation {
  return { id, agent_id: "writer", title: id, pinned: false, created_at: "2026-11-14 12:00:00", updated_at: "2026-11-14 12:00:00", ...extra };
}
function agent(id: string, name: string, agent_kind = "standard"): Agent {
  return { id, name, agent_kind, provider: "mock", model: "mock", system_prompt: "", base_url: null, temperature: 0.7,
    max_tokens: 4096, extra_params: {}, sort_order: 0, cache_prompt: true, has_api_key: true, created_at: "", updated_at: "" };
}
function message(id: string, content: string, extra: Partial<Message> = {}): Message {
  return { id, conversation_id: "channel", role: "assistant", content, content_blocks: "[]", token_count: null, error: null,
    created_at: "2026-11-14 12:00:00", rowid: 1, model: null, sender_agent_id: "router", sender_agent_name: "Router", ...extra };
}
function decision(phase: RouterDecisionPayload["phase"]): SessionEvent {
  return { id: 1, seq: 1, session_id: "channel", actor: "agent:router", turn_id: "user-message", message_id: null,
    created_at: "2026-11-14 12:00:00", kind: "router_decision", payload: {
      v: 1, decision_id: "decision1", phase, action: "assign", trigger: { kind: "message", reference_id: "user-message" },
      source_conversation_id: "channel", router_agent_id: "router", router_conversation_id: "router-session",
      candidates: [{ agent_id: "writer", name: "写手" }], targets: phase === "planned" ? [] : [{ agent_id: "writer", child_conversation_id: "child" }],
      reason: "按能力分派", usage: null,
    } };
}

beforeEach(() => {
  routerPush.mockClear();
  setActivePinia(createPinia());
  const chat = useChatStore();
  const channel = conversation("channel", { kind: "channel", router_mode: true, project_id: "project" });
  chat.conversations = [channel, conversation("child", { kind: "delegation", parent_conversation_id: "channel" })];
  chat.activeConvId = "channel";
  chat.channelView = { channel, members: [{ agent_id: "writer", name: "写手", role: "coordinator" }],
    coordinator_agent_id: "writer", coordinator_appointed: true, router_mode: true };
  vi.spyOn(chat, "refreshChannelView").mockResolvedValue();
  vi.spyOn(chat, "loadConversations").mockResolvedValue();
  useAgentStore().list = [agent("writer", "写手"), agent("router", "Router", "router")];
  const channelView = useChannel();
  channelView.notices.value = [];
  channelView.electionCards.value = [];
  channelView.electionVoteIds.value = new Set();
  vi.spyOn(bridge.trajectory, "listEvents").mockResolvedValue([]);
});
afterEach(() => { wrappers.splice(0).forEach((w) => w.unmount()); useChatStore().clearSendTimeout(); vi.restoreAllMocks(); });

describe("Router channel UI", () => {
  it("Router audit sessions retain readable history while hiding composer and header mutations", async () => {
    const chat = useChatStore();
    chat.conversations = [conversation("audit", { kind: "router", agent_id: "router", project_id: "project" })];
    chat.activeConvId = "audit";
    chat.channelView = null;
    chat.draftText = "不要修改的草稿";
    chat.messages = [message("audit-history", "已有审计记录", { conversation_id: "audit" })];
    chat.lastFinishReason = "length";
    chat.lastFailedSend = { content: "旧发送", blocks: [] };
    chat.setConvError("audit", "旧错误", "send_failed");
    const send = vi.spyOn(chat, "sendMessage").mockResolvedValue();
    const header = keep(mount(ChatHeader));
    const input = keep(mount(ChatInput));
    const messages = keep(mount(ChatMessages));
    await flushPromises();
    expect(input.text()).toContain("Router 系统审计记录只读");
    expect(input.text()).toContain("任务请到项目协作提交");
    expect(input.find("textarea, input[type=file], .btn-send, .btn-stop, .btn-img").exists()).toBe(false);
    expect(header.text()).toContain("Router 系统审计 · 只读");
    expect(header.find(".header-right, .header-agent-link").exists()).toBe(false);
    await header.get(".header-title").trigger("dblclick");
    expect(header.find(".header-edit-input").exists()).toBe(false);
    expect(messages.get('[data-mid="audit-history"]').text()).toContain("已有审计记录");
    expect(messages.find('button[title="复制"]').exists()).toBe(true);
    expect(messages.find('button[title="引用"], .continue-btn').exists()).toBe(false);
    expect(messages.findAll("button").some((button) => button.text() === "重试")).toBe(false);
    expect(chat.draftText).toBe("不要修改的草稿");
    expect(send).not.toHaveBeenCalled();
  });

  it.each(["delegation", "worker"])("%s conversations retain their ordinary explicit send controls", async (kind) => {
    const chat = useChatStore();
    chat.conversations.push(conversation("task", { kind, parent_conversation_id: "channel" }));
    chat.activeConvId = "task";
    chat.channelView = null;
    const send = vi.spyOn(chat, "sendMessage").mockResolvedValue();
    const input = keep(mount(ChatInput));
    expect(input.find(".router-audit-readonly").exists()).toBe(false);
    await input.get("textarea").setValue("补充原任务要求");
    await input.get(".btn-send").trigger("click");
    expect(send).toHaveBeenCalledExactlyOnceWith("补充原任务要求", [{ type: "text", text: "补充原任务要求" }], undefined, "补充原任务要求");
  });

  it.each([false, true])("private submission receipt remains accepted (live=%s), navigates to channel instead of a fake child", async (live) => {
    const chat = useChatStore();
    chat.conversations.push(conversation("private"), conversation("unrelated-child", { kind: "delegation", parent_conversation_id: "private" }));
    chat.activeConvId = "private";
    chat.channelView = null;
    chat.ensureStream("unrelated-child").sending = true;
    const args = JSON.stringify({ task: "整理方案" });
    const content = JSON.stringify({ status: "accepted", channel_conversation_id: "channel", task_ref: "request", note: "已交由项目 Router 调度" });
    chat.messages = [message("assistant", "", { conversation_id: "private", sender_agent_id: null,
      content_blocks: live ? "[]" : JSON.stringify([{ type: "tool_use", id: "delegate", name: "start_delegate", input: args }]) })];
    if (live) {
      const stream = chat.ensureStream("private");
      stream.sending = true;
      stream.streamingToolCalls.set("delegate", { id: "delegate", name: "start_delegate", arguments: args, ended: true,
        result: { content, isError: false, durationMs: 0 } });
    } else {
      chat.messages.push(message("result", "", { role: "user", conversation_id: "private", content_blocks: JSON.stringify([
        { type: "tool_result", tool_use_id: "delegate", content, is_error: false },
      ]) }));
    }
    const select = vi.spyOn(chat, "selectConversation").mockImplementation(() => {});
    const openChild = vi.spyOn(chat, "openConversationAtTrajectory").mockResolvedValue();
    const w = keep(mount(ChatMessages));
    await flushPromises();
    const card = w.getComponent(DelegationCard);
    expect(card.props()).toMatchObject({ cardKind: "router", status: "accepted", agentId: null, childConvId: null,
      channelConvId: "channel", taskRef: "request", task: "整理方案" });
    expect(card.text()).toContain("已提交项目协作");
    expect(card.get(".dlg-open").text()).toBe("查看协作进展");
    expect(card.text()).not.toMatch(/Router|项目频道/);
    expect(card.text()).not.toMatch(/执行中|已完成|委派给/);
    await card.get(".dlg-open").trigger("click");
    await flushPromises();
    expect(select).toHaveBeenCalledExactlyOnceWith("channel");
    expect(openChild).not.toHaveBeenCalled();
  });
  it.each([false, true, undefined])("keeps a static member subtitle and @ direct access with legacy router_mode=%s", (mode) => {
    const chat = useChatStore();
    chat.conversations[0].router_mode = mode;
    chat.channelView!.router_mode = mode ?? false;
    chat.channelView!.coordinator_agent_id = null;
    const header = keep(mount(ChatHeader));
    expect(header.get(".header-title").text()).toBe("项目协作");
    expect(header.get(".channel-subtitle").text()).toContain("共 1 名成员");
    expect(header.get(".channel-subtitle").text()).not.toContain("Router");
    expect(header.get(".channel-subtitle").find("button").exists()).toBe(false);
    expect(header.text()).not.toContain("待选举");
    expect(header.find('[role="switch"]').exists()).toBe(false);
    expect(header.find(".header-agent-link").exists()).toBe(false);
    const input = keep(mount(ChatInput));
    expect(input.text()).toContain("提交任务 · 可 @ 指定成员");
    expect(input.text()).not.toContain("统筹");
    const messages = keep(mount(ChatMessages));
    expect(messages.get(".collaboration-welcome").text()).toContain("描述你要完成的任务，Agent 会根据需要分工推进，并在这里汇总进展与结果。");
  });

  it("does not expose retired channel control commands", () => {
    expect("setRouterMode" in bridge.channels).toBe(false);
    expect("setCoordinator" in bridge.channels).toBe(false);
    expect("reelect" in bridge.channels).toBe(false);
  });

  it("only actual dispatched targets are navigable and failure keeps its safe reason", async () => {
    const chat = useChatStore();
    const open = vi.spyOn(chat, "openConversationAtTrajectory").mockResolvedValue();
    const notice = keep(mount(ChannelNotice, { props: { event: decision("planned") } }));
    expect(notice.text()).toContain("已规划分派");
    expect(notice.find(".router-target").exists()).toBe(false);
    await notice.get(".router-trace").trigger("click");
    expect(open).toHaveBeenCalledExactlyOnceWith("router-session");
    open.mockClear();
    await notice.setProps({ event: decision("dispatched") });
    expect(notice.text()).toContain("已派发 1 个任务");
    await notice.get('button[aria-label="查看 写手 的任务"]').trigger("click");
    expect(open).toHaveBeenCalledExactlyOnceWith("child");
    const failed = decision("failed");
    if (failed.kind === "router_decision") failed.payload.reason = "成员配置不可用，请修复后重试";
    await notice.setProps({ event: failed });
    expect(notice.text()).toContain("Router 调度未完成：成员配置不可用，请修复后重试");
    expect(notice.classes()).toContain("danger");
  });

  it("renders separate assistant report cards, preserving ordinary messages and parent checks", async () => {
    const chat = useChatStore();
    chat.channelView!.router_mode = false; // Legacy snapshots cannot disable current continuation.
    chat.conversations[0].router_mode = false;
    const source = { source_conversation_id: "child", source_conversation_title: "调研任务", source_agent_name: "写手" };
    chat.messages = [message("prior", "计划说明"),
      message("report1", "【异步委派完成】已整理资料", { incoming_source: source }),
      message("report2", "【异步委派异常结束】权限不足", { incoming_source: source }),
      message("unrelated", "普通来件", { incoming_source: { ...source, source_conversation_id: "unrelated" } }),
    ];
    const open = vi.spyOn(chat, "openConversationAtTrajectory").mockResolvedValue();
    const send = vi.spyOn(chat, "sendMessage").mockResolvedValue();
    const messages = keep(mount(ChatMessages));
    await flushPromises();
    expect(messages.findAll(".tr-card")).toHaveLength(2);
    expect(messages.findAll(".tr-card.abnormal")).toHaveLength(1);
    expect(messages.get('[data-mid="prior"]').text()).toContain("计划说明");
    expect(messages.get('[data-mid="unrelated"]').find(".tr-card").exists()).toBe(false);
    await messages.findAll(".tr-open")[0].trigger("click");
    expect(open).toHaveBeenCalledExactlyOnceWith("child");
    const resume = messages.get('[data-mid="report1"] .tr-continue');
    expect(resume.element.tagName).toBe("BUTTON");
    expect(resume.attributes("type")).toBe("button");
    chat.draftText = "保留的新要求";
    await resume.trigger("click");
    await resume.trigger("click");
    expect(chat.pendingRefs).toHaveLength(1);
    expect(chat.pendingRefs[0]).toMatchObject({ refKind: "message", targetId: "report1" });
    expect(chat.draftText).toBe("保留的新要求");
    expect(resume.text()).toBe("已加入输入框引用");
    expect(send).not.toHaveBeenCalled();
    // A newly created Router has an event sender snapshot before Agent cache refresh.
    useAgentStore().list = useAgentStore().list.filter((entry) => entry.agent_kind !== "router");
    await flushPromises();
    expect(messages.get('[data-mid="report1"]').find(".tr-continue").exists()).toBe(true);
  });

  it.each(["private", "legacy-user", "ordinary-agent"])("does not offer Router continuation for %s reports", async (kind) => {
    const chat = useChatStore();
    const channel = chat.conversations[0];
    if (kind === "private") channel.kind = "chat";
    chat.messages = [message("report", "【异步委派完成】资料", {
      role: kind === "legacy-user" ? "user" : "assistant",
      sender_agent_id: kind === "ordinary-agent" ? "writer" : "router",
      incoming_source: { source_conversation_id: "child", source_conversation_title: "任务", source_agent_name: "写手" },
    })];
    const messages = keep(mount(ChatMessages));
    await flushPromises();
    expect(messages.find(".tr-card").exists()).toBe(true);
    expect(messages.find(".tr-continue").exists()).toBe(false);
  });

  it("Router busy preserves the last historical assistant; @ direct still streams normally", async () => {
    const chat = useChatStore();
    chat.messages = [message("history", "保留的历史回答", { sender_agent_id: "writer" })];
    const stream = chat.ensureStream("channel");
    stream.sending = true;
    stream.routerActive = true;
    chat.advancePhase("channel", "chat:start", {});
    const messages = keep(mount(ChatMessages));
    const input = keep(mount(ChatInput));
    await flushPromises();
    expect(messages.get('[data-mid="history"]').text()).toContain("保留的历史回答");
    expect(messages.get(".cursor-bar").text()).toContain("协作任务进行中");
    expect(input.text()).toContain("协作任务进行中");
    expect(messages.find(".collaboration-welcome").exists()).toBe(false);
    expect(messages.find(".channel-sender-shield").exists()).toBe(false);

    stream.routerActive = false;
    stream.streamingText = "@ 成员实时回答";
    chat.advancePhase("channel", "chat:chunk", {});
    await flushPromises();
    expect(messages.get('[data-mid="history"]').text()).toContain("@ 成员实时回答");
    expect(input.text()).not.toContain("协作任务进行中");
    stream.sending = false;
    await flushPromises();
    expect(input.text()).toContain("提交任务 · 可 @ 指定成员");
  });
});
