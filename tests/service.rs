#![cfg(unix)]

#[path = "service/access.rs"]
mod access;
#[path = "service/album_series.rs"]
mod album_series;
#[path = "service/anime_entries.rs"]
mod anime_entries;
#[path = "service/artist_join.rs"]
mod artist_join;
#[path = "service/catalog_lists.rs"]
mod catalog_lists;
#[path = "service/changes.rs"]
mod changes;
#[path = "service/charts.rs"]
mod charts;
#[path = "service/document_fields.rs"]
mod document_fields;
#[path = "service/edition_songs.rs"]
mod edition_songs;
#[path = "service/facts.rs"]
mod facts;
#[path = "service/fixtures.rs"]
mod fixtures;
#[path = "service/gates.rs"]
mod gates;
#[path = "service/lead.rs"]
mod lead;
#[path = "service/limits.rs"]
mod limits;
#[path = "service/lookups.rs"]
mod lookups;
#[path = "service/mend.rs"]
mod mend;
#[path = "service/mirror.rs"]
mod mirror;
#[path = "service/more_sources.rs"]
mod more_sources;
#[path = "service/musicbrainz_api.rs"]
mod musicbrainz_api;
#[path = "service/numbers.rs"]
mod numbers;
#[path = "service/numbers_by_hand.rs"]
mod numbers_by_hand;
#[path = "service/open_limits.rs"]
mod open_limits;
#[path = "service/idle.rs"]
mod opt_in;
#[path = "service/pages.rs"]
mod pages;
#[path = "service/part_releases.rs"]
mod part_releases;
#[path = "service/people_join.rs"]
mod people_join;
#[path = "service/portraits.rs"]
mod portraits;
#[path = "service/previews.rs"]
mod previews;
#[path = "service/refusals.rs"]
mod refusals;
#[path = "service/release_kinds.rs"]
mod release_kinds;
#[path = "service/scheduler.rs"]
mod scheduler;
#[path = "service/season_order.rs"]
mod season_order;
#[path = "service/settling.rs"]
mod settling;
#[path = "service/share.rs"]
mod share;
#[path = "service/shop_pages.rs"]
mod shop_pages;
#[path = "service/song_families.rs"]
mod song_families;
#[path = "service/store_search.rs"]
mod store_search;
#[path = "service/support.rs"]
mod support;
#[path = "service/wikipedia_backfill.rs"]
mod wikipedia_backfill;
