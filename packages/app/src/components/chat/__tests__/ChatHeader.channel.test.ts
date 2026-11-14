// 频道子标题：成员头像叠层 +「共 N 名成员」，仅作信息展示。
// 旧版 mode/角色不恢复旧执行语义；归档频道只读，子标题纯文本无入口。
import { describe, it, expect, beforeEach } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { mount } from "@vue/test-utils";
import { nextTick } from "vue";
import ChatHeader from "../ChatHeader.vue";
import { useChatStore } from "../../../stores/chat";
import type { ChannelView, Conversation } from "../../../types";

function channelConv(id: string, opts: { archived?: boolean } = {}): Conversation {
  return {
    id,
    agent_id: "a-coord",
    title: "频道测试项目",
    pinned: false,
    created_at: "2026-09-11 00:00:00",
    updated_at: "2026-09-11 00:00:00",
    project_id: "p1",
    kind: "channel",
    archived_at: opts.archived ? "2026-09-11 00:00:00" : null,
  };
}

/** 频道视图（6 成员默认；coordinator 指向首成员） */
function view(coordinatorId: string | null, memberCount = 6): ChannelView {
  const names = ["统筹甲", "成员乙", "成员丙", "成员丁", "成员戊", "成员己"];
  const members = Array.from({ length: memberCount }, (_, i) => ({
    agent_id: `ag-${i + 1}`,
    name: names[i],
    role: i === 0 ? "coordinator" : "member",
  }));
  return {
    channel: null,
    members,
    coordinator_agent_id: coordinatorId,
    coordinator_appointed: false, router_mode: false,
  };
}

/** 挂载频道会话并注入 channelView——测试环境 invoke 恒 undefined，
 * selectConversation 的异步拉取微任务后会把 channelView 置空，故冲刷后手动赋值驱动渲染 */
async function mountChannel(opts: { archived?: boolean; coordinatorId?: string | null } = {}) {
  const chat = useChatStore();
  chat.conversations = [channelConv("c1", { archived: opts.archived })];
  chat.selectConversation("c1");
  const wrapper = mount(ChatHeader, { attachTo: document.body });
  await Promise.resolve();
  await Promise.resolve();
  if (!opts.archived) {
    chat.channelView = view(opts.coordinatorId === undefined ? "ag-1" : opts.coordinatorId);
    await nextTick();
  }
  return wrapper;
}

describe("ChatHeader 频道子标题", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    document.body.innerHTML = "";
  });

  it("头像叠层（前 4 + 溢出 +N）+「共 N 名成员」，不强调调度机制", async () => {
    const wrapper = await mountChannel();
    expect(wrapper.get(".header-title-text").text()).toBe("项目协作");
    expect(wrapper.get(".header-title").attributes("title")).toBe("频道测试项目 · 项目协作");
    expect(wrapper.find(".header-channel-badge").exists()).toBe(false);
    await wrapper.get(".header-title").trigger("dblclick");
    expect(wrapper.find(".header-edit-row").exists()).toBe(false);
    expect(useChatStore().activeConversation?.title).toBe("频道测试项目");
    const text = wrapper.get(".channel-subtitle").text();
    expect(text).not.toContain("Router");
    expect(text).toContain("共 6 名成员");
    expect(wrapper.findAll(".stack-avatar")).toHaveLength(4);
    expect(wrapper.find(".stack-more").text()).toBe("+2");
  });

  it("旧统筹位空缺仍显示成员信息，不显示待选举", async () => {
    const wrapper = await mountChannel({ coordinatorId: null });
    expect(wrapper.get(".channel-subtitle").text()).toContain("共 6 名成员");
    expect(wrapper.text()).not.toContain("待选举");
    expect(wrapper.find(".coord-pending").exists()).toBe(false);
  });

  it("子标题不作为按钮，点击不再弹出成员浮层", async () => {
    const wrapper = await mountChannel();
    const subtitle = wrapper.get(".channel-subtitle");
    expect(subtitle.element.tagName).toBe("DIV");
    expect(subtitle.find("button").exists()).toBe(false);
    expect(subtitle.attributes("aria-haspopup")).toBeUndefined();
    expect(subtitle.attributes("tabindex")).toBeUndefined();
    await subtitle.trigger("click");
    expect(wrapper.find(".channel-popover").exists()).toBe(false);
  });

  it("归档频道：子标题纯文本「已归档 · 记录只读」，无入口按钮", async () => {
    const wrapper = await mountChannel({ archived: true });
    expect(wrapper.get(".header-title-text").text()).toBe("频道测试项目 · 项目协作");
    expect(wrapper.find(".channel-archived-text").text()).toBe("已归档 · 记录只读");
    expect(wrapper.find(".channel-subtitle").exists()).toBe(false);
  });

  it("不显示旧统筹者入口", async () => {
    const wrapper = await mountChannel();
    expect(wrapper.find(".coord-zone").exists()).toBe(false);
    expect(wrapper.find(".coord-btn").exists()).toBe(false);
  });
});
