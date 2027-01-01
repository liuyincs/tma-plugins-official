//! Last.fm 简介文本清洗：去掉 HTML 标签并解码常见实体（双 target 编译，宿主可单测）。
//!
//! 简介来自 Last.fm 的 `bio.summary` / `wiki.summary`，内容是 HTML；清洗结果
//! 会写进宿主的 `Bio.text`，宿主可能按 HTML 渲染，所以输出不能残留 HTML 标签。

/// 清洗最多轮数：正常简介 1–2 轮稳定，只有深层嵌套实体才多跑几轮。
/// 上限把单个简介的处理成本锁在线性（每轮 O(输入长度)）；最后一轮仍以
/// 剥标签收尾，所以即使到达上限，残留的也只是未解码的实体文本，不会是
/// HTML 标签。
const MAX_PASSES: usize = 16;

/// 去掉 HTML 标签并解码常见实体，重复到结果稳定。
///
/// 每轮依次「剥当前标签 → 解码实体 → 剥解码出的标签」：
/// - 先剥原始标签，标签属性里的 `&quot;`/`&gt;` 不会被当成引号边界，属性文本
///   不会漏成正文；
/// - 解码后新露出的标签（单层编码 `&lt;img src=x onerror=alert(1)&gt;`、
///   双重编码 `&amp;lt;b&amp;gt;x&amp;lt;/b&amp;gt;`、多层嵌套）在同一轮
///   就被剥掉，不会把标签还原进输出（宿主按 HTML 渲染即成存储型 XSS）；
/// - 剥标签拼接出的新实体在下一轮继续解码，直到结果不再变化。
///
/// 每轮都只缩短字符串（`strip_tags` 取子序列，实体替换为更短文本），
/// 所以通常很快稳定；空白折叠在最后做一次，与旧行为一致。
pub fn strip_html(html: &str) -> String {
    let mut text = html.to_string();
    for _ in 0..MAX_PASSES {
        let next = strip_tags(&decode_html_entities(&strip_tags(&text)));
        if next == text {
            text = next;
            break;
        }
        text = next;
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 去掉 HTML 标签，保留不是标签的尖括号文本（如 `1 < 2`、`<3`）。
///
/// 单次扫描识别引号内的 `>`（`<a title="A > B">`），避免属性文本被当正文
/// 漏出来；未闭合的标签丢弃剩余文本（与旧行为一致）。删除标签后相邻文本
/// 可能拼出新标签（如 `<<b>img ...>` 删掉 `<b>` 后拼出 `<img ...>`），
/// 所以反复剥到不动点；超过 `MAX_PASSES` 仍不收敛则返回空串安全丢弃，
/// 绝不把可能含标签的中间结果交出去。每轮只缩短字符串，必然终止。
fn strip_tags(s: &str) -> String {
    let mut current = s.to_string();
    for _ in 0..MAX_PASSES {
        let next = strip_tags_once(&current);
        if next == current {
            return current;
        }
        current = next;
    }
    String::new()
}

/// 剥一轮标签（不做拼接后的再检查，由 [`strip_tags`] 循环到不动点）。
fn strip_tags_once(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('<') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        if !starts_tag(after) {
            out.push('<');
            rest = after;
            continue;
        }
        match tag_end(after) {
            Some(end) => rest = &after[end + 1..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// `<` 后紧跟这些字符才按标签起点处理：字母、`/`、`!`、`?`。
/// 其余（空格、数字等）是普通文本尖括号（HTML 解析器同样不把它们当标签）。
fn starts_tag(after_lt: &str) -> bool {
    match after_lt.chars().next() {
        Some(c) => c.is_ascii_alphabetic() || matches!(c, '/' | '!' | '?'),
        None => false,
    }
}

/// 在标签起点之后找结束的 `>`（跳过属性值引号内的 `>`），返回其字节下标。
fn tag_end(s: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    let mut last_significant: Option<char> = None;
    for (idx, c) in s.char_indices() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None => {
                if c == '>' {
                    return Some(idx);
                }
                if (c == '"' || c == '\'') && last_significant == Some('=') {
                    quote = Some(c);
                }
            }
        }
        if !c.is_whitespace() {
            last_significant = Some(c);
        }
    }
    None
}

/// 解码常见 HTML 实体（单轮；多层编码由 [`strip_html`] 的循环收敛）。
///
/// `&amp;` 放在最后替换，保证每轮只解开一层编码：否则 `&amp;quot;` 会在
/// 同一轮里先还原出 `&quot;` 再被当成属性引号，破坏标签边界、泄露属性文本。
fn decode_html_entities(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 正常链接 + 普通实体：输出与旧行为一致。
    #[test]
    fn keeps_link_text_and_plain_entities() {
        assert_eq!(
            strip_html("Hello <a href=\"https://www.last.fm/music/X\">world</a> &amp; friends"),
            "Hello world & friends"
        );
        assert_eq!(
            strip_html("Tom &amp; Jerry &quot;quoted&quot;"),
            "Tom & Jerry \"quoted\""
        );
        assert_eq!(strip_html("&#39;x&#39; &apos;y&apos;"), "'x' 'y'");
        // 裸 `&` 不是实体，原样保留；空白折叠同旧行为。
        assert_eq!(strip_html("  R&B   <b>live</b>  "), "R&B live");
    }

    /// 实体编码的标签：解码后必须剥掉，不能还原成 HTML。
    #[test]
    fn strips_entity_encoded_tags() {
        assert_eq!(strip_html("&lt;img src=x onerror=alert(1)&gt;"), "");
        assert_eq!(
            strip_html("Artist &lt;script&gt;alert(1)&lt;/script&gt; bio"),
            "Artist alert(1) bio"
        );
        assert_eq!(strip_html("&lt;b&gt;x&lt;/b&gt;"), "x");
    }

    /// 双重/多重编码的标签：循环解码直到稳定，标签同样剥掉。
    #[test]
    fn strips_double_and_deeply_encoded_tags() {
        assert_eq!(strip_html("&amp;lt;b&amp;gt;x&amp;lt;/b&amp;gt;"), "x");
        assert_eq!(strip_html("&amp;lt;img src=x onerror=alert(1)&amp;gt;"), "");
        assert_eq!(
            strip_html("&amp;amp;lt;i&amp;amp;gt;y&amp;amp;lt;/i&amp;amp;gt;"),
            "y"
        );
    }

    /// 输出不含任何 HTML 标签起点（`<` 后跟字母、`/`、`!`、`?`）。
    fn has_tag_start(s: &str) -> bool {
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c == '<'
                && let Some(next) = chars.clone().next()
                && (next.is_ascii_alphabetic() || matches!(next, '/' | '!' | '?'))
            {
                return true;
            }
        }
        false
    }

    /// 输出不含任何 HTML 标签文本。
    #[test]
    fn output_never_contains_tag_text() {
        for input in [
            "&lt;img src=x onerror=alert(1)&gt;",
            "&amp;lt;b&amp;gt;x&amp;lt;/b&amp;gt;",
            "A &lt;svg onload=alert(1)&gt; B",
            "&amp;amp;lt;script&amp;amp;gt;x&amp;amp;lt;/script&amp;amp;gt;",
        ] {
            let out = strip_html(input);
            assert!(!has_tag_start(&out), "{input} -> {out}");
        }
    }

    /// 嵌套编码的标签在上限内逐层解码剥净，超过上限只留实体文本（无原样标签）。
    #[test]
    fn strips_tags_at_any_encoding_depth() {
        let mut img = "&lt;img src=x onerror=alert(1)&gt;".to_string();
        let mut bold = "&lt;b&gt;x&lt;/b&gt;".to_string();
        for depth in 0..=12 {
            let out = strip_html(&img);
            assert_eq!(out, "", "img 编码层数 {depth}: {img}");
            assert!(!has_tag_start(&out), "img 编码层数 {depth}: {out}");
            assert_eq!(strip_html(&bold), "x", "bold 编码层数 {depth}: {bold}");
            img = img.replace('&', "&amp;");
            bold = bold.replace('&', "&amp;");
        }
        // 超过轮数上限也只能留下实体文本，绝不能留下原样标签。
        let mut deep = "&lt;img src=x onerror=alert(1)&gt;".to_string();
        for _ in 0..40 {
            deep = deep.replace('&', "&amp;");
        }
        assert!(!has_tag_start(&strip_html(&deep)));
    }

    /// 普通文本里的（编码）尖括号不是标签，不能被当标签截断。
    #[test]
    fn keeps_plain_angle_brackets() {
        assert_eq!(
            strip_html("Released &lt; 100 copies in 1999"),
            "Released < 100 copies in 1999"
        );
        assert_eq!(strip_html("A &lt; B &gt; C"), "A < B > C");
        assert_eq!(strip_html("&lt;3"), "<3");
        assert_eq!(strip_html("1 < 2 > 0"), "1 < 2 > 0");
    }

    /// 标签属性里的引号与 `>`（含实体编码）不能破坏标签边界、泄露属性文本。
    #[test]
    fn tag_attributes_with_quotes_and_entities_do_not_leak() {
        assert_eq!(
            strip_html("<a title=\"A &gt; B\" href=\"x\">Artist</a>"),
            "Artist"
        );
        assert_eq!(strip_html("<a title=\"A > B\">Artist</a>"), "Artist");
        assert_eq!(strip_html("<a title='A > B'>Artist</a>"), "Artist");
        assert_eq!(strip_html("<a title=A>Artist</a>"), "Artist");
        // 属性值里的实体引号/实体大于号不能提前结束标签。
        assert_eq!(
            strip_html("<a title=\"A &quot; &gt; B\" href=\"x\">Artist</a>"),
            "Artist"
        );
        assert_eq!(
            strip_html("<a title='A &apos; &gt; B' href='x'>Artist</a>"),
            "Artist"
        );
        assert_eq!(
            strip_html("<a title=\"A &#39; &gt; B\" href=\"x\">Artist</a>"),
            "Artist"
        );
        // 整个标签（含属性里的实体引号）再编码一层，仍不能泄露属性文本。
        assert_eq!(
            strip_html(
                "&lt;a title=&quot;A &amp;quot; &amp;gt; B&quot; href=&quot;x&quot;&gt;Artist&lt;/a&gt;"
            ),
            "Artist"
        );
    }

    /// 删标签后拼接出的新标签（`<<b>img ...>` → `<img ...>`）也要剥净。
    #[test]
    fn strips_tags_exposed_by_tag_removal() {
        assert_eq!(strip_html("<<b>img src=x onerror=alert(1)>"), "");
        // 恰好用满轮数上限的拼接路径：15 层 `&amp;` 包裹 `<<b>img ...>`，
        // 第 16 轮才解码出拼接标签，必须靠 strip_tags 的不动点收尾剥净。
        let mut payload = "&lt;&lt;b&gt;img src=x onerror=alert(1)&gt;".to_string();
        for _ in 0..15 {
            payload = payload.replace('&', "&amp;");
        }
        assert_eq!(strip_html(&payload), "");
        // 再多一层就到上限，只剩实体文本，绝不能留下原样标签。
        let payload16 = payload.replace('&', "&amp;");
        assert!(!has_tag_start(&strip_html(&payload16)));
    }

    /// 解码后只有未闭合的标签起点：丢弃残缺标签，不留下 `<img`。
    #[test]
    fn drops_unclosed_tag_prefix() {
        assert_eq!(strip_html("hello &lt;img src=x"), "hello");
        assert_eq!(strip_html("hello <img src=x"), "hello");
    }
}
