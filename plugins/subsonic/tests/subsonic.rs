//! subsonic 官方插件验收测试：manifest 契约断言 + 真实签名包行为验收。
//!
//! 行为段走 `HostSim::…load_dir` 全链路（wasm 构建 → 测试私钥 pack → 验签
//! → manifest 比对 → instance-per-call 实例化），以 `call_http` 驱动
//! `tma_http` 导出，capability 桩应答 `tma_catalog_read`/`tma_identity_read`/
//! `tma_media_stream`；protocol/response 的纯逻辑单测随 crate 内
//! `#[cfg(test)]` 跑。

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use testkit::{
    CAPABILITY_DTO_VERSION, CapabilityStub, CatalogMatch, Driver, MediaByteRange, MediaMatch,
    PluginErrorCode, PluginHttpRequest, PluginHttpResponse, base64_decode, base64_encode,
    catalog_err, catalog_item, catalog_ok, identity_err, media_err, media_ok,
};

#[derive(Debug, Deserialize)]
struct Manifest {
    id: String,
    name: String,
    version: String,
    abi: Abi,
    extension_points: Vec<String>,
    permissions: Vec<Permission>,
    http: Http,
    author: Option<String>,
    homepage: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Abi {
    min: Version,
    max: Version,
}

#[derive(Debug, Deserialize)]
struct Version {
    major: u16,
    minor: u16,
}

#[derive(Debug, Deserialize)]
struct Permission {
    capability: Capability,
}

#[derive(Debug, Deserialize)]
struct Capability {
    name: String,
    reason: String,
}

#[derive(Debug, Deserialize)]
struct Http {
    routes: Vec<Route>,
}

#[derive(Debug, Deserialize)]
struct Route {
    path: String,
    methods: Vec<String>,
}

#[test]
fn manifest_declares_stable_subsonic_contract() {
    let raw = include_str!("../manifest.json");
    let manifest: Manifest = serde_json::from_str(raw).expect("manifest.json must be valid JSON");
    assert_eq!(manifest.id, "tma.official.subsonic");
    assert_eq!(manifest.name, "Subsonic / OpenSubsonic");
    assert_eq!(manifest.version, "0.1.0");
    assert_eq!((manifest.abi.min.major, manifest.abi.min.minor), (1, 6));
    assert_eq!((manifest.abi.max.major, manifest.abi.max.minor), (1, 6));
    assert_eq!(manifest.extension_points, vec!["http"]);
    assert_eq!(
        manifest
            .permissions
            .iter()
            .map(|permission| permission.capability.name.as_str())
            .collect::<Vec<_>>(),
        vec!["catalog.read", "identity.read", "media.stream"]
    );
    assert!(
        manifest.permissions.iter().all(|permission| !permission
            .capability
            .reason
            .trim()
            .is_empty())
    );
    assert_eq!(manifest.http.routes.len(), 1);
    assert_eq!(manifest.http.routes[0].path, "/rest/*");
    assert_eq!(
        manifest.http.routes[0].methods,
        vec!["GET".to_string(), "HEAD".to_string()]
    );
    assert_eq!(manifest.author.as_deref(), Some("TMA"));
    assert!(
        manifest
            .homepage
            .as_deref()
            .is_some_and(|url| url.ends_with("/plugins/subsonic"))
    );
}

#[test]
fn manifest_i18n_covers_en_and_zh_descriptions() {
    let raw = include_str!("../manifest.json");
    let manifest: Value = serde_json::from_str(raw).expect("manifest.json must be valid JSON");
    for locale in ["en", "zh"] {
        let description = manifest["i18n"][locale]["description"].as_str();
        assert!(
            description.is_some_and(|text| !text.trim().is_empty()),
            "i18n.{locale}.description must be present"
        );
    }
    assert_eq!(
        manifest["i18n"]["zh"]["description"].as_str().unwrap(),
        manifest["description"].as_str().unwrap(),
        "zh description 与顶层 description 同源"
    );
}

// ---------------------------------------------------------------------------
// 行为验收：真实签名包 + capability 桩 + tma_http 驱动
// ---------------------------------------------------------------------------

/// 插件实现的 Subsonic 协议版本（`subsonic-response` 的 version 字段）。
const SUBSONIC_VERSION: &str = "1.16.1";

/// 全链路夹具：wasm 构建 → 测试私钥 pack → 验签 → manifest 比对 → 实例化。
/// subsonic 不发 `http_request` 出站调用，HostSim 默认的空 stub 代理即可；
/// 请求留痕经返回的 `Driver` 观察面读出。
fn load(stub: Arc<CapabilityStub>) -> Driver {
    testkit::HostSim::new()
        .capabilities(stub)
        .load_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")))
}

fn get(path: &str, query: &[(&str, &str)]) -> PluginHttpRequest {
    get_with_headers(path, query, BTreeMap::new())
}

/// 构造 `tma_http` 入参：宿主侧已剥离认证参数，`identity` 是路由级身份
/// 快照（本插件实际认 `tma_identity_read` 的应答，不读该字段，置 None）。
fn get_with_headers(
    path: &str,
    query: &[(&str, &str)],
    headers: BTreeMap<String, String>,
) -> PluginHttpRequest {
    PluginHttpRequest {
        method: "GET".into(),
        path: path.into(),
        query: query
            .iter()
            .map(|(name, value)| ((*name).into(), vec![(*value).into()]))
            .collect(),
        headers,
        body_b64: None,
        identity: None,
    }
}

fn body_bytes(resp: &PluginHttpResponse) -> Vec<u8> {
    let b64 = resp.body_b64.as_deref().expect("响应应有 body_b64");
    base64_decode(b64).expect("body_b64 应为合法 base64")
}

fn body_text(resp: &PluginHttpResponse) -> String {
    String::from_utf8(body_bytes(resp)).expect("响应体应为 UTF-8")
}

fn body_json(resp: &PluginHttpResponse) -> Value {
    serde_json::from_slice(&body_bytes(resp)).expect("响应体应为 JSON")
}

/// XML failed 封套断言（业务错误一律 HTTP 200 + `<error code=N>`）。
fn assert_xml_failed(resp: &PluginHttpResponse, code: u16) {
    assert_eq!(resp.status, 200);
    let body = body_text(resp);
    assert!(body.contains("status=\"failed\""), "{body}");
    assert!(body.contains(&format!("code=\"{code}\"")), "{body}");
}

/// 真实签名包链路（`load` 本身即断言 pack/验签/manifest 比对/实例化），
/// 再以 ping 打通 XML 与 f=json 两种封套。ping 不查身份——桩可全未配置。
#[test]
fn signed_package_loads_and_ping_ok_in_both_envelopes() {
    let plugin = load(CapabilityStub::new());

    let resp = plugin
        .call_http(get(
            "/rest/ping.view",
            &[("v", SUBSONIC_VERSION), ("c", "testkit")],
        ))
        .unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(
        resp.headers["content-type"],
        "application/xml; charset=utf-8"
    );
    let body = body_text(&resp);
    assert!(
        body.contains("<subsonic-response status=\"ok\" version=\"1.16.1\""),
        "{body}"
    );
    assert!(body.contains("<ping version=\"1.16.1\""), "{body}");

    let resp = plugin
        .call_http(get("/rest/ping", &[("v", SUBSONIC_VERSION), ("f", "json")]))
        .unwrap();
    assert_eq!(
        resp.headers["content-type"],
        "application/json; charset=utf-8"
    );
    let envelope = body_json(&resp);
    assert_eq!(envelope["subsonic-response"]["status"], "ok");
    assert_eq!(envelope["subsonic-response"]["version"], "1.16.1");
    assert_eq!(envelope["subsonic-response"]["openSubsonic"], true);

    // ping 不发起任何 capability 宿主调用。
    assert!(plugin.identity_requests().is_empty());
    assert!(plugin.catalog_requests().is_empty());
    assert!(plugin.media_requests().is_empty());
}

/// `tma_identity_read` 应答 ok=false → 已认证端点回 failed 封套 error 50，
/// 且不再发起 catalog/media 调用。
///
/// 注：Subsonic 规范里「认证失败」是 error 40、50 是「已认证但无权执行」。
/// 本适配器的语义是宿主侧已完成传输层认证、tma 身份缺失，取 50（无权）
/// 是协议层有意之选；本断言锁定的是当前可观测行为，协议层日后改码时
/// 同步更新断言即可。
#[test]
fn unauthenticated_identity_fails_50_without_catalog_or_media_calls() {
    let plugin = load(
        CapabilityStub::new().with_identity(identity_err("unauthenticated", "匿名调用无身份")),
    );

    let resp = plugin
        .call_http(get("/rest/getArtists.view", &[("v", SUBSONIC_VERSION)]))
        .unwrap();
    assert_xml_failed(&resp, 50);
    let resp = plugin
        .call_http(get(
            "/rest/stream.view",
            &[("v", SUBSONIC_VERSION), ("id", "t-1")],
        ))
        .unwrap();
    assert_xml_failed(&resp, 50);

    assert_eq!(plugin.identity_requests().len(), 2, "两次调用各查一次身份");
    assert!(plugin.catalog_requests().is_empty(), "未认证不碰目录");
    assert!(plugin.media_requests().is_empty(), "未认证不碰媒体");
}

/// 协议校验在身份检查之前：缺 `v` → error 10；`v` 超过 1.16.1 或出现未知
/// 参数 → error 0。已认证但未知的端点 → error 0（身份调用照常发生）。
///
/// 注：Subsonic 规范对「客户端声明的版本高于服务端」规定 error 30，本
/// 适配器统一回 0（generic）；锁定现状而非规范码——协议层改 30 时此处
/// 同步更新断言。
#[test]
fn protocol_validation_rejects_bad_params() {
    let plugin = load(CapabilityStub::authenticated("u-1", "alice", false));

    let resp = plugin.call_http(get("/rest/ping.view", &[])).unwrap();
    assert_xml_failed(&resp, 10);

    let resp = plugin
        .call_http(get("/rest/ping.view", &[("v", "1.17.0")]))
        .unwrap();
    assert_xml_failed(&resp, 0);

    let resp = plugin
        .call_http(get(
            "/rest/ping.view",
            &[("v", SUBSONIC_VERSION), ("bogus", "1")],
        ))
        .unwrap();
    assert_xml_failed(&resp, 0);
    assert!(body_text(&resp).contains("bogus"));

    let resp = plugin
        .call_http(get("/rest/notAnEndpoint.view", &[("v", SUBSONIC_VERSION)]))
        .unwrap();
    assert_xml_failed(&resp, 0);
    assert_eq!(
        plugin.identity_requests().len(),
        1,
        "未知端点也先过身份检查再分发"
    );
}

/// 协议校验先于身份检查（ping 之外的端点也成立）：非 ping 端点缺 `v`，
/// 即使身份为 ok=false 也应回 error 10 而非 50，且完全不发起身份调用。
/// 已认证端点的缺失必填参数同样在 catalog 调用前被拦下。
#[test]
fn protocol_validation_precedes_identity_and_dispatch() {
    let plugin = load(
        CapabilityStub::new().with_identity(identity_err("unauthenticated", "匿名调用无身份")),
    );

    let resp = plugin.call_http(get("/rest/getArtists.view", &[])).unwrap();
    assert_xml_failed(&resp, 10);
    assert!(
        plugin.identity_requests().is_empty(),
        "缺 v 应在查身份之前被拒"
    );

    let plugin = load(CapabilityStub::authenticated("u-1", "alice", false));
    let resp = plugin
        .call_http(get("/rest/getAlbum.view", &[("v", SUBSONIC_VERSION)]))
        .unwrap();
    assert_xml_failed(&resp, 10);
    assert!(body_text(&resp).contains("id"));
    assert!(
        plugin.catalog_requests().is_empty(),
        "缺 id 不应发起目录调用"
    );
}

/// capability 调用未配置/未命中时是宿主函数级失败：整个 `tma_http` 调用
/// `Err`（Internal + 错误链带 capability 名），不是 failed 封套——桩缺配置
/// 不会被误读成已配置的业务失败。
#[test]
fn unconfigured_capability_fails_whole_call() {
    let plugin = load(CapabilityStub::authenticated("u-1", "alice", false));

    let err = plugin
        .call_http(get("/rest/getArtists.view", &[("v", SUBSONIC_VERSION)]))
        .unwrap_err();
    assert_eq!(err.code, PluginErrorCode::Internal);
    assert!(
        err.message.contains("tma_catalog_read"),
        "错误链应点名宿主函数: {}",
        err.message
    );
    // 先记录再失败：未命中请求仍留痕。
    assert_eq!(plugin.catalog_requests().len(), 1);
    assert_eq!(plugin.catalog_requests()[0].kind.as_deref(), Some("artist"));
}

/// `getMusicFolders` → catalog kind=library。
#[test]
fn get_music_folders_reads_library_kind() {
    let plugin = load(
        CapabilityStub::authenticated("u-1", "alice", false).with_catalog(
            CatalogMatch::kind("library"),
            catalog_ok(vec![catalog_item("lib-1", "library", "Music")]),
        ),
    );

    let resp = plugin
        .call_http(get(
            "/rest/getMusicFolders.view",
            &[("v", SUBSONIC_VERSION)],
        ))
        .unwrap();
    let body = body_text(&resp);
    assert!(body.contains("status=\"ok\""), "{body}");
    assert!(
        body.contains("<musicFolder id=\"lib-1\" name=\"Music\" />"),
        "{body}"
    );

    let reqs = plugin.catalog_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].kind.as_deref(), Some("library"));
    assert_eq!(reqs[0].limit, 1000);
    assert_eq!(reqs[0].version, CAPABILITY_DTO_VERSION);
}

/// `getMusicFolders` 同因：library 超一页时按 next_cursor 续页，文件夹不丢。
#[test]
fn get_music_folders_paginates_library_with_next_cursor() {
    let page_one: Vec<_> = (0..1000)
        .map(|index| {
            catalog_item(
                &format!("lib-{index:04}"),
                "library",
                &format!("Library {index}"),
            )
        })
        .collect();
    let mut page_one_response = catalog_ok(page_one);
    page_one_response.next_cursor = Some("library:2".into());
    let plugin = load(
        CapabilityStub::authenticated("u-1", "alice", false)
            .with_catalog(
                CatalogMatch::kind("library").and_cursor("library:2"),
                catalog_ok(vec![catalog_item("lib-1000", "library", "Library 1000")]),
            )
            .with_catalog(CatalogMatch::kind("library"), page_one_response),
    );

    let resp = plugin
        .call_http(get(
            "/rest/getMusicFolders.view",
            &[("v", SUBSONIC_VERSION)],
        ))
        .unwrap();
    let body = body_text(&resp);
    assert!(
        body.contains("<musicFolder id=\"lib-0000\" name=\"Library 0\" />"),
        "{body}"
    );
    assert!(
        body.contains("<musicFolder id=\"lib-1000\" name=\"Library 1000\" />"),
        "续页文件夹补齐"
    );

    let reqs = plugin.catalog_requests();
    assert_eq!(reqs.len(), 2, "library 分两页读取");
    assert!(reqs[0].cursor.is_none(), "首页不带 cursor");
    assert_eq!(reqs[0].limit, 1000);
    assert_eq!(
        reqs[1].cursor.as_deref(),
        Some("library:2"),
        "next_cursor 原样透传"
    );
    assert_eq!(reqs[1].limit, 1000);

    let resp = plugin
        .call_http(get(
            "/rest/getMusicFolders.view",
            &[("v", SUBSONIC_VERSION), ("f", "json")],
        ))
        .unwrap();
    let envelope = body_json(&resp);
    let folders = envelope["subsonic-response"]["musicFolders"]["musicFolder"]
        .as_array()
        .expect("musicFolder 应为数组");
    assert_eq!(folders.len(), 1001);
    assert_eq!(folders[0]["id"], "lib-0000");
    assert_eq!(folders[1000]["id"], "lib-1000");
}

/// `getArtists` → catalog kind=artist + name→query / offset→cursor /
/// count→limit 映射；XML 与 f=json 两种封套都验证内容。
#[test]
fn get_artists_maps_pagination_and_renders_both_envelopes() {
    let plugin = load(
        CapabilityStub::authenticated("u-1", "alice", false).with_catalog(
            CatalogMatch::kind("artist"),
            catalog_ok(vec![
                catalog_item("ar-1", "artist", "Alpha"),
                catalog_item("ar-2", "artist", "Beta & Co"),
            ]),
        ),
    );

    let resp = plugin
        .call_http(get("/rest/getArtists.view", &[("v", SUBSONIC_VERSION)]))
        .unwrap();
    assert_eq!(resp.status, 200);
    let body = body_text(&resp);
    assert!(
        body.contains(
            "<artists><index name=\"\"><artist id=\"ar-1\" name=\"Alpha\" /><artist id=\"ar-2\" name=\"Beta &amp; Co\" /></index></artists>"
        ),
        "{body}"
    );

    let resp = plugin
        .call_http(get(
            "/rest/getArtists.view",
            &[("v", SUBSONIC_VERSION), ("f", "json")],
        ))
        .unwrap();
    let envelope = body_json(&resp);
    let artists = &envelope["subsonic-response"]["artists"]["index"][0]["artist"];
    assert_eq!(artists[0]["id"], "ar-1");
    assert_eq!(artists[1]["name"], "Beta & Co");

    let reqs = plugin.catalog_requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].kind.as_deref(), Some("artist"));
    assert_eq!(reqs[0].limit, 20, "count 缺省 20");
    assert!(reqs[0].cursor.is_none(), "offset=0 不出 cursor");
    assert!(reqs[0].id.is_none() && reqs[0].parent_id.is_none());
    assert_eq!(reqs[0].version, CAPABILITY_DTO_VERSION);

    // 分页/过滤参数 → CatalogReadRequest 映射。
    plugin
        .call_http(get(
            "/rest/getArtists.view",
            &[
                ("v", SUBSONIC_VERSION),
                ("count", "5"),
                ("offset", "10"),
                ("name", "Bow"),
            ],
        ))
        .unwrap();
    let reqs = plugin.catalog_requests();
    let last = reqs.last().unwrap();
    assert_eq!(last.limit, 5);
    assert_eq!(last.cursor.as_deref(), Some("10"));
    assert_eq!(last.query.as_deref(), Some("Bow"));
}

/// `getAlbum` 是两次 catalog 调用：album by id → song by parent_id；
/// XML 与 f=json 两种封套都验证内容。
#[test]
fn get_album_chains_two_catalog_reads() {
    let mut album = catalog_item("al-1", "album", "Album One");
    album.artist = Some("Alpha".into());
    album.year = Some(1973);
    let mut intro = catalog_item("s-1", "song", "Intro");
    intro.album_id = Some("al-1".into());
    intro.artist = Some("Alpha".into());
    intro.format = Some("flac".into());
    intro.duration_ms = Some(61_000);
    let plugin = load(
        CapabilityStub::authenticated("u-1", "alice", false)
            .with_catalog(
                CatalogMatch::kind("album").and_id("al-1"),
                catalog_ok(vec![album]),
            )
            .with_catalog(
                CatalogMatch::kind("song").and_parent_id("al-1"),
                catalog_ok(vec![intro, catalog_item("s-2", "song", "Second")]),
            ),
    );

    let resp = plugin
        .call_http(get(
            "/rest/getAlbum.view",
            &[("v", SUBSONIC_VERSION), ("id", "al-1")],
        ))
        .unwrap();
    let body = body_text(&resp);
    assert!(
        body.contains("<album id=\"al-1\" name=\"Album One\" artist=\"Alpha\" songCount=\"2\">"),
        "{body}"
    );
    assert!(
        body.contains("<song id=\"s-1\" title=\"Intro\" isDir=\"false\""),
        "{body}"
    );
    assert!(body.contains("contentType=\"audio/flac\""), "{body}");

    let reqs = plugin.catalog_requests();
    assert_eq!(reqs.len(), 2, "album by id → songs by parent_id");
    assert_eq!(reqs[0].kind.as_deref(), Some("album"));
    assert_eq!(reqs[0].id.as_deref(), Some("al-1"));
    assert_eq!(reqs[0].limit, 1);
    assert_eq!(reqs[1].kind.as_deref(), Some("song"));
    assert_eq!(reqs[1].parent_id.as_deref(), Some("al-1"));
    assert_eq!(reqs[1].limit, 1000);

    let resp = plugin
        .call_http(get(
            "/rest/getAlbum.view",
            &[("v", SUBSONIC_VERSION), ("id", "al-1"), ("f", "json")],
        ))
        .unwrap();
    let envelope = body_json(&resp);
    let album = &envelope["subsonic-response"]["album"];
    assert_eq!(album["id"], "al-1");
    assert_eq!(album["songCount"].as_u64(), Some(2));
    assert_eq!(album["song"][0]["id"], "s-1");
    assert_eq!(album["song"][0]["contentType"], "audio/flac");
}

/// `getAlbum` 跨页：第一页 1000 首（宿主单页上限）带 next_cursor，第二页
/// 补齐余下曲目；游标原样透传，songCount 按完整列表计（XML 与 f=json 都验）。
#[test]
fn get_album_paginates_songs_with_next_cursor() {
    let mut album = catalog_item("al-big", "album", "Big Album");
    album.artist = Some("Alpha".into());
    let page_one: Vec<_> = (0..1000)
        .map(|index| catalog_item(&format!("s-{index:04}"), "song", &format!("Track {index}")))
        .collect();
    let page_two = vec![
        catalog_item("s-1000", "song", "Track 1000"),
        catalog_item("s-1001", "song", "Track 1001"),
    ];
    let mut page_one_response = catalog_ok(page_one);
    page_one_response.next_cursor = Some("song:al-big:1000".into());
    let plugin = load(
        CapabilityStub::authenticated("u-1", "alice", false)
            .with_catalog(
                CatalogMatch::kind("album").and_id("al-big"),
                catalog_ok(vec![album]),
            )
            .with_catalog(
                CatalogMatch::kind("song")
                    .and_parent_id("al-big")
                    .and_cursor("song:al-big:1000"),
                catalog_ok(page_two),
            )
            .with_catalog(
                CatalogMatch::kind("song").and_parent_id("al-big"),
                page_one_response,
            ),
    );

    let resp = plugin
        .call_http(get(
            "/rest/getAlbum.view",
            &[("v", SUBSONIC_VERSION), ("id", "al-big")],
        ))
        .unwrap();
    let body = body_text(&resp);
    assert!(body.contains("songCount=\"1002\""), "{body}");
    assert!(body.contains("<song id=\"s-0000\""), "首页曲目保留");
    assert!(body.contains("<song id=\"s-1001\""), "续页曲目补齐");

    let reqs = plugin.catalog_requests();
    assert_eq!(reqs.len(), 3, "album by id + 两页 songs");
    assert_eq!(reqs[0].kind.as_deref(), Some("album"));
    assert_eq!(reqs[1].kind.as_deref(), Some("song"));
    assert!(reqs[1].cursor.is_none(), "首页不带 cursor");
    assert_eq!(reqs[1].limit, 1000);
    assert_eq!(reqs[2].kind.as_deref(), Some("song"));
    assert_eq!(
        reqs[2].cursor.as_deref(),
        Some("song:al-big:1000"),
        "next_cursor 原样透传"
    );
    assert_eq!(reqs[2].limit, 1000);

    let resp = plugin
        .call_http(get(
            "/rest/getAlbum.view",
            &[("v", SUBSONIC_VERSION), ("id", "al-big"), ("f", "json")],
        ))
        .unwrap();
    let envelope = body_json(&resp);
    let album = &envelope["subsonic-response"]["album"];
    assert_eq!(album["songCount"].as_u64(), Some(1002));
    assert_eq!(
        album["song"].as_array().map(Vec::len),
        Some(1002),
        "song 数组应收齐全两页曲目"
    );
    assert_eq!(album["song"][0]["id"], "s-0000");
    assert_eq!(album["song"][1001]["id"], "s-1001");
}

/// 防循环：宿主回传与当前游标相同的 next_cursor 时立即停止，不无限续页；
/// 已读到的条目照常返回并计入 songCount。
#[test]
fn catalog_pagination_stops_when_next_cursor_repeats() {
    let mut page_one = catalog_ok(vec![catalog_item("s-1", "song", "One")]);
    page_one.next_cursor = Some("stuck".into());
    let mut page_two = catalog_ok(vec![catalog_item("s-2", "song", "Two")]);
    page_two.next_cursor = Some("stuck".into());
    let plugin = load(
        CapabilityStub::authenticated("u-1", "alice", false)
            .with_catalog(
                CatalogMatch::kind("album").and_id("al-1"),
                catalog_ok(vec![catalog_item("al-1", "album", "Album")]),
            )
            .with_catalog(
                CatalogMatch::kind("song")
                    .and_parent_id("al-1")
                    .and_cursor("stuck"),
                page_two,
            )
            .with_catalog(CatalogMatch::kind("song").and_parent_id("al-1"), page_one),
    );

    let resp = plugin
        .call_http(get(
            "/rest/getAlbum.view",
            &[("v", SUBSONIC_VERSION), ("id", "al-1")],
        ))
        .unwrap();
    let body = body_text(&resp);
    assert!(body.contains("songCount=\"2\""), "{body}");
    assert!(body.contains("<song id=\"s-2\""), "重复游标前读到的页保留");

    let reqs = plugin.catalog_requests();
    assert_eq!(reqs.len(), 3, "album + 两页后遇到重复游标即停");
    assert_eq!(reqs[2].cursor.as_deref(), Some("stuck"));
}

/// 防循环：成环游标（a → b → a）同样停止，不死循环也不重置已读条目。
#[test]
fn catalog_pagination_stops_on_cursor_cycle() {
    let mut page_one = catalog_ok(vec![catalog_item("s-1", "song", "One")]);
    page_one.next_cursor = Some("a".into());
    let mut page_a = catalog_ok(vec![catalog_item("s-2", "song", "Two")]);
    page_a.next_cursor = Some("b".into());
    let mut page_b = catalog_ok(vec![catalog_item("s-3", "song", "Three")]);
    page_b.next_cursor = Some("a".into());
    let plugin = load(
        CapabilityStub::authenticated("u-1", "alice", false)
            .with_catalog(
                CatalogMatch::kind("album").and_id("al-1"),
                catalog_ok(vec![catalog_item("al-1", "album", "Album")]),
            )
            .with_catalog(
                CatalogMatch::kind("song")
                    .and_parent_id("al-1")
                    .and_cursor("a"),
                page_a,
            )
            .with_catalog(
                CatalogMatch::kind("song")
                    .and_parent_id("al-1")
                    .and_cursor("b"),
                page_b,
            )
            .with_catalog(CatalogMatch::kind("song").and_parent_id("al-1"), page_one),
    );

    let resp = plugin
        .call_http(get(
            "/rest/getAlbum.view",
            &[("v", SUBSONIC_VERSION), ("id", "al-1")],
        ))
        .unwrap();
    let body = body_text(&resp);
    assert!(body.contains("songCount=\"3\""), "{body}");

    let reqs = plugin.catalog_requests();
    assert_eq!(reqs.len(), 4, "album + None→a→b 三页，再遇已见游标 a 即停");
    assert_eq!(reqs[1].cursor.as_deref(), None);
    assert_eq!(reqs[2].cursor.as_deref(), Some("a"));
    assert_eq!(reqs[3].cursor.as_deref(), Some("b"));
}

/// 空串 next_cursor 视为没有下一页，不发出携带空游标的续页请求。
#[test]
fn catalog_pagination_treats_empty_next_cursor_as_end() {
    let mut page_one = catalog_ok(vec![catalog_item("s-1", "song", "One")]);
    page_one.next_cursor = Some(String::new());
    let plugin = load(
        CapabilityStub::authenticated("u-1", "alice", false)
            .with_catalog(
                CatalogMatch::kind("album").and_id("al-1"),
                catalog_ok(vec![catalog_item("al-1", "album", "Album")]),
            )
            .with_catalog(CatalogMatch::kind("song").and_parent_id("al-1"), page_one),
    );

    let resp = plugin
        .call_http(get(
            "/rest/getAlbum.view",
            &[("v", SUBSONIC_VERSION), ("id", "al-1")],
        ))
        .unwrap();
    let body = body_text(&resp);
    assert!(body.contains("songCount=\"1\""), "{body}");

    let reqs = plugin.catalog_requests();
    assert_eq!(reqs.len(), 2, "album + 一页曲目即停");
    assert!(reqs[1].cursor.is_none());
}

/// 续页失败：首页成功、第二页返回 ok:false → 整个响应为 failed 封套，
/// 不把首页的部分条目当完整专辑返回（也不重试已见游标）。
#[test]
fn catalog_pagination_propagates_second_page_failure() {
    let mut page_one = catalog_ok(vec![catalog_item("s-1", "song", "One")]);
    page_one.next_cursor = Some("page-2".into());
    let plugin = load(
        CapabilityStub::authenticated("u-1", "alice", false)
            .with_catalog(
                CatalogMatch::kind("album").and_id("al-1"),
                catalog_ok(vec![catalog_item("al-1", "album", "Album")]),
            )
            .with_catalog(
                CatalogMatch::kind("song")
                    .and_parent_id("al-1")
                    .and_cursor("page-2"),
                catalog_err("storage", "第二页目录读取失败"),
            )
            .with_catalog(CatalogMatch::kind("song").and_parent_id("al-1"), page_one),
    );

    let resp = plugin
        .call_http(get(
            "/rest/getAlbum.view",
            &[("v", SUBSONIC_VERSION), ("id", "al-1")],
        ))
        .unwrap();
    assert_xml_failed(&resp, 0);
    assert!(body_text(&resp).contains("第二页目录读取失败"));
    assert_eq!(
        plugin.catalog_requests().len(),
        3,
        "album + 首页 + 失败的第二页，不再继续续页"
    );
}

/// catalog 业务失败（ok:false DTO）→ failed 封套 code 0 + 原文 message；
/// 空 items → 实体不存在 → error 70（XML 与 f=json 封套各验一次）。
#[test]
fn catalog_failure_and_missing_entity_map_to_subsonic_errors() {
    let plugin = load(
        CapabilityStub::authenticated("u-1", "alice", false).with_catalog(
            CatalogMatch::kind("song").and_id("gone"),
            catalog_err("storage", "底层目录读取失败"),
        ),
    );
    let resp = plugin
        .call_http(get(
            "/rest/getSong.view",
            &[("v", SUBSONIC_VERSION), ("id", "gone")],
        ))
        .unwrap();
    assert_xml_failed(&resp, 0);
    assert!(body_text(&resp).contains("底层目录读取失败"));

    let plugin = load(
        CapabilityStub::authenticated("u-1", "alice", false)
            .with_catalog(CatalogMatch::kind("song"), catalog_ok(vec![])),
    );
    let resp = plugin
        .call_http(get(
            "/rest/getSong.view",
            &[("v", SUBSONIC_VERSION), ("id", "missing")],
        ))
        .unwrap();
    assert_xml_failed(&resp, 70);

    let resp = plugin
        .call_http(get(
            "/rest/getSong.view",
            &[("v", SUBSONIC_VERSION), ("id", "missing"), ("f", "json")],
        ))
        .unwrap();
    let envelope = body_json(&resp);
    assert_eq!(envelope["subsonic-response"]["status"], "failed");
    assert_eq!(
        envelope["subsonic-response"]["error"]["code"].as_u64(),
        Some(70)
    );
}

/// `stream`：Range 头 + format/maxBitRate → `MediaStreamRequest` 映射；
/// 宿主 206 + content-range + stream_id 原样透传为响应。
#[test]
fn stream_maps_media_request_and_forwards_response() {
    let mut media = media_ok(206, "audio/flac", Some(base64_encode(b"DATA")));
    media.content_length = Some(90);
    media.content_range = Some("bytes 10-99/1000".into());
    media.stream_id = Some("st-1".into());
    let plugin = load(
        CapabilityStub::authenticated("u-1", "alice", false)
            .with_media(MediaMatch::media_id("track-1"), media),
    );

    let resp = plugin
        .call_http(get_with_headers(
            "/rest/stream.view",
            &[
                ("v", SUBSONIC_VERSION),
                ("id", "track-1"),
                ("format", "flac"),
                ("maxBitRate", "320"),
            ],
            BTreeMap::from([("range".into(), "bytes=10-99".into())]),
        ))
        .unwrap();
    assert_eq!(resp.status, 206);
    assert_eq!(resp.headers["content-type"], "audio/flac");
    assert_eq!(resp.headers["content-range"], "bytes 10-99/1000");
    assert_eq!(resp.headers["content-length"], "90");
    assert_eq!(resp.headers["x-tma-stream-id"], "st-1");
    assert_eq!(body_bytes(&resp), b"DATA");

    let reqs = plugin.media_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].version, CAPABILITY_DTO_VERSION);
    assert_eq!(reqs[0].media_id, "track-1");
    assert_eq!(reqs[0].codec.as_deref(), Some("flac"));
    assert_eq!(reqs[0].bitrate_kbps, Some(320));
    assert_eq!(
        reqs[0].range,
        Some(MediaByteRange {
            start: 10,
            end: Some(99)
        })
    );
}

/// `stream`：宿主 ok=false + status 404 → Subsonic error 70。
#[test]
fn stream_media_failure_maps_to_error_70() {
    let plugin = load(
        CapabilityStub::authenticated("u-1", "alice", false).with_media(
            MediaMatch::media_id("missing"),
            media_err(404, "not_found", "曲目不存在"),
        ),
    );

    let resp = plugin
        .call_http(get(
            "/rest/stream.view",
            &[("v", SUBSONIC_VERSION), ("id", "missing")],
        ))
        .unwrap();
    assert_xml_failed(&resp, 70);
    assert!(body_text(&resp).contains("曲目不存在"));
}

/// `getCoverArt`：裸 id 补 `cover:` 前缀，已带 `cover:`/`track:`/`artist:`
/// 前缀的 media_id 原样透传；content-type 透传宿主响应。
#[test]
fn cover_art_prefixes_media_id_and_passes_content_type() {
    let plugin = load(
        CapabilityStub::authenticated("u-1", "alice", false).with_media(
            MediaMatch::default(),
            media_ok(200, "image/jpeg", Some(base64_encode(b"IMG"))),
        ),
    );

    let resp = plugin
        .call_http(get(
            "/rest/getCoverArt.view",
            &[("v", SUBSONIC_VERSION), ("id", "abc")],
        ))
        .unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(resp.headers["content-type"], "image/jpeg");

    for id in ["cover:x", "track:9", "artist:7"] {
        plugin
            .call_http(get(
                "/rest/getCoverArt.view",
                &[("v", SUBSONIC_VERSION), ("id", id)],
            ))
            .unwrap();
    }

    let ids: Vec<String> = plugin
        .media_requests()
        .into_iter()
        .map(|req| req.media_id)
        .collect();
    assert_eq!(ids, ["cover:abc", "cover:x", "track:9", "artist:7"]);
}

/// `getUser`：登录后的身份回显——分发前的身份检查 + 端点内再取
/// username/is_admin，一次请求共两次 `tma_identity_read`；角色映射为
/// 只读适配器档位（admin/settings 随宿主 is_admin，无写角色）。
#[test]
fn get_user_echoes_identity_and_readonly_roles() {
    let plugin = load(CapabilityStub::authenticated("u-1", "alice", true));

    let resp = plugin
        .call_http(get(
            "/rest/getUser.view",
            &[("v", SUBSONIC_VERSION), ("username", "alice")],
        ))
        .unwrap();
    let body = body_text(&resp);
    assert!(body.contains("status=\"ok\""), "{body}");
    assert!(
        body.contains("<user username=\"alice\" adminRole=\"true\" settingsRole=\"true\""),
        "{body}"
    );
    assert!(body.contains("uploadRole=\"false\""), "{body}");
    assert!(body.contains("streamRole=\"true\""), "{body}");

    assert_eq!(
        plugin.identity_requests().len(),
        2,
        "分发与端点实现各查一次身份"
    );
    assert!(plugin.catalog_requests().is_empty() && plugin.media_requests().is_empty());
}

/// `getArtist` = 两次 catalog 调用：artist by id → album by parent_id。
#[test]
fn get_artist_chains_detail_then_albums() {
    let mut album = catalog_item("al-9", "album", "The Downward Spiral");
    album.artist = Some("Nine Inch Nails".into());
    album.year = Some(1994);
    let plugin = load(
        CapabilityStub::authenticated("u-1", "alice", false)
            .with_catalog(
                CatalogMatch::kind("artist").and_id("ar-9"),
                catalog_ok(vec![catalog_item("ar-9", "artist", "Nine Inch Nails")]),
            )
            .with_catalog(
                CatalogMatch::kind("album").and_parent_id("ar-9"),
                catalog_ok(vec![album]),
            ),
    );

    let resp = plugin
        .call_http(get(
            "/rest/getArtist.view",
            &[("v", SUBSONIC_VERSION), ("id", "ar-9")],
        ))
        .unwrap();
    let body = body_text(&resp);
    assert!(
        body.contains("<artist id=\"ar-9\" name=\"Nine Inch Nails\" albumCount=\"1\">"),
        "{body}"
    );
    assert!(body.contains("<album id=\"al-9\""), "{body}");

    let reqs = plugin.catalog_requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].kind.as_deref(), Some("artist"));
    assert_eq!(reqs[0].id.as_deref(), Some("ar-9"));
    assert_eq!(reqs[0].limit, 1);
    assert_eq!(reqs[1].kind.as_deref(), Some("album"));
    assert_eq!(reqs[1].parent_id.as_deref(), Some("ar-9"));
    assert_eq!(reqs[1].limit, 500);
}

/// `getArtist` 跨页：第一页 500 张（页大小）带 next_cursor，第二页补齐；
/// 游标原样透传，albumCount 按完整列表计（XML 与 f=json 都验）。
#[test]
fn get_artist_paginates_albums_with_next_cursor() {
    let page_one: Vec<_> = (0..500)
        .map(|index| {
            catalog_item(
                &format!("al-{index:04}"),
                "album",
                &format!("Album {index}"),
            )
        })
        .collect();
    let page_two = vec![
        catalog_item("al-0500", "album", "Album 500"),
        catalog_item("al-0501", "album", "Album 501"),
    ];
    let mut page_one_response = catalog_ok(page_one);
    page_one_response.next_cursor = Some("album:ar-big:500".into());
    let plugin = load(
        CapabilityStub::authenticated("u-1", "alice", false)
            .with_catalog(
                CatalogMatch::kind("artist").and_id("ar-big"),
                catalog_ok(vec![catalog_item("ar-big", "artist", "Prolific")]),
            )
            .with_catalog(
                CatalogMatch::kind("album")
                    .and_parent_id("ar-big")
                    .and_cursor("album:ar-big:500"),
                catalog_ok(page_two),
            )
            .with_catalog(
                CatalogMatch::kind("album").and_parent_id("ar-big"),
                page_one_response,
            ),
    );

    let resp = plugin
        .call_http(get(
            "/rest/getArtist.view",
            &[("v", SUBSONIC_VERSION), ("id", "ar-big")],
        ))
        .unwrap();
    let body = body_text(&resp);
    assert!(
        body.contains("<artist id=\"ar-big\" name=\"Prolific\" albumCount=\"502\">"),
        "{body}"
    );
    assert!(body.contains("<album id=\"al-0000\""), "首页专辑保留");
    assert!(body.contains("<album id=\"al-0501\""), "续页专辑补齐");

    let reqs = plugin.catalog_requests();
    assert_eq!(reqs.len(), 3, "artist by id + 两页 albums");
    assert_eq!(reqs[0].kind.as_deref(), Some("artist"));
    assert_eq!(reqs[1].kind.as_deref(), Some("album"));
    assert!(reqs[1].cursor.is_none(), "首页不带 cursor");
    assert_eq!(reqs[1].limit, 500);
    assert_eq!(reqs[2].kind.as_deref(), Some("album"));
    assert_eq!(
        reqs[2].cursor.as_deref(),
        Some("album:ar-big:500"),
        "next_cursor 原样透传"
    );
    assert_eq!(reqs[2].limit, 500);

    let resp = plugin
        .call_http(get(
            "/rest/getArtist.view",
            &[("v", SUBSONIC_VERSION), ("id", "ar-big"), ("f", "json")],
        ))
        .unwrap();
    let envelope = body_json(&resp);
    let artist = &envelope["subsonic-response"]["artist"];
    assert_eq!(artist["albumCount"].as_u64(), Some(502));
    assert_eq!(
        artist["album"].as_array().map(Vec::len),
        Some(502),
        "album 数组应收齐全两页专辑"
    );
    assert_eq!(artist["album"][0]["id"], "al-0000");
    assert_eq!(artist["album"][501]["id"], "al-0501");
}

/// `getAlbumList`/`getAlbumList2`：size→limit、offset→cursor，XML 封套键
/// 随端点区分；`type` 接受但不改变宿主排序；过滤类参数明示拒绝且不发起
/// 目录调用。
#[test]
fn album_lists_map_size_offset_and_reject_filters() {
    let mut album = catalog_item("al-1", "album", "Album One");
    album.year = Some(1973);
    let plugin = load(
        CapabilityStub::authenticated("u-1", "alice", false)
            .with_catalog(CatalogMatch::kind("album"), catalog_ok(vec![album])),
    );

    let resp = plugin
        .call_http(get(
            "/rest/getAlbumList.view",
            &[
                ("v", SUBSONIC_VERSION),
                ("type", "newest"),
                ("size", "7"),
                ("offset", "3"),
            ],
        ))
        .unwrap();
    let body = body_text(&resp);
    assert!(body.contains("<albumList><album id=\"al-1\""), "{body}");

    let resp = plugin
        .call_http(get(
            "/rest/getAlbumList2.view",
            &[("v", SUBSONIC_VERSION), ("type", "alphabeticalByName")],
        ))
        .unwrap();
    assert!(body_text(&resp).contains("<albumList2>"), "{resp:?}");

    let reqs = plugin.catalog_requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].kind.as_deref(), Some("album"));
    assert_eq!(reqs[0].limit, 7);
    assert_eq!(reqs[0].cursor.as_deref(), Some("3"));
    assert!(reqs[1].cursor.is_none(), "offset=0 不出 cursor");

    let resp = plugin
        .call_http(get(
            "/rest/getAlbumList.view",
            &[("v", SUBSONIC_VERSION), ("genre", "Rock")],
        ))
        .unwrap();
    assert_xml_failed(&resp, 0);
    assert!(body_text(&resp).contains("genre"));
    assert_eq!(
        plugin.catalog_requests().len(),
        2,
        "过滤拒绝发生在目录调用之前"
    );
}

/// `getCoverArt` 带 `size`：缩放是可选提示，宿主不支持时忽略并按 `id`
/// 返回原图——字节与 Content-Type 与不带 `size` 时完全一致，不因 `size`
/// 让整个请求失败（主流客户端取封面都会带 size，如 `size=300`）。
#[test]
fn cover_art_ignores_size_and_returns_original_image() {
    let plugin = load(
        CapabilityStub::authenticated("u-1", "alice", false).with_media(
            MediaMatch::default(),
            media_ok(200, "image/jpeg", Some(base64_encode(b"IMG"))),
        ),
    );

    let plain = plugin
        .call_http(get(
            "/rest/getCoverArt.view",
            &[("v", SUBSONIC_VERSION), ("id", "abc")],
        ))
        .unwrap();
    let sized = plugin
        .call_http(get(
            "/rest/getCoverArt.view",
            &[("v", SUBSONIC_VERSION), ("id", "abc"), ("size", "300")],
        ))
        .unwrap();
    assert_eq!(sized.status, 200);
    assert_eq!(sized.headers["content-type"], "image/jpeg");
    assert_eq!(body_bytes(&sized), b"IMG");
    assert_eq!(body_bytes(&sized), body_bytes(&plain));
    assert_eq!(sized.headers["content-type"], plain.headers["content-type"]);

    let reqs = plugin.media_requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].media_id, "cover:abc");
    assert_eq!(
        reqs[1].media_id, "cover:abc",
        "size 不影响解析出的 media_id"
    );
    assert_eq!(reqs[1].codec, None);
    assert_eq!(reqs[1].bitrate_kbps, None);
    assert_eq!(reqs[1].range, None);
    assert_eq!(plugin.identity_requests().len(), 2);
}

/// `getCoverArt` 保留的边界：缺 `id` → error 10 且不发起媒体调用；
/// 未认证 → error 50 且不发起媒体调用（`size` 是否携带不改变这一点）。
#[test]
fn cover_art_keeps_missing_id_and_auth_checks() {
    let plugin = load(
        CapabilityStub::authenticated("u-1", "alice", false).with_media(
            MediaMatch::default(),
            media_ok(200, "image/jpeg", Some(base64_encode(b"IMG"))),
        ),
    );
    let resp = plugin
        .call_http(get(
            "/rest/getCoverArt.view",
            &[("v", SUBSONIC_VERSION), ("size", "300")],
        ))
        .unwrap();
    assert_xml_failed(&resp, 10);
    assert!(body_text(&resp).contains("id"));
    assert!(plugin.media_requests().is_empty(), "缺 id 不发起媒体调用");

    let plugin = load(
        CapabilityStub::new().with_identity(identity_err("unauthenticated", "匿名调用无身份")),
    );
    let resp = plugin
        .call_http(get(
            "/rest/getCoverArt.view",
            &[("v", SUBSONIC_VERSION), ("id", "abc"), ("size", "300")],
        ))
        .unwrap();
    assert_xml_failed(&resp, 50);
    assert!(plugin.media_requests().is_empty(), "未认证不碰媒体");
}

/// 构造「包内清单缺 `media.stream` 权限」的 `VerifiedPlugin`（构建出的
/// wasm + 裁剪后的清单手工组装，不经打包/验签——签名包结构保证两份清单
/// 必然一致，构造不出这样的包），验签后加载段按 `tma_manifest` 导出与
/// 包内清单的一致性检查拒绝安装。
///
/// 「清单缺权限但 wasm 照常调用」的形态（manifest.json 改后重建 wasm）
/// 由 testkit 逐次权限门在调用期拦截（拒绝应答与校验顺序由 testkit 内置
/// 契约夹具回放覆盖）；本用例验证篡改路径在加载期即被拦下。
#[test]
fn manifest_dropping_capability_is_rejected_at_load() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let wasm = std::fs::read(testkit::ensure_wasm_built(dir)).expect("读 wasm 产物失败");
    let mut manifest: Value = serde_json::from_str(include_str!("../manifest.json"))
        .expect("manifest.json 应为合法 JSON");
    manifest["permissions"]
        .as_array_mut()
        .expect("permissions 应为数组")
        .retain(|entry| entry["capability"]["name"].as_str() != Some("media.stream"));
    let manifest: testkit::PluginManifest =
        serde_json::from_value(manifest).expect("裁剪后的清单应仍合法");
    let verified = testkit::VerifiedPlugin {
        manifest_bytes: serde_json::to_vec(&manifest).unwrap(),
        manifest,
        wasm,
        icon: None,
    };

    let result = testkit::HostSim::new()
        .capabilities(CapabilityStub::authenticated("u-1", "alice", false))
        .load_verified(&verified);
    let err = match result {
        Err(err) => err,
        Ok(_) => panic!("应被清单一致性拒绝"),
    };
    assert!(
        err.message.contains("导出与包内清单不一致"),
        "应被清单一致性拒绝（而非探测调用失败或非法清单 JSON 分支）: {err:?}"
    );
}
