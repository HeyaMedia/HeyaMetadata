//! Names and marks for external links, by the site they point to.
use super::icon;
use reqwest::Url;

// Host suffix, sprite mark (empty when Simple Icons has none) and display name.
// The first match wins, so specific hosts come before their parent domains.
const SITES: &[(&str, &str, &str)] = &[
    (
        "commons.wikimedia.org",
        "wikimediacommons",
        "Wikimedia Commons",
    ),
    ("wikipedia.org", "wikipedia", "Wikipedia"),
    ("wikidata.org", "wikidata", "Wikidata"),
    ("music.youtube.com", "youtubemusic", "YouTube Music"),
    ("youtube.com", "youtube", "YouTube"),
    ("youtu.be", "youtube", "YouTube"),
    ("music.apple.com", "applemusic", "Apple Music"),
    ("itunes.apple.com", "applemusic", "Apple Music"),
    ("apple.com", "apple", "Apple"),
    ("discogs.com", "discogs", "Discogs"),
    ("spotify.com", "spotify", "Spotify"),
    ("tidal.com", "tidal", "TIDAL"),
    ("deezer.com", "deezer", "Deezer"),
    ("twitter.com", "x", "X"),
    ("x.com", "x", "X"),
    ("soundcloud.com", "soundcloud", "SoundCloud"),
    ("last.fm", "lastdotfm", "Last.fm"),
    ("imdb.com", "imdb", "IMDb"),
    ("instagram.com", "instagram", "Instagram"),
    ("facebook.com", "facebook", "Facebook"),
    ("genius.com", "genius", "Genius"),
    ("rapgenius.com", "genius", "Genius"),
    ("songkick.com", "songkick", "Songkick"),
    ("myspace.com", "myspace", "Myspace"),
    ("bandsintown.com", "bandsintown", "Bandsintown"),
    ("tiktok.com", "tiktok", "TikTok"),
    ("beatport.com", "beatport", "Beatport"),
    ("play.google.com", "googleplay", "Google Play"),
    ("audiomack.com", "audiomack", "Audiomack"),
    ("napster.com", "napster", "Napster"),
    ("archive.org", "internetarchive", "Internet Archive"),
    ("bandcamp.com", "bandcamp", "Bandcamp"),
    ("threads.net", "threads", "Threads"),
    ("bsky.app", "bluesky", "Bluesky"),
    ("vk.com", "vk", "VK"),
    ("twitch.tv", "twitch", "Twitch"),
    ("patreon.com", "patreon", "Patreon"),
    ("reddit.com", "reddit", "Reddit"),
    ("mixcloud.com", "mixcloud", "Mixcloud"),
    ("nicovideo.jp", "niconico", "Niconico"),
    ("linktr.ee", "linktree", "Linktree"),
    ("line.me", "line", "LINE"),
    ("myanimelist.net", "myanimelist", "MyAnimeList"),
    ("anilist.co", "anilist", "AniList"),
    ("themoviedb.org", "themoviedatabase", "TMDB"),
    ("letterboxd.com", "letterboxd", "Letterboxd"),
    ("trakt.tv", "trakt", "Trakt"),
    ("musicbrainz.org", "musicbrainz", "MusicBrainz"),
    ("rottentomatoes.com", "rottentomatoes", "Rotten Tomatoes"),
    ("metacritic.com", "metacritic", "Metacritic"),
    ("mubi.com", "mubi", "MUBI"),
    ("allmusic.com", "", "AllMusic"),
    ("rateyourmusic.com", "", "RateYourMusic"),
    ("qobuz.com", "", "Qobuz"),
    ("bbc.co.uk", "", "BBC"),
    ("setlist.fm", "", "setlist.fm"),
    ("whosampled.com", "", "WhoSampled"),
    ("secondhandsongs.com", "", "SecondHandSongs"),
    ("musixmatch.com", "", "Musixmatch"),
    ("vgmdb.net", "", "VGMdb"),
    ("imvdb.com", "", "IMVDb"),
    ("worldcat.org", "", "WorldCat"),
    ("mora.jp", "", "mora"),
    ("ototoy.jp", "", "OTOTOY"),
    ("melon.com", "", "Melon"),
    ("amazon.com", "", "Amazon"),
    ("amazon.co.uk", "", "Amazon UK"),
    ("amazon.co.jp", "", "Amazon Japan"),
];

/// The mark and, when the site is known, its display name.
pub(super) fn mark(url: &Url) -> (String, Option<&'static str>) {
    let host = url.host_str().unwrap_or_default().trim_end_matches('.');
    let site = SITES.iter().find(|(suffix, ..)| {
        host == *suffix
            || host
                .strip_suffix(suffix)
                .is_some_and(|rest| rest.ends_with('.'))
    });
    let mark = match site {
        Some((_, id, _)) if !id.is_empty() => format!(
            r#"<span class="site" data-site="{id}"><svg aria-hidden="true"><use href="/providers.svg#site-{id}"/></svg></span>"#
        ),
        _ => format!(r#"<span class="site">{}</span>"#, icon("launch")),
    };
    (mark, site.map(|s| s.2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::music::relationship_url;

    #[test]
    fn music_links_use_site_names_and_domain_boundaries() {
        for (url, name) in [
            (
                "https://itunes.apple.com/nl/artist/id884199",
                Some("Apple Music"),
            ),
            (
                "https://music.apple.com/nl/artist/vengaboys/884199",
                Some("Apple Music"),
            ),
            ("https://www.deezer.com/artist/765", Some("Deezer")),
            ("https://tidal.com/browse/artist/5123", Some("TIDAL")),
            (
                "https://open.spotify.com/artist/0123456789abcdefghijkL",
                Some("Spotify"),
            ),
            (
                "https://www.discogs.com/artist/11445-Vengaboys",
                Some("Discogs"),
            ),
            ("https://open.qobuz.com/artist/123", Some("Qobuz")),
            ("https://genius.com/artists/Vengaboys", Some("Genius")),
            ("https://rapgenius.com/artists/Vengaboys", Some("Genius")),
            ("https://www.last.fm./music/Vengaboys", Some("Last.fm")),
            ("https://nl.wikipedia.org/wiki/Vengaboys", Some("Wikipedia")),
            ("https://www.youtube.com/@Vengaboys", Some("YouTube")),
            (
                "https://music.youtube.com/channel/example",
                Some("YouTube Music"),
            ),
            ("https://www.vengaboys.com/", None),
            ("https://not-youtube.com/", None),
            ("https://youtube.com.example.org/", None),
        ] {
            let (_, actual) = mark(&relationship_url(url).unwrap());
            assert_eq!(actual, name, "{url}");
        }
    }
}
