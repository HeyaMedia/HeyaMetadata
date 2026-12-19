//! Field-level language hints, English labels and language addresses for the
//! catalogue.
use crate::catalog::{
    self,
    model::{Detail, Record},
};

/// A locale as `?lang=` spells it: the language alone where the locale is that
/// language's default, such as `ja` for ja-JP, otherwise the whole tag in
/// lower case, such as `pt-pt`.
pub(super) fn param(locale: &str) -> String {
    let base = locale.split('-').next().unwrap_or(locale);
    if locale == "und" || catalog::lookup::read_locale(Some(base)) == Some(locale) {
        base.to_owned()
    } else {
        locale.to_ascii_lowercase()
    }
}

/// The same choice as an `hreflang` value, such as `ja` or `pt-PT`.
pub(super) fn hreflang(locale: &str) -> String {
    let short = param(locale);
    if short.contains('-') {
        locale.to_owned()
    } else {
        short
    }
}

/// The start of a query that keeps the page's language, such as
/// `lang=ja&amp;`. English needs none.
pub(super) fn query(locale: &str) -> String {
    if locale == "en-US" {
        String::new()
    } else {
        format!("lang={}&amp;", param(locale))
    }
}

/// Where an old `?language=ja-JP` address now lives: the same page with
/// `?lang=ja`, or with no language for English or an unknown one.
pub(super) fn moved(uri: &axum::http::Uri) -> Option<String> {
    let mut url = reqwest::Url::parse("http://catalogue").ok()?;
    url.set_query(uri.query());
    if !url.query_pairs().any(|(key, _)| key == "language") {
        return None;
    }
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter_map(|(key, value)| {
            if key != "language" {
                return Some((key.into_owned(), value.into_owned()));
            }
            catalog::lookup::read_locale(Some(&value))
                .filter(|locale| *locale != "en-US")
                .map(|locale| ("lang".to_owned(), param(locale)))
        })
        .collect();
    url.query_pairs_mut().clear().extend_pairs(pairs);
    let mut out = uri.path().to_owned();
    if let Some(query) = url.query().filter(|q| !q.is_empty()) {
        out.push('?');
        out.push_str(query);
    }
    Some(out)
}

fn field<'a>(record: &'a Record, key: &str) -> Option<&'a str> {
    record.evidence.get(key)?.language.as_deref()
}

pub(super) fn attributes(record: &Record, key: &str) -> String {
    match field(record, key) {
        Some("en" | "en-US") | None => String::new(),
        Some(tag) => format!(r#" lang="{}" dir="auto""#, super::esc(tag)),
    }
}

pub(super) fn coverage(record: &Record, selected: &str) -> &'static str {
    if matches!(selected, "en-US" | "und") {
        return "";
    }
    let matches = |key| {
        field(record, key).is_some_and(|tag| tag.split('-').next() == selected.split('-').next())
    };
    match (matches("title"), matches("overview")) {
        (true, false) if matches!(record.detail, Detail::Artist(_) | Detail::Person(_)) => {
            " · Name only"
        }
        (true, false) if record.overview.is_some() => " · Title only",
        (false, true) if matches!(record.detail, Detail::Person(_) | Detail::Artist(_)) => {
            " · Biography only"
        }
        (false, true) => " · Overview only",
        _ => "",
    }
}

pub(super) fn name(tag: &str) -> &'static str {
    match tag.split('-').next().unwrap_or_default() {
        "ab" => "Abkhazian",
        "af" => "Afrikaans",
        "am" => "Amharic",
        "ar" => "Arabic",
        "as" => "Assamese",
        "av" => "Avaric",
        "az" => "Azerbaijani",
        "ba" => "Bashkir",
        "be" => "Belarusian",
        "bg" => "Bulgarian",
        "bn" => "Bangla",
        "bo" => "Tibetan",
        "bs" => "Bosnian",
        "ca" => "Catalan",
        "ce" => "Chechen",
        "cs" => "Czech",
        "cv" => "Chuvash",
        "cy" => "Welsh",
        "da" => "Danish",
        "de" => "German",
        "dv" => "Divehi",
        "ee" => "Ewe",
        "el" => "Greek",
        "en" => "English",
        "eo" => "Esperanto",
        "es" => "Spanish",
        "et" => "Estonian",
        "eu" => "Basque",
        "fa" => "Persian",
        "fi" => "Finnish",
        "fil" => "Filipino",
        "fj" => "Fijian",
        "fo" => "Faroese",
        "fr" => "French",
        "fy" => "Western Frisian",
        "ga" => "Irish",
        "gl" => "Galician",
        "gu" => "Gujarati",
        "gv" => "Manx",
        "ha" => "Hausa",
        "he" => "Hebrew",
        "hi" => "Hindi",
        "hr" => "Croatian",
        "ht" => "Haitian Creole",
        "hu" => "Hungarian",
        "hy" => "Armenian",
        "ia" => "Interlingua",
        "id" => "Indonesian",
        "ig" => "Igbo",
        "is" => "Icelandic",
        "it" => "Italian",
        "ja" => "Japanese",
        "jv" => "Javanese",
        "ka" => "Georgian",
        "kk" => "Kazakh",
        "km" => "Khmer",
        "kn" => "Kannada",
        "ko" => "Korean",
        "ks" => "Kashmiri",
        "ku" => "Kurdish",
        "kw" => "Cornish",
        "ky" => "Kyrgyz",
        "la" => "Latin",
        "lb" => "Luxembourgish",
        "li" => "Limburgish",
        "lo" => "Lao",
        "lt" => "Lithuanian",
        "lv" => "Latvian",
        "mg" => "Malagasy",
        "mi" => "Māori",
        "mk" => "Macedonian",
        "ml" => "Malayalam",
        "mn" => "Mongolian",
        "mr" => "Marathi",
        "ms" => "Malay",
        "my" => "Burmese",
        "nb" => "Norwegian Bokmål",
        "ne" => "Nepali",
        "nl" => "Dutch",
        "nn" => "Norwegian Nynorsk",
        "no" => "Norwegian",
        "nv" => "Navajo",
        "oc" => "Occitan",
        "om" => "Oromo",
        "or" => "Odia",
        "os" => "Ossetic",
        "pa" => "Punjabi",
        "pi" => "Pali",
        "pl" => "Polish",
        "ps" => "Pashto",
        "pt" => "Portuguese",
        "qu" => "Quechua",
        "ro" => "Romanian",
        "ru" => "Russian",
        "sa" => "Sanskrit",
        "sc" => "Sardinian",
        "sd" => "Sindhi",
        "se" => "Northern Sami",
        "sh" => "Serbo-Croatian",
        "si" => "Sinhala",
        "sk" => "Slovak",
        "sl" => "Slovenian",
        "so" => "Somali",
        "sq" => "Albanian",
        "sr" => "Serbian",
        "sv" => "Swedish",
        "sw" => "Swahili",
        "ta" => "Tamil",
        "te" => "Telugu",
        "tg" => "Tajik",
        "th" => "Thai",
        "tk" => "Turkmen",
        "tl" => "Tagalog",
        "tr" => "Turkish",
        "tt" => "Tatar",
        "tw" => "Twi",
        "ug" => "Uyghur",
        "uk" => "Ukrainian",
        "und" => "Original title",
        "ur" => "Urdu",
        "uz" => "Uzbek",
        "vi" => "Vietnamese",
        "vo" => "Volapük",
        "wa" => "Walloon",
        "yi" => "Yiddish",
        "yue" => "Cantonese",
        "za" => "Zhuang",
        "zh" => "Chinese",
        "zu" => "Zulu",
        _ => "Other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages_use_short_addresses() {
        assert_eq!(param("ja-JP"), "ja");
        assert_eq!(param("pt-PT"), "pt-pt");
        assert_eq!(param("und"), "und");
        assert_eq!(hreflang("fr-CA"), "fr-CA");
        assert_eq!(hreflang("da-DK"), "da");
        assert_eq!(query("en-US"), "");
        assert_eq!(query("ja-JP"), "lang=ja&amp;");
    }

    #[test]
    fn old_language_addresses_move_to_lang() {
        let moved = |uri: &str| moved(&uri.parse().unwrap());
        assert_eq!(
            moved("/catalog/a?language=ja-JP&tab=artwork").as_deref(),
            Some("/catalog/a?lang=ja&tab=artwork")
        );
        assert_eq!(
            moved("/catalog/a?language=en-US").as_deref(),
            Some("/catalog/a")
        );
        assert_eq!(
            moved("/catalog/a?language=zz&from=b").as_deref(),
            Some("/catalog/a?from=b")
        );
        assert_eq!(moved("/catalog/a?lang=ja"), None);
        assert_eq!(moved("/catalog/a"), None);
    }
}
