//! lastfm 官方插件验收测试（bio 语言回退 / body error / 上报 ignored / 缺凭据零外呼）。
//!
//! 断言逐条移植自 TMA 主仓 `crates/scrape/src/builtin_tests/lastfm.rs`；
//! 夹具由 `testkit` 提供。

use std::collections::BTreeMap;
use std::sync::Arc;

use testkit::{
    BEATLES_MBID, LibraryType, NowPlayingEventPayload, PluginErrorCode, PluginEventRequest, Route,
    RouteBuilder, ScrobbleEventPayload, StubProxy, TrackEventFields, artist_query,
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

// ---------------------------------------------------------------------------
// 上报事件（tma_event）：ignored 响应不再当成功
// ---------------------------------------------------------------------------

/// 上报配置：api_key + shared_secret + 用户授权落盘的 session_key。
const REPORT_CONFIG: &str = r#"{"api_key":"k","shared_secret":"s","session_key":"sk"}"#;

/// 与 src/scrobble.rs 单测同基线的曲目载荷（213s、无可选元数据）。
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

fn scrobble_request() -> PluginEventRequest {
    PluginEventRequest::Scrobble(ScrobbleEventPayload {
        event_id: "evt-int11".into(),
        track: track(),
        played_at: 1_735_689_600,
    })
}

fn now_playing_request() -> PluginEventRequest {
    PluginEventRequest::NowPlaying(NowPlayingEventPayload {
        track: track(),
        position_ms: 42_000,
        duration_ms: 213_000,
    })
}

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

    let resp = plugin.call_event(scrobble_request()).unwrap();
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

        let resp = plugin.call_event(scrobble_request()).unwrap();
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

    let resp = plugin.call_event(now_playing_request()).unwrap();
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

    let resp = plugin.call_event(scrobble_request()).unwrap();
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

    let resp = plugin.call_event(scrobble_request()).unwrap();
    assert!(!resp.ok);
    let err = resp.error.expect("拒绝应带 error");
    assert_eq!(err.code, PluginErrorCode::RateLimited, "顶层 error 29 优先");
    assert!(err.retryable);
    assert_eq!(err.message, "Last.fm error 29: Rate limit exceeded");
}
