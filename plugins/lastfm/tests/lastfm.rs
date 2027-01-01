//! lastfm 官方插件验收测试（bio 语言回退 / body error / 上报 ignored / 缺凭据零外呼）。
//!
//! 断言逐条移植自 TMA 主仓 `crates/scrape/src/builtin_tests/lastfm.rs`；
//! 事件（scrobble / now_playing）与网页授权（authorize start/complete）经
//! testkit 的 stub 出站与真实签名包驱动。

use std::collections::BTreeMap;
use std::sync::Arc;

use testkit::{
    BEATLES_MBID, LibraryType, NowPlayingEventPayload, PluginActionRequest, PluginErrorCode,
    PluginEventRequest, Route, RouteBuilder, ScrobbleEventPayload, StubProxy, TrackEventFields,
    artist_query,
};

/// 构建 wasm → 测试私钥 pack → 验签 → 实例化（`tma_config` 返回 runtime_config 原样）。
fn load(runtime_config: &str, proxy: Arc<StubProxy>) -> testkit::Driver {
    testkit::HostSim::new()
        .config(runtime_config)
        .proxy(proxy)
        .load_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")))
}

/// bio 中文缺失 → 英文重取；图片取最大尺寸；MBID 直落；api_key 进 query。
#[test]
fn lastfm_bio_falls_back_to_en_and_emits_image_ids_and_url() {
    let zh_body = serde_json::json!({
        "artist": {
            "name": "The Beatles",
            "mbid": BEATLES_MBID,
            "url": "https://www.last.fm/music/The+Beatles",
            "image": [
                { "size": "small", "#text": "https://img.lastfm/small.jpg" },
                { "size": "mega", "#text": "https://img.lastfm/mega.jpg" }
            ],
            "bio": { "summary": "", "content": "" }
        }
    });
    let en_body = serde_json::json!({
        "artist": {
            "bio": { "summary": "English bio <a href=\"x\">link</a> Read more on Last.fm." }
        }
    });
    let proxy = StubProxy::new(vec![
        Route {
            needle: "lang=zh".into(),
            status: 200,
            headers: BTreeMap::new(),
            body: zh_body.to_string(),
        },
        Route {
            needle: "lang=en".into(),
            status: 200,
            headers: BTreeMap::new(),
            body: en_body.to_string(),
        },
    ]);
    let provider = load(r#"{"api_key":"test-key","language":"zh"}"#, proxy);

    let r = provider
        .call_scrape(artist_query(Some(BEATLES_MBID), Some("The Beatles")))
        .unwrap();

    // bio：zh 空回退 en；HTML 剥离 + Last.fm 尾巴截断。
    let bio = r.bio.expect("en 回退应产出 bio");
    assert_eq!(bio.text, "English bio link");
    assert_eq!(bio.source, "lastfm");
    // 图片：mega 优先于 small；无 license（Last.fm 无此语义）。
    let img = r.image.expect("应解析图片");
    assert_eq!(img.url, "https://img.lastfm/mega.jpg");
    assert_eq!(img.source, "lastfm");
    assert!(img.license.is_none());
    // external_id：优先 body mbid；URL 原样带出。
    assert_eq!(r.external_ids.len(), 1);
    assert_eq!(r.external_ids[0].provider, "lastfm");
    assert_eq!(r.external_ids[0].external_id, BEATLES_MBID);
    assert_eq!(
        r.external_ids[0].url.as_deref(),
        Some("https://www.last.fm/music/The+Beatles")
    );
    assert!((r.confidence - 1.0).abs() < f32::EPSILON, "MBID 直查 1.0");

    // 两次 getInfo：lang=zh 与 lang=en；api_key 原样拼 query。
    let urls = provider.http_urls();
    assert_eq!(urls.len(), 2);
    assert!(urls[0].starts_with("https://ws.audioscrobbler.com/2.0/"));
    assert!(
        urls.iter()
            .all(|u| u.contains("method=artist.getInfo") && u.contains("api_key=test-key")),
        "api_key 应随每个请求: {urls:?}"
    );
    assert!(urls[0].contains("lang=zh") && urls[1].contains("lang=en"));
}

/// Last.fm 200 响应体内的凭据/参数类 error（4/6 等）→ 不可重试的
/// InvalidArgument，透传 error 码与 message。
#[test]
fn lastfm_body_error_credential_and_param_errors_are_not_retryable() {
    for (code, message) in [
        (4, "Invalid authentication credentials"),
        (6, "The artist you supplied could not be found"),
    ] {
        let proxy = StubProxy::new(vec![RouteBuilder::json(
            "ws.audioscrobbler.com",
            serde_json::json!({ "error": code, "message": message }),
        )]);
        let provider = load(r#"{"api_key":"k"}"#, proxy);

        let err = provider
            .call_scrape(artist_query(Some(BEATLES_MBID), None))
            .unwrap_err();
        assert_eq!(err.code, PluginErrorCode::InvalidArgument, "error {code}");
        assert!(!err.retryable, "error {code} 不应重试");
        assert!(
            err.message
                .contains(&format!("Last.fm error {code}: {message}")),
            "应透传 body error/message: {}",
            err.message
        );
    }
}

/// 其余业务类 error（如 2/5/7/8 等）仍为不可重试的 PermanentFailure。
#[test]
fn lastfm_body_error_other_business_errors_stay_permanent() {
    for code in [2, 3, 5, 7, 8, 13] {
        let proxy = StubProxy::new(vec![RouteBuilder::json(
            "ws.audioscrobbler.com",
            serde_json::json!({ "error": code, "message": "boom" }),
        )]);
        let provider = load(r#"{"api_key":"k"}"#, proxy);

        let err = provider
            .call_scrape(artist_query(Some(BEATLES_MBID), None))
            .unwrap_err();
        assert_eq!(err.code, PluginErrorCode::PermanentFailure, "error {code}");
        assert!(!err.retryable, "error {code} 不应重试");
        assert!(err.message.contains(&format!("Last.fm error {code}")));
    }
}

/// 刮削收到限流（29）与临时故障（11/16）→ 可重试错误：29 为 RateLimited，
/// 11/16 为可重试 Network（与上报侧 `scrobble::body_error` 同一码表）。
#[test]
fn lastfm_body_error_rate_limit_and_transient_errors_are_retryable() {
    for (code, expected) in [
        (29, PluginErrorCode::RateLimited),
        (11, PluginErrorCode::Network),
        (16, PluginErrorCode::Network),
    ] {
        let proxy = StubProxy::new(vec![RouteBuilder::json(
            "ws.audioscrobbler.com",
            serde_json::json!({ "error": code, "message": "try later" }),
        )]);
        let provider = load(r#"{"api_key":"k"}"#, proxy);

        let err = provider
            .call_scrape(artist_query(Some(BEATLES_MBID), None))
            .unwrap_err();
        assert_eq!(err.code, expected, "error {code}");
        assert!(err.retryable, "error {code} 应可重试");
        assert!(
            err.message
                .contains(&format!("Last.fm error {code}: try later")),
            "应透传 body error/message: {}",
            err.message
        );
    }
}

/// 畸形响应（`error` 键存在但非整数，如字符串 / null）：仍是不可重试的
/// PermanentFailure，不能当作成功响应吞掉。
#[test]
fn lastfm_non_integer_body_error_is_still_a_failure() {
    for raw in [serde_json::json!("10"), serde_json::json!(null)] {
        let proxy = StubProxy::new(vec![RouteBuilder::json(
            "ws.audioscrobbler.com",
            serde_json::json!({ "error": raw, "message": "Invalid API key" }),
        )]);
        let provider = load(r#"{"api_key":"k"}"#, proxy);

        let err = provider
            .call_scrape(artist_query(Some(BEATLES_MBID), None))
            .unwrap_err();
        assert_eq!(err.code, PluginErrorCode::PermanentFailure, "error {raw}");
        assert!(!err.retryable, "error {raw}");
        assert!(
            err.message.starts_with("Last.fm error ") && err.message.ends_with(": Invalid API key"),
            "应保留错误文案: {}",
            err.message
        );
    }
}

/// 未配置 api_key：PermanentFailure 且零外呼（原生 new() 返回 None 的等价语义）。
#[test]
fn lastfm_missing_api_key_fails_without_outbound() {
    let provider = load("{}", StubProxy::new(vec![]));

    let err = provider
        .call_scrape(artist_query(Some(BEATLES_MBID), None))
        .unwrap_err();
    assert_eq!(err.code, PluginErrorCode::PermanentFailure);
    assert!(err.message.contains("api_key"));
    assert!(provider.http_requests().is_empty(), "缺凭据不应外呼");
}

/// manifest 契约：版本与 Cargo.toml 同源（`env!("CARGO_PKG_VERSION")`），
/// ABI 声明的闭区间固定为 1.5–1.7，三档宿主（v0.1.41 / v0.1.53 / v0.1.56）
/// 都落在已实测范围内且不把区间说大。
#[test]
fn manifest_declares_version_and_abi_range() {
    let raw = include_str!("../manifest.json");
    let manifest: testkit::PluginManifest =
        serde_json::from_str(raw).expect("manifest.json must be valid JSON");
    assert_eq!(manifest.id, "tma.official.lastfm");
    assert_eq!(manifest.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(manifest.abi.min, testkit::AbiVersion::new(1, 5));
    assert_eq!(manifest.abi.max, testkit::AbiVersion::new(1, 7));
    for host in [
        testkit::AbiVersion::new(1, 5),
        testkit::AbiVersion::new(1, 6),
        testkit::AbiVersion::new(1, 7),
    ] {
        assert!(
            manifest.abi_compatible(host),
            "宿主 ABI {host:?} 应接受该包的 1.5..=1.7 声明"
        );
    }
    assert!(
        !manifest.abi_compatible(testkit::AbiVersion::new(1, 4)),
        "1.4 宿主不在声明区间内（1.5 才声明 library_types）"
    );
}

// ---------------------------------------------------------------------------
// 事件：scrobble / now_playing + authorize 网页授权（模拟上游）
// ---------------------------------------------------------------------------

fn track() -> TrackEventFields {
    TrackEventFields {
        library_type: LibraryType::Music,
        track_title: "曲名".into(),
        primary_artist: "主艺人".into(),
        artists: vec![],
        album_name: None,
        album_artist: None,
        track_number: None,
        disc_number: None,
        year: None,
        duration_seconds: Some(213),
        recording_mbid: None,
        artist_mbids: None,
        album_mbid: None,
    }
}

fn scrobble(track: TrackEventFields) -> PluginEventRequest {
    PluginEventRequest::Scrobble(ScrobbleEventPayload {
        event_id: "evt-1".into(),
        track,
        played_at: 1_735_689_600,
    })
}

fn now_playing(track: TrackEventFields) -> PluginEventRequest {
    PluginEventRequest::NowPlaying(NowPlayingEventPayload {
        track,
        position_ms: 42_000,
        duration_ms: 213_500,
    })
}

/// 从 urlencoded form body 取 `api_sig` 并断言是 32 位十六进制 MD5。
fn assert_api_sig(body: &str) {
    let sig = body
        .split('&')
        .find_map(|pair| pair.strip_prefix("api_sig="))
        .unwrap_or_else(|| panic!("form body 缺 api_sig: {body}"));
    assert_eq!(sig.len(), 32, "api_sig 应为 32 位十六进制：{sig}");
    assert!(
        sig.bytes().all(|b| b.is_ascii_hexdigit()),
        "api_sig 非十六进制：{sig}"
    );
}

fn authorize(payload: Option<serde_json::Value>, locale: Option<&str>) -> PluginActionRequest {
    PluginActionRequest {
        action_id: "authorize".into(),
        payload,
        locale: locale.map(str::to_string),
    }
}

/// scrobble / now_playing 事件 → `POST https://ws.audioscrobbler.com/2.0/`：
/// 已签名 form body（scrobble 走 track.scrobble 带 timestamp；now_playing 走
/// track.updateNowPlaying 不带 timestamp），均带 api_key / sk / api_sig。
#[test]
fn lastfm_scrobble_and_now_playing_post_signed_requests() {
    let proxy = StubProxy::new(vec![RouteBuilder::json(
        "ws.audioscrobbler.com/2.0/",
        serde_json::json!({}),
    )]);
    let plugin = load(
        r#"{"api_key":"test-key","shared_secret":"test-secret","session_key":"sess-1"}"#,
        proxy.clone(),
    );

    let resp = plugin.call_event(scrobble(track())).unwrap();
    assert!(resp.ok, "scrobble 应被接受: {resp:?}");
    let resp = plugin.call_event(now_playing(track())).unwrap();
    assert!(resp.ok, "now_playing 应被接受: {resp:?}");

    let requests = plugin.http_requests();
    assert_eq!(requests.len(), 2, "scrobble → now_playing 各一次出站");
    for req in &requests {
        assert_eq!(req.method, "POST");
        assert_eq!(req.url, "https://ws.audioscrobbler.com/2.0/");
        assert_eq!(
            req.headers.get("Content-Type").map(String::as_str),
            Some("application/x-www-form-urlencoded")
        );
    }
    let scrobble_body = String::from_utf8(requests[0].body.clone().expect("scrobble 带 form body"))
        .expect("body 是 UTF-8 form");
    assert!(scrobble_body.contains("method=track.scrobble"));
    assert!(scrobble_body.contains("timestamp=1735689600"));
    assert!(scrobble_body.contains("sk=sess-1"));
    assert!(scrobble_body.contains("api_key=test-key"));
    assert_api_sig(&scrobble_body);
    let now_body = String::from_utf8(requests[1].body.clone().expect("now_playing 带 form body"))
        .expect("body 是 UTF-8 form");
    assert!(now_body.contains("method=track.updateNowPlaying"));
    assert!(!now_body.contains("timestamp="), "now_playing 不带时间戳");
    assert!(now_body.contains("sk=sess-1"));
    assert!(now_body.contains("api_key=test-key"));
    assert_api_sig(&now_body);
}

/// 会话失效（Last.fm error 9）→ 拒绝且提示到「我的集成」重连；临时故障
/// （error 11）→ 拒绝但保持可重试（与宿主重试队列口径一致）。
#[test]
fn lastfm_scrobble_upstream_errors_are_classified() {
    let proxy = StubProxy::new(vec![RouteBuilder::json(
        "ws.audioscrobbler.com/2.0/",
        serde_json::json!({"error": 9, "message": "Invalid session key"}),
    )]);
    let plugin = load(
        r#"{"api_key":"k","shared_secret":"s","session_key":"expired"}"#,
        proxy.clone(),
    );
    let resp = plugin.call_event(scrobble(track())).unwrap();
    assert!(!resp.ok);
    let err = resp.error.expect("拒绝应带 PluginError");
    assert_eq!(err.code, PluginErrorCode::InvalidArgument);
    assert!(!err.retryable, "error 9 不可重试");
    assert!(err.message.contains("重新连接"), "{}", err.message);

    let proxy = StubProxy::new(vec![RouteBuilder::json(
        "ws.audioscrobbler.com/2.0/",
        serde_json::json!({"error": 11, "message": "Service offline"}),
    )]);
    let plugin = load(
        r#"{"api_key":"k","shared_secret":"s","session_key":"sess-1"}"#,
        proxy.clone(),
    );
    let resp = plugin.call_event(now_playing(track())).unwrap();
    assert!(!resp.ok);
    let err = resp.error.expect("拒绝应带 PluginError");
    assert!(err.retryable, "error 11 可重试");
}

/// 网页授权：start 调 auth.getToken 返回授权页与 resume_token；complete
/// 调 auth.getSession 换取 session_key 并经 persist_secrets 交宿主落盘。
#[test]
fn lastfm_authorize_start_then_complete_persists_session_key() {
    let cfg = r#"{"api_key":"test-key","shared_secret":"test-secret"}"#;

    let start_proxy = StubProxy::new(vec![RouteBuilder::json(
        "ws.audioscrobbler.com/2.0/",
        serde_json::json!({"token": "tok-1"}),
    )]);
    let plugin = load(cfg, start_proxy.clone());
    let start = plugin.call_action(authorize(None, Some("zh"))).unwrap();
    assert!(start.ok, "start 应成功: {}", start.message);
    assert!(start.pending, "start 后等待用户在上游授权");
    assert_eq!(start.resume_token.as_deref(), Some("tok-1"));
    assert_eq!(
        start.authorization_url.as_deref(),
        Some("https://www.last.fm/api/auth/?api_key=test-key&token=tok-1")
    );
    let reqs = plugin.http_requests();
    assert_eq!(reqs.len(), 1);
    let start_body = String::from_utf8(reqs[0].body.clone().unwrap()).unwrap();
    assert!(start_body.contains("method=auth.getToken"));
    assert_api_sig(&start_body);

    let complete_proxy = StubProxy::new(vec![RouteBuilder::json(
        "ws.audioscrobbler.com/2.0/",
        serde_json::json!({"session": {"name": "alice", "key": "sess-xyz"}}),
    )]);
    let plugin = load(cfg, complete_proxy.clone());
    let complete = plugin
        .call_action(authorize(
            Some(serde_json::json!({"phase": "complete", "token": "tok-1"})),
            Some("zh"),
        ))
        .unwrap();
    assert!(complete.ok, "complete 应成功: {}", complete.message);
    assert!(!complete.pending);
    assert_eq!(
        complete
            .persist_secrets
            .as_ref()
            .and_then(|map| map.get("session_key"))
            .map(String::as_str),
        Some("sess-xyz")
    );
    let reqs = plugin.http_requests();
    assert_eq!(reqs.len(), 1);
    let complete_body = String::from_utf8(reqs[0].body.clone().unwrap()).unwrap();
    assert!(complete_body.contains("method=auth.getSession"));
    assert!(complete_body.contains("token=tok-1"));
    assert_api_sig(&complete_body);
}

/// 上游明确拒绝凭据（Last.fm error 4）→ ok:false 且文案指 API key/Shared
/// secret 无效，不是网络错误。
#[test]
fn lastfm_authorize_invalid_credentials_reports_rejected() {
    let proxy = StubProxy::new(vec![RouteBuilder::json(
        "ws.audioscrobbler.com/2.0/",
        serde_json::json!({"error": 4, "message": "Invalid authentication credentials"}),
    )]);
    let plugin = load(
        r#"{"api_key":"bad-key","shared_secret":"bad-secret"}"#,
        proxy.clone(),
    );
    let resp = plugin.call_action(authorize(None, Some("zh"))).unwrap();
    assert!(!resp.ok);
    assert!(
        resp.message.contains("无效"),
        "中文文案应指凭据无效: {}",
        resp.message
    );
}

// ---------------------------------------------------------------------------
// Driver 验收：上报策略门禁 + 授权 phase 轮询（纯策略经 call_event /
// call_action 驱动，出站走 StubProxy 记录）
// ---------------------------------------------------------------------------

/// 过短曲目（<30s）直接接受跳过：零外呼。
#[test]
fn lastfm_short_track_event_is_accepted_without_outbound() {
    let proxy = StubProxy::new(vec![]);
    let plugin = load(
        r#"{"api_key":"k","shared_secret":"s","session_key":"sess-1"}"#,
        proxy,
    );
    let mut t = track();
    t.duration_seconds = Some(29);
    let resp = plugin.call_event(scrobble(t)).unwrap();
    assert!(resp.ok, "过短曲目应被接受跳过: {resp:?}");
    assert!(plugin.http_requests().is_empty(), "过短曲目不应发出请求");
}

/// 未绑定 session_key（有 api_key+shared_secret）→ 拒绝「未绑定」，零外呼。
#[test]
fn lastfm_scrobble_without_session_key_is_rejected_without_outbound() {
    let proxy = StubProxy::new(vec![]);
    let plugin = load(r#"{"api_key":"k","shared_secret":"s"}"#, proxy);
    let resp = plugin.call_event(scrobble(track())).unwrap();
    assert!(!resp.ok);
    let err = resp.error.expect("拒绝应带 PluginError");
    assert_eq!(err.code, PluginErrorCode::InvalidArgument);
    assert!(!err.retryable);
    assert!(err.message.contains("未绑定"), "{}", err.message);
    assert!(plugin.http_requests().is_empty(), "未绑定不应外呼");
}

/// 有 session_key 但缺全局 shared_secret → 拒绝「未配置」，零外呼。
#[test]
fn lastfm_event_without_shared_secret_is_rejected_without_outbound() {
    let proxy = StubProxy::new(vec![]);
    let plugin = load(r#"{"api_key":"k","session_key":"sess-1"}"#, proxy);
    let resp = plugin.call_event(now_playing(track())).unwrap();
    assert!(!resp.ok);
    let err = resp.error.expect("拒绝应带 PluginError");
    assert_eq!(err.code, PluginErrorCode::InvalidArgument);
    assert!(err.message.contains("未配置"), "{}", err.message);
    assert!(plugin.http_requests().is_empty(), "缺凭据不应外呼");
}

/// authorize complete 上游 error 14（token 尚未授权）→ 成功态但 pending，
/// 宿主据此继续轮询 complete。
#[test]
fn lastfm_authorize_complete_pending_when_token_not_yet_authorized() {
    let proxy = StubProxy::new(vec![RouteBuilder::json(
        "ws.audioscrobbler.com/2.0/",
        serde_json::json!({"error": 14, "message": "This token has not yet been authorized"}),
    )]);
    let plugin = load(r#"{"api_key":"k","shared_secret":"s"}"#, proxy);
    let resp = plugin
        .call_action(authorize(
            Some(serde_json::json!({"phase": "complete", "token": "tok-1"})),
            Some("zh"),
        ))
        .unwrap();
    assert!(resp.ok, "error 14 是等待态而非失败: {}", resp.message);
    assert!(resp.pending, "应保持 pending: {}", resp.message);
    assert!(resp.message.contains("等待"), "{}", resp.message);
    let reqs = plugin.http_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method, "POST");
    let body = String::from_utf8(reqs[0].body.clone().unwrap()).unwrap();
    assert!(body.contains("method=auth.getSession"));
    assert!(body.contains("token=tok-1"));
}

/// authorize complete 缺 token → 「授权未开始」，零外呼。
#[test]
fn lastfm_authorize_complete_without_token_fails_without_outbound() {
    let proxy = StubProxy::new(vec![]);
    let plugin = load(r#"{"api_key":"k","shared_secret":"s"}"#, proxy);
    let resp = plugin
        .call_action(authorize(
            Some(serde_json::json!({"phase": "complete"})),
            Some("zh"),
        ))
        .unwrap();
    assert!(!resp.ok);
    assert!(resp.message.contains("授权未开始"), "{}", resp.message);
    assert!(plugin.http_requests().is_empty(), "缺 token 不应外呼");
}

/// bio summary 里实体编码的标签不能还原成 HTML：单层编码剥成空简介，
/// 双重编码剥掉标签后只留文本，普通实体的输出保持原样（INT-16）。
#[test]
fn lastfm_bio_strips_entity_encoded_and_double_encoded_tags() {
    for (summary, expected) in [
        ("&lt;img src=x onerror=alert(1)&gt;", None),
        ("&amp;lt;b&amp;gt;x&amp;lt;/b&amp;gt;", Some("x")),
        ("A &lt;b&gt;bold&lt;/b&gt; &amp; B", Some("A bold & B")),
    ] {
        let body = serde_json::json!({
            "artist": {
                "name": "The Beatles",
                "mbid": BEATLES_MBID,
                "bio": { "summary": summary, "content": "" }
            }
        });
        let proxy = StubProxy::new(vec![RouteBuilder::json("ws.audioscrobbler.com", body)]);
        let provider = load(r#"{"api_key":"k"}"#, proxy);

        let r = provider
            .call_scrape(artist_query(Some(BEATLES_MBID), Some("The Beatles")))
            .unwrap();
        match expected {
            Some(text) => {
                let bio = r.bio.expect("应产出 bio");
                assert_eq!(bio.text, text, "summary: {summary}");
                assert_eq!(bio.source, "lastfm");
            }
            None => assert!(r.bio.is_none(), "summary: {summary} 应剥成空简介"),
        }
    }
}

// ---------------------------------------------------------------------------
// 上报事件（tma_event）：ignored 响应不再当成功
// ---------------------------------------------------------------------------

/// 上报配置：api_key + shared_secret + 用户授权落盘的 session_key。
const REPORT_CONFIG: &str = r#"{"api_key":"k","shared_secret":"s","session_key":"sk"}"#;

/// ignored=1 且无顶层 error：事件不返回 accepted；时间戳过旧（code 3）
/// 不可重试，原因文案透传。
#[test]
fn lastfm_ignored_scrobble_is_rejected() {
    let proxy = StubProxy::new(vec![RouteBuilder::json(
        "ws.audioscrobbler.com",
        serde_json::json!({
            "scrobbles": {
                "@attr": { "accepted": "0", "ignored": "1" },
                "scrobble": {
                    "artist": { "#text": "主艺人", "corrected": "0" },
                    "track": { "#text": "曲名", "corrected": "0" },
                    "timestamp": "1735689600",
                    "ignoredMessage": { "code": "3", "#text": "Timestamp was too old" }
                }
            }
        }),
    )]);
    let plugin = load(REPORT_CONFIG, proxy);

    let resp = plugin.call_event(scrobble(track())).unwrap();
    assert!(!resp.ok, "ignored=1 不得当成功: {resp:?}");
    let err = resp.error.expect("拒绝应带 error");
    assert_eq!(err.code, PluginErrorCode::PermanentFailure);
    assert!(!err.retryable, "时间戳过旧重试无意义");
    assert_eq!(
        err.message,
        "Last.fm ignored scrobble (code 3): Timestamp was too old"
    );

    let requests = plugin.http_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].url, "https://ws.audioscrobbler.com/2.0/");
    let body = String::from_utf8_lossy(requests[0].body.as_deref().expect("POST 必带 form body"));
    assert!(body.contains("method=track.scrobble"), "{body}");
}

/// 按忽略原因区分可重试：当日额度用尽（5）→ RateLimited，时间戳过新（4）
/// → 可重试 Network；两者都不返回 accepted。
#[test]
fn lastfm_ignored_scrobble_retryability_follows_reason() {
    for (code, text, expected) in [
        (
            "5",
            "Daily scrobble limit exceeded",
            PluginErrorCode::RateLimited,
        ),
        ("4", "Timestamp was too new", PluginErrorCode::Network),
    ] {
        let proxy = StubProxy::new(vec![RouteBuilder::json(
            "ws.audioscrobbler.com",
            serde_json::json!({
                "scrobbles": {
                    "@attr": { "accepted": "0", "ignored": "1" },
                    "scrobble": { "ignoredMessage": { "code": code, "#text": text } }
                }
            }),
        )]);
        let plugin = load(REPORT_CONFIG, proxy);

        let resp = plugin.call_event(scrobble(track())).unwrap();
        assert!(!resp.ok, "ignored=1 不得当成功: {resp:?}");
        let err = resp.error.expect("拒绝应带 error");
        assert_eq!(err.code, expected, "code {code}");
        assert!(err.retryable, "code {code} 应可重试");
        assert!(err.message.contains(text), "应带原因原文: {}", err.message);
    }
}

/// now playing 被忽略（`nowplaying.ignoredMessage.code != 0`）同样拒绝，
/// 不能当 accepted。
#[test]
fn lastfm_ignored_now_playing_is_rejected() {
    let proxy = StubProxy::new(vec![RouteBuilder::json(
        "ws.audioscrobbler.com",
        serde_json::json!({
            "nowplaying": {
                "artist": { "#text": "主艺人", "corrected": "0" },
                "track": { "#text": "曲名", "corrected": "0" },
                "ignoredMessage": { "code": "1", "#text": "Artist was ignored" }
            }
        }),
    )]);
    let plugin = load(REPORT_CONFIG, proxy);

    let resp = plugin.call_event(now_playing(track())).unwrap();
    assert!(!resp.ok, "now playing 被忽略不得当成功: {resp:?}");
    let err = resp.error.expect("拒绝应带 error");
    assert_eq!(err.code, PluginErrorCode::PermanentFailure);
    assert!(!err.retryable);
    assert_eq!(
        err.message,
        "Last.fm ignored now playing (code 1): Artist was ignored"
    );

    let requests = plugin.http_requests();
    assert_eq!(requests.len(), 1);
    let body = String::from_utf8_lossy(requests[0].body.as_deref().expect("POST 必带 form body"));
    assert!(body.contains("method=track.updateNowPlaying"), "{body}");
}

/// 正常响应（ignored=0、code=0）仍 accepted，成功路径不受影响。
#[test]
fn lastfm_accepted_scrobble_still_accepted() {
    let proxy = StubProxy::new(vec![RouteBuilder::json(
        "ws.audioscrobbler.com",
        serde_json::json!({
            "scrobbles": {
                "@attr": { "accepted": "1", "ignored": "0" },
                "scrobble": {
                    "artist": { "#text": "主艺人", "corrected": "0" },
                    "track": { "#text": "曲名", "corrected": "0" },
                    "ignoredMessage": { "code": "0", "#text": "" }
                }
            }
        }),
    )]);
    let plugin = load(REPORT_CONFIG, proxy);

    let resp = plugin.call_event(scrobble(track())).unwrap();
    assert!(resp.ok, "正常响应应 accepted: {resp:?}");
    assert!(resp.error.is_none());
}

/// 顶层 error 优先于 ignored：保留 INT-13 的 body error 码表结果
/// （29 → RateLimited 可重试），不被 ignored 原因码覆盖。
#[test]
fn lastfm_top_level_error_wins_over_ignored() {
    let proxy = StubProxy::new(vec![RouteBuilder::json(
        "ws.audioscrobbler.com",
        serde_json::json!({
            "error": 29,
            "message": "Rate limit exceeded",
            "scrobbles": {
                "@attr": { "accepted": "0", "ignored": "1" },
                "scrobble": { "ignoredMessage": { "code": "3", "#text": "Timestamp was too old" } }
            }
        }),
    )]);
    let plugin = load(REPORT_CONFIG, proxy);

    let resp = plugin.call_event(scrobble(track())).unwrap();
    assert!(!resp.ok);
    let err = resp.error.expect("拒绝应带 error");
    assert_eq!(err.code, PluginErrorCode::RateLimited, "顶层 error 29 优先");
    assert!(err.retryable);
    assert_eq!(err.message, "Last.fm error 29: Rate limit exceeded");
}
