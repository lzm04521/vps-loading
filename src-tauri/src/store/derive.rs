//! 库存筛选面板的派生规则：从存库的列（`spec_json`、`price`、`unit`）现算筛选用的数值。
//! 规则移植自上游 kyoa.de 页面脚本，中文转录见设计文档 §1.1、§1.2；纯函数、无 IO、查询时现算。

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
}
