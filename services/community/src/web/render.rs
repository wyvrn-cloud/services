//! Posts' Markdown as HTML for the web, as announcement channels render theirs:
//! HTML written into a post is shown as text, never run. Beyond that, a link goes
//! only to `http(s):` or `mailto:` and is marked as the poster's (`nofollow ugc`),
//! and a picture from elsewhere is a link to it, never fetched by the page.

use pulldown_cmark::{html, CowStr, Event, LinkType, Options, Parser, Tag, TagEnd};

/// `text` with `&`, `<`, `>`, `"` and `'` written as entities.
pub fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            c => escaped.push(c),
        }
    }
    escaped
}

/// Whether a link may be followed from a page: the web, or mail.
fn followable(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
}

/// The web addresses written bare in `text` (not in Markdown's own link syntax),
/// each with where it starts and ends, as GitHub's Markdown links them: `http://`
/// or `https://` up to a space or `<`, less what ends a sentence after it (and a
/// closing bracket that opened before it).
pub fn bare_links(text: &str) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find("http").map(|at| from + at) {
        let rest = &text[at..];
        let scheme = if rest.starts_with("https://") { 8 } else if rest.starts_with("http://") { 7 } else { 0 };
        // Only at the start of a word.
        let starts_word = at == 0 || !text[..at].chars().next_back().is_some_and(|c| c.is_alphanumeric());
        if scheme == 0 || !starts_word {
            from = at + 4;
            continue;
        }
        let mut end = at + rest.find(|c: char| c.is_whitespace() || c == '<').unwrap_or(rest.len());
        loop {
            let candidate = &text[at..end];
            let last = candidate.chars().next_back();
            let unbalanced = last == Some(')') && candidate.matches(')').count() > candidate.matches('(').count();
            if matches!(last, Some('.' | ',' | ':' | ';' | '!' | '?' | '"' | '\'' | '*' | '_' | '~')) || unbalanced {
                end -= last.map_or(1, char::len_utf8);
            } else {
                break;
            }
        }
        if end > at + scheme {
            found.push((at, end));
        }
        from = end.max(at + scheme);
    }
    found
}

/// Text of a post, an address written bare in it made a link (outside a link).
fn push_text<'a>(events: &mut Vec<Event<'a>>, said: &str, in_link: usize) {
    if said.is_empty() {
        return;
    }
    if in_link > 0 || !said.contains("http") {
        events.push(Event::Text(CowStr::from(said.to_string())));
        return;
    }
    let mut at = 0;
    for (start, end) in bare_links(said) {
        if start > at {
            events.push(Event::Text(CowStr::from(said[at..start].to_string())));
        }
        let address = &said[start..end];
        events.push(Event::Html(CowStr::from(format!("<a href=\"{}\" rel=\"nofollow ugc noopener noreferrer\">{}</a>", escape(address), escape(address)))));
        at = end;
    }
    if at < said.len() {
        events.push(Event::Text(CowStr::from(said[at..].to_string())));
    }
}

pub use wyvrn_service::timestamps::{html as time_html, parse as timestamp};

/// A post's Markdown, as HTML that runs nothing and fetches nothing.
pub fn markdown(text: &str) -> String {
    markdown_with(text, &|_, _| None)
}

/// [`markdown`], except that a picture `shown` gives an address for (from its own
/// address and its words) is drawn there, small, as a custom emoji is.
pub fn markdown_with(text: &str, shown: &dyn Fn(&str, &str) -> Option<String>) -> String {
    let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    let mut events = Vec::new();
    // Inside a picture, its words are gathered for the link that stands for it.
    let mut picture: Option<(String, String)> = None;
    let mut dropped_links = 0usize;
    // Inside a link (or code), an address written bare stays as it is.
    let mut in_link = 0usize;
    let mut in_code = 0usize;
    // Text the parser hands over in pieces (it stops at `_` and `*`, which might
    // have been emphasis) is joined again, so that an address in it is whole.
    let mut joined: Vec<Event> = Vec::new();
    for event in Parser::new_ext(text, options) {
        match (joined.last_mut(), event) {
            (Some(Event::Text(before)), Event::Text(more)) => *before = CowStr::from(format!("{before}{more}")),
            (_, event) => joined.push(event),
        }
    }
    for event in joined {
        if let Some((_, words)) = picture.as_mut() {
            match event {
                Event::End(TagEnd::Image) => {
                    let (address, words) = picture.take().unwrap_or_default();
                    if let Some(source) = shown(&address, &words) {
                        let name = words.trim().trim_matches(':');
                        let name = if name.is_empty() { "emoji".to_string() } else { format!(":{name}:") };
                        events.push(Event::Html(CowStr::from(format!("<img class=\"emoji\" src=\"{}\" alt=\"{}\" title=\"{}\" loading=\"lazy\">", escape(&source), escape(&name), escape(&name)))));
                        continue;
                    }
                    let words = if words.trim().is_empty() { "picture".to_string() } else { words };
                    if followable(&address) {
                        events.push(Event::Html(CowStr::from(format!("<a href=\"{}\" rel=\"nofollow ugc noopener noreferrer\">{}</a>", escape(&address), escape(&words)))));
                    } else {
                        events.push(Event::Text(CowStr::from(words)));
                    }
                }
                Event::Text(said) | Event::Code(said) => words.push_str(&said),
                _ => {}
            }
            continue;
        }
        match event {
            // What a poster wrote as HTML is shown as they wrote it.
            Event::Html(raw) | Event::InlineHtml(raw) => events.push(Event::Text(raw)),
            Event::Start(Tag::Image { dest_url, .. }) => picture = Some((dest_url.to_string(), String::new())),
            Event::Start(Tag::CodeBlock(kind)) => {
                in_code += 1;
                events.push(Event::Start(Tag::CodeBlock(kind)));
            }
            Event::End(TagEnd::CodeBlock) => {
                in_code = in_code.saturating_sub(1);
                events.push(Event::End(TagEnd::CodeBlock));
            }
            // A time (`<t:1767225600:F>`, as the app and Discord write one): in
            // UTC until web.js shows it in the reader's own zone.
            Event::Text(said) if in_code == 0 && said.contains("<t:") => {
                for piece in wyvrn_service::timestamps::pieces(&said) {
                    match piece {
                        wyvrn_service::timestamps::Piece::Text(words) => push_text(&mut events, words, in_link),
                        wyvrn_service::timestamps::Piece::Time(seconds, style) => events.push(Event::Html(CowStr::from(time_html(seconds, style)))),
                    }
                }
            }
            Event::Text(said) if in_code == 0 => push_text(&mut events, &said, in_link),
            Event::Start(Tag::Link { link_type, dest_url, .. }) => {
                in_link += 1;
                let address = match link_type {
                    LinkType::Email => format!("mailto:{dest_url}"),
                    _ => dest_url.to_string(),
                };
                if followable(&address) {
                    events.push(Event::Html(CowStr::from(format!("<a href=\"{}\" rel=\"nofollow ugc noopener noreferrer\">", escape(&address)))));
                } else {
                    dropped_links += 1;
                }
            }
            Event::End(TagEnd::Link) => {
                in_link = in_link.saturating_sub(1);
                if dropped_links > 0 {
                    dropped_links -= 1;
                } else {
                    events.push(Event::Html(CowStr::from("</a>")));
                }
            }
            other => events.push(other),
        }
    }
    let mut rendered = String::new();
    html::push_html(&mut rendered, events.into_iter());
    rendered
}

/// A custom emoji's shortcode: 2 to 32 letters, digits and `_` (stickers/1.0's,
/// and Discord's names).
fn shortcode(name: &str) -> bool {
    (2..=32).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Where in `said` (text of a post, outside code and links) a custom emoji is
/// named rather than drawn: Discord's `<:name:id>` (`<a:name:id>` animated), and
/// `:name:` where `known` has a picture for it. Each with what it becomes: the
/// emoji as stickers/1.0 writes one, `![name](picture)`, where `known` (by name,
/// and by Discord id) has one, else `:name:`.
fn named_emoji(said: &str, known: &dyn Fn(&str, Option<&str>) -> Option<String>) -> Vec<(usize, usize, String)> {
    let bytes = said.as_bytes();
    let mut found = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'<' {
            let rest = &said[at + 1..];
            if let Some(inner) = rest.strip_prefix("a:").or_else(|| rest.strip_prefix(':')) {
                if let Some((name, id)) = inner.split_once('>').and_then(|(body, _)| body.split_once(':')) {
                    if shortcode(name) && !id.is_empty() && id.len() <= 64 && !id.contains(|c: char| c.is_whitespace() || c == ':' || c == '<') {
                        let end = at + 1 + (rest.len() - inner.len()) + name.len() + 1 + id.len() + 1;
                        let shown = match known(name, Some(id)) {
                            Some(picture) => format!("![{name}]({picture})"),
                            None => format!(":{name}:"),
                        };
                        found.push((at, end, shown));
                        at = end;
                        continue;
                    }
                }
            }
        } else if bytes[at] == b':' && !said[..at].chars().next_back().is_some_and(char::is_alphanumeric) {
            if let Some(name) = said[at + 1..].split(':').next().filter(|name| shortcode(name) && at + 1 + name.len() < said.len()) {
                let end = at + 1 + name.len() + 1;
                if !said[end..].chars().next().is_some_and(char::is_alphanumeric) {
                    if let Some(picture) = known(name, None) {
                        found.push((at, end, format!("![{name}]({picture})")));
                        at = end;
                        continue;
                    }
                }
            }
        }
        at += 1;
    }
    found
}

/// `text` with the custom emoji named in it (above) written as stickers/1.0
/// writes them, so that they are drawn: a post from Discord, or bridged from it,
/// where the Storm has the emoji in its packs. Code, links and pictures are left
/// as they are.
pub fn with_named_emoji(text: &str, known: &dyn Fn(&str, Option<&str>) -> Option<String>) -> String {
    if !text.contains(':') {
        return text.to_string();
    }
    let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut inside = 0usize;
    // A run of text, as the parser hands it over in pieces (it stops at `<`, `_`, ...).
    let mut run: Option<std::ops::Range<usize>> = None;
    let flush = |run: &mut Option<std::ops::Range<usize>>, out: &mut String, copied: &mut usize| {
        if let Some(range) = run.take() {
            for (start, end, shown) in named_emoji(&text[range.clone()], known) {
                out.push_str(&text[*copied..range.start + start]);
                out.push_str(&shown);
                *copied = range.start + end;
            }
        }
    };
    for (event, range) in Parser::new_ext(text, options).into_offset_iter() {
        match event {
            Event::Text(_) if inside == 0 => {
                match run.as_mut() {
                    Some(open) if open.end == range.start => open.end = range.end,
                    _ => {
                        flush(&mut run, &mut out, &mut copied);
                        run = Some(range);
                    }
                }
                continue;
            }
            Event::Start(Tag::Link { .. } | Tag::Image { .. } | Tag::CodeBlock(_)) => inside += 1,
            Event::End(TagEnd::Link | TagEnd::Image | TagEnd::CodeBlock) => inside = inside.saturating_sub(1),
            _ => {}
        }
        flush(&mut run, &mut out, &mut copied);
    }
    flush(&mut run, &mut out, &mut copied);
    out.push_str(&text[copied..]);
    out
}

/// The most emoji a post can be made of and still be drawn large, as the app has it.
pub const GIANT_EMOJI_LIMIT: usize = 25;

/// How many emoji a post is, if it is nothing else: emoji and custom emoji (a
/// picture `custom` says is one), with only space between them, and no more than
/// [`GIANT_EMOJI_LIMIT`]; `0` for anything else. As the app's emojiOnly.ts.
pub fn emoji_only_count(text: &str, custom: &dyn Fn(&str) -> bool) -> usize {
    let mut count = 0;
    let mut inside: Option<String> = None;
    for event in Parser::new(text) {
        match event {
            Event::Start(Tag::Image { dest_url, .. }) => inside = Some(dest_url.to_string()),
            Event::End(TagEnd::Image) => match inside.take() {
                Some(address) if custom(&address) => count += 1,
                _ => return 0,
            },
            Event::Start(Tag::Paragraph) | Event::End(TagEnd::Paragraph) | Event::SoftBreak => {}
            Event::Text(_) if inside.is_some() => {}
            Event::Text(said) => match emoji_in(&said) {
                Some(n) => count += n,
                None => return 0,
            },
            _ => return 0,
        }
        if count > GIANT_EMOJI_LIMIT {
            return 0;
        }
    }
    count
}

/// How many emoji `text` is, space aside, or `None` if it is anything else. An emoji
/// with its modifiers (skin tone, the emoji form, a keycap, tags) and the emoji joined
/// to it (a family, a profession) is one; so is a flag, a pair of regional indicators.
fn emoji_in(text: &str) -> Option<usize> {
    let chars: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
    let (mut count, mut at) = (0, 0);
    let regional = |c: char| ('\u{1F1E6}'..='\u{1F1FF}').contains(&c);
    while at < chars.len() {
        let c = chars[at];
        if regional(c) {
            if !chars.get(at + 1).is_some_and(|next| regional(*next)) {
                return None;
            }
            at += 2;
        } else if matches!(c, '0'..='9' | '#' | '*') {
            // A keycap: the character, perhaps the emoji form, and the keycap mark.
            at += 1;
            if chars.get(at) == Some(&'\u{FE0F}') {
                at += 1;
            }
            if chars.get(at) != Some(&'\u{20E3}') {
                return None;
            }
            at += 1;
        } else if is_emoji(c) {
            at += 1;
        } else {
            return None;
        }
        count += 1;
        loop {
            match chars.get(at).copied() {
                Some('\u{FE0F}' | '\u{20E3}' | '\u{1F3FB}'..='\u{1F3FF}' | '\u{E0020}'..='\u{E007F}') => at += 1,
                Some('\u{200D}') if chars.get(at + 1).is_some_and(|next| is_emoji(*next)) => at += 2,
                _ => break,
            }
        }
    }
    Some(count)
}

/// Whether `c` is a character drawn as an emoji (or one that becomes one with the
/// emoji form after it).
fn is_emoji(c: char) -> bool {
    matches!(c,
        '\u{1F000}'..='\u{1FAFF}' | '\u{2600}'..='\u{27BF}' | '\u{2300}'..='\u{23FF}' | '\u{2B00}'..='\u{2BFF}' |
        '\u{2190}'..='\u{21FF}' | '\u{25A0}'..='\u{25FF}' | '\u{2934}' | '\u{2935}' | '\u{3030}' | '\u{303D}' |
        '\u{3297}' | '\u{3299}' | '\u{00A9}' | '\u{00AE}' | '\u{203C}' | '\u{2049}' | '\u{2122}' | '\u{2139}')
}

/// The size a post of `count` emoji alone is drawn at, larger the fewer there are,
/// as the app does; nothing for `0`.
pub fn giant_class(count: usize) -> &'static str {
    match count {
        0 => "",
        1..=3 => " giant-emoji few",
        4..=10 => " giant-emoji some",
        _ => " giant-emoji many",
    }
}

/// Up to `most` characters of what a post says, as plain text on one line: a
/// page's description.
pub fn excerpt(text: &str, most: usize) -> String {
    let mut plain = String::new();
    for event in Parser::new(text) {
        match event {
            Event::Text(said) | Event::Code(said) | Event::Html(said) | Event::InlineHtml(said) => plain.push_str(&said),
            Event::SoftBreak | Event::HardBreak | Event::End(_) => plain.push(' '),
            _ => {}
        }
    }
    let plain = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    if plain.chars().count() <= most {
        return plain;
    }
    let cut: String = plain.chars().take(most.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

/// A time as people read it: `1 Nov 2026, 14:05 UTC`.
pub fn when(at: i64) -> String {
    chrono::DateTime::from_timestamp(at, 0).map(|t| t.format("%-d %b %Y, %H:%M UTC").to_string()).unwrap_or_default()
}

/// A time as machines read it (`<time datetime>`, schema.org, the sitemap).
pub fn iso(at: i64) -> String {
    chrono::DateTime::from_timestamp(at, 0).map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string()).unwrap_or_default()
}

/// The size of a file, as a person reads it.
pub fn size(bytes: u64) -> String {
    match bytes {
        b if b >= 1024 * 1024 * 1024 => format!("{:.1} GB", b as f64 / (1024.0 * 1024.0 * 1024.0)),
        b if b >= 1024 * 1024 => format!("{:.1} MB", b as f64 / (1024.0 * 1024.0)),
        b if b >= 1024 => format!("{} KB", b / 1024),
        b => format!("{b} bytes"),
    }
}

/// JSON for inside a `<script type="application/ld+json">`: nothing in it can
/// end the script.
pub fn json_ld(value: &serde_json::Value) -> String {
    value.to_string().replace('<', "\\u003c").replace('>', "\\u003e").replace('&', "\\u0026")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timestamp_is_a_time_in_utc_until_the_page_shows_it_in_the_readers_zone() {
        assert_eq!(timestamp("<t:1798750800:R>"), Some((1798750800, 'R')));
        assert_eq!(timestamp("<t:1798750800>"), Some((1798750800, 'f')));
        assert_eq!(timestamp("<t:soon>"), None);
        assert_eq!(timestamp("<t:1:xy>"), None);
        let shown = markdown("Party <t:1798750800:F>! `<t:1798750800>`");
        assert!(shown.contains(r#"<time class="timestamp" datetime="2026-12-31T21:00:00Z" data-style="F">Thursday, December 31, 2026 21:00 UTC</time>"#), "{shown}");
        assert!(shown.contains("<code>&lt;t:1798750800&gt;</code>"), "{shown}");
        // Other HTML is still shown as written.
        assert!(markdown("<b>hi</b> <t:soon>").contains("&lt;b&gt;hi&lt;/b&gt; &lt;t:soon&gt;"));
    }

    #[test]
    fn html_in_a_post_is_only_ever_text() {
        let rendered = markdown("**hi** <script>alert(1)</script> <b onclick=x>there</b>");
        assert!(rendered.contains("<strong>hi</strong>"));
        assert!(!rendered.contains("<script"));
        assert!(!rendered.contains("<b "));
        assert!(rendered.contains("&lt;script&gt;"));
    }

    #[test]
    fn links_go_only_to_the_web_and_are_the_posters() {
        let rendered = markdown("[ok](https://example.com/a?b=\"c\") [bad](javascript:alert(1)) [data](data:text/html,x) <https://auto.example>");
        assert!(rendered.contains("<a href=\"https://example.com/a?b=&quot;c&quot;\" rel=\"nofollow ugc noopener noreferrer\">ok</a>"));
        assert!(!rendered.contains("javascript:"));
        assert!(!rendered.contains("data:text"));
        assert!(rendered.contains("bad"));
        assert!(rendered.contains("href=\"https://auto.example\""));
    }

    #[test]
    fn an_address_written_bare_is_a_link_but_not_in_code_or_a_link() {
        let html = markdown("see https://www.youtube.com/watch?v=CD_wOuLtjUc, then (https://example.com/a_(b)) `https://code.example` [x](https://linked.example)");
        assert!(html.contains("<a href=\"https://www.youtube.com/watch?v=CD_wOuLtjUc\" rel=\"nofollow ugc noopener noreferrer\">https://www.youtube.com/watch?v=CD_wOuLtjUc</a>,"), "{html}");
        assert!(html.contains(">https://example.com/a_(b)</a>)"), "{html}");
        assert!(html.contains("<code>https://code.example</code>"), "{html}");
        assert_eq!(html.matches("https://linked.example").count(), 1, "{html}");
        assert_eq!(bare_links("xhttps://no.example and http:// nothing"), vec![]);
        assert!(!markdown("https://a.example/<script>").contains("<script>"));
    }

    #[test]
    fn a_post_of_emoji_alone_is_counted_as_the_app_counts_it() {
        let custom = |address: &str| address.ends_with("0123456789abcdef0123456789abcdef.webp");
        let emoji = "![party](https://pack.example/0123456789abcdef0123456789abcdef.webp)";
        assert_eq!(emoji_only_count("🎉", &custom), 1);
        assert_eq!(emoji_only_count("👍🏽 ❤️ 👨‍👩‍👧 🇨🇦 #️⃣", &custom), 5);
        assert_eq!(emoji_only_count(&format!("{emoji} {emoji} 🎉"), &custom), 3);
        assert_eq!(emoji_only_count("hi 🎉", &custom), 0);
        assert_eq!(emoji_only_count("![x](https://elsewhere.example/a.png)", &custom), 0);
        assert_eq!(emoji_only_count(&"🎉".repeat(26), &custom), 0);
        assert_eq!((giant_class(1), giant_class(4), giant_class(11), giant_class(0)), (" giant-emoji few", " giant-emoji some", " giant-emoji many", ""));
    }

    #[test]
    fn a_picture_from_elsewhere_is_a_link_to_it() {
        let rendered = markdown("look ![a cat](https://cats.example/cat.png) ![x](javascript:1)");
        assert!(!rendered.contains("<img"));
        assert!(rendered.contains("<a href=\"https://cats.example/cat.png\" rel=\"nofollow ugc noopener noreferrer\">a cat</a>"));
        assert!(!rendered.contains("javascript"));
    }

    #[test]
    fn custom_emoji_named_in_text_are_written_to_be_drawn() {
        let pack = "https://storm.example/s/emoji";
        let known = |name: &str, id: Option<&str>| match (name.to_ascii_lowercase().as_str(), id) {
            (_, Some("555")) => Some(format!("{pack}/0123456789abcdef0123456789abcdef.png")),
            ("hug", _) => Some(format!("{pack}/fedcba9876543210fedcba9876543210.png")),
            _ => None,
        };
        let hug = format!("![hug]({pack}/fedcba9876543210fedcba9876543210.png)");
        assert_eq!(with_named_emoji(":hug:", &known), hug);
        assert_eq!(with_named_emoji("hi <:frostyhi:555> and <a:dance:666>", &known), format!("hi ![frostyhi]({pack}/0123456789abcdef0123456789abcdef.png) and :dance:"));
        assert_eq!(with_named_emoji("<:Hug:CdNL4VjCADM=>", &known), hug.replace("[hug]", "[Hug]"));
        assert_eq!(with_named_emoji(":hug::hug: :nope: a:hug: 12:30:45", &known), format!("{hug}{hug} :nope: a:hug: 12:30:45"));
        // Code, links and pictures stay as they are.
        assert_eq!(with_named_emoji("`:hug:` [:hug:](https://x.example)\n\n```\n:hug:\n```", &known), "`:hug:` [:hug:](https://x.example)\n\n```\n:hug:\n```");
        assert_eq!(with_named_emoji("**:hug:** _x_", &known), format!("**{hug}** _x_"));
        // And it is drawn, as a post of nothing but it is drawn large.
        let custom = |address: &str| address.ends_with("fedcba9876543210fedcba9876543210.png");
        assert_eq!(emoji_only_count(&with_named_emoji(":hug: :hug:", &known), &custom), 2);
    }

    #[test]
    fn excerpts_are_plain_and_short() {
        assert_eq!(excerpt("# Title\n\nSome **bold** text", 100), "Title Some bold text");
        assert_eq!(excerpt("abcdefghij", 5), "abcd…");
    }

    #[test]
    fn json_ld_cannot_end_its_script() {
        assert!(!json_ld(&serde_json::json!({ "a": "</script><script>x" })).contains("</script>"));
    }
}
