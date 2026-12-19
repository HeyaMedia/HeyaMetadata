use super::*;
use crate::catalog::{
    discography::{self as music, DiscographyItem},
    model::Link,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Review {
    action: String,
    members: Vec<Uuid>,
    reason: String,
}

pub(super) async fn review(
    State(pool): State<PgPool>,
    Path(artist): Path<Uuid>,
    axum::Json(input): axum::Json<Review>,
) -> Result<StatusCode, ApiError> {
    music::review(
        &pool,
        artist,
        &input.members,
        &input.action,
        "local-catalog",
        input.reason.trim(),
    )
    .await
    .map_err(|_| invalid())?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) fn controls(artist: Uuid, releases: &BTreeMap<Uuid, DiscographyItem>) -> String {
    if !local_controls() {
        return String::new();
    }
    let mut groups: Vec<_> = releases.values().collect();
    groups.sort_by_key(|g| {
        (
            g.confidence.unwrap_or(101),
            std::cmp::Reverse(g.date.as_deref()),
            &g.title,
        )
    });
    let mut html = format!(
        r#"<details class="review js-only" id="review"><summary>Review editions {}</summary>
    <p>Compare releases from this artist. Scores describe matching evidence on a scale of 100. Lower scores appear first.</p>
    <form data-review="/catalog/{artist}/grouping">
    <input type="search" aria-label="Find editions" placeholder="Find a release or provider…" maxlength="160">
    <div class="edition-list">"#,
        icon("right")
    );
    let mut seen = BTreeSet::new();
    for group in groups {
        let score = match group.confidence {
            Some(_)
                if group
                    .grouped_by
                    .contains(&heya_metadata_api::GroupingEvidence::OperatorReview) =>
            {
                "Reviewed".to_owned()
            }
            Some(n) => format!("Evidence {n}/100"),
            None => "Single entry".to_owned(),
        };
        write!(
            html,
            r#"<fieldset><legend>{} <span>{score}</span></legend>"#,
            esc(&group.title)
        )
        .unwrap();
        if !group.grouped_by.is_empty() {
            write!(html, "<p>{}</p>", basis(group)).unwrap();
        }
        for l in &group.versions {
            if let Some(id) = l.entity_id
                && seen.insert(id)
            {
                write!(html,r#"<label><input type="checkbox" value="{id}"><span>{}</span><strong>{}</strong><time>{}</time></label>"#,esc(provider(l)),esc(&l.title),esc(l.date.as_deref().unwrap_or("Undated"))).unwrap();
            }
        }
        html.push_str("</fieldset>");
    }
    html.push_str(r#"</div><p class="review-empty" hidden>No editions match this search.</p>
    <input name="reason" type="text" aria-label="Reason for change" placeholder="Reason for the change" required maxlength="500">
    <div class="review-actions"><button type="submit" class="action" value="join" disabled>Group selected</button>
    <button type="submit" value="separate" disabled>Separate</button><button type="submit" value="reset" disabled>Use automatic matching</button>
    <output aria-live="polite">Select editions to review</output></div></form></details>"#);
    html
}

pub(super) async fn collect(
    pool: &PgPool,
    artist: Uuid,
    links: &mut Vec<Link>,
    known: &BTreeSet<Uuid>,
) -> Result<BTreeMap<Uuid, DiscographyItem>, ApiError> {
    let mut groups = BTreeMap::new();
    if let Some(discography) = music::read(pool, artist)
        .await
        .map_err(ApiError::unavailable)?
    {
        links.retain(|l| !matches!(l.relation.as_str(), "release_group" | "store_release"));
        for mut release in discography.items {
            // Use the published album group as the common landing page. An
            // unfilled group must never displace a cached store album.
            if let Some(i) = release.versions.iter().position(|v| {
                v.relation == "release_group" && v.entity_id.is_some_and(|id| known.contains(&id))
            }) {
                release.versions.swap(0, i);
            }
            let Some(id) = release.versions.first().and_then(|l| l.entity_id) else {
                continue;
            };
            links.push(Link {
                relation: release.category.clone(),
                entity_id: Some(id),
                ..Default::default()
            });
            groups.insert(id, release);
        }
    }
    Ok(groups)
}

fn provider(l: &Link) -> &str {
    ui::provider(
        l.source
            .as_deref()
            .or_else(|| l.target.as_ref().map(|t| t.scheme.as_str()))
            .unwrap_or("Catalogue"),
    )
}

pub(super) fn card(
    artist: Uuid,
    release: &DiscographyItem,
    art: Option<String>,
    saved: bool,
) -> String {
    let primary = &release.versions[0];
    let id = primary.entity_id.expect("discography identity");
    let href = if !saved
        && !local_controls()
        && crate::musicbrainz::read_enabled()
        && crate::musicbrainz::clickhouse_enabled()
        && let Some(group) = release
            .versions
            .iter()
            .filter_map(|v| v.target.as_ref())
            .find_map(|r| {
                if r.kind == "release_group" && r.scheme == "musicbrainz" {
                    catalog::music::mbid(&r.value)
                } else {
                    None
                }
            }) {
        format!("/music/brainz/release-group/{group}")
    } else {
        format!("/catalog/{id}?from={artist}")
    };
    let photo = art
        .or_else(|| {
            release
                .versions
                .iter()
                .filter(|l| l.image.is_some())
                .find_map(sections::link_image)
        })
        .or_else(|| sections::link_image(primary));
    let image = photo
        .map(|src| poster(Some(&src), "release", true))
        .unwrap_or_else(|| vinyl(&release.title));
    let mut providers = BTreeSet::new();
    let mut options = String::new();
    for version in &release.versions {
        if version.entity_id.is_some() && providers.insert(provider(version)) {
            write!(
                options,
                r#"<span hidden data-provider="{}"></span>"#,
                esc(provider(version))
            )
            .unwrap();
        }
    }
    let subtitle = release
        .aliases
        .iter()
        .find(|alias| music::eastern(alias) != music::eastern(&release.title))
        .map(|s| format!(r#"<span class="native-title">{}</span>"#, esc(s)))
        .unwrap_or_default();
    let date = release
        .date
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|d| format!("<time>{}</time> · ", esc(d)))
        .unwrap_or_default();
    let description = if providers.len() > 1 {
        plural(providers.len(), "source")
    } else {
        esc(provider(primary))
    };
    let names = release
        .aliases
        .iter()
        .chain(release.versions.iter().map(|l| &l.title))
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        r#"<li data-aliases="{}"><a href="{href}">{image}<span class="item-info"><b>{}</b>{subtitle}<small>{date}<span class="version-count">{description}</span></small></span></a>{options}</li>"#,
        esc(&names),
        esc(&release.title)
    )
}

fn basis(release: &DiscographyItem) -> String {
    use heya_metadata_api::GroupingEvidence::*;
    let labels = release
        .grouped_by
        .iter()
        .map(|basis| match basis {
            SharedIdentity => "shared identifier",
            AlbumLink => "explicit album link",
            TitleAndYear => "title and year",
            EditionLabel => "edition label",
            CorroboratedYear => "release year confirmed by multiple sources",
            TrackSequence => "track order and durations",
            ProductCode => "matching UPC or EAN and title",
            LocalizedAlias => "alternate title",
            CrossScriptDate => "unique date and format across writing systems",
            OperatorReview => "manual review",
        })
        .collect::<Vec<_>>();
    labels.join(" · ")
}
