import { describe, expect, it } from "vitest";
import { parseDelegateInput, parseDelegateResult } from "../cardParsers";

describe("project Router submission receipt", () => {
  it("parses unnamed task input without assigning its caller as executor", () => {
    expect(parseDelegateInput('{"task":"整理方案"}')).toEqual({ agentId: null, task: "整理方案" });
    expect(parseDelegateInput('{"agent_id":"writer","task":"整理方案"}')).toEqual({ agentId: "writer", task: "整理方案" });
  });
  it("keeps accepted channel/task reference separate from a real child execution result", () => {
    expect(parseDelegateResult(JSON.stringify({ status: "accepted", channel_conversation_id: "channel", task_ref: "request",
      note: "已交由项目 Router 调度" }))).toEqual({ childConvId: null, agentName: null, finishReason: null, rounds: null,
      channelConvId: "channel", taskRef: "request", note: "已交由项目 Router 调度" });
    expect(parseDelegateResult('{"status":"accepted"}')).toBeNull();
    expect(parseDelegateResult('{"channel_conversation_id":"channel"}')).toBeNull();
    expect(parseDelegateResult('{"child_conversation_id":"child","agent_name":"写手","finish_reason":"stop","rounds":2}'))
      .toEqual({ childConvId: "child", agentName: "写手", finishReason: "stop", rounds: 2 });
  });
});
