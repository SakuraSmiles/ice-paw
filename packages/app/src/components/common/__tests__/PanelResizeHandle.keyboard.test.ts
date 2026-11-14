import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { defineComponent, h, nextTick } from "vue";
import { mount, type VueWrapper } from "@vue/test-utils";
import PanelResizeHandle from "../PanelResizeHandle.vue";
import { useResizablePanel } from "../../../composables/useResizablePanel";

let wrapper: VueWrapper | undefined;
let panel: ReturnType<typeof useResizablePanel>;
const bubbled = vi.fn();
const originalViewport = window.innerWidth;

function viewport(width: number) {
  Object.defineProperty(window, "innerWidth", { configurable: true, value: width });
  window.dispatchEvent(new Event("resize"));
}
function mountPanel(dir: 1 | -1 = 1) {
  const Host = defineComponent({
    setup() {
      panel = useResizablePanel({ key: "keyboard-test", default: 420, min: 300, max: 720, dir });
      return () => h("section", [h(PanelResizeHandle, {
        label: "调整测试面板宽度", min: panel.minWidth, max: panel.maxWidth.value, value: panel.width.value,
        onResizekey: panel.resizeByKeyboard, onDragstart: panel.startDrag, onReset: panel.reset,
      })]);
    },
  });
  wrapper = mount(Host, { attachTo: document.body });
  wrapper.element.addEventListener("keydown", bubbled);
  return wrapper.get('[role="separator"]');
}
async function key(value: string) {
  const event = new KeyboardEvent("keydown", { key: value, bubbles: true, cancelable: true });
  wrapper!.get('[role="separator"]').element.dispatchEvent(event);
  await nextTick();
  return event;
}

beforeEach(() => { localStorage.clear(); bubbled.mockClear(); viewport(1920); });
afterEach(() => {
  wrapper?.unmount(); wrapper = undefined;
  document.body.innerHTML = "";
  viewport(originalViewport);
});

describe("面板尺寸键盘调整", () => {
  it("把手可聚焦并提供名称、方向与尺寸；调整后保存且不冒泡", async () => {
    const handle = mountPanel();
    expect(handle.attributes()).toMatchObject({
      tabindex: "0", "aria-label": "调整测试面板宽度", "aria-orientation": "vertical",
      "aria-valuemin": "300", "aria-valuemax": "720", "aria-valuenow": "420", "aria-valuetext": "420 像素",
    });
    expect(handle.attributes("title")).toContain("Enter");
    (handle.element as HTMLElement).focus();
    expect(document.activeElement).toBe(handle.element);
    expect((await key("ArrowRight")).defaultPrevented).toBe(true);
    expect(bubbled).not.toHaveBeenCalled();
    expect(handle.attributes("aria-valuenow")).toBe("428");
    expect(localStorage.getItem("icepaw-panel-keyboard-test")).toBe("428");
    expect(document.activeElement).toBe(handle.element);
    await key("ArrowLeft");
    expect(panel.width.value).toBe(420);
  });

  it("右侧检查器左移增宽、右移变窄，与 dir=-1 拖拽相同", async () => {
    const handle = mountPanel(-1);
    await key("ArrowLeft");
    expect(handle.attributes("aria-valuenow")).toBe("428");
    expect(localStorage.getItem("icepaw-panel-keyboard-test")).toBe("428");
    await key("ArrowRight");
    expect(panel.width.value).toBe(420);
  });

  it("Home/End 到当前边界，方向键不越界，Enter 重置并清除保存值", async () => {
    const handle = mountPanel();
    await key("Home"); await key("ArrowLeft");
    expect(panel.width.value).toBe(300);
    expect(localStorage.getItem("icepaw-panel-keyboard-test")).toBe("300");
    viewport(1000);
    await key("End"); await key("ArrowRight");
    expect(handle.attributes("aria-valuemax")).toBe("500");
    expect(handle.attributes("aria-valuenow")).toBe("500");
    await key("Enter");
    expect(panel.width.value).toBe(420);
    expect(localStorage.getItem("icepaw-panel-keyboard-test")).toBeNull();
    expect(bubbled).not.toHaveBeenCalled();
  });

  it("窗口尺寸、初始默认值和重置共用视口上限，卸载后解除 resize 监听", async () => {
    viewport(600);
    const handle = mountPanel();
    expect(handle.attributes("aria-valuenow")).toBe("300");
    expect(handle.attributes("aria-valuemax")).toBe("300");
    viewport(1920); await key("End");
    expect(panel.width.value).toBe(720);
    viewport(800); await nextTick();
    expect(handle.attributes("aria-valuemax")).toBe("400");
    expect(handle.attributes("aria-valuenow")).toBe("400");
    expect(localStorage.getItem("icepaw-panel-keyboard-test")).toBe("720"); // resize 不写用户偏好
    await key("Enter");
    expect(panel.width.value).toBe(400);
    expect(localStorage.getItem("icepaw-panel-keyboard-test")).toBeNull();
    await key("Home"); await handle.trigger("dblclick");
    expect(panel.width.value).toBe(400);
    expect(localStorage.getItem("icepaw-panel-keyboard-test")).toBeNull();
    wrapper!.unmount(); wrapper = undefined;
    viewport(600);
    expect(panel.width.value).toBe(400);
  });

  it("Tab、Escape 和文字键不拦截，可离开把手或交给页面", async () => {
    mountPanel();
    for (const name of ["Tab", "Escape", "a"]) expect((await key(name)).defaultPrevented).toBe(false);
    expect(bubbled).toHaveBeenCalledTimes(3);
    expect(panel.width.value).toBe(420);
    expect(localStorage.getItem("icepaw-panel-keyboard-test")).toBeNull();
  });

  it("鼠标仍在拖拽结束才保存，双击仍恢复默认", async () => {
    const handle = mountPanel();
    await handle.trigger("pointerdown", { button: 0, clientX: 100 });
    window.dispatchEvent(new PointerEvent("pointermove", { clientX: 120 }));
    await nextTick();
    expect(panel.width.value).toBe(440);
    expect(localStorage.getItem("icepaw-panel-keyboard-test")).toBeNull();
    window.dispatchEvent(new PointerEvent("pointerup")); await nextTick();
    expect(localStorage.getItem("icepaw-panel-keyboard-test")).toBe("440");
    expect(panel.dragging.value).toBe(false);
    await handle.trigger("dblclick");
    expect(panel.width.value).toBe(420);
    expect(localStorage.getItem("icepaw-panel-keyboard-test")).toBeNull();
  });
});
