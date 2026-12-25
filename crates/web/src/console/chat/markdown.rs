//! Server-side rendering of chat texts (console-webchat D8).
//!
//! Agent replies and notices are Markdown; raw HTML in them is shown as
//! text, never interpreted, and links may only point to `http`, `https`,
//! `mailto` or a path of this site. Images become links (the console loads
//! no images from other sites). Members' messages are not Markdown: they
//! are escaped and keep their line breaks (through CSS).

use pulldown_cmark::{CowStr, Event, LinkType, Options, Parser, Tag, html};

/// Whether `dest` may be a link target.
fn safe_destination(dest: &str) -> bool {
    let d = dest.trim();
    let lower = d.to_ascii_lowercase();
    lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("mailto:")
        || (d.starts_with('/') && !d.starts_with("//") && !d.starts_with("/\\"))
}

fn link<'a>(kind: LinkType, dest: CowStr<'a>, title: CowStr<'a>) -> Tag<'a> {
    let dest = if safe_destination(&dest) {
        dest
    } else {
        CowStr::Borrowed("#")
    };
    Tag::Link(kind, dest, title)
}

/// Renders Markdown `text` to safe HTML.
pub fn render(text: &str) -> String {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let events = Parser::new_ext(text, options).map(|event| match event {
        // Raw HTML (blocks and inline) is shown as text.
        Event::Html(raw) => Event::Text(raw),
        Event::Start(Tag::Link(k, d, t)) => Event::Start(link(k, d, t)),
        Event::End(Tag::Link(k, d, t)) => Event::End(link(k, d, t)),
        Event::Start(Tag::Image(k, d, t)) => Event::Start(link(k, d, t)),
        Event::End(Tag::Image(k, d, t)) => Event::End(link(k, d, t)),
        other => other,
    });
    let mut out = String::with_capacity(text.len() * 3 / 2);
    html::push_html(&mut out, events);
    // Only the renderer's own anchors can match: raw HTML was escaped.
    out.replace(
        "<a href=\"",
        "<a rel=\"noopener noreferrer nofollow\" href=\"",
    )
}

/// Escapes plain `text` for HTML (a member's message).
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_html_is_text() {
        let out = render("before <script>alert(1)</script> after");
        assert!(!out.contains("<script"), "{out}");
        assert!(out.contains("&lt;script&gt;"), "{out}");
        let block = render("<div onclick=\"x()\">hi</div>\n\ntext");
        assert!(!block.contains("<div"), "{block}");
    }

    #[test]
    fn unsafe_links_are_neutralised() {
        let out = render("[click](javascript:alert(1)) [x](data:text/html,hi) [y](//evil.example)");
        assert!(!out.contains("javascript:"), "{out}");
        assert!(!out.contains("data:"), "{out}");
        assert!(!out.contains("//evil"), "{out}");
        assert_eq!(out.matches("href=\"#\"").count(), 3, "{out}");
    }

    #[test]
    fn safe_links_get_rel() {
        let out = render("[docs](https://example.com/a) [mail](mailto:a@b.c) [page](/console/w/1)");
        assert!(
            out.contains(r#"<a rel="noopener noreferrer nofollow" href="https://example.com/a">"#),
            "{out}"
        );
        assert!(out.contains(r#"href="mailto:a@b.c""#), "{out}");
        assert!(out.contains(r#"href="/console/w/1""#), "{out}");
    }

    #[test]
    fn images_become_links() {
        let out = render("![cat](https://example.com/cat.png)");
        assert!(!out.contains("<img"), "{out}");
        assert!(
            out.contains(r#"href="https://example.com/cat.png""#),
            "{out}"
        );
    }

    #[test]
    fn tables_and_code() {
        let out = render("| a | b |\n|---|---|\n| 1 | 2 |\n\n```\nlet x = 1 < 2;\n```");
        assert!(out.contains("<table>"), "{out}");
        assert!(out.contains("<pre><code>let x = 1 &lt; 2;"), "{out}");
    }

    #[test]
    fn escape_plain_text() {
        assert_eq!(escape("<b>&\"'"), "&lt;b&gt;&amp;&quot;&#39;");
    }
}
