//! What an answer must look like. A page or an interface can change without a
//! word. A field that is gone, has another form or lies outside sensible bounds
//! then refuses the whole answer, before a wrong value is written.

use serde_json::{Map, Value};
use std::ops::RangeInclusive;

/// Why an answer is refused.
pub(super) type Checked<T> = Result<T, String>;

/// The fields of one record. Every field that is read must be there, but it may
/// be empty.
pub(super) struct Fields<'a> {
    data: &'a Map<String, Value>,
    /// Fields that a well-kept record fills.
    usual: &'static [&'static str],
    pub expected: i16,
    pub filled: i16,
}

impl<'a> Fields<'a> {
    pub fn new(record: &'a Value, usual: &'static [&'static str]) -> Checked<Self> {
        Ok(Self {
            data: record.as_object().ok_or("the record is no object")?,
            usual,
            expected: 0,
            filled: 0,
        })
    }

    /// A field as text. None: it is there and empty.
    pub fn text(&mut self, name: &str, longest: usize) -> Checked<Option<String>> {
        let value = self
            .data
            .get(name)
            .ok_or_else(|| format!("the field {name} is gone"))?;
        let text = match value {
            Value::Null => None,
            Value::String(text) => Some(lines(text).trim().to_owned()).filter(|t| !t.is_empty()),
            Value::Number(number) => Some(number.to_string()),
            _ => return Err(format!("the field {name} has another form")),
        };
        if let Some(text) = &text {
            if text.chars().count() > longest {
                return Err(format!("the field {name} is longer than {longest}"));
            }
            if markup(text) {
                return Err(format!("the field {name} holds markup"));
            }
        }
        if self.usual.contains(&name) {
            self.expected += 1;
            self.filled += i16::from(text.is_some());
        }
        Ok(text)
    }

    /// The same for a field that a record need not have.
    pub fn maybe(&mut self, name: &str, longest: usize) -> Checked<Option<String>> {
        if self.has(name) {
            self.text(name, longest)
        } else {
            Ok(None)
        }
    }

    pub fn has(&self, name: &str) -> bool {
        self.data.contains_key(name)
    }

    pub fn needed(&mut self, name: &str, longest: usize) -> Checked<String> {
        self.text(name, longest)?
            .ok_or_else(|| format!("the field {name} is empty"))
    }

    pub fn number(&mut self, name: &str, bounds: RangeInclusive<f64>) -> Checked<Option<f64>> {
        let Some(text) = self.text(name, 40)? else {
            return Ok(None);
        };
        let number: f64 = text
            .parse()
            .map_err(|_| format!("the field {name} is no number"))?;
        if !bounds.contains(&number) {
            return Err(format!("the field {name} is out of bounds"));
        }
        Ok(Some(number))
    }

    /// A year. Zero stands for an empty one.
    pub fn year(&mut self, name: &str) -> Checked<Option<String>> {
        let year = self.number(name, 0.0..=2100.0)?.filter(|y| *y > 0.0);
        match year {
            Some(year) if year < 1000.0 || year.fract() != 0.0 => {
                Err(format!("the field {name} is no year"))
            }
            year => Ok(year.map(|y| format!("{y:04}"))),
        }
    }

    /// A picture that one of `hosts` serves over HTTPS. Old records still say HTTP.
    pub fn picture(&mut self, name: &str, hosts: &[&str]) -> Checked<Option<String>> {
        let Some(url) = self.text(name, 500)? else {
            return Ok(None);
        };
        let url = match url.strip_prefix("http://") {
            Some(rest) => format!("https://{rest}"),
            None => url,
        };
        let served = reqwest::Url::parse(&url).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host_str().is_some_and(|host| hosts.contains(&host))
                && url.query().is_none()
                && url.username().is_empty()
        });
        if served {
            Ok(Some(url))
        } else {
            Err(format!("the field {name} is no picture of this source"))
        }
    }
}

/// Some people type a line break as a tag. Any other tag is a changed answer.
fn lines(text: &str) -> String {
    ["<br />", "<br/>", "<br>"]
        .iter()
        .fold(text.to_owned(), |text, tag| text.replace(tag, "\n"))
}

/// A tag that opens or closes. Names such as `<3` or `<PIG>` are none.
fn markup(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    ["</", "<div", "<p>", "<br", "<script", "<html", "<a href"]
        .iter()
        .any(|tag| text.contains(tag))
}

/// Whether a page asks its reader to prove to be human. Such a page can come with
/// status 200. Only a web page counts, because a text may mention all this.
pub(super) fn robot_check(body: &[u8]) -> bool {
    let start = String::from_utf8_lossy(&body[..body.len().min(16 * 1024)]).to_ascii_lowercase();
    let page = start.trim_start_matches('\u{feff}').trim_start();
    if !page.starts_with('<') || !page.contains("<html") {
        return false;
    }
    [
        "client challenge",
        "just a moment...",
        "attention required!",
        "you're a human",
        "you are human",
        "you are a human",
        "you are not a robot",
        "you're not a robot",
        "cf-challenge",
        "challenge-platform",
        "g-recaptcha",
        "h-captcha",
    ]
    .iter()
    .any(|sign| page.contains(sign))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_field_that_is_gone_or_changed_refuses_and_an_empty_one_does_not() {
        let record = json!({"empty":null,"blank":" ","name":" A ","number":"12","list":[1],
            "page":"<div>Sign in</div>","lines":"One.<br /><br>Two.","heart":"I <3 you"});
        let mut fields = Fields::new(&record, &["empty", "name"]).unwrap();
        assert_eq!(fields.text("empty", 9), Ok(None));
        assert_eq!(fields.text("blank", 9), Ok(None));
        assert_eq!(fields.text("name", 9), Ok(Some("A".into())));
        assert_eq!(fields.text("heart", 9), Ok(Some("I <3 you".into())));
        assert_eq!(fields.text("lines", 99), Ok(Some("One.\n\nTwo.".into())));
        assert_eq!((fields.expected, fields.filled), (2, 1));
        assert_eq!(fields.number("number", 1.0..=12.0), Ok(Some(12.0)));
        assert_eq!(fields.maybe("gone", 9), Ok(None));
        for refused in [
            fields.text("gone", 9).err(),
            fields.text("list", 9).err(),
            fields.text("page", 99).err(),
            fields.text("name", 0).err(),
            fields.needed("empty", 9).err(),
            fields.number("name", 0.0..=9.0).err(),
            fields.number("number", 0.0..=9.0).err(),
        ] {
            assert!(refused.is_some());
        }
        assert!(Fields::new(&json!([]), &[]).is_err());
    }

    #[test]
    fn years_and_pictures_have_a_form() {
        let record = json!({"zero":"0","year":"1996","typo":"199","late":"19960",
            "ours":"https://a.example/1.jpg","theirs":"https://b.example/1.jpg",
            "plain":"http://a.example/1.jpg","signed":"https://a.example/1.jpg?key=1"});
        let mut fields = Fields::new(&record, &[]).unwrap();
        assert_eq!(fields.year("zero"), Ok(None));
        assert_eq!(fields.year("year"), Ok(Some("1996".into())));
        assert!(fields.year("typo").is_err());
        assert!(fields.year("late").is_err());
        assert!(fields.picture("ours", &["a.example"]).unwrap().is_some());
        assert_eq!(
            fields.picture("plain", &["a.example"]),
            Ok(Some("https://a.example/1.jpg".into()))
        );
        for name in ["theirs", "signed"] {
            assert!(fields.picture(name, &["a.example"]).is_err());
        }
    }

    #[test]
    fn a_robot_check_is_known_by_its_content_and_only_on_a_page() {
        for page in [
            "<!DOCTYPE html><html><title>Client Challenge</title></html>",
            "\n<html><head><title>Just a moment...</title></head></html>",
            "<html><body>Make sure you're a human to go on</body></html>",
        ] {
            assert!(robot_check(page.as_bytes()), "{page}");
        }
        for other in [
            r#"{"bio":"Just a moment... is their first album"}"#,
            "<html><title>Page not found</title></html>",
            "<?xml version='1.0'?><rss>Just a moment...</rss>",
            "",
        ] {
            assert!(!robot_check(other.as_bytes()), "{other}");
        }
    }
}
