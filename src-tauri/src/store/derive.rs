//! 库存筛选面板的派生规则：从存库的列现算筛选用的数值与标记（规格数值、月均价、地区分组、线路、场景）。
//! 规则移植自上游 kyoa.de 页面脚本，中文转录见设计文档 §1.1–§1.5；纯函数、无 IO、查询时现算。

use crate::model::{RouteTag, Scene};
use serde_json::{Map, Value};

// ---------- 规格数值（§1.1） ----------

/// 流量「不限 / 无限」时的取值
const UNLIMITED_TRAFFIC_GB: f64 = 999999.0;

/// 流量视为不限的记号；英文不分大小写
const UNLIMITED_MARKS: [&str; 4] = ["不限", "无限", "unmetered", "unlimited"];

/// 规格数值；取不到数字为 0，流量「不限」为 999999
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpecNumbers {
    pub cpu: f64,
    pub ram_gb: f64,
    pub disk_gb: f64,
    pub bandwidth_mbps: f64,
    pub traffic_gb: f64,
}

/// 从 `spec_json` 取 CPU 核数、内存 GB、存储 GB、带宽 Mbps、流量 GB。
/// 不是 JSON 对象时当空对象，各项为 0。
/// 一个槽位有多个键时取存库键序里靠前的那个：采集端存库时键已按键名排序，和上游按文档顺序取第一个不同；
/// 2026-11-30 只读核对，906 个在售商品里没有这样的行。
pub fn spec_numbers(spec_json: &str) -> SpecNumbers {
    // 各槽位取第一个命中的键，后面的键不再生效
    let mut cpu = None;
    let mut ram_gb = None;
    let mut disk_gb = None;
    let mut bandwidth_mbps = None;
    let mut traffic_gb = None;
    for (label, text) in spec_entries(spec_json) {
        if is_label(&label, &["CPU", "处理器"]) {
            // 核数不换算
            fill_slot(&mut cpu, &text, |value, _| value);
        } else if is_label(&label, &["内存", "RAM"]) {
            fill_slot(&mut ram_gb, &text, gigabytes);
        } else if is_label(&label, &["存储", "硬盘", "磁盘", "DISK"]) {
            fill_slot(&mut disk_gb, &text, gigabytes);
        } else if is_label(&label, &["带宽", "BANDWIDTH"]) {
            fill_slot(&mut bandwidth_mbps, &text, mbps);
        } else if is_label(&label, &["流量", "TRAFFIC"]) && traffic_gb.is_none() {
            traffic_gb = Some(traffic_gb_of(&text));
        }
    }
    SpecNumbers {
        cpu: cpu.unwrap_or(0.0),
        ram_gb: ram_gb.unwrap_or(0.0),
        disk_gb: disk_gb.unwrap_or(0.0),
        bandwidth_mbps: bandwidth_mbps.unwrap_or(0.0),
        traffic_gb: traffic_gb.unwrap_or(0.0),
    }
}

/// 把 `spec_json` 展开成（标签, 文本）列表：键名去掉开头的非字母数字字符（emoji、空格）得到标签，
/// 值转成字符串并去掉首尾空白；空值跳过。不是 JSON 对象时当空对象，不报错。
fn spec_entries(spec_json: &str) -> Vec<(String, String)> {
    let map: Map<String, Value> = serde_json::from_str(spec_json).unwrap_or_default();
    map.into_iter()
        .filter_map(|(key, value)| {
            let text = match value {
                Value::String(s) => s,
                // null 是空值
                Value::Null => return None,
                // 数字、布尔取显示文本；数组、对象取 JSON 文本
                other => other.to_string(),
            };
            let text = text.trim();
            if text.is_empty() {
                return None;
            }
            let label = key.trim_start_matches(|c: char| !c.is_alphanumeric());
            Some((label.to_string(), text.to_string()))
        })
        .collect()
}

/// 标签是否命中清单里的某个名字（英文不分大小写）
fn is_label(label: &str, names: &[&str]) -> bool {
    names.iter().any(|&name| label.eq_ignore_ascii_case(name))
}

/// 槽位还没被占用时，取文本里第一个数字、连同后面的单位换算后写入；取不到数字为 0
fn fill_slot(slot: &mut Option<f64>, text: &str, convert: fn(f64, &str) -> f64) {
    if slot.is_some() {
        return;
    }
    *slot = Some(match first_number(text) {
        Some((value, rest)) => convert(value, unit_after(rest)),
        None => 0.0,
    });
}

/// 找文本里第一个「整数或小数」（相当于 `\d+(?:\.\d+)?`），返回数值和数字后面的剩余文本。
/// 不引入正则库，手写扫描。
fn first_number(text: &str) -> Option<(f64, &str)> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() && !bytes[i].is_ascii_digit() {
        i += 1;
    }
    let start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    // 小数点后面紧跟数字才算小数
    if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    }
    let value = text.get(start..i)?.parse::<f64>().ok()?;
    Some((value, &text[i..]))
}

/// 数字后面的单位：跳过空白后连续的英文字母（`1.5TB` → `TB`，`2 核` → 空）
fn unit_after(rest: &str) -> &str {
    let rest = rest.trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(rest.len());
    &rest[..end]
}

/// 内存 / 存储 / 流量：单位按前缀匹配、不分大小写（同上游）：以 T 开头乘 1024，以 M 开头除以 1024，
/// 其余（含 G 开头和没有单位）按 GB；如 `512MiB` → 0.5、`1.5TiB` → 1536、`500GiB` → 500
fn gigabytes(value: f64, unit: &str) -> f64 {
    if unit.starts_with(['T', 't']) {
        value * 1024.0
    } else if unit.starts_with(['M', 'm']) {
        value / 1024.0
    } else {
        value
    }
}

/// 带宽：单位以 G 开头（Gbps、Gb、G、GB）乘 1000，其余（含没有单位）按 Mbps
fn mbps(value: f64, unit: &str) -> f64 {
    if unit.starts_with(['G', 'g']) {
        value * 1000.0
    } else {
        value
    }
}

/// 流量 GB：文本含不限的记号时取 999999，否则同内存
fn traffic_gb_of(text: &str) -> f64 {
    let lower = text.to_lowercase();
    if UNLIMITED_MARKS.iter().any(|&mark| lower.contains(mark)) {
        return UNLIMITED_TRAFFIC_GB;
    }
    first_number(text).map_or(0.0, |(value, rest)| gigabytes(value, unit_after(rest)))
}

// ---------- 月均价（§1.2） ----------

/// 外币 → 人民币汇率（上游页面的兜底值）
pub const FX_RATES: [(&str, f64); 6] = [
    ("USD", 7.25),
    ("CAD", 5.2),
    ("EUR", 7.85),
    ("GBP", 9.2),
    ("HKD", 0.93),
    ("CNY", 1.0),
];

/// 币种判断顺序，先中先得：HK$、C$ 排在 $ 之前。记号一律小写，判断前价格文本先转小写。
const CURRENCY_ORDER: [(&str, &[&str]); 6] = [
    ("HKD", &["hk$", "hkd"]),
    ("CAD", &["c$", "cad"]),
    ("EUR", &["€", "eur"]),
    ("GBP", &["£", "gbp"]),
    ("USD", &["$", "usd"]),
    ("CNY", &["¥", "￥", "cny", "rmb"]),
];

/// 月均人民币价，四舍五入到一位小数；金额为 0 或一次性付费时为 None
pub fn monthly_cny(price: &str, unit: &str) -> Option<f64> {
    // 金额是去掉逗号后的第一个数字，没有数字按 0
    let amount = first_number(&price.replace(',', "")).map_or(0.0, |(value, _)| value);
    // 一次性付费无值
    let months = billing_months(unit)?;
    if amount == 0.0 {
        return None;
    }
    let currency = currency_of(price);
    let (_, rate) = FX_RATES
        .iter()
        .find(|(code, _)| *code == currency)
        .expect("币种判断结果必在汇率表里");
    let monthly = amount * rate / months;
    Some((monthly * 10.0).round() / 10.0)
}

/// 按先后顺序从价格文本判断币种，先中先得；都没中按 CNY
fn currency_of(price: &str) -> &'static str {
    let lower = price.to_lowercase();
    CURRENCY_ORDER
        .iter()
        .find(|(_, marks)| marks.iter().any(|&mark| lower.contains(mark)))
        .map_or("CNY", |&(code, _)| code)
}

/// 计费周期折成月数，一次性付费为 None。按设计文档 §1.2 的顺序判断，先中先得（「半年」在「年」之前）
fn billing_months(unit: &str) -> Option<f64> {
    // 周期为空按月
    if unit.is_empty() {
        return Some(1.0);
    }
    let unit = unit.strip_suffix('付').unwrap_or(unit);
    let lower = unit.to_lowercase();
    // 「数字 + 年」→ 数字 × 12（中间允许空白），如 5年、3 年
    let numbered_years = first_number(unit)
        .filter(|(_, rest)| rest.trim_start().starts_with('年'))
        .map(|(years, _)| years * 12.0);
    if unit.contains("一次") {
        None
    } else if unit.contains("三年") {
        Some(36.0)
    } else if unit.contains("两年") || unit.contains("二年") {
        Some(24.0)
    } else if let Some(months) = numbered_years {
        Some(months)
    } else if unit.contains("半年") {
        Some(6.0)
    } else if unit.contains('年') || lower.contains("year") || lower.contains("yr") {
        Some(12.0)
    } else if unit.contains('季') || lower.contains("quarter") {
        Some(3.0)
    } else if unit.contains('周') {
        Some(7.0 / 30.0)
    } else if unit.contains('日') || unit.contains('天') {
        Some(1.0 / 30.0)
    } else {
        Some(1.0)
    }
}

// ---------- 文本匹配小工具（§1.6） ----------
// 规则只有三类：子串包含、独立记号（两侧不是 ASCII 字母或数字）、可选空白，一律手写扫描，不用正则库。
// 带 `_ci` 的函数英文不分大小写：只折叠 ASCII 字母，汉字按字节原样比较（家宽属性片段例外，区分大小写，
// 见 `leftmost_home_attr`）。边界判断只认 ASCII 字母和数字，不能用 `is_alphanumeric`：它把汉字也算字母，
// 紧贴汉字的记号（如 `三网9929优化` 里的 9929）会判不上。

/// `pattern` 在 `text[at..]` 处是否匹配，英文不分大小写；匹配返回结束位置
fn match_ci_at(text: &str, at: usize, pattern: &str) -> Option<usize> {
    let end = at.checked_add(pattern.len())?;
    let bytes = text.as_bytes().get(at..end)?;
    bytes
        .eq_ignore_ascii_case(pattern.as_bytes())
        .then_some(end)
}

/// 子串包含，英文不分大小写
fn contains_ci(text: &str, pattern: &str) -> bool {
    !pattern.is_empty()
        && text
            .as_bytes()
            .windows(pattern.len())
            .any(|window| window.eq_ignore_ascii_case(pattern.as_bytes()))
}

/// 紧挨记号的这个字符（None 表示已到文本开头 / 结尾）是否满足「独立记号」的边界：不是 ASCII 字母或数字
fn is_token_edge(next: Option<char>) -> bool {
    next.is_none_or(|c| !c.is_ascii_alphanumeric())
}

/// 记号文本在 `text[at..]` 处是否匹配（不管两侧）；是则返回记号结束位置。
/// 记号内的空格对应零个或多个空白（`CN2 GIA` 也匹配 `CN2GIA`）。
fn token_text_at_ci(text: &str, token: &str, at: usize) -> Option<usize> {
    let mut parts = token.split(' ');
    let mut end = match_ci_at(text, at, parts.next()?)?;
    for part in parts {
        end += text[end..]
            .chars()
            .take_while(|c| c.is_whitespace())
            .map(char::len_utf8)
            .sum::<usize>();
        end = match_ci_at(text, end, part)?;
    }
    Some(end)
}

/// 记号在 `text[at..]` 处是否作为独立记号出现（两侧不是 ASCII 字母或数字）；是则返回记号结束位置。
/// 要求独立记号的地方都用它：对应表规则（`route_from_table`）、线路标签匹配（`route_matches`）、
/// 精品线路清单（`is_premium_route`）、ISP / 家宽的独立记号关键词。
/// 「三网」和「运营商标签 + 若干非分隔符字符 + 线路记号」两条规则不要求边界，用 `token_text_at_ci`
fn token_at_ci(text: &str, token: &str, at: usize) -> Option<usize> {
    let end = token_text_at_ci(text, token, at)?;
    let bounded =
        is_token_edge(text[..at].chars().next_back()) && is_token_edge(text[end..].chars().next());
    bounded.then_some(end)
}

/// 记号在文本里各处独立出现的区间（起点, 终点），从左到右
fn token_spans_ci<'t>(text: &'t str, token: &'t str) -> impl Iterator<Item = (usize, usize)> + 't {
    text.char_indices()
        .filter_map(move |(at, _)| token_at_ci(text, token, at).map(|end| (at, end)))
}

/// 记号在文本里第一个独立出现的位置
fn find_token_ci(text: &str, token: &str) -> Option<(usize, usize)> {
    token_spans_ci(text, token).next()
}

/// 独立记号包含：记号两侧不是 ASCII 字母或数字；英文不分大小写
fn contains_token_ci(text: &str, token: &str) -> bool {
    find_token_ci(text, token).is_some()
}

/// 含 `head` + 零个或多个空白 + `tail`（如 `CN2` + 可选空白 + `GIA`）；文本须已转大写
fn contains_with_optional_space(text: &str, head: &str, tail: &str) -> bool {
    text.match_indices(head)
        .any(|(at, _)| text[at + head.len()..].trim_start().starts_with(tail))
}

/// 连续空白压成一个空格，去掉首尾空白
fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ---------- 地区分组（§1.3） ----------

/// 地区分组代码，按展示顺序；不含 OTHER（它排在最后）
pub const REGION_CODES: [&str; 25] = [
    "HK", "US", "JP", "SG", "DE", "GB", "NL", "CA", "TW", "MY", "KR", "FI", "TR", "FR", "CH", "AU",
    "BR", "PL", "ID", "RO", "MO", "TOY", "BLIND", "EVENT", "MULTI",
];

/// 地区分组表（顺序即展示顺序）：代码 → 匹配关键词。MULTI、OTHER 不靠关键词，见 `region_code`。
const REGION_GROUPS: [(&str, &[&str]); 24] = [
    ("HK", &["香港", "hk", "hong kong"]),
    (
        "US",
        &[
            "美国",
            "洛杉矶",
            "纽约",
            "圣何塞",
            "西雅图",
            "new jersey",
            "manassas",
            "los angeles",
            "dallas",
            "us",
        ],
    ),
    ("JP", &["日本", "东京", "大阪", "tokyo", "osaka", "jp"]),
    ("SG", &["新加坡", "singapore", "sg"]),
    ("DE", &["德国", "法兰克福", "frankfurt", "de"]),
    ("GB", &["英国", "伦敦", "london", "uk", "gb"]),
    ("NL", &["荷兰", "阿姆斯特丹", "nl"]),
    ("CA", &["加拿大", "温哥华", "多伦多", "ca"]),
    ("TW", &["台湾", "台北", "taipei", "tw"]),
    ("MY", &["马来西亚", "malaysia", "my"]),
    ("KR", &["韩国", "首尔", "seoul", "kr"]),
    ("FI", &["芬兰", "finland", "fi"]),
    ("TR", &["土耳其", "turkey", "tr"]),
    ("FR", &["法国", "france", "fr"]),
    ("CH", &["瑞士", "switzerland", "ch"]),
    ("AU", &["澳大利亚", "悉尼", "australia", "au"]),
    ("BR", &["巴西", "brazil", "br"]),
    ("PL", &["波兰", "poland", "pl"]),
    ("ID", &["印度尼西亚", "印尼", "indonesia", "id"]),
    ("RO", &["罗马尼亚", "romania", "ro"]),
    ("MO", &["澳门", "macau", "mo"]),
    ("TOY", &["玩具lxc"]),
    ("BLIND", &["盲盒"]),
    ("EVENT", &["活动专区"]),
];

/// 地区文本 → 地区分组代码：先去掉首尾空白（同上游）；空串 → OTHER；含 `/` 或「多」→ MULTI；
/// 否则按表顺序逐组、逐关键词判断，命中即返回该组；都没中 → OTHER。
/// 关键词是 1~2 个英文字母时要求完全相等（`us` 不匹配 `Russia`），否则要求包含；英文不分大小写。
/// 「含『多』→ 多节点」排在关键词匹配之前，所以「多伦多」归多节点：照搬上游的怪处，不修。
pub fn region_code(region_cn: &str) -> &'static str {
    let region_cn = region_cn.trim();
    if region_cn.is_empty() {
        return "OTHER";
    }
    if region_cn.contains('/') || region_cn.contains('多') {
        return "MULTI";
    }
    REGION_GROUPS
        .iter()
        .find_map(|&(code, keywords)| {
            keywords
                .iter()
                .any(|&keyword| keyword_hits(region_cn, keyword))
                .then_some(code)
        })
        .unwrap_or("OTHER")
}

/// 关键词是 1~2 个英文字母时要求完全相等，否则要求包含；英文不分大小写
fn keyword_hits(text: &str, keyword: &str) -> bool {
    let is_short_code = keyword.len() <= 2 && keyword.bytes().all(|b| b.is_ascii_alphabetic());
    if is_short_code {
        text.eq_ignore_ascii_case(keyword)
    } else {
        contains_ci(text, keyword)
    }
}

// ---------- 线路解析（§1.4） ----------

/// 家宽属性片段，按此顺序取第一个命中的；区分大小写（同上游：`ISP`、`AT&T` 都是大写）
const HOME_ATTRS: [&str; 9] = [
    "AT&T家宽",
    "动态家宽",
    "双ISP",
    "单ISP",
    "ISP",
    "家宽住宅",
    "静态住宅",
    "家宽",
    "商宽",
];

/// 线路记号表，按此顺序；记号内的空格可有可无
const ROUTE_TOKENS: [&str; 17] = [
    "CTGGIA", "CTG GIA", "CN2 GIA", "CN2GIA", "CN2 GT", "CN2GT", "CN2", "163 PP", "163PP", "163",
    "AS10099", "10099", "9929", "AS4837", "4837", "CMIN2", "CMI",
];

/// 电信还没确定时，在整行里按这个顺序找记号（记号两侧不能是 ASCII 字母或数字）
const CT_TOKENS: [&str; 9] = [
    "CTGGIA", "CTG GIA", "CN2 GIA", "CN2GIA", "CN2 GT", "CN2GT", "CN2", "163PP", "163",
];

/// 联通还没确定时，在整行里按这个顺序找记号
const CU_TOKENS: [&str; 5] = ["AS10099", "10099", "9929", "AS4837", "4837"];

/// 移动还没确定时，在整行里按这个顺序找记号
const CM_TOKENS: [&str; 4] = ["CMIN2", "CMI", "AS58807", "58807"];

/// 步骤 1 换成空格的分隔符
const ROUTE_SEPARATORS: [char; 7] = ['+', '＋', ',', '，', '、', '/', '／'];

/// 「标签 + 若干非分隔符字符 + 线路记号」里不能越过的分隔符（照设计文档列出；步骤 1 已把它们
/// 全部换成空格，线路行里不会再出现）
const LABEL_SEPARATORS: [char; 6] = ['，', ',', '、', '/', '／', '+'];

/// 运营商标签
const CARRIER_LABELS: [&str; 3] = ["电信", "联通", "移动"];

/// 整行是它时，三网都是「国际线路」
const TIER1_INTERNATIONAL: &str = "Tier 1 国际线路";

/// 线路解析结果：Empty = 没有线路；Single = 单线路；Carriers = 三网（电信 ct、联通 cu、移动 cm）
#[derive(Debug, Clone, PartialEq)]
pub enum Route {
    Empty,
    Single(String),
    Carriers { ct: String, cu: String, cm: String },
}

/// `parse_route` 的结果。home_attr：从线路文本里剥出来的家宽属性片段（去重）
pub struct ParsedRoute {
    pub route: Route,
    pub home_attr: Vec<String>,
}

/// 解析存库的 `route` 文本：先剥出家宽属性片段，再解析剩下的线路行（§1.4）
pub fn parse_route(text: &str) -> ParsedRoute {
    let (line, home_attr) = split_home_attr(text);
    ParsedRoute {
        route: parse_route_line(&line),
        home_attr,
    }
}

/// 步骤 1：把家宽属性片段从文本里剥出来，记下片段（去重）并原位换成空格；
/// 再把分隔符换成空格、合并空白，得到线路行
fn split_home_attr(text: &str) -> (String, Vec<String>) {
    let mut home_attr: Vec<&'static str> = Vec::new();
    let mut line = String::with_capacity(text.len());
    let mut rest = text;
    // 换成空格不会造出新的片段（清单里的片段都不含空白），所以从左到右扫一遍即可
    while let Some((at, pattern, end)) = leftmost_home_attr(rest) {
        line.push_str(&rest[..at]);
        line.push(' ');
        if !home_attr.contains(&pattern) {
            home_attr.push(pattern);
        }
        rest = &rest[end..];
    }
    line.push_str(rest);
    let line: String = line
        .chars()
        .map(|c| {
            if ROUTE_SEPARATORS.contains(&c) {
                ' '
            } else {
                c
            }
        })
        .collect();
    (
        collapse_whitespace(&line),
        home_attr.into_iter().map(str::to_string).collect(),
    )
}

/// 文本最左边的家宽属性片段：(位置, 清单里的片段, 结束位置)；同一位置多个片段能匹配时按清单顺序，
/// 所以「AT&T家宽」整体是一个片段，不会被里面的「家宽」抢先。片段区分大小写（同上游）
fn leftmost_home_attr(text: &str) -> Option<(usize, &'static str, usize)> {
    text.char_indices().find_map(|(at, _)| {
        HOME_ATTRS.iter().find_map(|&pattern| {
            text[at..]
                .starts_with(pattern)
                .then(|| (at, pattern, at + pattern.len()))
        })
    })
}

/// 步骤 2：解析线路行，得到无线路 / 单线路 / 三网
fn parse_route_line(line: &str) -> Route {
    // 空行 → 无线路
    if line.is_empty() {
        return Route::Empty;
    }
    // 整行是「国际线路」或「Tier 1 国际线路」→ 三网都是国际线路
    if line.eq_ignore_ascii_case("国际线路") || line.eq_ignore_ascii_case(TIER1_INTERNATIONAL) {
        return all_carriers("国际线路");
    }
    // 以「三网」开头：后面的文本以某个线路记号开头就取该记号，否则取整段 → 三网都是这个值。
    // 记号不要求两侧是边界，同标签规则
    if let Some(rest) = line.strip_prefix("三网").map(str::trim_start) {
        let value = match first_token_text_from(rest, 0) {
            Some((0, end)) => &rest[..end],
            _ => rest,
        };
        return all_carriers(value);
    }
    // 「标签 + 若干非分隔符字符 + 线路记号」
    let mut ct = route_after_label(line, "电信");
    let mut cu = route_after_label(line, "联通");
    let mut cm = route_after_label(line, "移动");
    // 还没确定的运营商，按对应表在整行里找记号
    if ct.is_none() {
        ct = route_from_table(line, &CT_TOKENS);
    }
    if cu.is_none() {
        cu = route_from_table(line, &CU_TOKENS);
    }
    if cm.is_none() {
        cm = route_from_table(line, &CM_TOKENS);
    }
    // 收尾
    match (ct, cu, cm) {
        // 一家都没识别出 → 单线路，整行就是线路名
        (None, None, None) => Route::Single(line.to_string()),
        // 只识别出联通且是 4837 → 三网都是 4837
        (None, Some(only), None) if is_as_4837(&only) => all_carriers(&only),
        // 只识别出一家且文本里没有「电信 / 联通 / 移动」字样 → 三网都是这一家的值
        (Some(only), None, None) | (None, Some(only), None) | (None, None, Some(only))
            if !has_carrier_label(line) =>
        {
            all_carriers(&only)
        }
        // 没有电信但有联通和移动 → 电信取联通的值
        (None, Some(cu), Some(cm)) => Route::Carriers {
            ct: cu.clone(),
            cu,
            cm,
        },
        // 其余：没识别出的运营商留空
        (ct, cu, cm) => Route::Carriers {
            ct: ct.unwrap_or_default(),
            cu: cu.unwrap_or_default(),
            cm: cm.unwrap_or_default(),
        },
    }
}

/// 三网都是同一个值
fn all_carriers(value: &str) -> Route {
    Route::Carriers {
        ct: value.into(),
        cu: value.into(),
        cm: value.into(),
    }
}

/// 「标签 + 若干非分隔符字符 + 线路记号」：从标签之后逐个位置向后找，第一个能让某个记号匹配的位置
/// 就是命中位置（相当于上游正则的懒惰匹配）；记号不要求两侧是边界（同上游）；中途遇到分隔符就不算，
/// 换标签的下一处。返回记下的记号文本
fn route_after_label(line: &str, label: &str) -> Option<String> {
    let mut from = 0;
    while let Some(at) = line[from..].find(label) {
        let start = from + at + label.len();
        // 标签之后、第一个分隔符之前的一段
        let stop = start
            + line[start..]
                .chars()
                .take_while(|c| !LABEL_SEPARATORS.contains(c))
                .map(char::len_utf8)
                .sum::<usize>();
        if let Some((token_at, end)) = first_token_text_from(&line[..stop], start) {
            return Some(line[token_at..end].to_string());
        }
        from = start;
    }
    None
}

/// 还没确定的运营商：按对应表的顺序，在整行里找第一个独立出现的记号（两侧不能是 ASCII 字母或数字，
/// 同上游），返回记号文本
fn route_from_table(line: &str, tokens: &[&str]) -> Option<String> {
    tokens
        .iter()
        .find_map(|&token| find_token_ci(line, token).map(|(at, end)| line[at..end].to_string()))
}

/// 从 `from` 起第一个有线路记号文本匹配的位置，返回记号区间；同一位置多个记号能匹配时按记号表顺序。
/// 不要求记号两侧是边界（同上游）：「三网」和「标签 + 若干非分隔符字符 + 线路记号」两条规则用它；
/// 对应表那条规则要求边界，用 `find_token_ci`
fn first_token_text_from(text: &str, from: usize) -> Option<(usize, usize)> {
    text.char_indices()
        .skip_while(|(at, _)| *at < from)
        .find_map(|(at, _)| {
            ROUTE_TOKENS
                .iter()
                .find_map(|&token| token_text_at_ci(text, token, at).map(|end| (at, end)))
        })
}

/// 文本里是否有「电信」「联通」「移动」字样
fn has_carrier_label(line: &str) -> bool {
    CARRIER_LABELS.iter().any(|&label| line.contains(label))
}

/// 联通的值是否 4837：可带 AS 前缀，空白不计（`4837`、`AS4837`、`AS 4837`）
fn is_as_4837(value: &str) -> bool {
    let compact: String = value.chars().filter(|c| !c.is_whitespace()).collect();
    compact.eq_ignore_ascii_case("4837") || compact.eq_ignore_ascii_case("AS4837")
}

/// 线路是否带某个标签：把电信值、联通值、移动值、单线路值拼成一段文本并转大写后判断（§1.4 步骤 3）。
/// 无线路的套餐任何标签都不匹配。
pub fn route_matches(route: &Route, tag: RouteTag) -> bool {
    let (ct, cu, cm, single) = match route {
        // 无线路 → 任何标签都不匹配
        Route::Empty => return false,
        Route::Single(single) => ("", "", "", single.as_str()),
        Route::Carriers { ct, cu, cm } => (ct.as_str(), cu.as_str(), cm.as_str(), ""),
    };
    let text = format!("{ct} {cu} {cm} {single}").to_uppercase();
    match tag {
        RouteTag::Cn2Gia => contains_with_optional_space(&text, "CN2", "GIA"),
        RouteTag::CtgGia => contains_with_optional_space(&text, "CTG", "GIA"),
        RouteTag::C9929 => text.contains("9929"),
        RouteTag::Cmin2 => text.contains("CMIN2"),
        RouteTag::C10099 => text.contains("10099"),
        RouteTag::C4837 => text.contains("4837"),
        // 独立记号 CMI，避免命中 CMIN2
        RouteTag::Cmi => contains_token_ci(&text, "CMI"),
        // 独立记号 CN2，且其后（跳过空白）不是 GIA 也不是 GT
        RouteTag::Cn2 => token_spans_ci(&text, "CN2").any(|(_, end)| {
            let after = text[end..].trim_start();
            !after.starts_with("GIA") && !after.starts_with("GT")
        }),
        RouteTag::Cn2Gt => contains_with_optional_space(&text, "CN2", "GT"),
        RouteTag::Softbank => text.contains("SOFTBANK") || text.contains("软银"),
        RouteTag::Iij => text.contains("IIJ"),
        RouteTag::DirectOpt => text.contains("直连优化"),
        RouteTag::MobileOpt => text.contains("移动优化") || text.contains("移动快乐"),
        RouteTag::International => {
            text.contains("国际") || text.contains("BGP") || text.contains("GLOBAL")
        }
    }
}

// ---------- 场景判定（§1.5） ----------

/// 亚太低延迟的地区代码
const APAC_CODES: [&str; 7] = ["HK", "JP", "SG", "TW", "KR", "MY", "MO"];

/// 欧美线路的地区代码。清单里的 `UK` 照上游保留：英国的代码是 GB，它匹配不到任何组
const EU_US_CODES: [&str; 11] = [
    "US", "DE", "GB", "UK", "NL", "FR", "CA", "FI", "CH", "PL", "RO",
];

/// 规格里的核心槽位标签（§1.1 的表）。不在此列的键，标签含「备注」的归备注，否则归附加规格
const CORE_SLOT_LABELS: [&str; 15] = [
    "CPU",
    "处理器",
    "内存",
    "RAM",
    "存储",
    "硬盘",
    "磁盘",
    "DISK",
    "带宽",
    "BANDWIDTH",
    "流量",
    "TRAFFIC",
    "IP",
    "IP地址",
    "IP 地址",
];

/// ISP / 家宽的子串关键词；文本须已转大写
const ISP_HOME_SUBSTRINGS: [&str; 7] = [
    "家宽",
    "商宽",
    "住宅",
    "家庭宽带",
    "RESIDENTIAL",
    "AT&T",
    "HINET",
];

/// ISP / 家宽的独立记号关键词（两侧不能是 ASCII 字母或数字）
const ISP_HOME_TOKENS: [&str; 4] = ["ISP", "ATT", "HKT", "HKBN"];

/// 套餐是否符合某个场景（§1.5）。仅看有货、只看售罄、只看关注走 SQL 条件，不在这里判断
pub fn scene_matches(d: &Derived, scene: Scene) -> bool {
    match scene {
        // 解析结果是三网形态，且三家的值都命中精品线路
        Scene::ChinaOpt => is_china_opt(&d.route),
        Scene::Apac => APAC_CODES.contains(&d.region_code),
        Scene::EuUs => EU_US_CODES.contains(&d.region_code),
        Scene::IspHome => d.isp_home,
        Scene::HasPromo => d.has_promo,
        Scene::HasReview => d.has_review,
    }
}

/// 三网优化：解析结果是三网形态，且电信、联通、移动三家的值都非空、都命中精品线路
fn is_china_opt(route: &Route) -> bool {
    match route {
        Route::Carriers { ct, cu, cm } => [ct, cu, cm]
            .iter()
            .all(|value| !value.is_empty() && is_premium_route(value)),
        _ => false,
    }
}

/// 三网优化的精品线路清单：值转大写后命中任一条即算
fn is_premium_route(value: &str) -> bool {
    let value = value.to_uppercase();
    contains_with_optional_space(&value, "CN2", "GIA")
        || contains_with_optional_space(&value, "CTG", "GIA")
        || contains_with_optional_space(&value, "CN2", "GT")
        || contains_token_ci(&value, "CN2")
        || contains_as_token(&value, "9929")
        || value.contains("CUII")
        || contains_as_token(&value, "10099")
        || value.contains("CUG")
        || value.contains("CMIN2")
        || contains_as_token(&value, "58807")
}

/// 独立记号 `数字` 或 `AS` + `数字`（如 9929 / AS9929）
fn contains_as_token(text: &str, digits: &str) -> bool {
    contains_token_ci(text, digits) || contains_token_ci(text, &format!("AS{digits}"))
}

/// ISP / 家宽场景：把 ip_attr、系列名、套餐名、家宽备注、备注项的值、附加规格项的值拼成一段文本，
/// 命中任一关键词即算（英文不分大小写）
fn isp_home_of(input: &DeriveInput, home_attr: &[String]) -> bool {
    let spec_texts = spec_entries(input.spec_json);
    let mut parts: Vec<&str> = vec![input.ip_attr, input.series_name, input.name];
    parts.extend(home_attr.iter().map(String::as_str));
    parts.extend(
        spec_texts
            .iter()
            .filter(|(label, _)| !is_label(label, &CORE_SLOT_LABELS))
            .map(|(_, value)| value.as_str()),
    );
    has_isp_home_keyword(&parts.join(" ").to_uppercase())
}

/// ISP / 家宽的关键词：`双ISP` / `单ISP` 中间可有空白，另有子串关键词和独立记号关键词；文本须已转大写
fn has_isp_home_keyword(text: &str) -> bool {
    contains_with_optional_space(text, "双", "ISP")
        || contains_with_optional_space(text, "单", "ISP")
        || ISP_HOME_SUBSTRINGS
            .iter()
            .any(|&keyword| text.contains(keyword))
        || ISP_HOME_TOKENS
            .iter()
            .any(|&token| contains_token_ci(text, token))
}

// ---------- 派生结果 ----------

/// 一行套餐的派生输入（第一段查询读出的列）
pub struct DeriveInput<'a> {
    pub region_cn: &'a str,
    pub route: &'a str,
    pub ip_attr: &'a str,
    pub promo: &'a str,
    pub blog_url: &'a str,
    pub price: &'a str,
    pub unit: &'a str,
    pub name: &'a str,
    pub series_name: &'a str,
    pub spec_json: &'a str,
}

/// 每行只算一次，筛选与计数共用
#[derive(Debug, Clone, PartialEq)]
pub struct Derived {
    pub region_code: &'static str,
    pub route: Route,
    pub spec: SpecNumbers,
    pub monthly_cny: Option<f64>,
    pub isp_home: bool,
    /// 含优惠码：promo 去掉首尾空白后非空
    pub has_promo: bool,
    /// 有测评报告：blog_url 去掉首尾空白后非空且不是 `#`
    pub has_review: bool,
}

/// 把一行套餐的各列派生成筛选用的值，每项只算一次
pub fn derive(input: &DeriveInput) -> Derived {
    let parsed = parse_route(input.route);
    let blog_url = input.blog_url.trim();
    Derived {
        region_code: region_code(input.region_cn),
        isp_home: isp_home_of(input, &parsed.home_attr),
        route: parsed.route,
        spec: spec_numbers(input.spec_json),
        monthly_cny: monthly_cny(input.price, input.unit),
        has_promo: !input.promo.trim().is_empty(),
        has_review: !blog_url.is_empty() && blog_url != "#",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_numbers_table() {
        // (spec_json, CPU 核, 内存 GB, 存储 GB, 带宽 Mbps, 流量 GB)
        let cases = [
            (r#"{"💻 CPU":"1核","🔧 内存":"1GB","💾 存储":"10GB","🌐 流量":"8TB","⚡ 带宽":"10Gbps"}"#, 1.0, 1.0, 10.0, 10000.0, 8192.0), // 键名带 emoji
            (r#"{"CPU":"8-32核","内存":"4-8G","存储":"20GB + 500GB","流量":"不限流量","带宽":"1GB"}"#, 8.0, 4.0, 20.0, 1000.0, 999999.0), // 区间和叠加都取第一个数；1GB 带宽按 G 算
            (r#"{"CPU":"0.5 核","内存":"512M","存储":"1.5TB","流量":"1T","带宽":"2.5Gb"}"#, 0.5, 0.5, 1536.0, 2500.0, 1024.0),
            (r#"{"CPU":"2 核","RAM":"768MB","DISK":"40GB NVMe","TRAFFIC":"不限制","BANDWIDTH":"500M"}"#, 2.0, 0.75, 40.0, 500.0, 999999.0), // 英文键名
            (r#"{"处理器":"4核"}"#, 4.0, 0.0, 0.0, 0.0, 0.0),
            (r#"{"CPU":"共享","内存":"—"}"#, 0.0, 0.0, 0.0, 0.0, 0.0), // 取不到数字
            (r#"{"备注":"建站机","IP地址":"IPv4"}"#, 0.0, 0.0, 0.0, 0.0, 0.0), // 只有备注和 IP
            ("not json", 0.0, 0.0, 0.0, 0.0, 0.0), // 非法 JSON 不 panic
            (r#"{"CPU":2,"内存":4}"#, 2.0, 4.0, 0.0, 0.0, 0.0), // 数值型的值
            (r#"{"内存":"512MiB","存储":"1.5TiB","流量":"500GiB","带宽":"2.5GiB"}"#, 0.0, 0.5, 1536.0, 2500.0, 500.0), // 单位按前缀匹配，同上游
        ];
        for (json, cpu, ram_gb, disk_gb, bandwidth_mbps, traffic_gb) in cases {
            let n = spec_numbers(json);
            assert_eq!(
                (n.cpu, n.ram_gb, n.disk_gb, n.bandwidth_mbps, n.traffic_gb),
                (cpu, ram_gb, disk_gb, bandwidth_mbps, traffic_gb),
                "{json}"
            );
        }
    }

    #[test]
    fn monthly_cny_table() {
        let cases = [
            ("$5.99", "月", Some(43.4)),
            ("￥28.88", "月", Some(28.9)),        // 全角 ￥ 是人民币，不折算
            ("¥60", "年", Some(5.0)),
            ("¥299", "年付", Some(24.9)),
            ("$66", "年", Some(39.9)),
            ("$16.88", "半年", Some(20.4)),
            ("C$33.99", "月", Some(176.7)),       // 加元
            ("HK$39.90", "月", Some(37.1)),       // 港币
            ("¥29.9", "季付", Some(10.0)),
            ("¥1,199", "月", Some(1199.0)),       // 千位逗号
            ("起价 $29.99 CAD 月缴 ~ $20.99 USD ~ ¥149.95 CNY", "月", Some(155.9)), // 多币种长文本：先判出加元，取第一个数
            ("$10", "", Some(72.5)),              // 周期为空按月
            ("$0", "月", None),                   // 金额为 0
            ("¥100", "一次", None),               // 一次性付费
            ("", "月", None),
            ("$120", "3年", Some(24.2)),          // 数字年数：36 个月
            ("$120", "3 年", Some(24.2)),         // 数字和「年」之间允许空白
        ];
        for (price, unit, expected) in cases {
            let got = monthly_cny(price, unit);
            assert_eq!(got.is_some(), expected.is_some(), "{price} {unit}");
            if let (Some(g), Some(e)) = (got, expected) {
                assert!((g - e).abs() < 1e-9, "{price} {unit}: {g} != {e}");
            }
        }
    }

    #[test]
    fn region_code_table() {
        let cases = [
            ("香港", "HK"), ("美国", "US"), ("Los Angeles", "US"), ("大阪", "JP"),
            ("日本东京", "JP"), ("新加坡", "SG"), ("德国", "DE"), ("英国", "GB"),
            ("荷兰", "NL"), ("加拿大", "CA"), ("台湾", "TW"), ("马来西亚", "MY"),
            ("韩国", "KR"), ("芬兰", "FI"), ("土耳其", "TR"), ("罗马尼亚", "RO"),
            ("澳门", "MO"), ("玩具LXC", "TOY"), ("盲盒专区", "BLIND"),
            ("香港/新加坡/日本", "MULTI"), // 带斜杠归多节点
            ("多伦多", "MULTI"),           // 照搬上游的怪处：含「多」先归多节点
            ("us", "US"),                  // 两个字母的关键词要求完全相等
            ("Russia", "OTHER"),           // 不因为含 us 归到美国
            ("", "OTHER"), ("火星", "OTHER"),
            ("活动专区", "EVENT"),
            ("  us  ", "US"),   // 见第 3 条
        ];
        for (text, code) in cases {
            assert_eq!(region_code(text), code, "{text}");
        }
    }

    #[test]
    fn region_codes_are_in_display_order() {
        assert_eq!(REGION_CODES.len(), 25);
        assert_eq!(&REGION_CODES[..3], &["HK", "US", "JP"]);
        assert_eq!(&REGION_CODES[21..], &["TOY", "BLIND", "EVENT", "MULTI"]);
    }

    #[test]
    fn parse_route_table() {
        use Route::*;
        let carriers = |ct: &str, cu: &str, cm: &str| {
            Carriers { ct: ct.into(), cu: cu.into(), cm: cm.into() }
        };
        let cases: [(&str, Route); 25] = [
            ("", Empty),
            ("电信/联通CN2GIA，移动CMIN2", carriers("CN2GIA", "CN2GIA", "CMIN2")),
            ("电信 CN2 GIA / 联通 9929 / 移动 CMIN2", carriers("CN2 GIA", "9929", "CMIN2")),
            ("三网CN2GIA", carriers("CN2GIA", "CN2GIA", "CN2GIA")),
            ("三网9929优化", carriers("9929", "9929", "9929")),
            ("9929", carriers("9929", "9929", "9929")),
            ("CN2/LG线路", carriers("CN2", "CN2", "CN2")),
            ("CN2GIA+9929+CMIN2", carriers("CN2GIA", "9929", "CMIN2")),
            ("国际线路", carriers("国际线路", "国际线路", "国际线路")),
            ("直连优化", Single("直连优化".into())),
            ("IIJ", Single("IIJ".into())),
            ("BGP线路", Single("BGP线路".into())),
            ("移动快乐", Single("移动快乐".into())),
            ("联通 4837 三网优化回程", carriers("4837", "4837", "4837")),   // 只识别出联通且是 4837 → 三网都是 4837
            ("9929+CMIN2", carriers("9929", "9929", "CMIN2")),               // 没有电信但有联通和移动 → 电信取联通的值
            ("电信CN2GIA 联通9929", carriers("CN2GIA", "9929", "")),          // 只识别两家，第三家留空
            ("Tier 1 国际线路", carriers("国际线路", "国际线路", "国际线路")),
            ("三网优化", carriers("优化", "优化", "优化")),                   // 「三网」后面不是记号时取整段
            ("家宽+双isp", Single("双isp".into())),                          // 见第 4 条
            ("+++", Empty),                                                   // 只有分隔符 → 无线路
            ("联通AS9929", carriers("", "9929", "")),                         // 见第 2 条
            ("9929优化", carriers("9929", "9929", "9929")),                   // 边界只认 ASCII 字母和数字：记号右侧紧贴汉字也算独立记号，对应表规则认出 9929，三网都是它
            ("优化CMIN2", carriers("CMIN2", "CMIN2", "CMIN2")),               // 记号左侧紧贴汉字同理：对应表规则认出 CMIN2，三网都是它
            ("X9929", Single("X9929".into())),                                // 记号紧贴 ASCII 字母就不算独立记号：对应表规则认不出 9929，整行按单线路处理
            ("三网CMIN2X", carriers("CMIN2", "CMIN2", "CMIN2")),              // 「三网」规则只锚定开头、记号右侧不要求边界：从 CMIN2X 里取出 CMIN2，三网都是它
        ];
        for (text, expected) in cases {
            assert_eq!(parse_route(text).route, expected, "{text}");
        }
    }

    #[test]
    fn home_attr_is_split_from_route() {
        use Route::*;
        let p = parse_route("CN2GIA+双ISP");
        assert_eq!(p.home_attr, vec!["双ISP".to_string()]);
        assert_eq!(p.route, carriers_like("CN2GIA"));
        // 「AT&T家宽」整体是一个片段，优先于里面的「家宽」
        let p = parse_route("AT&T家宽");
        assert_eq!(p.home_attr, vec!["AT&T家宽".to_string()]);
        assert_eq!(p.route, Empty);
        // 片段区分大小写（同上游）：小写的 双isp 不剥
        assert_eq!(parse_route("家宽+双isp").home_attr, vec!["家宽".to_string()]);
    }

    #[test]
    fn route_matches_table() {
        let m = |text: &str, tag: &str| {
            route_matches(&parse_route(text).route, RouteTag::parse(tag).unwrap())
        };
        assert!(m("CN2GIA+9929+CMIN2", "CN2GIA") && m("CN2GIA+9929+CMIN2", "9929") && m("CN2GIA+9929+CMIN2", "CMIN2"));
        assert!(m("电信 CN2 GIA / 联通 9929 / 移动 CMIN2", "CN2GIA"));
        assert!(m("CN2/LG线路", "CN2") && !m("CN2/LG线路", "CN2GIA") && !m("CN2/LG线路", "CN2GT"));
        assert!(!m("CN2GIA+9929+CMIN2", "CN2")); // CN2 不命中 CN2GIA
        assert!(!m("CN2GT+10099+CMI", "CN2") && m("CN2GT+10099+CMI", "CN2GT"));
        assert!(m("CTGGIA+10099+CMI", "CTGGIA") && m("CTGGIA+10099+CMI", "CMI") && !m("CTGGIA+10099+CMI", "CN2"));
        assert!(!m("CN2GIA+9929+CMIN2", "CMI")); // CMI 不命中 CMIN2
        assert!(m("CN2GT+10099+CMI", "10099") && m("163+4837+CMI", "4837"));
        assert!(m("Softbank", "Softbank") && m("软银", "Softbank"));
        assert!(m("直连优化", "直连优化"));
        assert!(m("移动快乐", "移动优化") && m("移动优化", "移动优化"));
        assert!(m("国际线路", "国际线路") && m("BGP线路", "国际线路") && m("Global", "国际线路") && !m("IIJ", "国际线路"));
        assert!(m("IIJ", "IIJ"));
        assert!(!m("", "CN2GIA") && !m("普通直连", "CN2GIA"));
        assert!(m("cn2 gia+9929+cmin2", "CN2GIA") && m("cn2 gia+9929+cmin2", "CMIN2") && m("softbank", "Softbank")); // 记号不分大小写
        assert!(m("联通 4837 三网优化回程", "4837"));
    }

    fn carriers_like(v: &str) -> Route {
        Route::Carriers { ct: v.into(), cu: v.into(), cm: v.into() }
    }

    // 简报原文是 fn input(region_cn: &str, route: &str) -> DeriveInput<'_>，两个入参生命周期不同，
    // 返回位置的 '_ 推断不出来（E0106），按编译器建议写成具名生命周期；语义不变
    fn input<'a>(region_cn: &'a str, route: &'a str) -> DeriveInput<'a> {
        DeriveInput {
            region_cn, route, ip_attr: "", promo: "", blog_url: "", price: "", unit: "",
            name: "", series_name: "", spec_json: "{}",
        }
    }

    #[test]
    fn region_and_carrier_scenes() {
        let has = |region_cn: &str, route: &str, s: &str| {
            scene_matches(&derive(&input(region_cn, route)), Scene::parse(s).unwrap())
        };
        assert!(has("香港", "", "apac") && has("大阪", "", "apac") && has("澳门", "", "apac"));
        assert!(!has("美国", "", "apac") && !has("香港/新加坡/日本", "", "apac"));
        assert!(has("美国", "", "eu_us") && has("Los Angeles", "", "eu_us") && has("罗马尼亚", "", "eu_us"));
        assert!(!has("日本", "", "eu_us") && !has("澳大利亚", "", "eu_us"));
        assert!(has("美国", "CN2GIA+9929+CMIN2", "china_opt"));
        assert!(has("美国", "三网9929优化", "china_opt"));
        assert!(has("美国", "电信/联通CN2GIA，移动CMIN2", "china_opt"));
        assert!(!has("美国", "CN2GT+10099+CMI", "china_opt")); // 移动只有普通 CMI，不算精品
        assert!(!has("美国", "163+4837+CMI", "china_opt"));
        assert!(!has("美国", "直连优化", "china_opt") && !has("美国", "", "china_opt"));
    }

    #[test]
    fn isp_home_table() {
        let isp = |ip_attr: &str, name: &str, series_name: &str, route: &str, spec_json: &str| {
            let i = DeriveInput { ip_attr, name, series_name, spec_json, ..input("美国", route) };
            scene_matches(&derive(&i), Scene::IspHome)
        };
        assert!(isp("", "", "", "", r#"{"💻 CPU":"1核","🏠 IP 属性":"GLBB家宽"}"#)); // 附加规格里的 IP 属性
        assert!(isp("", "", "", "", r#"{"📝 备注":"IP为GTT伪家宽","💻 CPU":"1核"}"#)); // 备注里的家宽
        assert!(isp("动态家宽", "", "", "", "{}"));                                   // ip_attr
        assert!(isp("", "AT&T 独享线路", "", "", "{}"));                              // 套餐名
        assert!(isp("", "", "", "CN2GIA+双ISP", "{}"));                               // 从线路文本里剥出来的家宽属性
        assert!(!isp("", "", "", "CN2GIA+9929+CMIN2", "{}"));
        assert!(!isp("", "洛杉矶4837", "圣何塞4837", "", r#"{"💻 CPU":"1核"}"#));
        assert!(!isp("", "", "", "", r#"{"💻 CPU":"1核","IP":"住宅IP"}"#)); // IP 槽位不进 ISP / 家宽 的文本（上游把 IP 归核心槽位）
        assert!(isp("", "", "", "", r#"{"📝 备注":"原生HKT"}"#)); // HKT 是独立记号关键词：边界只认 ASCII 字母和数字，前一个字符是汉字也算独立记号
    }

    #[test]
    fn promo_and_review_scenes() {
        let mut i = input("美国", "");
        assert!(!scene_matches(&derive(&i), Scene::HasPromo) && !scene_matches(&derive(&i), Scene::HasReview));
        i.promo = "NEW10";
        assert!(scene_matches(&derive(&i), Scene::HasPromo));
        i.blog_url = "#";
        assert!(!scene_matches(&derive(&i), Scene::HasReview)); // 只有占位符不算有测评
        i.blog_url = "https://example.com/review";
        assert!(scene_matches(&derive(&i), Scene::HasReview));
    }
}
