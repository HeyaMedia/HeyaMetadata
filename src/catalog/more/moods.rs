//! The names of moods. Sources write them freely, and a list of a hundred near
//! synonyms helps nobody who picks music by its mood.

/// Each mood with the words that sources use for it, in small letters.
const MOODS: [(&str, &[&str]); 11] = [
    (
        "Happy",
        &[
            "cheerful",
            "good natured",
            "good-natured",
            "fun",
            "carefree",
            "joyful",
            "upbeat",
            "uplifting",
            "playful",
        ],
    ),
    (
        "Energetic",
        &[
            "excitable",
            "boisterous",
            "rousing",
            "lively",
            "party",
            "exciting",
        ],
    ),
    (
        "Angry",
        &["aggressive", "confrontational", "rebellious", "hostile"],
    ),
    ("Intense", &["gritty", "passionate", "powerful", "tense"]),
    ("Epic", &["theatrical", "dramatic", "triumphant"]),
    (
        "Dreamy",
        &[
            "hypnotic",
            "trippy",
            "ethereal",
            "atmospheric",
            "psychedelic",
        ],
    ),
    (
        "Relaxed",
        &[
            "gentle",
            "smooth",
            "calm",
            "mellow",
            "peaceful",
            "laid back",
            "chill",
        ],
    ),
    (
        "Reflective",
        &["philosophical", "sophisticated", "thoughtful", "nostalgic"],
    ),
    (
        "Dark",
        &["moody", "creepy", "troubled", "gloomy", "eerie", "ominous"],
    ),
    (
        "Sad",
        &[
            "melancholy",
            "melancholic",
            "sombre",
            "somber",
            "depressing",
        ],
    ),
    ("Romantic", &["intimate", "sensual", "sexy", "love"]),
];

/// The mood that a word stands for. None: nobody has placed the word yet.
pub(super) fn named(word: &str) -> Option<&'static str> {
    let word = word.trim().to_lowercase();
    MOODS
        .iter()
        .find(|(name, words)| name.to_lowercase() == word || words.contains(&word.as_str()))
        .map(|(name, _)| *name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn near_words_are_one_mood_and_unknown_ones_are_none() {
        assert_eq!(named("Happy"), Some("Happy"));
        assert_eq!(named(" good Natured "), Some("Happy"));
        assert_eq!(named("Trippy"), Some("Dreamy"));
        assert_eq!(named("High"), None);
        let mut words: Vec<&str> = MOODS.iter().flat_map(|m| m.1).copied().collect();
        let all = words.len();
        words.sort_unstable();
        words.dedup();
        assert_eq!(words.len(), all, "a word stands for one mood");
    }
}
