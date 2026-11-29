import {
  useEffect,
  useRef,
  useState,
  type ChangeEvent,
  type CompositionEvent,
  type CSSProperties,
  type KeyboardEvent as ReactKeyboardEvent,
  type ReactNode,
} from "react";
import { Badge, Button, Card, Input, Select, type InputRef } from "antd";
import {
  DownOutlined,
  SearchOutlined,
  SlidersOutlined,
  UndoOutlined,
  UpOutlined,
} from "@ant-design/icons";
import { useTranslation } from "react-i18next";
import { ROUTE_TAGS, type FilterStats } from "../types";

export type Status = "all" | "in" | "out";

export interface Filters {
  q: string;
  status: Status;
  watch: boolean;
  scenes: string[];
  region: string | null;
  route: string | null;
  minCpu: number | null;
  minRamGb: number | null;
  minDiskGb: number | null;
  minBandwidthMbps: number | null;
  minTrafficGb: number | null;
  maxMonthlyCny: number | null;
}

/** q 为空串、status 为 all、watch 为 false、scenes 为空数组，其余 null */
export const DEFAULT_FILTERS: Filters = {
  q: "",
  status: "all",
  watch: false,
  scenes: [],
  region: null,
  route: null,
  minCpu: null,
  minRamGb: null,
  minDiskGb: null,
  minBandwidthMbps: null,
  minTrafficGb: null,
  maxMonthlyCny: null,
};

/** 配置与预算里的六个数值条件 */
type NumericField =
  | "minCpu"
  | "minRamGb"
  | "minDiskGb"
  | "minBandwidthMbps"
  | "minTrafficGb"
  | "maxMonthlyCny";

/** 「不限」不是数值，用字符串哨兵，和 0.5 这类档位区分开 */
const ANY = "any";
/** 输入停顿多久才回传搜索词 */
const SEARCH_DEBOUNCE_MS = 300;
/** 地区行收起时露出的分组数，多出来的收进「更多地区」 */
const COLLAPSED_REGION_COUNT = 11;

/** 地区分组代码 → 旗标；表里没有的代码用 🌍 */
const REGION_FLAGS: Record<string, string> = {
  HK: "🇭🇰", US: "🇺🇸", JP: "🇯🇵", SG: "🇸🇬",
  DE: "🇩🇪", GB: "🇬🇧", NL: "🇳🇱", CA: "🇨🇦",
  TW: "🇹🇼", MY: "🇲🇾", KR: "🇰🇷", FI: "🇫🇮",
  TR: "🇹🇷", FR: "🇫🇷", CH: "🇨🇭", AU: "🇦🇺",
  BR: "🇧🇷", PL: "🇵🇱", ID: "🇮🇩", RO: "🇷🇴",
  MO: "🇲🇴", TOY: "🧸", BLIND: "📦", EVENT: "🎁",
  MULTI: "🌏", OTHER: "🌍",
};

/** 走 scenes 白名单的六个场景标签：回传给后端的场景标识 → 文案键 */
const SCENE_CHIPS = [
  { id: "china_opt", labelKey: "products.scene.chinaOpt" },
  { id: "apac", labelKey: "products.scene.apac" },
  { id: "eu_us", labelKey: "products.scene.euUs" },
  { id: "isp_home", labelKey: "products.scene.ispHome" },
  { id: "has_promo", labelKey: "products.scene.hasPromo" },
  { id: "has_review", labelKey: "products.scene.hasReview" },
];

/** 三个中文线路标签走文案键；其余标签本身就是展示文案 */
const ROUTE_LABEL_KEYS: Record<string, string> = {
  "直连优化": "products.routes.direct",
  "移动优化": "products.routes.mobile",
  "国际线路": "products.routes.international",
};

/** 档位：value 是回传给后端的数，n 是文案里显示的数（如 1024 GB 显示成 1 TB） */
interface Rank {
  value: number;
  n: number;
  labelKey: string;
}

/** 回传值和显示值相同的一组档位 */
function ranks(labelKey: string, ...values: number[]): Rank[] {
  return values.map((v) => ({ value: v, n: v, labelKey }));
}

/** 配置与预算的六个下拉，顺序即展示顺序 */
const CONFIG_FIELDS: { field: NumericField; id: string; labelKey: string; options: Rank[] }[] = [
  {
    field: "minCpu",
    id: "filter-cpu",
    labelKey: "products.filter.cpu",
    options: ranks("products.filter.coresAtLeast", 1, 2, 4, 8, 16),
  },
  {
    field: "minRamGb",
    id: "filter-ram",
    labelKey: "products.filter.ram",
    options: [
      { value: 0.5, n: 512, labelKey: "products.filter.mbAtLeast" },
      ...ranks("products.filter.gbAtLeast", 1, 2, 4, 8, 16),
    ],
  },
  {
    field: "minDiskGb",
    id: "filter-disk",
    labelKey: "products.filter.disk",
    options: ranks("products.filter.gbAtLeast", 10, 20, 40, 80, 160),
  },
  {
    field: "minBandwidthMbps",
    id: "filter-bandwidth",
    labelKey: "products.filter.bandwidth",
    // 满 1000 Mbps 的档位按设计文档显示成 Gbps，回传给后端的仍是 Mbps
    options: [
      ...ranks("products.filter.mbpsAtLeast", 100, 200, 500),
      { value: 1000, n: 1, labelKey: "products.filter.gbpsAtLeast" },
      { value: 2500, n: 2.5, labelKey: "products.filter.gbpsAtLeast" },
    ],
  },
  {
    field: "minTrafficGb",
    id: "filter-traffic",
    labelKey: "products.filter.traffic",
    options: [
      { value: 500, n: 500, labelKey: "products.filter.gbAtLeast" },
      ...ranks("products.filter.tbAtLeast", 1, 2, 5).map((r) => ({ ...r, value: r.n * 1024 })),
    ],
  },
  {
    field: "maxMonthlyCny",
    id: "filter-budget",
    labelKey: "products.filter.budget",
    options: ranks("products.filter.budgetAtMost", 30, 60, 100, 200),
  },
];

/** 搜索行：大搜索框占满，右侧三个按钮 */
const searchRowStyle: CSSProperties = { display: "flex", alignItems: "center", gap: 8 };

/** 搜索框占满搜索行的剩余宽度；minWidth: 0 让它在窄窗口下能跟着收缩 */
const searchStyle: CSSProperties = { flex: 1, minWidth: 0 };

/** 搜索框右侧的「/」键帽 */
const kbdStyle: CSSProperties = {
  border: "1px solid #d9d9d9",
  borderRadius: 4,
  padding: "0 4px",
  fontSize: 11,
  lineHeight: "16px",
  color: "#999",
  fontFamily: "inherit",
};

/** 标签行：行标签定宽靠上，标签容器可换行 */
const rowStyle: CSSProperties = {
  display: "flex",
  alignItems: "flex-start",
  gap: 8,
  marginTop: 8,
};
// 列宽要放得下英文的 Scenes / Region；中文标签短，和第一个标签之间会多些留白
const rowLabelStyle: CSSProperties = {
  flexShrink: 0,
  width: 48,
  whiteSpace: "nowrap",
  fontSize: 12,
  color: "#666",
  lineHeight: "24px",
};
const chipsStyle: CSSProperties = { display: "flex", flexWrap: "wrap", gap: 6 };

/** 标签末尾的联动计数 */
const chipCountStyle: CSSProperties = { fontSize: 11, marginLeft: 4 };

/** 配置与预算抽屉 */
const drawerStyle: CSSProperties = {
  display: "grid",
  gridTemplateColumns: "repeat(auto-fit, minmax(150px, 1fr))",
  gap: 12,
  marginTop: 12,
  paddingTop: 12,
  borderTop: "1px solid #f0f0f0",
};
const fieldLabelStyle: CSSProperties = {
  display: "block",
  fontSize: 12,
  color: "#666",
  marginBottom: 4,
};

/** 标签行：左侧行标签 + 右侧可换行的标签 */
function ChipRow({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div style={rowStyle}>
      <span style={rowLabelStyle}>{label}</span>
      <div style={chipsStyle}>{children}</div>
    </div>
  );
}

/** 筛选标签。交给 antd 的 children 一律在这里包成片段：子节点是恰好两个汉字的字符串时
 *  （如「全部」）antd 会自动插空格，可访问名称就对不上了 */
function Chip({
  selected,
  onClick,
  count,
  children,
}: {
  selected?: boolean;
  onClick: () => void;
  /** 联动计数；没加载到时不传，标签不带数字 */
  count?: number;
  children: ReactNode;
}) {
  return (
    <Button
      shape="round"
      size="small"
      type={selected ? "primary" : "default"}
      // 选中与否不能只靠颜色区分：读屏软件靠 aria-pressed 读出「已按下」
      aria-pressed={!!selected}
      onClick={onClick}
    >
      <>
        {children}
        {count !== undefined && <span style={chipCountStyle}>{count}</span>}
      </>
    </Button>
  );
}

/** 库存页筛选面板：大搜索框 + 场景、地区、线路三行标签 + 可收起的配置与预算。
 *  只持有界面状态（输入框文字、展开与否），筛选值由调用方持有，变化一律经 onChange 回传 */
export function FilterPanel({
  stats,
  value,
  onChange,
  onReset,
}: {
  /** 联动计数；未加载到或加载失败时为 null，标签不带数字 */
  stats: FilterStats | null;
  value: Filters;
  /** 任一筛选变化后回传完整的新状态（面板内部状态不算） */
  onChange: (next: Filters) => void;
  /** 点「重置筛选」：面板已清掉输入框和未触发的搜索，筛选状态由调用方重置 */
  onReset: () => void;
}) {
  const { t } = useTranslation();
  const [keyword, setKeyword] = useState(value.q);
  const [regionsExpanded, setRegionsExpanded] = useState(false);
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [collapsed, setCollapsed] = useState(false);
  // 组字中不排搜索；timer 存等待触发的搜索
  const composing = useRef(false);
  const timer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  const searchRef = useRef<InputRef>(null);
  // 定时器触发时拿到的是排搜索那一轮渲染的闭包，value 可能已经过期：从 ref 取最新的
  const latest = useRef({ value, onChange });
  latest.current = { value, onChange };

  const reportSearch = (q: string) => latest.current.onChange({ ...latest.current.value, q });

  // 空串等同清空，立即回传；其余等停顿 300 毫秒，连续输入只回传最后一次
  const queueSearch = (q: string) => {
    clearTimeout(timer.current);
    if (q === "") reportSearch(q);
    else timer.current = setTimeout(() => reportSearch(q), SEARCH_DEBOUNCE_MS);
  };

  // 卸载后不再触发等待中的搜索
  useEffect(() => () => clearTimeout(timer.current), []);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      const tag = (e.target as HTMLElement | null)?.tagName;
      // 斜杠落在别的输入框里是正常输入，不拦
      const slash = e.key === "/" && tag !== "INPUT" && tag !== "TEXTAREA" && tag !== "SELECT";
      const ctrlK = (e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k";
      if (!slash && !ctrlK) return;
      e.preventDefault();
      searchRef.current?.focus();
      searchRef.current?.select();
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, []);

  const onSearchChange = (e: ChangeEvent<HTMLInputElement>) => {
    setKeyword(e.target.value);
    // 组字过程中的每次变化都不是最终文本，等 compositionend 再搜
    if (!composing.current) queueSearch(e.target.value);
  };

  const onCompositionEnd = (e: CompositionEvent<HTMLInputElement>) => {
    composing.current = false;
    queueSearch(e.currentTarget.value);
  };

  // 组字途中失焦（点别处、切窗口）时结束事件可能不来：失焦就复位标志，
  // 否则之后每次输入和回车都不再搜
  const onSearchBlur = () => {
    composing.current = false;
  };

  const onPressEnter = (e: ReactKeyboardEvent<HTMLInputElement>) => {
    // 组字中按回车是在确认候选字，不是要搜索：等 compositionend 再搜
    if (composing.current) return;
    clearTimeout(timer.current);
    reportSearch(e.currentTarget.value);
  };

  // 只清输入框、还没触发的搜索和组字标志；筛选状态由调用方重置
  const reset = () => {
    clearTimeout(timer.current);
    composing.current = false;
    setKeyword("");
    onReset();
  };

  // 「仅看有货」「只看售罄」共用 status：一个在 all↔in、一个在 all↔out 间切换，天然互斥
  const toggleStatus = (status: Status) =>
    onChange({ ...value, status: value.status === status ? "all" : status });
  const toggleWatch = () => onChange({ ...value, watch: !value.watch });
  // 场景多选：移出白名单，或加在末尾
  const toggleScene = (id: string) =>
    onChange({
      ...value,
      scenes: value.scenes.includes(id) ? value.scenes.filter((s) => s !== id) : [...value.scenes, id],
    });

  const regions = stats?.regions ?? [];
  // 收起时只露前 11 个；已选中的分组排在后面也要补上，否则看不出当前筛的是哪个地区
  const head = regionsExpanded ? regions : regions.slice(0, COLLAPSED_REGION_COUNT);
  const shownRegions =
    value.region !== null && !head.some((r) => r.code === value.region)
      ? [...head, regions.find((r) => r.code === value.region) ?? { code: value.region, count: 0 }]
      : head;
  // 「更多地区」的数量按真正收起的算：收起时补在末尾的已选分组已经显示出来了，不能再算进「更多」里。
  // 收起时算出来是 0（被收起的恰好只有已选中的那个）就不显示这个按钮；展开后照旧显示「收起地区」
  const hiddenRegionCount = regions.length - shownRegions.length;
  // 已选中的标签再点不回调；没选地区时点「全部」也不回调，免得白查一次
  const selectRegion = (code: string) => {
    if (value.region !== code) onChange({ ...value, region: code });
  };
  const selectAllRegions = () => {
    if (value.region !== null) onChange({ ...value, region: null });
  };
  const selectRoute = (tag: string) => {
    if (value.route !== tag) onChange({ ...value, route: tag });
  };
  const selectAllRoutes = () => {
    if (value.route !== null) onChange({ ...value, route: null });
  };
  const routeCount = (tag: string) => stats?.routes.find((r) => r.tag === tag)?.count ?? 0;

  const setCount = CONFIG_FIELDS.filter((f) => value[f.field] !== null).length;
  const toggleLabel = collapsed ? t("products.filter.expand") : t("products.filter.collapse");

  return (
    <Card size="small">
      <div style={searchRowStyle}>
        <Input
          ref={searchRef}
          style={searchStyle}
          prefix={<SearchOutlined />}
          suffix={<kbd style={kbdStyle}>/</kbd>}
          allowClear
          placeholder={t("products.searchPlaceholder")}
          value={keyword}
          onChange={onSearchChange}
          onCompositionStart={() => {
            composing.current = true;
          }}
          onCompositionEnd={onCompositionEnd}
          onBlur={onSearchBlur}
          onPressEnter={onPressEnter}
        />
        {/* 角标是已设的配置项数，为 0 时 antd 不显示 */}
        <Badge count={setCount} size="small">
          <Button
            type={drawerOpen || setCount > 0 ? "primary" : "default"}
            icon={<SlidersOutlined />}
            onClick={() => setDrawerOpen((open) => !open)}
          >
            {t("products.filter.configBudget")}
          </Button>
        </Badge>
        <Button icon={<UndoOutlined />} onClick={reset}>
          {t("products.filter.reset")}
        </Button>
        <Button
          type="text"
          icon={collapsed ? <DownOutlined /> : <UpOutlined />}
          aria-label={toggleLabel}
          title={toggleLabel}
          onClick={() => setCollapsed((c) => !c)}
        />
      </div>

      {collapsed ? null : (
        <>
          <ChipRow label={t("products.filter.sceneLabel")}>
            <Chip selected={value.status === "in"} onClick={() => toggleStatus("in")}>
              {t("products.scene.inStock")}
            </Chip>
            <Chip selected={value.status === "out"} onClick={() => toggleStatus("out")}>
              {t("products.scene.outStock")}
            </Chip>
            <Chip selected={value.watch} onClick={toggleWatch}>
              {t("products.watchOnly")}
            </Chip>
            {SCENE_CHIPS.map((s) => (
              <Chip key={s.id} selected={value.scenes.includes(s.id)} onClick={() => toggleScene(s.id)}>
                {t(s.labelKey)}
              </Chip>
            ))}
          </ChipRow>

          <ChipRow label={t("products.region")}>
            <Chip selected={value.region === null} onClick={selectAllRegions} count={stats?.regionTotal}>
              {t("common.all")}
            </Chip>
            {shownRegions.map((r) => (
              <Chip
                key={r.code}
                selected={value.region === r.code}
                onClick={() => selectRegion(r.code)}
                count={stats ? r.count : undefined}
              >
                {REGION_FLAGS[r.code] ?? "🌍"}
                {t(`products.regions.${r.code}`, { defaultValue: r.code })}
              </Chip>
            ))}
            {regions.length > COLLAPSED_REGION_COUNT && (regionsExpanded || hiddenRegionCount > 0) && (
              <Chip onClick={() => setRegionsExpanded((expanded) => !expanded)}>
                {regionsExpanded
                  ? t("products.filter.fewerRegions")
                  : t("products.filter.moreRegions", { count: hiddenRegionCount })}
              </Chip>
            )}
          </ChipRow>

          <ChipRow label={t("products.route")}>
            <Chip selected={value.route === null} onClick={selectAllRoutes} count={stats?.routeTotal}>
              {t("products.filter.allRoutes")}
            </Chip>
            {ROUTE_TAGS.map((tag) => {
              const count = routeCount(tag);
              // 计数加载到以后，没有套餐的标签不占位；已选中的照常显示，免得看不出筛选还在
              if (stats && count === 0 && value.route !== tag) return null;
              return (
                <Chip
                  key={tag}
                  selected={value.route === tag}
                  onClick={() => selectRoute(tag)}
                  count={stats ? count : undefined}
                >
                  {ROUTE_LABEL_KEYS[tag] ? t(ROUTE_LABEL_KEYS[tag]) : tag}
                </Chip>
              );
            })}
          </ChipRow>

          {drawerOpen && (
            <div style={drawerStyle}>
              {CONFIG_FIELDS.map((f) => (
                <div key={f.id}>
                  <label htmlFor={f.id} style={fieldLabelStyle}>
                    {t(f.labelKey)}
                  </label>
                  <Select
                    id={f.id}
                    style={{ width: "100%" }}
                    // 档位只有六七个，关掉虚拟滚动，选项全部真实渲染。虚拟模式下 antd 另有一份
                    // 隐藏的无障碍节点（文本是选项的原始值，如 1 GB+ 是「1」），测试按文字找角标数字会撞上
                    virtual={false}
                    value={value[f.field] ?? ANY}
                    onChange={(v) => onChange({ ...value, [f.field]: v === ANY ? null : v })}
                    options={[
                      { value: ANY, label: t("products.filter.unlimited") },
                      ...f.options.map((o) => ({ value: o.value, label: t(o.labelKey, { n: o.n }) })),
                    ]}
                  />
                </div>
              ))}
            </div>
          )}
        </>
      )}
    </Card>
  );
}
