//! Field-level language hints and English labels for the catalogue.
use crate::catalog::model::{Detail, Record};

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
