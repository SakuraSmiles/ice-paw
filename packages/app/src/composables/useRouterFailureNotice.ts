import { readonly, shallowRef } from "vue";
import type { ChatRouterFailedPayload } from "../types";

const notice = shallowRef<ChatRouterFailedPayload | null>(null);
let timer: ReturnType<typeof setTimeout> | null = null;

export function clearRouterFailureNotice() {
  if (timer) clearTimeout(timer);
  timer = null;
  notice.value = null;
}

/** 独立提示通道：不写聊天消息、执行终态或输入草稿。 */
export function showRouterFailureNotice(payload: ChatRouterFailedPayload) {
  clearRouterFailureNotice();
  notice.value = { ...payload };
  timer = setTimeout(clearRouterFailureNotice, 12_000);
}

export function useRouterFailureNotice() {
  return { notice: readonly(notice), dismiss: clearRouterFailureNotice };
}
