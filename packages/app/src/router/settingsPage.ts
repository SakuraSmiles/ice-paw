import { defineComponent, h, type Component } from "vue";
import SettingsPageLoader from "../pages/settings/SettingsPageLoader.vue";
import type { SettingsPageKey } from "../utils/navigationDiagnostics";

/** 返回同步、稳定的路由组件：路由立即提交，模块在内容区按需加载。 */
export function settingsPage(pageKey: SettingsPageKey, title: string, loader: () => Promise<{ default: Component }>) {
  return defineComponent({
    name: `SettingsPage_${pageKey}`,
    setup: () => () => h(SettingsPageLoader, { pageKey, title, loader }),
  });
}
