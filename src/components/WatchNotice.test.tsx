import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { App } from "antd";
import { I18nextProvider } from "react-i18next";
import i18next from "i18next";
import { HashRouter } from "react-router-dom";
import zhCN from "../i18n/zh-CN.json";
import type { StatusEvent, WatchNotice as WatchNoticeData } from "../types";
import { noticeTake, onStatusEvent } from "../api/ipc";
import WatchNotice from "./WatchNotice";

// 保留真实模块的其余导出，只把两个 IPC 调用换成桩
vi.mock("../api/ipc", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../api/ipc")>()),
  noticeTake: vi.fn(),
  onStatusEvent: vi.fn(),
}));

const notice: WatchNoticeData = {
  items: [{ vendorName: "云悠", seriesName: "默认", name: "东京 1C1G" }],
};

/** 订阅状态事件时交出来的回调；测试里用它模拟一次"采集完成" */
let onEvent: ((event: StatusEvent) => void) | undefined;

beforeEach(() => {
  onEvent = undefined;
  vi.spyOn(console, "warn").mockImplementation(() => undefined);
  window.location.hash = "";
  vi.mocked(noticeTake).mockReset().mockResolvedValue(null);
  vi.mocked(onStatusEvent).mockReset().mockImplementation((cb) => {
    onEvent = cb;
    return Promise.resolve(() => undefined);
  });
});

/** 组件用到 antd 的全局通知、多语言和路由跳转，需要三层 Provider */
function renderNotice() {
  const i18n = i18next.createInstance();
  void i18n.init({
    lng: "zh-CN",
    resources: { "zh-CN": { translation: zhCN } },
    interpolation: { escapeValue: false },
  });
  return render(
    <HashRouter>
      <App>
        <I18nextProvider i18n={i18n}>
          <WatchNotice />
        </I18nextProvider>
      </App>
    </HashRouter>,
  );
}

const title = () => screen.queryByText("有 1 个关注的商品没找回");

async function emit(event: StatusEvent) {
  await act(async () => {
    onEvent!(event);
  });
}

describe("WatchNotice", () => {
  it("启动时取到通知就弹右下角提示、列出商品名，按钮跳到库存页", async () => {
    vi.mocked(noticeTake).mockResolvedValue(notice);
    renderNotice();

    expect(await screen.findByText("有 1 个关注的商品没找回")).toBeInTheDocument();
    expect(screen.getByText("云悠 · 默认 · 东京 1C1G")).toBeInTheDocument();
    expect(vi.mocked(noticeTake)).toHaveBeenCalledTimes(1);

    await userEvent.click(screen.getByRole("button", { name: "去库存页" }));
    expect(window.location.hash).toBe("#/products");
  });

  it("没有通知时什么都不弹", async () => {
    renderNotice();

    await waitFor(() => expect(vi.mocked(noticeTake)).toHaveBeenCalledTimes(1));
    expect(title()).toBeNull();
  });

  it("每次采集完成后会再取一次，采集开始时不取", async () => {
    renderNotice();

    await waitFor(() => expect(vi.mocked(noticeTake)).toHaveBeenCalledTimes(1));
    expect(onEvent).toBeDefined();
    await emit({ state: "running", message: "", at: "" });
    expect(vi.mocked(noticeTake)).toHaveBeenCalledTimes(1);

    await emit({ state: "done", message: "", at: "" });
    await waitFor(() => expect(vi.mocked(noticeTake)).toHaveBeenCalledTimes(2));
  });

  it("取通知失败时静默、下次采集完成再取", async () => {
    vi.mocked(noticeTake).mockRejectedValueOnce(new Error("后端还没就绪"));
    renderNotice();

    await waitFor(() => expect(vi.mocked(noticeTake)).toHaveBeenCalledTimes(1));
    expect(title()).toBeNull();

    vi.mocked(noticeTake).mockResolvedValue(notice);
    await emit({ state: "done", message: "", at: "" });
    expect(await screen.findByText("有 1 个关注的商品没找回")).toBeInTheDocument();
  });
});
