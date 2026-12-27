//! kyoa.de 数据拉取与解析：旧文件 data.js 与网站接口 /api/catalog 两种形态都认，
//! 解析结果统一成旧文件的结构（见 `parse_payload`）。
//! 行为与旧版 source.py 对齐：条件请求、429/5xx 与网络错误退避重试（最多 3 次）。
//! 超时按"停滞"算而不是按总时长算：上游响应可能很大，慢但一直有数据的下载要让它读完。

use async_trait::async_trait;
use std::time::Duration;

use super::{FetchOutcome, SourceError, SourceProvider};
use crate::model::RequestConfig;

/// 单次尝试的总时长上限（不含重试之间的退避）。停滞超时只防"卡住"，这里再防"涓流连接一直读不完"。
/// 代价是极端情况下（前两次卡在响应头、第三次涓流）一次采集最长会占到十几分钟，期间手动采集会被跳过。
const TOTAL_LIMIT: Duration = Duration::from_secs(600);

pub struct KyoaProvider {
    client: reqwest::Client,
}

impl KyoaProvider {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::new(),
        }
    }
}

impl Default for KyoaProvider {
    fn default() -> Self {
        Self::new()
    }
}

/// 响应是否可重试（与旧版一致：429/500/502/503/504）
fn retryable_status(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504)
}

/// reqwest 的 Display 只打印错误类别（如 "error decoding response body"），不带原因；
/// 这里把错误源链一并带上，日志里才分得清是超时还是连接被断。
fn error_chain(e: &reqwest::Error) -> String {
    use std::error::Error as _;

    let mut msg = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        msg.push_str(": ");
        msg.push_str(&cause.to_string());
        source = cause.source();
    }
    msg
}

/// 从源 URL 推导 Referer（scheme://host[:port]/）。
/// kyoa.de 已对数据文件和接口开启防盗链：缺 Referer 一律 403，故请求需带上；
/// 镜像/自建源同理从其自身地址推导。
fn referer_for(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    match parsed.port() {
        // url crate 对 scheme 默认端口（80/443）返回 None
        Some(port) => Some(format!("{}://{}:{}/", parsed.scheme(), host, port)),
        None => Some(format!("{}://{}/", parsed.scheme(), host)),
    }
}

#[async_trait]
impl SourceProvider for KyoaProvider {
    async fn fetch(
        &self,
        url: &str,
        request: &RequestConfig,
        etag: Option<&str>,
        last_modified: Option<&str>,
    ) -> Result<FetchOutcome, SourceError> {
        // 停滞超时：响应头、以及响应体相邻两段数据之间最多等多久。
        // 上游文件已有十几 MB，慢但一直有数据的下载不该被掐断，所以它不再是总时长。
        let stall = Duration::from_secs(request.timeout_seconds.clamp(1, 120));
        let mut last_error: Option<String> = None;

        for attempt in 0..3 {
            let mut builder = self
                .client
                .get(url)
                .timeout(TOTAL_LIMIT)
                .header(
                    "User-Agent",
                    if request.user_agent.is_empty() {
                        "vps-monitor/0.3"
                    } else {
                        &request.user_agent
                    },
                )
                .header("Accept", "application/json, application/javascript, text/javascript, */*;q=0.8");
            if let Some(referer) = referer_for(url) {
                builder = builder.header("Referer", referer);
            }
            // 空串等于没有游标（数据源不返回版本标记时本地存的是空串）
            if let Some(etag) = etag.filter(|v| !v.is_empty()) {
                builder = builder.header("If-None-Match", etag);
            }
            if let Some(lm) = last_modified.filter(|v| !v.is_empty()) {
                builder = builder.header("If-Modified-Since", lm);
            }

            let backoff = Duration::from_secs(2 * (attempt as u64 + 1));
            let mut response = match tokio::time::timeout(stall, builder.send()).await {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    last_error = Some(error_chain(&e));
                    tokio::time::sleep(backoff).await;
                    continue;
                }
                Err(_) => {
                    last_error = Some(format!("{stall:?} 内没有收到响应头"));
                    tokio::time::sleep(backoff).await;
                    continue;
                }
            };

            let status = response.status().as_u16();
            if retryable_status(status) && attempt < 2 {
                // body 丢弃即可；记录状态便于失败后诊断
                last_error = Some(format!("HTTP {status}"));
                tokio::time::sleep(Duration::from_secs(3 * (attempt as u64 + 1))).await;
                continue;
            }

            if status == 304 {
                return Ok(FetchOutcome::NotModified {
                    etag: response
                        .headers()
                        .get(reqwest::header::ETAG)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string)
                        .or_else(|| etag.map(str::to_string)),
                    last_modified: response
                        .headers()
                        .get(reqwest::header::LAST_MODIFIED)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string)
                        .or_else(|| last_modified.map(str::to_string)),
                });
            }
            if status != 200 {
                let body = tokio::time::timeout(stall, response.text())
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .unwrap_or_default();
                let snippet: String = body.chars().take(200).collect::<String>().replace('\n', " ");
                return Err(SourceError::Http { status, snippet });
            }

            let etag_out = response
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let lm_out = response
                .headers()
                .get(reqwest::header::LAST_MODIFIED)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);

            // 逐段读响应体：只有超过 stall 没有新数据才算失败。
            // 一次读到底的 `bytes()` 配合总超时，慢速下载到点会把已收到的内容全部作废。
            let mut bytes: Vec<u8> = Vec::new();
            loop {
                match tokio::time::timeout(stall, response.chunk()).await {
                    Ok(Ok(Some(chunk))) => bytes.extend_from_slice(&chunk),
                    Ok(Ok(None)) => break,
                    Ok(Err(e)) => {
                        return Err(SourceError::Network(format!(
                            "读取响应体失败（已收到 {} 字节）：{}",
                            bytes.len(),
                            error_chain(&e)
                        )));
                    }
                    Err(_) => {
                        return Err(SourceError::Network(format!(
                            "响应体超过 {stall:?} 没有新数据（已收到 {} 字节）",
                            bytes.len()
                        )));
                    }
                }
            }

            // 与旧版 utf-8-sig + errors=replace 对齐：BOM 剥除、非法字节替换
            let text = String::from_utf8_lossy(&bytes).to_string();
            return Ok(FetchOutcome::Modified {
                text,
                etag: etag_out,
                last_modified: lm_out,
            });
        }

        Err(SourceError::Network(format!(
            "请求失败：{}",
            last_error.unwrap_or_else(|| "未知错误".into())
        )))
    }

    fn parse(&self, text: &str) -> Result<serde_json::Value, SourceError> {
        parse_payload(text)
    }
}

fn parse_err<T>(msg: impl Into<String>) -> Result<T, SourceError> {
    Err(SourceError::Parse(msg.into()))
}

/// 文本 → payload JSON，统一成旧文件的形态（顶层 `vendors` / `history`，系列键等于系列名）。
/// 输入支持三种：`window.DATA = {...};` 前缀、纯 JSON、`{` 之前的杂前缀。
/// 数据支持两种：顶层带 `vendors`（旧文件），或顶层带 `data.vendors`（网站接口 `/api/catalog`）。
fn parse_payload(text: &str) -> Result<serde_json::Value, SourceError> {
    let text = text.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        return parse_err("响应内容为空");
    }

    let candidate: &str = if let Some(rest) = text.strip_prefix("window.DATA") {
        let rest = rest.trim_start();
        match rest.strip_prefix('=') {
            Some(after) => after.trim(),
            None => return parse_err("window.DATA 后缺少 ="),
        }
    } else {
        match text.find('{') {
            Some(start) => &text[start..],
            None => return parse_err("未找到 window.DATA JSON 对象"),
        }
    };

    // 流式取首个 JSON 值，忽略尾部多余内容（等价 Python raw_decode，兼容尾部分号）
    let mut stream = serde_json::Deserializer::from_str(candidate).into_iter::<serde_json::Value>();
    let value = match stream.next() {
        Some(Ok(v)) => v,
        Some(Err(e)) => return parse_err(format!("JSON 解析失败：{e}")),
        None => return parse_err("JSON 解析失败：空内容"),
    };
    unwrap_payload(value)
}

/// 两种数据形态统一成旧文件的结构：顶层带 `vendors` 原样返回；
/// 顶层带 `data.vendors`（网站接口）则拆掉外层包装、把系列键换回系列名；都不是按结构错误报
fn unwrap_payload(mut value: serde_json::Value) -> Result<serde_json::Value, SourceError> {
    if value.get("vendors").is_some() {
        return Ok(value);
    }
    let data = value
        .get_mut("data")
        .filter(|d| d.is_object() && d.get("vendors").is_some())
        .ok_or_else(|| SourceError::Parse("数据结构异常：缺少 vendors 字段".into()))?;
    let mut data = data.take();
    if let Some(map) = data.as_object_mut() {
        rekey_series(map);
    }
    Ok(data)
}

/// 接口形态里系列的 `key` 是哈希，换回系列名，与旧文件（及本地库的身份）一致；没有系列名置空，由归一化回落
fn rekey_series(data: &mut serde_json::Map<String, serde_json::Value>) {
    for series in data
        .get_mut("vendors")
        .and_then(|v| v.as_array_mut())
        .into_iter()
        .flatten()
        .filter_map(|vendor| vendor.get_mut("series"))
        .filter_map(|series| series.as_array_mut())
        .flatten()
    {
        let name = series.get("name").cloned().unwrap_or(serde_json::Value::Null);
        if let Some(map) = series.as_object_mut() {
            map.insert("key".to_string(), name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_with_window_data_prefix_and_trailing_semicolon() {
        let text = r#"window.DATA = {"vendors":[{"key":"v"}],"history":[]};"#;
        let value = parse_payload(text).unwrap();
        assert!(value.get("vendors").is_some());
    }

    #[test]
    fn parse_plain_json_and_prefix_noise() {
        let plain = r#" {"vendors":[]} "#;
        assert!(parse_payload(plain).is_ok());

        // { 前有杂前缀：退到首个 '{' 解析
        let noisy = "var x = 1;\n{\"vendors\":[]}";
        assert!(parse_payload(noisy).is_ok());
    }

    /// 接口形态里商品自带的编号要穿过解析、进到归一化结果里
    #[test]
    fn parse_catalog_keeps_product_id_for_normalize() {
        let text = r#"{"data":{"vendors":[{"key":"v","name":"V","series":[{"key":"s","name":"S","products":[
            {"id":"x-1","name":"A","region":"东京","buy_url":"https://x","price_usd":5.0,"status":true}]}]}],"history":[]}}"#;
        let snapshot = crate::monitor::normalize::normalize(&parse_payload(text).unwrap());
        assert_eq!(snapshot.products[0].source_id, "x-1");
    }

    #[test]
    fn parse_bom_stripped() {
        let text = "\u{feff}window.DATA={\"vendors\":[]};";
        assert!(parse_payload(text).is_ok());
    }

    /// 网站接口的返回：外层包装 + 两个同名系列（键是哈希）
    const CATALOG: &str = r#"{"data":{"vendors":[{"key":"evoxt","name":"Evoxt","series":[
        {"key":"532b9dfaec4a668ccaac","name":"Standard","region":"加拿大","products":[{"name":"VM-1","region":"加拿大"}]},
        {"key":"a5e0cdd049eba876a33b","name":"Standard","region":"波兰","products":[{"name":"VM-1","region":"波兰"}]}]}],
        "history":[{"time":"2026-12-25 18:37","name":"云悠 美国 洛杉矶 C.Std.T Basic","price":"¥19.99","buy_url":"https://example.com/buy"}]},
        "fxRates":{"USD":6.6887},"revision":655,"sync":{"checkedAt":"2026-12-25T10:43:54.380975+00:00","mode":"live"},
        "updatedAt":"2026-12-25T07:25:44.779331+00:00"}"#;

    /// 同一份数据的旧文件形态：两个地区并成一个系列
    const DATA_JS: &str = r#"{"vendors":[{"key":"evoxt","name":"Evoxt","series":[
        {"key":"Standard","name":"Standard","region":"加拿大","products":[
            {"name":"VM-1","region":"加拿大"},{"name":"VM-1","region":"波兰"}]}]}],"history":[
        {"time":"2026-12-25 18:37","name":"云悠 美国 洛杉矶 C.Std.T Basic","price":"¥19.99","buy_url":"https://example.com/buy"}]}"#;

    /// 解析结果里的身份集合（排序后）与地区清单
    fn identities(value: &serde_json::Value) -> (Vec<(String, String, String)>, Vec<String>) {
        let mut ids = Vec::new();
        let mut regions = Vec::new();
        for vendor in value["vendors"].as_array().unwrap() {
            for series in vendor["series"].as_array().unwrap() {
                for product in series["products"].as_array().unwrap() {
                    let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
                    ids.push((text(&vendor["key"]), text(&series["key"]), text(&product["name"])));
                    regions.push(text(&product["region"]));
                }
            }
        }
        ids.sort();
        (ids, regions)
    }

    #[test]
    fn parse_catalog_envelope_unwraps_data_and_rekeys_series() {
        let value = parse_payload(CATALOG).unwrap();
        // 外层包装拆掉：补货动态在顶层，接口多出来的键不带出来
        assert!(value.get("data").is_none());
        assert!(value.get("sync").is_none());
        assert_eq!(value["history"].as_array().unwrap().len(), 1);
        let keys: Vec<&str> = value["vendors"][0]["series"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["key"].as_str().unwrap())
            .collect();
        assert_eq!(keys, ["Standard", "Standard"]);
    }

    /// 同一份数据的两种形态，解析后的身份集合与地区清单完全相同
    #[test]
    fn catalog_and_data_js_forms_yield_same_identities() {
        let catalog = identities(&parse_payload(CATALOG).unwrap());
        let data_js = identities(&parse_payload(DATA_JS).unwrap());
        assert_eq!(catalog, data_js);
    }

    /// 三种输入（纯 JSON、window.DATA 前缀、杂前缀）对接口数据的结论一致
    #[test]
    fn parse_catalog_envelope_in_all_input_forms() {
        let plain = parse_payload(CATALOG).unwrap();
        assert_eq!(plain, parse_payload(&format!("window.DATA = {CATALOG};")).unwrap());
        assert_eq!(plain, parse_payload(&format!("var x = 1;\n{CATALOG}")).unwrap());
    }

    /// 系列名缺失：系列键为空，归一化回落到"默认"系列，商品不丢
    #[test]
    fn parse_catalog_series_without_name_falls_back_in_normalize() {
        let text = r#"{"data":{"vendors":[{"key":"v","series":[{"key":"k","products":[{"name":"VM-1"}]}]}]}}"#;
        let snapshot = crate::monitor::normalize::normalize(&parse_payload(text).unwrap());
        assert_eq!(snapshot.products.len(), 1);
        assert_eq!(snapshot.products[0].series_key, "默认");
    }

    #[test]
    fn parse_rejects_bad_input() {
        assert!(matches!(parse_payload(""), Err(SourceError::Parse(_))));
        assert!(matches!(parse_payload("no braces here"), Err(SourceError::Parse(_))));
        // 缺 vendors 字段
        assert!(matches!(
            parse_payload(r#"window.DATA = {"foo":1};"#),
            Err(SourceError::Parse(_))
        ));
        // JSON 中断
        assert!(matches!(
            parse_payload(r#"window.DATA = {"vendors":[};"#),
            Err(SourceError::Parse(_))
        ));
        // 两种形态都不是的 JSON：按结构错误报，不再原样放行
        assert!(matches!(parse_payload(r#"{"foo":1}"#), Err(SourceError::Parse(_))));
        assert!(matches!(parse_payload(r#"{"data":{"foo":1}}"#), Err(SourceError::Parse(_))));
        assert!(matches!(parse_payload(r#"{"data":[1]}"#), Err(SourceError::Parse(_))));
        assert!(matches!(parse_payload(r#"[1, {"a": 1}]"#), Err(SourceError::Parse(_))));
        assert_eq!(
            parse_payload(r#"{"foo":1}"#).unwrap_err().to_string(),
            "解析失败: 数据结构异常：缺少 vendors 字段"
        );
    }

    #[test]
    fn referer_derived_from_source_url() {
        assert_eq!(
            referer_for("https://kyoa.de/data.js").as_deref(),
            Some("https://kyoa.de/")
        );
        // 非默认端口保留
        assert_eq!(
            referer_for("http://mirror.example:8080/data.js").as_deref(),
            Some("http://mirror.example:8080/")
        );
        // scheme 默认端口规范化掉，不重复拼接
        assert_eq!(
            referer_for("https://x.example:443/data.js").as_deref(),
            Some("https://x.example/")
        );
        assert_eq!(referer_for("not a url"), None);
    }

    // ---- fetch：用最小 TCP 假上游验证超时语义与 gzip ----

    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const BODY: &str = r#"window.DATA = {"vendors":[{"key":"v"}]};"#;

    /// BODY 的 gzip 压缩结果（`gzip.compress(BODY, mtime=0)`）
    const GZ: [u8; 58] = [
        0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x0a, 0x2b, 0xcf, 0xcc, 0x4b, 0xc9,
        0x2f, 0xd7, 0x73, 0x71, 0x0c, 0x71, 0x54, 0xb0, 0x55, 0xa8, 0x56, 0x2a, 0x4b, 0x05, 0xf2,
        0x8b, 0x8a, 0x95, 0xac, 0xa2, 0xab, 0x95, 0xb2, 0x53, 0x2b, 0x95, 0xac, 0x94, 0xca, 0x94,
        0x6a, 0x63, 0x6b, 0xad, 0x01, 0x45, 0xf6, 0x1b, 0x61, 0x28, 0x00, 0x00, 0x00,
    ];

    fn request_with_timeout(seconds: u64) -> RequestConfig {
        RequestConfig {
            timeout_seconds: seconds,
            ..Default::default()
        }
    }

    /// 以给定的超时配置请求一次，断言失败并返回错误
    async fn fetch_err(url: &str, seconds: u64) -> SourceError {
        match KyoaProvider::new()
            .fetch(url, &request_with_timeout(seconds), None, None)
            .await
        {
            Err(e) => e,
            Ok(_) => panic!("fetch 应失败"),
        }
    }

    fn ok_head(len: usize) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/javascript\r\nContent-Length: {len}\r\n\r\n"
        )
        .into_bytes()
    }

    /// 起一个假上游：接一个连接，读完请求头后按 `parts`（内容 + 写完后的等待）写出，
    /// 写完后把连接再挂 `hold` 这么久（模拟"发一半停住"），最后断开。
    /// 返回 data.js 的地址和收到的原始请求。
    async fn spawn_server(
        parts: Vec<(Vec<u8>, Duration)>,
        hold: Duration,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/data.js", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut raw = Vec::new();
            let mut buf = [0u8; 1024];
            // GET 没有请求体，读到请求头结束为止
            while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                let Ok(n) = socket.read(&mut buf).await else {
                    break;
                };
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
            }
            seen.lock().unwrap().push(String::from_utf8_lossy(&raw).to_lowercase());
            for (part, wait) in &parts {
                if socket.write_all(part).await.is_err() {
                    break;
                }
                tokio::time::sleep(*wait).await;
            }
            tokio::time::sleep(hold).await;
        });
        (url, requests)
    }

    /// 整段下载耗时超过停滞超时，但相邻两段数据的间隔都没超过：必须读完，不能掐断。
    /// 间隔 500ms 对停滞超时 2s，给重负载的机器留足余量；断言"整体超过 2 秒"由服务端的
    /// 睡眠时长保证（睡眠不会提前醒），所以整体不会早于 2.5 秒。
    #[tokio::test]
    async fn slow_but_progressing_body_is_not_cut_off() {
        let step = Duration::from_millis(500);
        let mut parts = vec![(ok_head(BODY.len()), step)];
        for piece in BODY.as_bytes().chunks(7) {
            parts.push((piece.to_vec(), step));
        }
        let (url, _) = spawn_server(parts, Duration::ZERO).await;

        let started = std::time::Instant::now();
        let outcome = KyoaProvider::new()
            .fetch(&url, &request_with_timeout(2), None, None)
            .await
            .unwrap();
        // 守住用例本身：若整体没超过停滞超时，就没能证明"不是按总时长算的"
        assert!(started.elapsed() > Duration::from_secs(2));

        match outcome {
            FetchOutcome::Modified { text, .. } => assert_eq!(text, BODY),
            _ => panic!("应为 Modified"),
        }
    }

    /// 响应体发了一半停住：到停滞超时就失败，并报出已收到多少
    #[tokio::test]
    async fn stalled_body_fails_after_stall_timeout() {
        let mut first = ok_head(BODY.len());
        first.extend_from_slice(&BODY.as_bytes()[..10]);
        let (url, _) = spawn_server(vec![(first, Duration::ZERO)], Duration::from_secs(60)).await;

        let started = std::time::Instant::now();
        let msg = fetch_err(&url, 1).await.to_string();
        assert!(msg.contains("响应体超过 1s 没有新数据"), "{msg}");
        assert!(msg.contains("已收到 10 字节"), "{msg}");
        assert!(started.elapsed() < Duration::from_secs(10), "不该等到总时长上限");
    }

    /// 连响应头都不回：同样按停滞超时失败（而不是干等到总时长上限），最终错误带上原因。
    /// 暂停时钟下 TCP 收发仍是真实时间，所以只断言客户端一侧的结论。
    #[tokio::test(start_paused = true)]
    async fn missing_response_header_fails_after_stall_timeout() {
        let (url, _) = spawn_server(vec![], Duration::from_secs(60)).await;

        let err = fetch_err(&url, 1).await;
        assert!(
            err.to_string().contains("请求失败：1s 内没有收到响应头"),
            "{err}"
        );
    }

    /// 响应体没发完连接就断了：按"读取失败"报错，带上已收字节数和底层原因
    #[tokio::test]
    async fn cut_off_body_fails_with_bytes_received() {
        let mut first = ok_head(BODY.len());
        first.extend_from_slice(&BODY.as_bytes()[..10]);
        // 声明的长度比实际发出去的多：写完 10 字节就断开
        let (url, _) = spawn_server(vec![(first, Duration::ZERO)], Duration::ZERO).await;

        let err = fetch_err(&url, 5).await;
        assert!(matches!(err, SourceError::Network(_)), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("读取响应体失败（已收到 10 字节）"), "{msg}");
        // reqwest 自己只给一句错误类别；底层原因要跟在它后面
        let cause = msg.split("字节）：").nth(1).unwrap_or_default();
        assert!(cause.contains(": "), "应带上底层原因：{msg}");
    }

    /// gzip 响应在 HTTP 层正常结束、但压缩流被截断（上游原地重写时的形态）：
    /// 必须按读取失败处理，不能把解压出来的半截内容当成完整数据
    #[tokio::test]
    async fn truncated_gzip_body_fails_instead_of_partial_data() {
        let half = &GZ[..GZ.len() / 2];
        let parts = vec![
            (
                b"HTTP/1.1 200 OK\r\nContent-Type: application/javascript\r\n\
                 Content-Encoding: gzip\r\nTransfer-Encoding: chunked\r\n\r\n"
                    .to_vec(),
                Duration::ZERO,
            ),
            (format!("{:x}\r\n", half.len()).into_bytes(), Duration::ZERO),
            (half.to_vec(), Duration::ZERO),
            // 结束块：HTTP 层看这是一份完整响应
            (b"\r\n0\r\n\r\n".to_vec(), Duration::ZERO),
        ];
        let (url, _) = spawn_server(parts, Duration::ZERO).await;

        let err = fetch_err(&url, 5).await;
        assert!(matches!(err, SourceError::Network(_)), "{err:?}");
        assert!(err.to_string().contains("读取响应体失败"), "{err}");
    }

    /// 上游回 gzip 时请求要声明支持，并自动解压后再交给解析
    #[tokio::test]
    async fn gzip_response_is_decoded() {
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/javascript\r\n\
             Content-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            GZ.len()
        )
        .into_bytes();
        let (url, requests) = spawn_server(
            vec![(head, Duration::ZERO), (GZ.to_vec(), Duration::ZERO)],
            Duration::from_secs(1),
        )
        .await;

        let outcome = KyoaProvider::new()
            .fetch(&url, &request_with_timeout(5), None, None)
            .await
            .unwrap();
        let raw = requests.lock().unwrap()[0].clone();
        assert!(raw.contains("accept-encoding: gzip"), "请求应声明支持 gzip：{raw}");
        assert!(raw.contains("accept: application/json"), "请求应声明要 JSON：{raw}");
        match outcome {
            FetchOutcome::Modified { text, .. } => assert_eq!(text, BODY),
            _ => panic!("应为 Modified"),
        }
    }

    /// 本地游标是空串时不发条件请求头；有值才发
    #[tokio::test]
    async fn conditional_headers_follow_non_empty_cursors() {
        let body = vec![(ok_head(BODY.len()), Duration::ZERO), (BODY.as_bytes().to_vec(), Duration::ZERO)];
        let (url, requests) = spawn_server(body.clone(), Duration::ZERO).await;
        KyoaProvider::new()
            .fetch(&url, &request_with_timeout(5), Some(""), Some(""))
            .await
            .unwrap();
        let raw = requests.lock().unwrap()[0].clone();
        assert!(!raw.contains("if-none-match"), "{raw}");
        assert!(!raw.contains("if-modified-since"), "{raw}");

        let (url, requests) = spawn_server(body, Duration::ZERO).await;
        KyoaProvider::new()
            .fetch(&url, &request_with_timeout(5), Some("W/\"x\""), Some("Wed, 01 Jan 2026 00:00:00 GMT"))
            .await
            .unwrap();
        let raw = requests.lock().unwrap()[0].clone();
        assert!(raw.contains("if-none-match: w/\"x\""), "{raw}");
        assert!(raw.contains("if-modified-since: wed, 01 jan 2026 00:00:00 gmt"), "{raw}");
    }
}
