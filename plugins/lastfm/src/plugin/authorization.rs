//! Last.fm connection checking and browser authorization lifecycle.
//!
//! 本文件只做动作分发与 `test_connection`；`authorize` 的 phase 策略在
//! `crate::scrobble::handle_authorize`，这里仅读取配置并接线 transport。

use super::*;
use tma_plugin_sdk::{PluginActionRequest, PluginActionResponse};

pub(crate) fn run_action(req: PluginActionRequest) -> Result<PluginActionResponse, PluginError> {
    let zh = req.locale.as_deref().is_some_and(|l| l.starts_with("zh"));
    match req.action_id.as_str() {
        "test_connection" => run_test_connection(zh),
        "authorize" => run_authorize(zh, req.payload.as_ref()),
        other => Ok(PluginActionResponse::failure(if zh {
            format!("未知动作：{other}")
        } else {
            format!("unknown action: {other}")
        })),
    }
}

fn run_test_connection(zh: bool) -> Result<PluginActionResponse, PluginError> {
    let api_key = load_config::<LastFmConfig>(&read_config()?)
        .api_key
        .trim()
        .to_string();
    if api_key.is_empty() {
        return Ok(PluginActionResponse::failure(if zh {
            "未配置 api_key，请先在插件配置中填写".into()
        } else {
            "api_key is not configured; set it in the plugin config first".into()
        }));
    }
    let params: [(&str, &str); 4] = [
        ("method", "chart.gettopartists"),
        ("api_key", &api_key),
        ("format", "json"),
        ("limit", "1"),
    ];
    match lastfm_get(&params) {
        Ok(_) => Ok(PluginActionResponse::success(if zh {
            "连接成功，凭据有效".into()
        } else {
            "Connection OK, credentials are valid".into()
        })),
        Err(e) => Ok(PluginActionResponse::failure(e.message)),
    }
}

fn run_authorize(zh: bool, payload: Option<&Value>) -> Result<PluginActionResponse, PluginError> {
    let cfg = load_config::<LastFmConfig>(&read_config()?);
    Ok(scrobble::handle_authorize(
        zh,
        payload,
        &cfg.api_key,
        &cfg.shared_secret,
        &lastfm_post_signed,
    ))
}
