#![cfg(unix)]

#[path = "service/acceptance.rs"]
mod acceptance;
#[path = "service/album_tracks.rs"]
mod album_tracks;
#[path = "service/api_contract.rs"]
mod api_contract;
#[path = "service/availability.rs"]
mod availability;
#[path = "service/catalog.rs"]
mod catalog;
#[path = "service/changes.rs"]
mod changes;
#[path = "service/coverage.rs"]
mod coverage;
#[path = "service/edition_songs.rs"]
mod edition_songs;
#[path = "service/enrichment.rs"]
mod enrichment;
#[path = "service/exchange.rs"]
mod exchange;
#[path = "service/fixtures.rs"]
mod fixtures;
#[path = "service/flows.rs"]
mod flows;
#[path = "service/languages.rs"]
mod languages;
#[path = "service/limits.rs"]
mod limits;
#[path = "service/linked.rs"]
mod linked;
#[path = "service/lookups.rs"]
mod lookups;
#[path = "service/mirror.rs"]
mod mirror;
#[path = "service/numbers.rs"]
mod numbers;
#[path = "service/idle.rs"]
mod opt_in;
#[path = "service/optional.rs"]
mod optional;
#[path = "service/people_join.rs"]
mod people_join;
#[path = "service/previews.rs"]
mod previews;
#[path = "service/readiness.rs"]
mod readiness;
#[path = "service/recommendations.rs"]
mod recommendations;
#[path = "service/refusals.rs"]
mod refusals;
#[path = "service/scheduler.rs"]
mod scheduler;
#[path = "service/store_search.rs"]
mod store_search;
#[path = "service/support.rs"]
mod support;
#[path = "service/workload.rs"]
mod workload;
