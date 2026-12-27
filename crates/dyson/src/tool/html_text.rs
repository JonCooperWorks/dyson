//! HTML to plain text for `web_fetch`.
//!
//! The page comes from a stranger, so this is one forward pass: no recursion
//! (nested tags cannot exhaust the stack) and no byte scanned more than a
//! fixed number of times (many small tags cannot burn a worker thread).

/// Longest entity name looked at after an `&`, in bytes.  The longest one in
/// the HTML standard is 31.
const MAX_ENTITY: usize = 32;

/// The visible text of `html`: `<head>`, scripts, styles and comments are
/// dropped, whitespace is collapsed, blocks are separated by blank lines, and
/// a link is written as `text (url)`.
pub(super) fn html_to_text(html: &str) -> String {
    let mut out = String::new();
    // The open link: its URL, and where its text starts in `out`.  Links do
    // not nest in HTML; a new one ends the one before it.
    let mut link: Option<(String, usize)> = None;
    let mut rest = html;
    while let Some(lt) = rest.find('<') {
        push_text(&mut out, &rest[..lt]);
        rest = &rest[lt + 1..];
        if let Some(comment) = rest.strip_prefix("!--") {
            rest = comment.find("-->").map_or("", |end| &comment[end + 3..]);
            continue;
        }
        if !rest.starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '/' | '!' | '?')) {
            // "a < b", not a tag.
            out.push('<');
            continue;
        }
        let Some(gt) = rest.find('>') else {
            // No tag can close from here on, so the rest is text.
            out.push('<');
            break;
        };
        let tag = &rest[..gt];
        rest = &rest[gt + 1..];
        let (name, attributes) = tag.split_once(char::is_whitespace).unwrap_or((tag, ""));
        let name = name.to_ascii_lowercase();
        match name.strip_suffix('/').unwrap_or(&name) {
            "a" => {
                close_link(&mut out, link.take());
                link = Some((href(attributes), out.len()));
            }
            "/a" => close_link(&mut out, link.take()),
            "br" | "li" | "/ol" | "/ul" => push_break(&mut out, "\r\n"),
            "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "/h1" | "/h2" | "/h3" | "/h4"
            | "/h5" | "/h6" => push_break(&mut out, "\r\n\r\n"),
            skipped @ ("head" | "script" | "style") => rest = after_closing(rest, skipped),
            _ => {}
        }
    }
    push_text(&mut out, rest);
    close_link(&mut out, link);
    out
}

/// What follows `</name>`, or nothing when it is never closed.
fn after_closing<'a>(html: &'a str, name: &str) -> &'a str {
    let closing = format!("</{name}>");
    html.as_bytes()
        .windows(closing.len())
        .position(|window| window.eq_ignore_ascii_case(closing.as_bytes()))
        .map_or("", |at| &html[at + closing.len()..])
}

fn push_break(out: &mut String, with: &str) {
    if !out.is_empty() && !out.ends_with("\r\n\r\n") {
        out.push_str(with);
    }
}

/// The decoded `href` of an `<a>`; empty when it has none worth showing.
fn href(attributes: &str) -> String {
    let value = attributes
        .split_ascii_whitespace()
        .find_map(|attribute| {
            let (key, value) = attribute.split_once('=')?;
            key.eq_ignore_ascii_case("href")
                .then(|| value.trim_matches(['"', '\'']))
        })
        .filter(|value| !value.starts_with("javascript:"))
        .unwrap_or_default();
    let mut decoded = String::with_capacity(value.len());
    push_text(&mut decoded, value);
    decoded
}

fn close_link(out: &mut String, link: Option<(String, usize)>) {
    let Some((url, start)) = link else { return };
    if url.is_empty() {
        return;
    }
    let text = out[start..].trim();
    if text.is_empty() {
        out.push_str(&url);
    } else if text != url {
        out.truncate(out.trim_end().len());
        out.push_str(" (");
        out.push_str(&url);
        out.push(')');
    }
}

/// Append text between tags: whitespace collapsed, entities decoded.
fn push_text(out: &mut String, text: &str) {
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if c == '&'
            && let Some((decoded, len)) = entity(rest)
        {
            out.push_str(&decoded);
            rest = &rest[len..];
            continue;
        }
        if !c.is_whitespace() || c == '\u{a0}' {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with([' ', '\n']) {
            out.push(' ');
        }
        rest = &rest[c.len_utf8()..];
    }
}

/// The entity `text` (which begins with `&`) starts with, decoded, and its
/// length in bytes.
fn entity(text: &str) -> Option<(String, usize)> {
    let end = text
        .bytes()
        .skip(1)
        .take(MAX_ENTITY)
        .position(|b| !b.is_ascii_alphanumeric() && b != b'#')
        .map_or(text.len().min(MAX_ENTITY + 1), |at| at + 1);
    let name = text.get(1..end).filter(|name| !name.is_empty())?;
    // The library has the full entity table.  It only recurses for tags, and
    // a lone entity has none.
    let reference = format!("&{name};");
    let decoded = nanohtml2text::html2text(&reference);
    let semicolon = usize::from(text[end..].starts_with(';'));
    (decoded != reference).then_some((decoded, end + semicolon))
}

#[cfg(test)]
mod tests {
    use super::html_to_text;
    use std::time::{Duration, Instant};

    #[test]
    fn ordinary_pages_read_as_text() {
        for (html, text) in [
            ("", ""),
            ("<html><head><title>T</title></head><body>x</body>", "x"),
            ("<p>two</p><p>paragraphs</p>", "two\r\n\r\nparagraphs"),
            (
                "First<H2 class=a>Second</H2>next",
                "First\r\n\r\nSecond\r\n\r\nnext",
            ),
            ("two<br>line<br/>breaks", "two\r\nline\r\nbreaks"),
            ("a\n  b\r\n<b> c</b>", "a b c"),
            ("a<script>var x='<p>';</SCRIPT>b<style>p{}</style>c", "abc"),
            ("a<!-- <p>hidden --> b", "a b"),
            (
                "click <a class=x href=\"test\">here</a>!",
                "click here (test)!",
            ),
            ("<a href='u'><span>here </span></a> or", "here (u) or"),
            (
                "<a href=u>u</a> <a href=v></a> <a href=javascript:x>j</a>",
                "u v j",
            ),
            ("<a href='?a=1&amp;b=2'>q</a>", "q (?a=1&b=2)"),
            (
                "fish &amp; chips &lt;b&gt; &copy;2017 &#39;q&#x27;",
                "fish & chips <b> \u{a9}2017 'q'",
            ),
            ("Tom & Jerry &neither; &", "Tom & Jerry &neither; &"),
            ("two&nbsp;&nbsp;spaces", "two\u{a0}\u{a0}spaces"),
            ("1 < 2 and 3 > 2", "1 < 2 and 3 > 2"),
            (
                "\u{20ac} <b\u{20ac}>\u{1f600}</b> cut <b",
                "\u{20ac} \u{1f600} cut <b",
            ),
            (
                "&\u{20ac} &aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\u{20ac}",
                "&\u{20ac} &aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\u{20ac}",
            ),
        ] {
            assert_eq!(html_to_text(html), text, "{html:?}");
        }
    }

    #[test]
    fn hostile_pages_take_linear_time_and_constant_stack() {
        let started = Instant::now();
        // Each took a stack frame per tag, or a pass over the rest of the page
        // per tag, in a converter that looks ahead from every tag.
        for unit in [
            "<a>",
            "<a href=x>",
            "<a></a>",
            "<script></script>",
            "<style></style>",
            "<!---->",
            "<",
            "<b",
            "&",
            "&amp",
            "<p> ",
        ] {
            let page = unit.repeat(3_000_000 / unit.len());
            // A small stack, so depth shows up as a crash on any platform.
            std::thread::Builder::new()
                .stack_size(256 * 1024)
                .spawn(move || html_to_text(&page).len())
                .unwrap()
                .join()
                .unwrap();
        }
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "{:?}",
            started.elapsed()
        );
    }
}
