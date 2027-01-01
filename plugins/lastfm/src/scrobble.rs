//! lastfm 插件的上报与授权纯逻辑（0.3.0 起）：Last.fm web API 签名、
//! track.scrobble / track.updateNowPlaying / auth.getToken / auth.getSession
//! 的请求组装、body 级 error 码表映射、上报响应 ignored 判定与 <30s 跳过判据；
//! 上报事件策略与网页授权 phase 策略也集中在本模块。
//!
//! 本模块**双 target 编译**（宿主 `cargo test -p tma-builtin-lastfm` 跑单测；
//! wasm 侧经 `crate::plugin` 引用），因此只允许「纯数据变换 + 注入传输闭包」：
//! 不声明 extism 宿主函数、不触碰 transport / read_config（那些只在 wasm target
//! 存在）；出站请求由调用方以 `&dyn Fn(&str) -> Result<Value, PluginError>`
//! 注入。
//!
//! 签名算法（官方 auth 规则）：除 `format` 外全部请求参数按键名排序，按
//! `k`+`v` 无分隔拼接，末尾拼 shared_secret，取 MD5 十六进制即 `api_sig`。

use std::collections::BTreeMap;

use md5::{Digest, Md5};
use serde_json::Value;
use tma_plugin_sdk::{
    PluginActionResponse, PluginError, PluginErrorCode, PluginEventRequest, PluginEventResponse,
    TrackEventFields, percent_encode_query, should_skip_scrobble,
};

/// 过短曲目不上报（与 `tma_plugin_sdk::MIN_SCROBBLE_SECONDS` 同源）。
/// 多艺术家口径（`tma_plugin_sdk::join_artists` 再导出，供单测）。
pub(crate) use tma_plugin_sdk::join_artists;

// ---------------------------------------------------------------------------
// 签名
// ---------------------------------------------------------------------------

/// MD5 十六进制（小写）：api_sig 与通用摘要共用。
pub(crate) fn md5_hex(input: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(32);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// 官方 api_sig：参数（除 format 外）按键名排序拼 `k`+`v`，末尾拼 shared_secret。
///
/// `BTreeMap<&str, String>` 的键序即签名要求的字节序排序；哈希输入用**未编码**
/// 原始值（百分号编码只发生在组装 body 时）。
pub(crate) fn api_sig(params: &BTreeMap<&str, String>, shared_secret: &str) -> String {
    let mut concat = String::new();
    for (k, v) in params {
        concat.push_str(k);
        concat.push_str(v);
    }
    concat.push_str(shared_secret);
    md5_hex(&concat)
}

/// 组装已签名的 urlencoded form body：`api_sig` 参与签名后追加，`format=json`
/// 只入 body 不参与签名（官方规则），二者都追加在排序参数之后。
pub(crate) fn build_signed_form_body(
    params: &BTreeMap<&str, String>,
    shared_secret: &str,
) -> String {
    let sig = api_sig(params, shared_secret);
    let mut pairs: Vec<String> = params
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode_query(k), percent_encode_query(v)))
        .collect();
    pairs.push(format!("api_sig={}", percent_encode_query(&sig)));
    pairs.push("format=json".to_string());
    pairs.join("&")
}

// ---------------------------------------------------------------------------
// 事件载荷 → 请求参数
// ---------------------------------------------------------------------------

/// <30s 跳过判据（`tma_plugin_sdk::should_skip_scrobble` 再导出）。
pub(crate) fn should_skip(duration_seconds: Option<u64>) -> bool {
    should_skip_scrobble(duration_seconds)
}

/// 组装 track.scrobble / track.updateNowPlaying 的已签名 form body。
///
/// `timestamp` 仅 scrobble 携带（updateNowPlaying 无时间戳参数）；Option 字段
/// （album/albumArtist/trackNumber/mbid）缺省或空白时**不传**（Last.fm 对空串
/// 参数按非法值处理，缺参则按未知处理）；`mbid` 取 recording MBID。
pub(crate) fn build_scrobble_body(
    method: &str,
    track: &TrackEventFields,
    timestamp: Option<i64>,
    api_key: &str,
    session_key: &str,
    shared_secret: &str,
) -> String {
    let mut params: BTreeMap<&str, String> = BTreeMap::new();
    params.insert("method", method.to_string());
    params.insert("artist", join_artists(track));
    params.insert("track", track.track_title.trim().to_string());
    if let Some(ts) = timestamp {
        params.insert("timestamp", ts.to_string());
    }
    if let Some(album) = non_empty(track.album_name.as_deref()) {
        params.insert("album", album.to_string());
    }
    if let Some(album_artist) = non_empty(track.album_artist.as_deref()) {
        params.insert("albumArtist", album_artist.to_string());
    }
    if let Some(n) = track.track_number {
        params.insert("trackNumber", n.to_string());
    }
    if let Some(mbid) = non_empty(track.recording_mbid.as_deref()) {
        params.insert("mbid", mbid.to_string());
    }
    params.insert("api_key", api_key.to_string());
    params.insert("sk", session_key.to_string());
    build_signed_form_body(&params, shared_secret)
}

/// 组装 auth.getToken 的已签名 form body。
pub(crate) fn build_get_token_body(api_key: &str, shared_secret: &str) -> String {
    let mut params: BTreeMap<&str, String> = BTreeMap::new();
    params.insert("method", "auth.getToken".to_string());
    params.insert("api_key", api_key.to_string());
    build_signed_form_body(&params, shared_secret)
}

/// 组装 auth.getSession 的已签名 form body（网页授权第二步）。
pub(crate) fn build_get_session_body(token: &str, api_key: &str, shared_secret: &str) -> String {
    let mut params: BTreeMap<&str, String> = BTreeMap::new();
    params.insert("method", "auth.getSession".to_string());
    params.insert("token", token.to_string());
    params.insert("api_key", api_key.to_string());
    build_signed_form_body(&params, shared_secret)
}

/// Last.fm 网页授权页（用户在此登录并允许访问）。
pub(crate) fn authorization_url(api_key: &str, token: &str) -> String {
    format!(
        "https://www.last.fm/api/auth/?api_key={}&token={}",
        percent_encode_query(api_key),
        percent_encode_query(token),
    )
}

/// Last.fm error 14：request token 尚未被用户授权（轮询 complete 的中间态）。
pub(crate) fn is_token_not_authorized(body: &Value) -> bool {
    body.get("error").and_then(Value::as_i64) == Some(14)
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

// ---------------------------------------------------------------------------
// 响应错误映射
// ---------------------------------------------------------------------------

/// Last.fm body 级 error（HTTP 200 + `{"error":N,"message":M}`）→ PluginError。
/// 刮削（`lastfm_get`）、上报（`lastfm_post_signed` 之后）与授权共用此码表。
///
/// 码表（官方 error code 语义 → 宿主重试语义）：
/// - 4（认证失败）/ 6（参数非法）/ 9（会话失效）/ 10、26（key 无效或被封）：
///   凭据/配置类 → `InvalidArgument`（不可重试，重新授权或修配置才有解）；
/// - 29（限流）→ `RateLimited`（可重试）；
/// - 11（服务离线）/ 16（临时错误）→ `Network`（可重试，上游临时故障）；
/// - 其余（2/3/5/7/8/13 等）→ `PermanentFailure`（不可重试）；
/// - `error` 键存在但非整数（畸形响应，如 `"10"` / `null`）→ 仍按
///   `PermanentFailure` 处理（文案保留原始取值），不当作成功吞掉。
///
/// 非 body 级错误（真 HTTP 状态码）走共享 `status_to_error`（429→限流、
/// 5xx→network、其余 4xx→permanent），不在本函数职责内。
pub(crate) fn body_error(body: &Value) -> Option<PluginError> {
    let raw_code = body.get("error")?;
    let msg = body
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("Last.fm API error");
    let Some(code) = raw_code.as_i64() else {
        return Some(PluginError::new(
            PluginErrorCode::PermanentFailure,
            format!("Last.fm error {raw_code}: {msg}"),
        ));
    };
    let text = format!("Last.fm error {code}: {msg}");
    Some(match code {
        4 | 6 | 9 | 10 | 26 => PluginError::new(PluginErrorCode::InvalidArgument, text),
        29 => PluginError::new(PluginErrorCode::RateLimited, text),
        11 | 16 => PluginError::network(text, true),
        _ => PluginError::new(PluginErrorCode::PermanentFailure, text),
    })
}

// ---------------------------------------------------------------------------
// 上报响应被忽略（ignored）映射
// ---------------------------------------------------------------------------

/// `ignoredMessage.code`（官方文档 track.scrobble / track.updateNowPlaying
/// 的 attributes 表）：1 艺人被忽略、2 曲目被忽略、3 时间戳过旧、
/// 4 时间戳过新、5 当日 scrobble 额度用尽。
const IGNORED_TIMESTAMP_NEW: i64 = 4;
const IGNORED_DAILY_LIMIT: i64 = 5;

/// 官方原因码 → 原因文案（响应缺 `#text` 时的兜底；未知码给 None）。
fn ignored_code_reason(code: i64) -> Option<&'static str> {
    match code {
        1 => Some("Artist was ignored"),
        2 => Some("Track was ignored"),
        3 => Some("Timestamp was too old"),
        IGNORED_TIMESTAMP_NEW => Some("Timestamp was too new"),
        IGNORED_DAILY_LIMIT => Some("Daily scrobble limit exceeded"),
        _ => None,
    }
}

/// Last.fm JSON 的数值字段既可能是整数也可能是数字串（如 `"ignored": "1"`）。
fn loose_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// 节点上的 `ignoredMessage` → (原因码, 原因原文)：仅 `code != 0` 视为被忽略。
fn ignored_message(node: &Value) -> Option<(i64, Option<String>)> {
    let message = node.get("ignoredMessage")?;
    let code = message.get("code").and_then(loose_i64).unwrap_or(0);
    if code == 0 {
        return None;
    }
    let text = message
        .get("#text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some((code, text))
}

/// `track.scrobble` 响应判忽略：`scrobbles.@attr.ignored >= 1` 或任一条
/// `scrobble.ignoredMessage.code != 0`。返回 (原因码, 原因原文)；
/// `ignored >= 1` 但缺原因码时给 `None`（仍算忽略，只是分不了类）。
fn scrobble_ignored(scrobbles: &Value) -> Option<(Option<i64>, Option<String>)> {
    let ignored_count = scrobbles
        .get("@attr")
        .and_then(|attr| attr.get("ignored"))
        .and_then(loose_i64)
        .unwrap_or(0);
    let nodes: Vec<&Value> = match scrobbles.get("scrobble") {
        Some(Value::Array(items)) => items.iter().collect(),
        Some(node) if node.is_object() => vec![node],
        _ => Vec::new(),
    };
    let message = nodes.iter().find_map(|node| ignored_message(node));
    if ignored_count <= 0 {
        return message.map(|(code, text)| (Some(code), text));
    }
    Some(match message {
        Some((code, text)) => (Some(code), text),
        None => (None, None),
    })
}

/// 上报响应被 Last.fm 忽略时的错误（HTTP 200 且**无顶层 `error`**）。
///
/// `track.scrobble` / `track.updateNowPlaying` 遇到「艺人/曲目被忽略、时间戳
/// 过旧/过新、当日额度用尽」仍回 HTTP 200，只在响应体里用 `ignoredMessage`
/// （scrobble 另有 `scrobbles.@attr.ignored` 计数）表示未收录，没有顶层
/// `error`。这类响应若当成功交回宿主，宿主会把播放记录标记已投递且不再重试，
/// 造成静默丢失；这里返回错误并按 `ignoredMessage.code` 区分可重试性：
///
/// - 5（当日 scrobble 额度用尽）→ `RateLimited`（可重试：额度恢复后可补报）；
/// - 4（时间戳过新，时钟偏差类）→ 可重试 `Network`（时间推进后可被接受）；
/// - 1（艺人被忽略）/ 2（曲目被忽略）/ 3（时间戳过旧）→ `PermanentFailure`
///   （重试无意义，不会被收录）；
/// - 未知原因码，或 `ignored >= 1` 但缺 `ignoredMessage` → `PermanentFailure`
///   （仍返回失败，不吞成成功）。
///
/// 与刮削分类分离：`body_error` 的顶层 error 码表不变，本函数只在上报路径
/// 调用，且调用方先查 [`body_error`]（顶层 error 优先保留）。
pub(crate) fn ignored_error(body: &Value) -> Option<PluginError> {
    let (kind, code, text) = if let Some(scrobbles) = body.get("scrobbles") {
        let (code, text) = scrobble_ignored(scrobbles)?;
        ("scrobble", code, text)
    } else {
        let nowplaying = body.get("nowplaying")?;
        let (code, text) = ignored_message(nowplaying)?;
        ("now playing", Some(code), text)
    };
    let reason = text
        .or_else(|| code.and_then(ignored_code_reason).map(str::to_string))
        .unwrap_or_else(|| "unknown reason".to_string());
    let message = match code {
        Some(code) => format!("Last.fm ignored {kind} (code {code}): {reason}"),
        None => format!("Last.fm ignored {kind}: {reason}"),
    };
    Some(match code {
        Some(IGNORED_DAILY_LIMIT) => PluginError::new(PluginErrorCode::RateLimited, message),
        Some(IGNORED_TIMESTAMP_NEW) => PluginError::network(message, true),
        _ => PluginError::new(PluginErrorCode::PermanentFailure, message),
    })
}

/// Last.fm error 9（Invalid session key）：网页授权无法静默重换，需用户再点连接。
pub(crate) fn is_invalid_session(err: &PluginError) -> bool {
    err.code == PluginErrorCode::InvalidArgument && err.message.contains("Last.fm error 9:")
}

// ---------------------------------------------------------------------------
// 上报事件策略（scrobble / now_playing）
// ---------------------------------------------------------------------------

/// 上报所需凭据（构造时 trim；空 session_key 表示用户尚未连接 Last.fm）。
pub(crate) struct ReportCredentials {
    pub api_key: String,
    pub shared_secret: String,
    pub session_key: String,
}

impl ReportCredentials {
    pub(crate) fn new(api_key: &str, shared_secret: &str, session_key: &str) -> Self {
        Self {
            api_key: api_key.trim().to_string(),
            shared_secret: shared_secret.trim().to_string(),
            session_key: session_key.trim().to_string(),
        }
    }
}

/// `tma_event` 策略本体：无 session_key / 缺全局凭据 → 拒绝；<30s 曲目直接
/// 接受跳过；scrobble → `track.scrobble`（`played_at` 作 timestamp），
/// now_playing → `track.updateNowPlaying`（无时间戳）；响应先看顶层 body
/// error（[`body_error`]），再看被忽略的响应（[`ignored_error`]）；Last.fm
/// error 9（会话失效）→ 拒绝并提示到「我的集成」重新连接。
///
/// 出站经注入的 `post`（form body → 响应 JSON）；调用方负责 transport 接线。
pub(crate) fn handle_event(
    req: &PluginEventRequest,
    credentials: &ReportCredentials,
    post: &dyn Fn(&str) -> Result<Value, PluginError>,
) -> PluginEventResponse {
    if credentials.session_key.is_empty() {
        return PluginEventResponse::rejected(PluginError::new(
            PluginErrorCode::InvalidArgument,
            "Last.fm 未绑定：请到「我的集成」连接 Last.fm 账户".into(),
        ));
    }
    if credentials.api_key.is_empty() || credentials.shared_secret.is_empty() {
        return PluginEventResponse::rejected(PluginError::new(
            PluginErrorCode::InvalidArgument,
            "Last.fm 未配置 api_key/shared_secret，无法上报".into(),
        ));
    }

    let (method, track, timestamp) = match req {
        PluginEventRequest::Scrobble(payload) => {
            ("track.scrobble", &payload.track, Some(payload.played_at))
        }
        PluginEventRequest::NowPlaying(payload) => ("track.updateNowPlaying", &payload.track, None),
    };
    if should_skip(track.duration_seconds) {
        return PluginEventResponse::accepted();
    }

    let body = build_scrobble_body(
        method,
        track,
        timestamp,
        &credentials.api_key,
        &credentials.session_key,
        &credentials.shared_secret,
    );
    let outcome: Result<(), PluginError> = match post(&body) {
        // 顶层 error 优先保留（与刮削/授权同一码表），再看被忽略的响应——
        // ignored 不能当成功交回宿主（否则不再重试，播放记录静默丢失）。
        Ok(resp) => match body_error(&resp).or_else(|| ignored_error(&resp)) {
            Some(err) => Err(err),
            None => Ok(()),
        },
        Err(err) => Err(err),
    };
    match outcome {
        Ok(()) => PluginEventResponse::accepted(),
        Err(err) if is_invalid_session(&err) => PluginEventResponse::rejected(PluginError::new(
            PluginErrorCode::InvalidArgument,
            "Last.fm 会话已失效，请到「我的集成」重新连接".into(),
        )),
        Err(err) => PluginEventResponse::rejected(err),
    }
}

// ---------------------------------------------------------------------------
// 网页授权 phase 策略（authorize 动作）
// ---------------------------------------------------------------------------

/// 授权动作 phase：payload.phase == "complete" → Complete；其余（含缺省/未知）→ Start。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthPhase {
    Start,
    Complete,
}

/// 从 `payload.phase` 解析授权阶段；缺省/未知一律按 `Start`（向后兼容）。
pub(crate) fn auth_phase(payload: Option<&Value>) -> AuthPhase {
    let phase = payload
        .and_then(|value| value.get("phase"))
        .and_then(Value::as_str)
        .unwrap_or("start");
    match phase {
        "complete" => AuthPhase::Complete,
        _ => AuthPhase::Start,
    }
}

/// `authorize` 动作策略本体：校验全局 API key / Shared secret 后按 phase 分派
/// 网页授权第一步（`auth.getToken`）或第二步（`auth.getSession`）。
///
/// 出站经注入的 `post`（form body → 响应 JSON）；调用方负责 transport 接线。
pub(crate) fn handle_authorize(
    zh: bool,
    payload: Option<&Value>,
    api_key: &str,
    shared_secret: &str,
    post: &dyn Fn(&str) -> Result<Value, PluginError>,
) -> PluginActionResponse {
    let api_key = api_key.trim();
    let shared_secret = shared_secret.trim();
    if api_key.is_empty() || shared_secret.is_empty() {
        return PluginActionResponse::failure(if zh {
            "管理员尚未配置 Last.fm 的 API key 与 Shared secret，无法连接".into()
        } else {
            "Last.fm API key and shared secret are not configured by an admin".into()
        });
    }
    match auth_phase(payload) {
        AuthPhase::Complete => complete_web_auth(zh, payload, api_key, shared_secret, post),
        AuthPhase::Start => start_web_auth(zh, api_key, shared_secret, post),
    }
}

fn start_web_auth(
    zh: bool,
    api_key: &str,
    shared_secret: &str,
    post: &dyn Fn(&str) -> Result<Value, PluginError>,
) -> PluginActionResponse {
    let body = build_get_token_body(api_key, shared_secret);
    let resp = match post(&body) {
        Ok(value) => value,
        Err(e) => {
            return PluginActionResponse::failure(authorize_transport_message(zh, &e));
        }
    };
    if let Some(err) = body_error(&resp) {
        return PluginActionResponse::failure(authorize_upstream_message(zh, &err));
    }
    let Some(token) = resp
        .get("token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return PluginActionResponse::failure(if zh {
            "授权失败：响应缺少 token".into()
        } else {
            "Authorization failed: response has no token".into()
        });
    };
    PluginActionResponse::pending_authorization(
        if zh {
            "请在打开的 Last.fm 页面允许访问".into()
        } else {
            "Allow access in the Last.fm tab that just opened".into()
        },
        authorization_url(api_key, &token),
        token,
    )
}

fn complete_web_auth(
    zh: bool,
    payload: Option<&Value>,
    api_key: &str,
    shared_secret: &str,
    post: &dyn Fn(&str) -> Result<Value, PluginError>,
) -> PluginActionResponse {
    let token = payload
        .and_then(|value| value.get("token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    if token.is_empty() {
        return PluginActionResponse::failure(if zh {
            "授权未开始：请先点击连接".into()
        } else {
            "Authorization has not started; click Connect first".into()
        });
    }
    let body = build_get_session_body(token, api_key, shared_secret);
    let resp = match post(&body) {
        Ok(value) => value,
        Err(e) => {
            return PluginActionResponse::failure(authorize_transport_message(zh, &e));
        }
    };
    if is_token_not_authorized(&resp) {
        return PluginActionResponse::pending_wait(if zh {
            "等待 Last.fm 授权".into()
        } else {
            "Waiting for Last.fm authorization".into()
        });
    }
    if let Some(err) = body_error(&resp) {
        return PluginActionResponse::failure(authorize_upstream_message(zh, &err));
    }
    let Some(session_key) = resp
        .get("session")
        .and_then(|s| s.get("key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return PluginActionResponse::failure(if zh {
            "授权失败：响应缺少 session.key".into()
        } else {
            "Authorization failed: response has no session.key".into()
        });
    };
    let account = resp
        .get("session")
        .and_then(|s| s.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let details = account.map(|name| {
        if zh {
            format!("Last.fm 账户：{name}")
        } else {
            format!("Last.fm account: {name}")
        }
    });
    let mut persist = BTreeMap::new();
    persist.insert("session_key".to_string(), session_key);
    PluginActionResponse {
        ok: true,
        message: if zh {
            "已授权".into()
        } else {
            "Authorized".into()
        },
        details,
        persist_secrets: Some(persist),
        authorization_url: None,
        resume_token: None,
        pending: false,
    }
}

/// 传输层错误（`post` 返回 Err）本地化文案：网络/限流 vs 请求被拒。
fn authorize_transport_message(zh: bool, err: &PluginError) -> String {
    let networkish = matches!(
        err.code,
        PluginErrorCode::Network | PluginErrorCode::RateLimited
    );
    if networkish {
        if zh {
            format!("授权失败：网络错误或服务暂不可用（{}）", err.message)
        } else {
            format!(
                "Authorization failed: network error or service unavailable ({})",
                err.message
            )
        }
    } else if zh {
        format!("授权失败：请求被拒绝（{}）", err.message)
    } else {
        format!("Authorization failed: request rejected ({})", err.message)
    }
}

/// 上游 body 级 error 本地化文案：凭据无效（InvalidArgument）单独提示。
fn authorize_upstream_message(zh: bool, err: &PluginError) -> String {
    if matches!(err.code, PluginErrorCode::InvalidArgument) {
        if zh {
            format!("授权失败：API key 或 Shared secret 无效（{}）", err.message)
        } else {
            format!(
                "Authorization failed: invalid API key or shared secret ({})",
                err.message
            )
        }
    } else if zh {
        format!("授权失败：{}", err.message)
    } else {
        format!("Authorization failed: {}", err.message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tma_plugin_sdk::{NowPlayingEventPayload, ScrobbleEventPayload};

    fn track() -> TrackEventFields {
        TrackEventFields {
            library_type: tma_plugin_sdk::LibraryType::Music,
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

    // ------------------------- api_sig -------------------------

    /// 官方算法向量：参数按键排序拼 k+v（无分隔），末尾拼 secret，取 MD5。
    /// 期望值由独立实现（Python hashlib）预先算出固定。
    #[test]
    fn api_sig_matches_reference_vectors() {
        let mut params = BTreeMap::new();
        params.insert("method", "auth.getMobileSession".to_string());
        params.insert("username", "user".to_string());
        params.insert("password", "pass".to_string());
        params.insert("api_key", "abc".to_string());
        assert_eq!(
            api_sig(&params, "secret"),
            "0ade3f9005e8c0f38a43d4771a895327"
        );

        let mut params = BTreeMap::new();
        params.insert("method", "track.scrobble".to_string());
        params.insert("artist", "A, B".to_string());
        params.insert("track", "T".to_string());
        params.insert("timestamp", "1700000000".to_string());
        params.insert("api_key", "abc".to_string());
        params.insert("sk", "sess".to_string());
        assert_eq!(api_sig(&params, "shh"), "77f48cc95eabc1ae84077f804cd92916");
    }

    /// 签名按 key 字节序排序（BTreeMap 天然满足），与插入顺序无关。
    #[test]
    fn api_sig_is_key_order_independent() {
        let a: BTreeMap<&str, String> = [("b", "2".to_string()), ("a", "1".to_string())]
            .into_iter()
            .collect();
        let b: BTreeMap<&str, String> = [("a", "1".to_string()), ("b", "2".to_string())]
            .into_iter()
            .collect();
        assert_eq!(api_sig(&a, "s"), api_sig(&b, "s"));
    }

    #[test]
    fn md5_hex_known_digests() {
        assert_eq!(md5_hex(""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex("周杰伦"), "7a8941058aaf4df5147042ce104568da");
    }

    // ------------------------- form body -------------------------

    /// format 不参与签名：body 里手动加 format 后 api_sig 与裸参数向量一致。
    #[test]
    fn signed_body_excludes_format_from_signature() {
        let mut params = BTreeMap::new();
        params.insert("method", "auth.getMobileSession".to_string());
        params.insert("username", "user".to_string());
        params.insert("password", "pass".to_string());
        params.insert("api_key", "abc".to_string());
        let body = build_signed_form_body(&params, "secret");
        assert!(body.contains("api_sig=0ade3f9005e8c0f38a43d4771a895327"));
        assert!(body.contains("format=json"));
        // 值按查询组件百分号编码（空格 %20 而非 +），键序即排序序。
        assert!(body.starts_with("api_key=abc&method=auth.getMobileSession"));
    }

    /// scrobble 参数组装：全字段齐备时的形态（timestamp/album/albumArtist/
    /// trackNumber/mbid=recording_mbid 全带上）。
    #[test]
    fn scrobble_body_carries_all_fields_when_present() {
        let mut t = track();
        t.album_name = Some("专辑".into());
        t.album_artist = Some("专辑艺人".into());
        t.track_number = Some(3);
        t.recording_mbid = Some("rec-mbid".into());
        let body = build_scrobble_body(
            "track.scrobble",
            &t,
            Some(1_700_000_000),
            "key",
            "sess",
            "shh",
        );
        for expect in [
            "method=track.scrobble",
            "track=%E6%9B%B2%E5%90%8D",
            "timestamp=1700000000",
            "album=%E4%B8%93%E8%BE%91",
            "albumArtist=",
            "trackNumber=3",
            "mbid=rec-mbid",
            "api_key=key",
            "sk=sess",
            "api_sig=",
            "format=json",
        ] {
            assert!(body.contains(expect), "body 缺 {expect}: {body}");
        }
    }

    /// Option 字段缺省时不传：最小载荷只剩识别核心 + 会话/签名参数。
    #[test]
    fn scrobble_body_omits_absent_optional_fields() {
        let body = build_scrobble_body(
            "track.updateNowPlaying",
            &track(),
            None,
            "key",
            "sess",
            "shh",
        );
        for absent in [
            "timestamp=",
            "album=",
            "albumArtist=",
            "trackNumber=",
            "mbid=",
        ] {
            assert!(!body.contains(absent), "body 不应含 {absent}: {body}");
        }
        // now_playing（timestamp=None）不携带时间戳参数。
        assert_eq!(
            body.split('&').find(|p| p.starts_with("method=")),
            Some("method=track.updateNowPlaying")
        );
    }

    /// 空白字符串视为缺省（Last.fm 对空串参数按非法值处理）。
    #[test]
    fn scrobble_body_treats_blank_strings_as_absent() {
        let mut t = track();
        t.album_name = Some("  ".into());
        t.recording_mbid = Some("".into());
        let body = build_scrobble_body("track.scrobble", &t, Some(1), "k", "s", "shh");
        assert!(!body.contains("album="));
        assert!(!body.contains("mbid="));
    }

    /// 网页授权：getToken 无 sk；getSession 带 token 无 sk；授权页含 api_key+token。
    #[test]
    fn web_auth_body_and_url_shape() {
        let token_body = build_get_token_body("abc", "secret");
        assert!(token_body.contains("method=auth.getToken"));
        assert!(token_body.contains("api_key=abc"));
        assert!(!token_body.contains("sk="));
        assert!(token_body.contains("api_sig="));

        let session_body = build_get_session_body("tok en", "abc", "secret");
        assert!(session_body.contains("method=auth.getSession"));
        assert!(session_body.contains("token=tok%20en"));
        assert!(!session_body.contains("sk="));

        let url = authorization_url("key/+", "tok en");
        assert!(url.starts_with("https://www.last.fm/api/auth/?"));
        assert!(url.contains("api_key=key%2F%2B"));
        assert!(url.contains("token=tok%20en"));

        assert!(is_token_not_authorized(&serde_json::json!({
            "error": 14,
            "message": "This token has not yet been authorized"
        })));
        assert!(!is_token_not_authorized(&serde_json::json!({ "error": 4 })));
        assert!(!is_token_not_authorized(
            &serde_json::json!({ "token": "x" })
        ));
    }

    // ------------------------- 多艺术家 -------------------------

    /// artist 单串口径：primary + artists 以 ", " 拼接；空白名跳过；无 artists
    /// 时退回 primary。
    #[test]
    fn join_artists_joins_with_comma_space() {
        let mut t = track();
        assert_eq!(join_artists(&t), "主艺人");
        t.artists = vec!["客串".into(), " ".into(), "另一组".into()];
        assert_eq!(join_artists(&t), "主艺人, 客串, 另一组");
    }

    // ------------------------- <30s 跳过 -------------------------

    #[test]
    fn short_tracks_are_skipped_but_unknown_duration_is_not() {
        assert!(should_skip(Some(0)));
        assert!(should_skip(Some(29)));
        assert!(!should_skip(Some(30)));
        assert!(!should_skip(Some(31)));
        assert!(!should_skip(None), "时长未知不跳过");
    }

    // ------------------------- body error 映射 -------------------------

    /// 码表逐项锁定：凭据类→InvalidArgument（不可重试）、29→RateLimited、
    /// 11/16→Network（可重试）、其余→PermanentFailure；无 error 键 → None。
    #[test]
    fn body_error_code_table() {
        fn err_of(code: i64) -> PluginError {
            body_error(&serde_json::json!({ "error": code, "message": "boom" })).unwrap()
        }
        for code in [4, 6, 9, 10, 26] {
            let e = err_of(code);
            assert_eq!(e.code, PluginErrorCode::InvalidArgument, "error {code}");
            assert!(!e.retryable, "error {code} 不可重试");
            assert!(e.message.contains(&format!("Last.fm error {code}")));
        }
        let e = err_of(29);
        assert_eq!(e.code, PluginErrorCode::RateLimited);
        assert!(e.retryable);
        for code in [11, 16] {
            let e = err_of(code);
            assert_eq!(e.code, PluginErrorCode::Network, "error {code}");
            assert!(e.retryable, "error {code} 可重试");
        }
        for code in [2, 3, 5, 7, 8, 13] {
            let e = err_of(code);
            assert_eq!(e.code, PluginErrorCode::PermanentFailure, "error {code}");
            assert!(!e.retryable);
        }
        // 无 error 键（成功响应）→ None。
        assert_eq!(body_error(&serde_json::json!({ "session": {} })), None);
        assert_eq!(body_error(&Value::Null), None);
        // message 缺省也有兜底文案。
        let e = body_error(&serde_json::json!({ "error": 4 })).unwrap();
        assert!(e.message.contains("Last.fm API error"));
        // error 键存在但非整数（畸形响应）仍是永久失败，不能当成功吞掉。
        for raw in [
            serde_json::json!("10"),
            serde_json::json!(null),
            serde_json::json!(1.5),
        ] {
            let e = body_error(&serde_json::json!({ "error": raw, "message": "bad" })).unwrap();
            assert_eq!(e.code, PluginErrorCode::PermanentFailure, "error {raw}");
            assert!(!e.retryable, "error {raw}");
            assert!(e.message.starts_with("Last.fm error "));
            assert!(e.message.ends_with(": bad"));
        }
        assert!(is_invalid_session(&err_of(9)));
        assert!(!is_invalid_session(&err_of(4)));
    }

    // ------------------------- 上报事件策略 -------------------------

    fn scrobble_event(duration_seconds: Option<u64>) -> PluginEventRequest {
        let mut t = track();
        t.duration_seconds = duration_seconds;
        PluginEventRequest::Scrobble(ScrobbleEventPayload {
            event_id: "evt-1".into(),
            track: t,
            played_at: 1_735_689_600,
        })
    }

    fn now_playing_event(duration_seconds: Option<u64>) -> PluginEventRequest {
        let mut t = track();
        t.duration_seconds = duration_seconds;
        PluginEventRequest::NowPlaying(NowPlayingEventPayload {
            track: t,
            position_ms: 42_000,
            duration_ms: 213_500,
        })
    }

    fn creds() -> ReportCredentials {
        ReportCredentials::new("key", "secret", "sess")
    }

    /// 凭据构造时 trim：三字段前后空白不参与判空与签名。
    #[test]
    fn report_credentials_trim_fields() {
        let c = ReportCredentials::new(" key ", " secret ", " sess ");
        assert_eq!(c.api_key, "key");
        assert_eq!(c.shared_secret, "secret");
        assert_eq!(c.session_key, "sess");
    }

    /// 未绑定（session_key 空白）与缺 api_key / shared_secret：各自拒绝文案，
    /// 且都在调用 post 之前返回（零出站）。
    #[test]
    fn event_gates_reject_before_any_post() {
        let calls = std::cell::Cell::new(0u32);
        let post = |_: &str| -> Result<Value, PluginError> {
            calls.set(calls.get() + 1);
            Ok(serde_json::json!({}))
        };

        let unbound = ReportCredentials::new("key", "secret", "   ");
        let resp = handle_event(&scrobble_event(Some(213)), &unbound, &post);
        assert!(!resp.ok);
        let err = resp.error.expect("未绑定应带 PluginError");
        assert_eq!(err.code, PluginErrorCode::InvalidArgument);
        assert!(!err.retryable);
        assert_eq!(
            err.message,
            "Last.fm 未绑定：请到「我的集成」连接 Last.fm 账户"
        );

        let no_api_key = ReportCredentials::new("  ", "secret", "sess");
        let resp = handle_event(&scrobble_event(Some(213)), &no_api_key, &post);
        assert!(!resp.ok);
        let err = resp.error.expect("缺 api_key 应带 PluginError");
        assert_eq!(err.code, PluginErrorCode::InvalidArgument);
        assert_eq!(
            err.message,
            "Last.fm 未配置 api_key/shared_secret，无法上报"
        );

        let no_secret = ReportCredentials::new("key", "", "sess");
        let resp = handle_event(&now_playing_event(Some(213)), &no_secret, &post);
        assert!(!resp.ok);
        let err = resp.error.expect("缺 shared_secret 应带 PluginError");
        assert_eq!(err.code, PluginErrorCode::InvalidArgument);
        assert_eq!(
            err.message,
            "Last.fm 未配置 api_key/shared_secret，无法上报"
        );

        // 门禁先于跳过：未绑定 + <30s 仍是拒绝而非 accepted。
        let resp = handle_event(&scrobble_event(Some(29)), &unbound, &post);
        assert!(!resp.ok);
        assert_eq!(
            resp.error.expect("未绑定应带 PluginError").message,
            "Last.fm 未绑定：请到「我的集成」连接 Last.fm 账户"
        );

        assert_eq!(calls.get(), 0, "门禁拒绝不应调用 post");
    }

    /// <30s 曲目（scrobble 与 now_playing 皆然）直接接受跳过，不调 post。
    #[test]
    fn short_track_event_is_accepted_without_post() {
        let calls = std::cell::Cell::new(0u32);
        let post = |_: &str| -> Result<Value, PluginError> {
            calls.set(calls.get() + 1);
            Ok(serde_json::json!({}))
        };
        for req in [scrobble_event(Some(29)), now_playing_event(Some(29))] {
            let resp = handle_event(&req, &creds(), &post);
            assert!(resp.ok, "短曲目应被接受: {resp:?}");
        }
        assert_eq!(calls.get(), 0, "<30s 不应调用 post");
    }

    /// 时长未知（None）与恰好 30s 都不跳过，并发出正确方法/时间戳的 form body。
    #[test]
    fn non_short_events_post_expected_method_and_timestamp() {
        let bodies = std::cell::RefCell::new(Vec::new());
        let post = |body: &str| -> Result<Value, PluginError> {
            bodies.borrow_mut().push(body.to_string());
            Ok(serde_json::json!({}))
        };

        let resp = handle_event(&scrobble_event(None), &creds(), &post);
        assert!(resp.ok);
        let resp = handle_event(&now_playing_event(Some(30)), &creds(), &post);
        assert!(resp.ok);

        let bodies = bodies.into_inner();
        assert_eq!(bodies.len(), 2);
        assert!(bodies[0].contains("method=track.scrobble"));
        assert!(bodies[0].contains("timestamp=1735689600"));
        assert!(bodies[1].contains("method=track.updateNowPlaying"));
        assert!(!bodies[1].contains("timestamp="));
    }

    /// 上报错误映射：body error 9 与传输 error 9 都换成「重新连接」文案
    /// （InvalidArgument、不可重试）；29→RateLimited 可重试；11/16→Network
    /// 可重试；无 error 键 → 接受。
    #[test]
    fn event_error_mapping_and_retry_semantics() {
        fn assert_invalid_session(resp: PluginEventResponse) {
            assert!(!resp.ok);
            let err = resp.error.expect("error 9 应带 PluginError");
            assert_eq!(err.code, PluginErrorCode::InvalidArgument);
            assert!(!err.retryable);
            assert_eq!(err.message, "Last.fm 会话已失效，请到「我的集成」重新连接");
        }

        let from_body = |_: &str| -> Result<Value, PluginError> {
            Ok(serde_json::json!({"error": 9, "message": "Invalid session key"}))
        };
        assert_invalid_session(handle_event(
            &scrobble_event(Some(213)),
            &creds(),
            &from_body,
        ));

        let from_transport = |_: &str| -> Result<Value, PluginError> {
            Err(PluginError::new(
                PluginErrorCode::InvalidArgument,
                "Last.fm error 9: Invalid session key".into(),
            ))
        };
        assert_invalid_session(handle_event(
            &now_playing_event(Some(213)),
            &creds(),
            &from_transport,
        ));

        for (code, expected, retryable) in [
            (29, PluginErrorCode::RateLimited, true),
            (11, PluginErrorCode::Network, true),
            (16, PluginErrorCode::Network, true),
        ] {
            let post = |_: &str| -> Result<Value, PluginError> {
                Ok(serde_json::json!({"error": code, "message": "boom"}))
            };
            let resp = handle_event(&scrobble_event(Some(213)), &creds(), &post);
            assert!(!resp.ok, "error {code} 应拒绝");
            let err = resp.error.expect("应带 PluginError");
            assert_eq!(err.code, expected, "error {code}");
            assert_eq!(err.retryable, retryable, "error {code}");
            assert!(err.message.contains(&format!("Last.fm error {code}")));
        }

        let ok = |_: &str| -> Result<Value, PluginError> { Ok(serde_json::json!({})) };
        let resp = handle_event(&now_playing_event(Some(213)), &creds(), &ok);
        assert!(resp.ok);
    }

    // ------------------------- 授权 phase 策略 -------------------------

    /// phase 解析：仅 "complete" 走 Complete；缺省/空对象/未知一律 Start。
    #[test]
    fn auth_phase_parsing() {
        assert_eq!(auth_phase(None), AuthPhase::Start);
        assert_eq!(auth_phase(Some(&serde_json::json!({}))), AuthPhase::Start);
        assert_eq!(
            auth_phase(Some(&serde_json::json!({"phase": "start"}))),
            AuthPhase::Start
        );
        assert_eq!(
            auth_phase(Some(&serde_json::json!({"phase": "weird"}))),
            AuthPhase::Start
        );
        assert_eq!(
            auth_phase(Some(&serde_json::json!({"phase": "complete"}))),
            AuthPhase::Complete
        );
    }

    /// 未配置 API key / Shared secret：zh 与 en 各自文案，零出站。
    #[test]
    fn authorize_requires_configured_credentials() {
        let calls = std::cell::Cell::new(0u32);
        let post = |_: &str| -> Result<Value, PluginError> {
            calls.set(calls.get() + 1);
            Ok(serde_json::json!({}))
        };
        for (api_key, secret) in [("  ", "secret"), ("key", "")] {
            let zh = handle_authorize(true, None, api_key, secret, &post);
            assert!(!zh.ok);
            assert_eq!(
                zh.message,
                "管理员尚未配置 Last.fm 的 API key 与 Shared secret，无法连接"
            );
            let en = handle_authorize(false, None, api_key, secret, &post);
            assert!(!en.ok);
            assert_eq!(
                en.message,
                "Last.fm API key and shared secret are not configured by an admin"
            );
        }
        assert_eq!(calls.get(), 0, "缺配置不应调用 post");
    }

    /// Start：auth.getToken 成功 → pending_authorization（url + resume_token）；
    /// 响应缺 token → 失败文案含 token。
    #[test]
    fn authorize_start_token_flow() {
        let seen = std::cell::RefCell::new(String::new());
        let post = |body: &str| -> Result<Value, PluginError> {
            *seen.borrow_mut() = body.to_string();
            Ok(serde_json::json!({"token": "tok-1"}))
        };
        let resp = handle_authorize(true, None, "key", "secret", &post);
        assert!(resp.ok);
        assert!(resp.pending);
        assert_eq!(resp.message, "请在打开的 Last.fm 页面允许访问");
        assert_eq!(
            resp.authorization_url.as_deref(),
            Some("https://www.last.fm/api/auth/?api_key=key&token=tok-1")
        );
        assert_eq!(resp.resume_token.as_deref(), Some("tok-1"));
        assert!(resp.details.is_none());
        assert!(resp.persist_secrets.is_none());
        assert!(seen.borrow().contains("method=auth.getToken"));

        let no_token = |_: &str| -> Result<Value, PluginError> { Ok(serde_json::json!({})) };
        let resp = handle_authorize(true, None, "key", "secret", &no_token);
        assert!(!resp.ok);
        assert_eq!(resp.message, "授权失败：响应缺少 token");
    }

    /// Complete：缺 token → 授权未开始（零出站）；error 14 → 等待授权；
    /// error 4 → 凭据无效；成功 → persist session_key 与账户详情（zh/en）。
    #[test]
    fn authorize_complete_flow() {
        let calls = std::cell::Cell::new(0u32);
        let never = |_: &str| -> Result<Value, PluginError> {
            calls.set(calls.get() + 1);
            Ok(serde_json::json!({}))
        };
        let complete = serde_json::json!({"phase": "complete", "token": "tok-1"});

        let no_token = serde_json::json!({"phase": "complete"});
        let resp = handle_authorize(true, Some(&no_token), "key", "secret", &never);
        assert!(!resp.ok);
        assert_eq!(resp.message, "授权未开始：请先点击连接");
        let resp = handle_authorize(false, Some(&no_token), "key", "secret", &never);
        assert!(!resp.ok);
        assert_eq!(
            resp.message,
            "Authorization has not started; click Connect first"
        );
        assert_eq!(calls.get(), 0, "缺 token 不应调用 post");

        let not_yet = |_: &str| -> Result<Value, PluginError> {
            Ok(
                serde_json::json!({"error": 14, "message": "This token has not yet been authorized"}),
            )
        };
        let resp = handle_authorize(true, Some(&complete), "key", "secret", &not_yet);
        assert!(resp.ok);
        assert!(resp.pending);
        assert_eq!(resp.message, "等待 Last.fm 授权");
        assert!(resp.authorization_url.is_none());
        assert!(resp.resume_token.is_none());

        let invalid = |_: &str| -> Result<Value, PluginError> {
            Ok(serde_json::json!({"error": 4, "message": "Invalid authentication credentials"}))
        };
        let resp = handle_authorize(true, Some(&complete), "key", "secret", &invalid);
        assert!(!resp.ok);
        assert_eq!(
            resp.message,
            "授权失败：API key 或 Shared secret 无效（Last.fm error 4: Invalid authentication credentials）"
        );

        let seen = std::cell::RefCell::new(String::new());
        let success = |body: &str| -> Result<Value, PluginError> {
            *seen.borrow_mut() = body.to_string();
            Ok(serde_json::json!({"session": {"name": "alice", "key": "sess-xyz"}}))
        };
        let resp = handle_authorize(true, Some(&complete), "key", "secret", &success);
        assert!(resp.ok);
        assert_eq!(resp.message, "已授权");
        assert_eq!(resp.details.as_deref(), Some("Last.fm 账户：alice"));
        assert_eq!(
            resp.persist_secrets
                .as_ref()
                .and_then(|m| m.get("session_key"))
                .map(String::as_str),
            Some("sess-xyz")
        );
        assert!(resp.authorization_url.is_none());
        assert!(resp.resume_token.is_none());
        assert!(!resp.pending);
        assert!(seen.borrow().contains("method=auth.getSession"));
        assert!(seen.borrow().contains("token=tok-1"));

        let en = handle_authorize(false, Some(&complete), "key", "secret", &success);
        assert_eq!(en.message, "Authorized");
        assert_eq!(en.details.as_deref(), Some("Last.fm account: alice"));
    }

    /// 传输层错误文案：Network → 网络文案；非网络 → 请求被拒绝文案（zh）。
    #[test]
    fn authorize_transport_failure_messages() {
        let network_err = |_: &str| -> Result<Value, PluginError> {
            Err(PluginError::network("timeout".into(), true))
        };
        let resp = handle_authorize(true, None, "key", "secret", &network_err);
        assert!(!resp.ok);
        assert_eq!(resp.message, "授权失败：网络错误或服务暂不可用（timeout）");

        let rejected = |_: &str| -> Result<Value, PluginError> {
            Err(PluginError::new(
                PluginErrorCode::PermanentFailure,
                "HTTP 403".into(),
            ))
        };
        let resp = handle_authorize(true, None, "key", "secret", &rejected);
        assert!(!resp.ok);
        assert_eq!(resp.message, "授权失败：请求被拒绝（HTTP 403）");
    }

    // ------------------------- ignored 映射 -------------------------

    /// ignored=1 且无顶层 error：必须报错而不是成功；原因码按官方表区分可重试性
    /// （1 艺人被忽略 / 2 曲目被忽略 / 3 时间戳过旧 / 4 时间戳过新 / 5 额度用尽）。
    #[test]
    fn ignored_scrobble_is_an_error_classified_by_reason() {
        fn err_for(code: &str, text: &str) -> PluginError {
            let body = serde_json::json!({
                "scrobbles": {
                    "@attr": { "accepted": "0", "ignored": "1" },
                    "scrobble": {
                        "artist": { "#text": "主艺人", "corrected": "0" },
                        "track": { "#text": "曲名", "corrected": "0" },
                        "timestamp": "1700000000",
                        "ignoredMessage": { "code": code, "#text": text }
                    }
                }
            });
            ignored_error(&body).expect("ignored=1 必须返回错误")
        }

        // 1/2/3：重试无意义 → 不可重试的永久失败，保留原因原文。
        for (code, text) in [
            ("1", "Artist was ignored"),
            ("2", "Track was ignored"),
            ("3", "Timestamp was too old"),
        ] {
            let e = err_for(code, text);
            assert_eq!(e.code, PluginErrorCode::PermanentFailure, "code {code}");
            assert!(!e.retryable, "code {code} 不可重试");
            assert_eq!(
                e.message,
                format!("Last.fm ignored scrobble (code {code}): {text}")
            );
        }
        // 5 当日额度用尽 → RateLimited 可重试。
        let e = err_for("5", "Daily scrobble limit exceeded");
        assert_eq!(e.code, PluginErrorCode::RateLimited);
        assert!(e.retryable);
        assert!(e.message.contains("Daily scrobble limit exceeded"));
        // 4 时间戳过新（时钟偏差）→ 可重试 Network。
        let e = err_for("4", "Timestamp was too new");
        assert_eq!(e.code, PluginErrorCode::Network);
        assert!(e.retryable);
        // 未知原因码：仍失败，但不可重试。
        let e = err_for("99", "something new");
        assert_eq!(e.code, PluginErrorCode::PermanentFailure);
        assert!(!e.retryable);
        assert_eq!(
            e.message,
            "Last.fm ignored scrobble (code 99): something new"
        );
    }

    /// 计数字段/原因码既可能是官方 JSON 的数字串也可能是整数；`#text` 缺省时
    /// 回退官方原因文案；`ignored=0` + code=0 的成功响应不误报。
    #[test]
    fn ignored_detection_handles_string_and_number_forms() {
        for (ignored, code) in [
            (serde_json::json!("1"), serde_json::json!("3")),
            (serde_json::json!(1), serde_json::json!(3)),
        ] {
            let body = serde_json::json!({
                "scrobbles": {
                    "@attr": { "accepted": "0", "ignored": ignored },
                    "scrobble": { "ignoredMessage": { "code": code } }
                }
            });
            let e = ignored_error(&body).expect("应识别为被忽略");
            assert_eq!(e.code, PluginErrorCode::PermanentFailure);
            assert!(!e.retryable);
            assert_eq!(
                e.message,
                "Last.fm ignored scrobble (code 3): Timestamp was too old"
            );
        }

        // 正常成功响应（单条 scrobble 为对象，数组形态同判）→ None。
        for scrobble in [
            serde_json::json!({ "ignoredMessage": { "code": "0", "#text": "" } }),
            serde_json::json!([{ "ignoredMessage": { "code": "0", "#text": "" } }]),
        ] {
            let body = serde_json::json!({
                "scrobbles": {
                    "@attr": { "accepted": "1", "ignored": "0" },
                    "scrobble": scrobble
                }
            });
            assert_eq!(ignored_error(&body), None);
        }
        // 批量数组里有一条被忽略也失败。
        let body = serde_json::json!({
            "scrobbles": {
                "@attr": { "accepted": "1", "ignored": "1" },
                "scrobble": [
                    { "ignoredMessage": { "code": "0", "#text": "" } },
                    { "ignoredMessage": { "code": "2", "#text": "Track was ignored" } }
                ]
            }
        });
        let e = ignored_error(&body).expect("数组里被忽略的条目也要报错");
        assert_eq!(
            e.message,
            "Last.fm ignored scrobble (code 2): Track was ignored"
        );
    }

    /// ignored>=1 但缺 ignoredMessage（或 code=0）：仍返回失败，原因归未知、不可重试
    /// （计数优先：code=0 不能把 ignored=1 洗成成功）。
    #[test]
    fn ignored_without_reason_still_fails() {
        for body in [
            serde_json::json!({
                "scrobbles": { "@attr": { "accepted": "0", "ignored": "1" } }
            }),
            serde_json::json!({
                "scrobbles": {
                    "@attr": { "accepted": "0", "ignored": "1" },
                    "scrobble": { "ignoredMessage": { "code": "0", "#text": "" } }
                }
            }),
        ] {
            let e = ignored_error(&body).expect("ignored>=1 必须失败");
            assert_eq!(e.code, PluginErrorCode::PermanentFailure, "body={body}");
            assert!(!e.retryable, "body={body}");
            assert_eq!(
                e.message, "Last.fm ignored scrobble: unknown reason",
                "body={body}"
            );
        }
    }

    /// now_playing 无 @attr 计数，只看 `nowplaying.ignoredMessage.code`；
    /// code=0 的成功响应不误报。
    #[test]
    fn ignored_now_playing_is_an_error() {
        let ignored = serde_json::json!({
            "nowplaying": {
                "artist": { "#text": "主艺人", "corrected": "0" },
                "track": { "#text": "曲名", "corrected": "0" },
                "ignoredMessage": { "code": "1", "#text": "Artist was ignored" }
            }
        });
        let e = ignored_error(&ignored).expect("now playing 被忽略必须失败");
        assert_eq!(e.code, PluginErrorCode::PermanentFailure);
        assert!(!e.retryable);
        assert_eq!(
            e.message,
            "Last.fm ignored now playing (code 1): Artist was ignored"
        );

        let ok = serde_json::json!({
            "nowplaying": {
                "artist": { "#text": "主艺人" },
                "track": { "#text": "曲名" },
                "ignoredMessage": { "code": "0", "#text": "" }
            }
        });
        assert_eq!(ignored_error(&ok), None);
    }

    /// 非上报响应（空 body / 授权 / 顶层 error / 刮削）不含 ignored 结构 → None，
    /// 顶层 error 仍归 `body_error` 管，互不干扰。
    #[test]
    fn non_report_responses_are_not_ignored() {
        for body in [
            Value::Null,
            serde_json::json!({ "session": { "key": "sk", "name": "u" } }),
            serde_json::json!({ "error": 9, "message": "Invalid session key" }),
            serde_json::json!({ "nowplaying": Value::Null }),
            serde_json::json!({ "scrobbles": {} }),
        ] {
            assert_eq!(ignored_error(&body), None, "body={body}");
        }
    }
    /// 上报事件策略与 ignored 判定的衔接（INT-11）：HTTP 200 被忽略（ignored>=1
    /// 且无顶层 error）不能当成功交回；顶层 error 仍优先于 ignored。
    #[test]
    fn event_maps_ignored_response_and_prefers_top_level_error() {
        let ignored_body = |_: &str| -> Result<Value, PluginError> {
            Ok(serde_json::json!({
                "scrobbles": {
                    "@attr": { "accepted": "0", "ignored": "1" },
                    "scrobble": {
                        "ignoredMessage": { "code": "5", "#text": "Daily scrobble limit exceeded" }
                    }
                }
            }))
        };
        let resp = handle_event(&scrobble_event(Some(213)), &creds(), &ignored_body);
        assert!(!resp.ok, "ignored 响应不能当成功交回");
        let err = resp.error.expect("ignored 应带 PluginError");
        assert_eq!(err.code, PluginErrorCode::RateLimited);
        assert!(err.retryable);

        // 顶层 error 9 与 ignored 同时出现 → 仍走 error 9 会话失效文案（body_error 优先）。
        let both = |_: &str| -> Result<Value, PluginError> {
            Ok(serde_json::json!({
                "error": 9,
                "message": "Invalid session key",
                "scrobbles": { "@attr": { "accepted": "0", "ignored": "1" } }
            }))
        };
        let resp = handle_event(&scrobble_event(Some(213)), &creds(), &both);
        assert!(!resp.ok);
        assert_eq!(
            resp.error.expect("应带 PluginError").message,
            "Last.fm 会话已失效，请到「我的集成」重新连接"
        );
    }
}
