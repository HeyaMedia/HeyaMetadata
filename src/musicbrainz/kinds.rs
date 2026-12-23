//! MusicBrainz names of the kinds, and the names in `items`.

/// The kind in `items` for a MusicBrainz kind.
pub(super) fn item_kind(kind: &str) -> &str {
    match kind {
        "recording" => "song",
        "release-group" => "album",
        other => other,
    }
}

/// The MusicBrainz kind of a kind in `items`, when it has one.
pub(super) fn of_item(kind: &str) -> Option<&'static str> {
    let kind = match kind {
        "song" => "recording",
        "album" => "release-group",
        other => other,
    };
    super::TYPES.iter().find(|k| **k == kind).copied()
}

/// SQL for the MusicBrainz kind of a column of type `item_kind`.
pub(super) fn sql_name(column: &str) -> String {
    format!(
        "CASE {column} WHEN 'song' THEN 'recording' WHEN 'album' THEN 'release-group'
         ELSE {column}::text END"
    )
}

/// The table with the columns of a kind, and those that MusicBrainz fills.
pub(super) fn table(kind: &str) -> Option<(&'static str, &'static str)> {
    Some(match kind {
        "area" => ("areas", "type_id,ended,end_date,iso_codes"),
        "artist" => (
            "artists",
            "area_id,begin_area_id,end_area_id,type_id,gender_id,country_id,ended,end_date,ipis,isnis",
        ),
        "label" => (
            "labels",
            "area_id,label_code,type_id,country_id,ended,end_date,ipis,isnis",
        ),
        "place" => (
            "places",
            "latitude,longitude,area_id,type_id,ended,end_date,address",
        ),
        "event" => ("events", "type_id,cancelled,end_date,start_time,setlist"),
        "instrument" => ("instruments", "type_id"),
        "work" => ("works", "type_id,language_ids,iswcs"),
        "recording" => ("songs", "artist_credit_id,length_ms,is_video,isrcs"),
        "release-group" => ("albums", "artist_credit_id,type_id,other_type_ids"),
        "release" => (
            "releases",
            "album_id,artist_credit_id,cover_count,status_id,packaging_id,quality_id,\
             language_id,script_id,country_id,has_front,has_back,barcode,asin",
        ),
        _ => return None,
    })
}
