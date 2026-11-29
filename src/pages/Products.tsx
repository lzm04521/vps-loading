import { useCallback, useEffect, useState } from "react";
import { App, Card, Pagination, Select, Space } from "antd";
import { useTranslation } from "react-i18next";
import type { FilterStats, ProductPage, ProductQuery, VendorStat } from "../types";
import { filterStats, productsList, vendorsList } from "../api/ipc";
import { ipcErrorMessage } from "../i18n/errors";
import { DEFAULT_FILTERS, FilterPanel, type Filters } from "../components/FilterPanel";
import { ProductCard } from "../components/ProductCard";
import { VendorFilter } from "../components/VendorFilter";

const DEFAULT_PAGE_SIZE = 24;
const PAGE_SIZE_OPTIONS = [24, 48, 96, 200, 500, 1000];

export default function Products() {
  const { t } = useTranslation();
  const { message } = App.useApp();
  const [page, setPage] = useState<ProductPage>({ total: 0, items: [] });
  const [vendors, setVendors] = useState<VendorStat[]>([]);
  const [loading, setLoading] = useState(false);

  const [filters, setFilters] = useState<Filters>(DEFAULT_FILTERS);
  // 筛选标签上的联动计数；未加载到或加载失败时为 null，标签不带数字
  const [stats, setStats] = useState<FilterStats | null>(null);
  const [vendor, setVendor] = useState<string[]>([]);
  const [sort, setSort] = useState("default");
  const [current, setCurrent] = useState(1);
  const [pageSize, setPageSize] = useState(DEFAULT_PAGE_SIZE);

  const reload = useCallback(async () => {
    setLoading(true);
    // 筛选条件；商家在侧栏单独选，所以在这里并入
    const filterQuery: Partial<ProductQuery> = {
      status: filters.status,
      vendors: vendor.length ? vendor : null,
      region: filters.region,
      q: filters.q.trim() || null,
      // 最低价、最高价是后端保留的字段，页面已没有对应控件，固定传 null
      minPrice: null,
      maxPrice: null,
      watch: filters.watch,
      scenes: filters.scenes,
      route: filters.route,
      minCpu: filters.minCpu,
      minRamGb: filters.minRamGb,
      minDiskGb: filters.minDiskGb,
      minBandwidthMbps: filters.minBandwidthMbps,
      minTrafficGb: filters.minTrafficGb,
      maxMonthlyCny: filters.maxMonthlyCny,
    };
    // 联动计数另起一个 Promise，不进下面列表的 try：它失败不影响主列表，只把计数清掉并提示
    void filterStats(filterQuery).then(setStats, (e) => {
      setStats(null);
      message.error(ipcErrorMessage(e, t));
    });
    try {
      const result = await productsList({
        ...filterQuery,
        sort,
        limit: pageSize,
        offset: (current - 1) * pageSize,
      });
      setPage(result);
    } catch (e) {
      message.error(ipcErrorMessage(e, t));
    } finally {
      setLoading(false);
    }
  }, [filters, vendor, sort, current, pageSize, message, t]);

  useEffect(() => {
    void reload();
  }, [reload]);

  useEffect(() => {
    // 商家列表加载失败要提示，不能悄悄当成没有商家
    void vendorsList().then(setVendors, (e) => message.error(ipcErrorMessage(e, t)));
  }, [message, t]);

  const resetPage = () => setCurrent(1);

  /** 筛选面板上改了条件：合并进筛选状态并回到第 1 页 */
  const patch = (next: Partial<Filters>) => {
    setFilters((f) => ({ ...f, ...next }));
    resetPage();
  };

  /** 「重置筛选」：面板条件回到默认，侧栏已选商家一并清掉；排序和每页条数不动 */
  const resetFilters = () => {
    setFilters(DEFAULT_FILTERS);
    setVendor([]);
    resetPage();
  };

  const content = (
    <Space direction="vertical" size={12} style={{ flex: 1, minWidth: 0 }}>
      <FilterPanel value={filters} stats={stats} onChange={patch} onReset={resetFilters} />

      <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between" }}>
        <span>{t("products.resultCount", { total: page.total })}</span>
        <Select
          style={{ width: 170 }}
          value={sort}
          onChange={(v) => {
            setSort(v);
            resetPage();
          }}
          options={Object.entries({
            default: t("products.sorts.default"),
            price_asc: t("products.sorts.price_asc"),
            price_desc: t("products.sorts.price_desc"),
            change: t("products.sorts.change"),
            name: t("products.sorts.name"),
            vendor: t("products.sorts.vendor"),
          }).map(([value, label]) => ({ value, label }))}
        />
      </div>

      {page.items.length === 0 && !loading ? (
        <Card size="small">{t("products.noResults")}</Card>
      ) : (
        <div
          style={{
            display: "grid",
            // 按内容区宽度自动排列：每列至少 264px（卡片约 250px），最多 4 列；
            // 侧栏收放改变内容区宽度，列数自动增减
            gridTemplateColumns: "repeat(auto-fill, minmax(max(264px, calc(25% - 9px)), 1fr))",
            gap: 12,
          }}
        >
          {page.items.map((p) => (
            <ProductCard key={p.id} product={p} onWatchChanged={() => void reload()} />
          ))}
        </div>
      )}

      <Pagination
        current={current}
        pageSize={pageSize}
        total={page.total}
        showSizeChanger
        pageSizeOptions={PAGE_SIZE_OPTIONS}
        onChange={(p, sz) => {
          // 切换每页条数后回到第 1 页，避免高页码 offset 越界
          if (sz !== pageSize) {
            setPageSize(sz);
            setCurrent(1);
          } else {
            setCurrent(p);
          }
        }}
      />
    </Space>
  );

  return (
    <div style={{ display: "flex", alignItems: "flex-start", gap: 12 }}>
      <VendorFilter
        vendors={vendors}
        selected={vendor}
        onChange={(next) => {
          setVendor(next);
          resetPage();
        }}
      />
      {content}
    </div>
  );
}
