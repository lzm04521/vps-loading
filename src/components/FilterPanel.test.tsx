import { act, fireEvent, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { I18nextProvider } from "react-i18next";
import i18next from "i18next";
import { describe, expect, it, vi } from "vitest";
import zhCN from "../i18n/zh-CN.json";
import type { FilterStats } from "../types";
import { DEFAULT_FILTERS, FilterPanel, type Filters } from "./FilterPanel";

const TWELVE_REGIONS = ["HK", "US", "JP", "SG", "DE", "GB", "NL", "CA", "TW", "MY", "KR", "FI"];

const stats: FilterStats = {
  regionTotal: 868,
  // 各不相同且都不是 1，免得和角标的数字混淆
  regions: TWELVE_REGIONS.map((code, i) => ({ code, count: i === 0 ? 157 : 100 - i })),
  routeTotal: 868,
  routes: [
    { tag: "CN2GIA", count: 96 },
    { tag: "CTGGIA", count: 0 },
    { tag: "9929", count: 158 },
  ],
};

/** 渲染面板：返回两个回调桩，以及“换一组筛选后重渲染”的方法 */
function renderPanel(value: Filters = DEFAULT_FILTERS, s: FilterStats | null = stats) {
  const i18n = i18next.createInstance();
  void i18n.init({
    lng: "zh-CN",
    resources: { "zh-CN": { translation: zhCN } },
    interpolation: { escapeValue: false },
  });
  const onChange = vi.fn();
  const onReset = vi.fn();
  const view = (v: Filters) => (
    <I18nextProvider i18n={i18n}>
      <FilterPanel value={v} stats={s} onChange={onChange} onReset={onReset} />
    </I18nextProvider>
  );
  const { rerender, unmount } = render(view(value));
  return { onChange, onReset, unmount, select: (v: Filters) => rerender(view(v)) };
}

const search = () => screen.getByPlaceholderText(/搜索商家、套餐/);
const chip = (name: RegExp) => screen.getByRole("button", { name });

describe("FilterPanel", () => {
  it("点场景标签回传新的筛选状态，再点一次取消", async () => {
    const user = userEvent.setup();
    const { onChange, select } = renderPanel();
    // 选中与否靠 aria-pressed 暴露给读屏软件：未选 false，选中 true
    expect(chip(/^三网优化$/)).toHaveAttribute("aria-pressed", "false");
    await user.click(chip(/^三网优化$/));
    expect(onChange).toHaveBeenLastCalledWith({ ...DEFAULT_FILTERS, scenes: ["china_opt"] });
    select({ ...DEFAULT_FILTERS, scenes: ["china_opt"] });
    expect(chip(/^三网优化$/)).toHaveAttribute("aria-pressed", "true");
    await user.click(chip(/^三网优化$/));
    expect(onChange).toHaveBeenLastCalledWith({ ...DEFAULT_FILTERS, scenes: [] });
  });

  it("仅看有货与只看售罄互斥，只看关注走关注条件", async () => {
    const user = userEvent.setup();
    const { onChange, select } = renderPanel({ ...DEFAULT_FILTERS, status: "in" });
    await user.click(chip(/^只看售罄$/));
    expect(onChange).toHaveBeenLastCalledWith({ ...DEFAULT_FILTERS, status: "out" });
    select(DEFAULT_FILTERS);
    await user.click(chip(/^只看关注$/));
    expect(onChange).toHaveBeenLastCalledWith({ ...DEFAULT_FILTERS, watch: true });
  });

  it("地区单选：点分组回传代码，点「全部」清空，已选中的再点不回调", async () => {
    const user = userEvent.setup();
    const { onChange, select } = renderPanel();
    await user.click(chip(/美国/));
    expect(onChange).toHaveBeenLastCalledWith({ ...DEFAULT_FILTERS, region: "US" });
    select({ ...DEFAULT_FILTERS, region: "US" });
    onChange.mockClear();
    await user.click(chip(/美国/));
    expect(onChange).not.toHaveBeenCalled();
    await user.click(chip(/^全部[ ]*868$/));
    expect(onChange).toHaveBeenLastCalledWith({ ...DEFAULT_FILTERS, region: null });
    select(DEFAULT_FILTERS);
    onChange.mockClear();
    await user.click(chip(/^全部[ ]*868$/));
    expect(onChange).not.toHaveBeenCalled();
  });

  it("地区超过 11 个时收起，已选中的分组始终显示", async () => {
    const user = userEvent.setup();
    const { unmount } = renderPanel();
    expect(chip(/美国/)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /芬兰/ })).toBeNull();
    await user.click(chip(/^[+]1 更多地区$/));
    expect(chip(/芬兰/)).toBeInTheDocument();
    expect(chip(/^收起地区$/)).toBeInTheDocument();
    unmount();
    // 收起状态下选中了排在后面的分组：也要显示
    renderPanel({ ...DEFAULT_FILTERS, region: "FI" });
    expect(chip(/芬兰[ ]*89$/)).toBeInTheDocument();
    // 被收起的只有已选中的这一个，它已经补在末尾显示：没有可展开的分组，不显示「更多地区」
    expect(screen.queryByRole("button", { name: /更多地区/ })).toBeNull();
  });

  it("已选地区数量为 0 时仍显示该分组", () => {
    renderPanel(
      { ...DEFAULT_FILTERS, region: "HK" },
      {
        regionTotal: 3,
        regions: [
          { code: "HK", count: 0 },
          { code: "US", count: 3 },
        ],
        routeTotal: 3,
        routes: [],
      },
    );
    expect(chip(/香港[ ]*0$/)).toBeInTheDocument();
  });

  it("线路标签数量为 0 时不渲染，已选中的除外", () => {
    const { select } = renderPanel();
    expect(chip(/^CN2GIA[ ]*96$/)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /^CTGGIA/ })).toBeNull();
    select({ ...DEFAULT_FILTERS, route: "CTGGIA" });
    expect(chip(/^CTGGIA[ ]*0$/)).toBeInTheDocument();
  });

  it("线路标签：点标签回传线路，点「全部线路」清空", async () => {
    const user = userEvent.setup();
    const { onChange, select } = renderPanel();
    await user.click(chip(/^CN2GIA/));
    expect(onChange).toHaveBeenLastCalledWith({ ...DEFAULT_FILTERS, route: "CN2GIA" });
    select({ ...DEFAULT_FILTERS, route: "CN2GIA" });
    // 已选中的标签再点不回调，免得白查一次
    onChange.mockClear();
    await user.click(chip(/^CN2GIA/));
    expect(onChange).not.toHaveBeenCalled();
    await user.click(chip(/^全部线路/));
    expect(onChange).toHaveBeenLastCalledWith({ ...DEFAULT_FILTERS, route: null });
    select(DEFAULT_FILTERS);
    onChange.mockClear();
    await user.click(chip(/^全部线路/));
    expect(onChange).not.toHaveBeenCalled();
  });

  it("配置与预算：角标显示已设项数，选一档回传对应条件", async () => {
    const user = userEvent.setup();
    const { onChange, select } = renderPanel();
    // 抽屉默认收起
    expect(screen.queryByRole("combobox", { name: "内存 至少" })).toBeNull();
    await user.click(chip(/配置与预算/));
    expect(screen.getAllByRole("combobox")).toHaveLength(6);
    await user.click(screen.getByRole("combobox", { name: "内存 至少" }));
    await user.click(await screen.findByText("2 GB+"));
    expect(onChange).toHaveBeenLastCalledWith({ ...DEFAULT_FILTERS, minRamGb: 2 });
    select({ ...DEFAULT_FILTERS, minRamGb: 2 });
    expect(screen.getByText("1")).toBeInTheDocument(); // 角标：已设 1 项
    // 满千的带宽档位按设计文档显示成 Gbps
    await user.click(screen.getByRole("combobox", { name: "带宽 至少" }));
    expect(await screen.findByText("1 Gbps+")).toBeInTheDocument();
    expect(screen.getByText("2.5 Gbps+")).toBeInTheDocument();
    expect(screen.queryByText("1000 Mbps+")).toBeNull();
  });

  it("配置抽屉里选回「不限」回传空值", async () => {
    const user = userEvent.setup();
    const { onChange, select } = renderPanel();
    await user.click(chip(/配置与预算/));
    // 选项按 role 找：没设条件的下拉当前值都显示「不限」，按文字找会撞上
    await user.click(screen.getByRole("combobox", { name: "内存 至少" }));
    await user.click(await screen.findByRole("option", { name: "2 GB+" }));
    expect(onChange).toHaveBeenLastCalledWith({ ...DEFAULT_FILTERS, minRamGb: 2 });
    select({ ...DEFAULT_FILTERS, minRamGb: 2 });
    await user.click(screen.getByRole("combobox", { name: "内存 至少" }));
    await user.click(await screen.findByRole("option", { name: "不限" }));
    expect(onChange).toHaveBeenLastCalledWith({ ...DEFAULT_FILTERS, minRamGb: null });
  });

  it("重置筛选：回调一次，并清掉输入框和还没触发的搜索", () => {
    vi.useFakeTimers();
    try {
      const { onReset, onChange } = renderPanel();
      fireEvent.change(search(), { target: { value: "abc" } });
      fireEvent.click(chip(/重置筛选/));
      expect(onReset).toHaveBeenCalledTimes(1);
      expect(search()).toHaveValue("");
      act(() => {
        vi.advanceTimersByTime(1000);
      });
      expect(onChange).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });

  it("收起后只留搜索行，展开后筛选保持", async () => {
    const user = userEvent.setup();
    const { onChange } = renderPanel({ ...DEFAULT_FILTERS, region: "US" });
    await user.click(screen.getByRole("button", { name: "收起筛选" }));
    expect(search()).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /美国/ })).toBeNull();
    expect(screen.queryByRole("button", { name: /三网优化/ })).toBeNull();
    await user.click(screen.getByRole("button", { name: "展开筛选" }));
    expect(chip(/美国/)).toHaveClass("ant-btn-primary");
    expect(onChange).not.toHaveBeenCalled();
  });

  it("斜杠和 Ctrl+K 聚焦搜索框，在输入框里按斜杠是输入字符", () => {
    renderPanel();
    const other = document.createElement("input");
    document.body.appendChild(other);
    // 焦点不在输入框上：斜杠被拦截并聚焦搜索框
    expect(fireEvent.keyDown(document.body, { key: "/" })).toBe(false);
    expect(search()).toHaveFocus();
    // 焦点在别的输入框里：不拦截，字符照常输入
    other.focus();
    expect(fireEvent.keyDown(other, { key: "/" })).toBe(true);
    expect(search()).not.toHaveFocus();
    // 在搜索框里自己按斜杠也不拦截
    search().focus();
    expect(fireEvent.keyDown(search(), { key: "/" })).toBe(true);
    expect(search()).toHaveFocus();
    // Ctrl+K 不受焦点位置限制
    expect(fireEvent.keyDown(other, { key: "k", ctrlKey: true })).toBe(false);
    expect(search()).toHaveFocus();
    other.remove();
  });

  it("输入即搜：停顿 300 毫秒才回传，回车和清空立即回传", () => {
    vi.useFakeTimers();
    try {
      const { onChange } = renderPanel();
      fireEvent.change(search(), { target: { value: "a" } });
      fireEvent.change(search(), { target: { value: "ab" } });
      act(() => {
        vi.advanceTimersByTime(299);
      });
      expect(onChange).not.toHaveBeenCalled();
      act(() => {
        vi.advanceTimersByTime(1);
      });
      // 连续输入只回传一次，值是最后一次输入
      expect(onChange).toHaveBeenCalledTimes(1);
      expect(onChange).toHaveBeenLastCalledWith({ ...DEFAULT_FILTERS, q: "ab" });
      fireEvent.change(search(), { target: { value: "abc" } });
      fireEvent.keyDown(search(), { key: "Enter", code: "Enter", keyCode: 13 });
      expect(onChange).toHaveBeenLastCalledWith({ ...DEFAULT_FILTERS, q: "abc" });
      fireEvent.change(search(), { target: { value: "" } });
      expect(onChange).toHaveBeenLastCalledWith({ ...DEFAULT_FILTERS, q: "" });
    } finally {
      vi.useRealTimers();
    }
  });

  it("中文输入法组字过程中不触发搜索", () => {
    vi.useFakeTimers();
    try {
      const { onChange } = renderPanel();
      fireEvent.compositionStart(search());
      fireEvent.change(search(), { target: { value: "xiang" } });
      act(() => {
        vi.advanceTimersByTime(1000);
      });
      // 组字中按回车是在确认候选字：也不搜
      fireEvent.keyDown(search(), { key: "Enter", code: "Enter", keyCode: 13 });
      expect(onChange).not.toHaveBeenCalled();
      fireEvent.change(search(), { target: { value: "香" } });
      fireEvent.compositionEnd(search());
      act(() => {
        vi.advanceTimersByTime(300);
      });
      expect(onChange).toHaveBeenCalledTimes(1);
      expect(onChange).toHaveBeenLastCalledWith({ ...DEFAULT_FILTERS, q: "香" });
      // 组字途中失焦、结束事件没有送达：搜索仍要能用
      fireEvent.compositionStart(search());
      fireEvent.change(search(), { target: { value: "xi" } });
      fireEvent.blur(search());
      fireEvent.change(search(), { target: { value: "x" } });
      act(() => {
        vi.advanceTimersByTime(300);
      });
      expect(onChange).toHaveBeenLastCalledWith({ ...DEFAULT_FILTERS, q: "x" });
    } finally {
      vi.useRealTimers();
    }
  });

  it("联动计数未加载时标签不带数字，已选地区仍显示", () => {
    renderPanel({ ...DEFAULT_FILTERS, region: "US" }, null);
    expect(chip(/^全部$/)).toBeInTheDocument();
    expect(chip(/美国$/)).toBeInTheDocument();
    expect(chip(/^CN2GIA$/)).toBeInTheDocument();
  });
});
