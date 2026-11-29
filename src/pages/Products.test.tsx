import { beforeEach, describe, expect, it, vi } from "vitest";
import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { App } from "antd";
import { I18nextProvider } from "react-i18next";
import i18next from "i18next";
import zhCN from "../i18n/zh-CN.json";
import type { FilterStats, VendorStat } from "../types";
import { filterStats, productsList, vendorsList } from "../api/ipc";
import Products from "./Products";

// 保留真实模块的其余导出（错误提示的格式化要用到 IpcError），只把 IPC 调用函数换成桩
vi.mock("../api/ipc", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../api/ipc")>()),
  productsList: vi.fn(),
  vendorsList: vi.fn(),
  filterStats: vi.fn(),
  watchToggle: vi.fn(),
}));
vi.mock("../api/external", () => ({ openExternal: vi.fn() }));

const vendors: VendorStat[] = [
  { key: "yunyoo", name: "云悠", logo: "", total: 57, ok: 34 },
  { key: "vmiss", name: "VMISS", logo: "", total: 11, ok: 0 },
  { key: "dmit", name: "DMIT", logo: "", total: 2, ok: 2 },
];

const stats: FilterStats = {
  regionTotal: 60,
  regions: [
    { code: "US", count: 40 },
    { code: "JP", count: 20 },
  ],
  routeTotal: 60,
  routes: [
    { tag: "CN2GIA", count: 12 },
    { tag: "9929", count: 0 },
  ],
};

beforeEach(() => {
  // 总数 60：每页 24 条，共 3 页
  vi.mocked(productsList).mockReset().mockResolvedValue({ total: 60, items: [] });
  vi.mocked(vendorsList).mockReset().mockResolvedValue(vendors);
  vi.mocked(filterStats).mockReset().mockResolvedValue(stats);
});

/** 渲染库存页：页面用到 antd 的全局提示与多语言，需要两层 Provider */
function renderPage() {
  const i18n = i18next.createInstance();
  void i18n.init({
    lng: "zh-CN",
    resources: { "zh-CN": { translation: zhCN } },
    interpolation: { escapeValue: false },
  });
  return render(
    <App>
      <I18nextProvider i18n={i18n}>
        <Products />
      </I18nextProvider>
    </App>,
  );
}

/** 等到最近一次库存查询带上给定条件。输入即搜要等 300 毫秒防抖，默认 1 秒超时余量不够 */
const lastQueryHas = (query: object) =>
  waitFor(() => expect(productsList).toHaveBeenLastCalledWith(expect.objectContaining(query)), {
    timeout: 3000,
  });

// 页面级测试要渲染整页并多次模拟点击，单条最长约 5 秒；全局上限 20 秒在较慢的机器上余量不足
describe("Products", { timeout: 60_000 }, () => {
  it("未选商家时不带商家条件", async () => {
    renderPage();
    await screen.findByText("共 60 款");
    expect(productsList).toHaveBeenLastCalledWith(
      expect.objectContaining({ vendors: null, offset: 0 }),
    );
  });

  it("勾选商家后带商家条件并回到第一页", async () => {
    const user = userEvent.setup();
    renderPage();
    await screen.findByText("共 60 款");
    await user.click(screen.getByTitle("2")); // 分页条第 2 页
    await lastQueryHas({ offset: 24 });
    await user.click(await screen.findByRole("checkbox", { name: "云悠" }));
    // 结果集变小后回到第 1 页，避免当前页越界
    await lastQueryHas({ vendors: ["yunyoo"], offset: 0 });
  });

  it("点「全部」后恢复不带商家条件", async () => {
    const user = userEvent.setup();
    renderPage();
    await user.click(await screen.findByRole("checkbox", { name: "云悠" }));
    await lastQueryHas({ vendors: ["yunyoo"] });
    await user.click(screen.getByRole("radio", { name: /全部 \(ALL\)/ }));
    await lastQueryHas({ vendors: null });
  });

  it("收起侧栏不触发重新查询，展开后已选保持", async () => {
    const user = userEvent.setup();
    renderPage();
    await user.click(await screen.findByRole("checkbox", { name: "云悠" }));
    await lastQueryHas({ vendors: ["yunyoo"] });
    vi.mocked(productsList).mockClear();
    await user.click(screen.getByRole("button", { name: "收起" }));
    expect(screen.getByRole("button", { name: "展开" })).toBeInTheDocument();
    expect(productsList).not.toHaveBeenCalled();
    await user.click(screen.getByRole("button", { name: "展开" }));
    expect(screen.getByRole("checkbox", { name: "云悠" })).toBeChecked();
    expect(productsList).not.toHaveBeenCalled();
  });

  it("顶部筛选条不再有商家下拉", async () => {
    const { container } = renderPage();
    await screen.findByText("共 60 款");
    // 按占位文字判断，不数下拉框总数：分页条的“每页条数”也是一个下拉
    const placeholders = Array.from(
      container.querySelectorAll(".ant-select-selection-placeholder"),
    ).map((e) => e.textContent);
    expect(placeholders).not.toContain("商家");
  });

  it("商家列表加载失败时给出提示，主列表照常", async () => {
    vi.mocked(vendorsList).mockRejectedValue(new Error("商家列表挂了"));
    renderPage();
    expect(await screen.findByText("共 60 款")).toBeInTheDocument();
    // 失败不能悄悄吞掉：用户要看到提示，而不是一个只有「全部」的空侧栏
    expect(await screen.findByText("商家列表挂了")).toBeInTheDocument();
  });

  it("筛选计数加载失败时给出提示，主列表照常", async () => {
    vi.mocked(filterStats).mockRejectedValue(new Error("筛选计数挂了"));
    renderPage();
    expect(await screen.findByText("共 60 款")).toBeInTheDocument();
    // 失败不能悄悄吞掉：用户要看到提示，而不是一组不带数字的标签
    expect(await screen.findByText("筛选计数挂了")).toBeInTheDocument();
  });

  it("场景条件带进查询并回到第一页", async () => {
    const user = userEvent.setup();
    renderPage();
    await screen.findByText("共 60 款");
    await user.click(screen.getByTitle("2")); // 分页条第 2 页
    await lastQueryHas({ offset: 24 });
    await user.click(screen.getByRole("button", { name: "三网优化" }));
    // 结果集变了就回第 1 页，避免当前页越界
    await lastQueryHas({ scenes: ["china_opt"], offset: 0 });
    // 联动计数按同一组条件查
    expect(filterStats).toHaveBeenLastCalledWith(expect.objectContaining({ scenes: ["china_opt"] }));
    // 但只带筛选条件，不带排序和分页
    const statsCalls = vi.mocked(filterStats).mock.calls;
    const statsQuery = statsCalls[statsCalls.length - 1]?.[0];
    expect(statsQuery).not.toHaveProperty("sort");
    expect(statsQuery).not.toHaveProperty("limit");
    expect(statsQuery).not.toHaveProperty("offset");
  });

  it("选商家后地区和线路条件保持", async () => {
    const user = userEvent.setup();
    renderPage();
    await screen.findByText("共 60 款");
    await user.click(screen.getByRole("button", { name: /美国/ }));
    await lastQueryHas({ region: "US" });
    await user.click(screen.getByRole("button", { name: /^CN2GIA/ }));
    await lastQueryHas({ region: "US", route: "CN2GIA" });
    await user.click(await screen.findByRole("checkbox", { name: "云悠" }));
    // 商家是独立的一组条件，不冲掉筛选面板里的地区和线路
    await lastQueryHas({ vendors: ["yunyoo"], region: "US", route: "CN2GIA" });
  });

  it("重置筛选清空全部条件含商家，排序不动", async () => {
    const user = userEvent.setup();
    renderPage();
    await screen.findByText("共 60 款");
    // 先换成非默认排序，否则分不清排序是「没动」还是「被重置回默认」。
    // 排序下拉在结果行里，没有可访问名称，按所在的行找（分页条的每页条数也是下拉）
    await user.click(within(screen.getByText("共 60 款").parentElement!).getByRole("combobox"));
    await user.click(await screen.findByText("价格从低到高"));
    await lastQueryHas({ sort: "price_asc" });
    await user.click(screen.getByRole("button", { name: "三网优化" }));
    await lastQueryHas({ scenes: ["china_opt"] });
    await user.click(screen.getByRole("button", { name: /美国/ }));
    await lastQueryHas({ region: "US" });
    await user.click(await screen.findByRole("checkbox", { name: "云悠" }));
    await lastQueryHas({ vendors: ["yunyoo"] });
    await user.click(screen.getByRole("button", { name: /重置筛选/ }));
    await lastQueryHas({
      vendors: null,
      region: null,
      route: null,
      scenes: [],
      q: null,
      offset: 0,
      sort: "price_asc",
    });
    expect(screen.getByRole("checkbox", { name: "云悠" })).not.toBeChecked();
  });

  it("关键词只有空格时不带关键词", async () => {
    const user = userEvent.setup();
    renderPage();
    await screen.findByText("共 60 款");
    const search = screen.getByPlaceholderText(/搜索商家、套餐/);
    await user.type(search, "cn2");
    await lastQueryHas({ q: "cn2" });
    vi.mocked(productsList).mockClear();
    await user.clear(search);
    await user.type(search, "  ");
    // 清空立即查一次，空格停顿后至少再查一次
    await waitFor(() => expect(vi.mocked(productsList).mock.calls.length).toBeGreaterThanOrEqual(2), {
      timeout: 3000,
    });
    // 纯空格等同没有关键词
    expect(vi.mocked(productsList).mock.calls.every(([query]) => query.q === null)).toBe(true);
  });
});
