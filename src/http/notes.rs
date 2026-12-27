//! Release notes as HTML. They are Markdown from outside, so only headings,
//! lists, paragraphs, bold, code and links are drawn. Everything else shows as
//! the text that it is.
use super::ui::esc;
use std::fmt::Write;

/// `base` is the address that relative links start from. It ends in a slash.
pub(super) fn html(source: &str, base: &str) -> String {
    let mut out = String::new();
    // The indents of the open lists, and the text that is being read.
    let mut lists: Vec<usize> = Vec::new();
    let mut text = String::new();
    let mut item = false;
    for line in source.lines().chain([""]) {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        let heading = trimmed.trim_start_matches('#');
        let level = trimmed.len() - heading.len();
        let starts = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "));
        if let Some(rest) = starts {
            flush(&mut out, &mut text, &mut item, base);
            let deeper = lists.last().is_none_or(|&last| indent > last);
            if deeper && lists.len() < 4 {
                lists.push(indent);
                out.push_str("<ul>");
            } else {
                while lists.len() > 1 && lists.last().is_some_and(|&last| indent < last) {
                    lists.pop();
                    out.push_str("</li></ul>");
                }
                out.push_str("</li>");
            }
            out.push_str("<li>");
            text.push_str(rest);
            item = true;
        } else if trimmed.is_empty() {
            flush(&mut out, &mut text, &mut item, base);
        } else if (1..=6).contains(&level) && heading.starts_with(' ') {
            flush(&mut out, &mut text, &mut item, base);
            close(&mut out, &mut lists);
            write!(out, "<h3>{}</h3>", inline(heading.trim(), base)).unwrap();
        } else {
            if text.is_empty() && indent == 0 {
                close(&mut out, &mut lists);
            }
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(trimmed);
        }
    }
    close(&mut out, &mut lists);
    out
}

fn flush(out: &mut String, text: &mut String, item: &mut bool, base: &str) {
    if !text.is_empty() {
        let body = inline(text.trim(), base);
        if *item {
            out.push_str(&body);
        } else {
            write!(out, "<p>{body}</p>").unwrap();
        }
        text.clear();
    }
    *item = false;
}

fn close(out: &mut String, lists: &mut Vec<usize>) {
    while lists.pop().is_some() {
        out.push_str("</li></ul>");
    }
}

fn inline(text: &str, base: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(['`', '*', '[']) {
        out.push_str(&esc(&rest[..at]));
        rest = &rest[at..];
        let drawn = if let Some(code) = rest.strip_prefix('`') {
            code.find('`').filter(|&end| end > 0).map(|end| {
                write!(out, "<code>{}</code>", esc(&code[..end])).unwrap();
                end + 2
            })
        } else if let Some(bold) = rest.strip_prefix("**") {
            bold.find("**").filter(|&end| end > 0).map(|end| {
                write!(out, "<strong>{}</strong>", inline(&bold[..end], base)).unwrap();
                end + 4
            })
        } else if rest.starts_with('[') {
            link(rest).and_then(|(name, target, length)| {
                let href = address(target, base)?;
                write!(
                    out,
                    r#"<a href="{}" rel="noopener nofollow">{}</a>"#,
                    esc(&href),
                    // No link within a link.
                    esc(&name.replace(['`', '*'], ""))
                )
                .unwrap();
                Some(length)
            })
        } else {
            None
        };
        // What starts nothing is the character itself. All three are one byte.
        let length = drawn.unwrap_or_else(|| {
            out.push_str(&rest[..1]);
            1
        });
        rest = &rest[length..];
    }
    out.push_str(&esc(rest));
    out
}

/// `[name](target)`: both, and how long it is.
fn link(text: &str) -> Option<(&str, &str, usize)> {
    let middle = text.find("](")?;
    let name = &text[1..middle];
    let end = text[middle + 2..].find(')')?;
    (!name.is_empty() && !name.contains('['))
        .then(|| (name, &text[middle + 2..middle + 2 + end], middle + end + 3))
}

/// Only `https` addresses, and paths within the repository.
fn address(target: &str, base: &str) -> Option<String> {
    let safe = |c: char| c.is_ascii_graphic() && !matches!(c, '"' | '\'' | '<' | '>' | '\\' | '`');
    if !target.chars().all(safe) {
        return None;
    }
    if target.starts_with("https://") {
        return Some(target.to_owned());
    }
    let inside =
        !target.is_empty() && !target.starts_with(['/', '#', '.']) && !target.contains(':');
    inside.then(|| format!("{base}{target}"))
}

#[cfg(test)]
mod tests {
    use super::html;
    const BASE: &str = "https://example.org/blob/1/";

    #[test]
    fn a_small_part_of_markdown_is_drawn() {
        let notes = "### Added\n\n- One **bold *x*** and `a < b`.\n  Goes on.\n  - Inner\n- Two [guide](docs/a.md#b) \
                     and [site](https://example.org/?a=1&b=2)\n\nThe end.";
        assert_eq!(
            html(notes, BASE),
            "<h3>Added</h3><ul><li>One <strong>bold *x</strong>* and <code>a &lt; b</code>. Goes on.\
             <ul><li>Inner</li></ul></li><li>Two \
             <a href=\"https://example.org/blob/1/docs/a.md#b\" rel=\"noopener nofollow\">guide</a> and \
             <a href=\"https://example.org/?a=1&amp;b=2\" rel=\"noopener nofollow\">site</a></li></ul>\
             <p>The end.</p>"
        );
    }

    #[test]
    fn nothing_from_outside_becomes_markup() {
        for notes in [
            "<script>alert(1)</script>",
            "- <img src=x onerror=alert(1)>",
            "### <b onclick=x>",
            "`<i>` **<i>** [<i>](https://example.org/)",
            "[x](javascript:alert(1))",
            "[x](https://example.org/\"onclick=\"x)",
            "[x](//example.org) [y](data:text/html,x) ![z](https://example.org/z.png)",
        ] {
            let out = html(notes, BASE);
            for bad in [
                "<script",
                "<img",
                "<b ",
                "<i>",
                "href=\"javascript",
                "\"onclick",
                "href=\"//",
                "href=\"data",
            ] {
                assert!(!out.contains(bad), "{notes} gave {out}");
            }
        }
        // Whatever is left open stays text, also in other scripts.
        for notes in ["**", "`", "[", "[a](", "*é*", "- ", "#", "[é](ü)"] {
            html(notes, BASE);
        }
    }
}
