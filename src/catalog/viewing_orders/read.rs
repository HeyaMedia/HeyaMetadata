//! The stored orders, as media servers read them.

use anyhow::Result;
use heya_metadata_api::{
    OrderedCollection, OrderedKind, OrderedTitle, ViewingOrder, ViewingOrders,
};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(sqlx::FromRow)]
struct Row {
    collection: Uuid,
    name: String,
    order_id: i32,
    order_name: String,
    description: Option<String>,
    item: Uuid,
    kind: String,
    title: String,
    date: Option<String>,
    show_title: Option<String>,
    number: Option<i32>,
    first_episode: Option<i32>,
    last_episode: Option<i32>,
}

/// Every collection with an order that has titles.
pub(crate) async fn all(pool: &PgPool) -> Result<ViewingOrders> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT c.uuid AS collection, c.title AS name, o.id AS order_id, o.name AS order_name,
                o.description, i.uuid AS item, i.kind::text AS kind, i.title, i.date,
                h.title AS show_title, s.number, e.first_episode, e.last_episode
         FROM viewing_orders o
         JOIN items c ON c.id = o.collection_id
         JOIN viewing_order_items e ON e.order_id = o.id
         JOIN items i ON i.id = e.item_id
         LEFT JOIN seasons s ON s.item_id = i.id
         LEFT JOIN items h ON h.id = s.show_id
         ORDER BY c.title, c.id, o.position, o.id, e.position",
    )
    .fetch_all(pool)
    .await?;
    let mut collections: Vec<OrderedCollection> = Vec::new();
    let mut order = None;
    for row in rows {
        let kind = match row.kind.as_str() {
            "movie" => OrderedKind::Movie,
            "show" => OrderedKind::Show,
            "season" => OrderedKind::Season,
            _ => continue,
        };
        if collections.last().is_none_or(|c| c.id != row.collection) {
            collections.push(OrderedCollection {
                id: row.collection,
                name: row.name,
                orders: Vec::new(),
            });
            order = None;
        }
        let Some(collection) = collections.last_mut() else {
            continue;
        };
        if order != Some(row.order_id) {
            order = Some(row.order_id);
            collection.orders.push(ViewingOrder {
                name: row.order_name,
                description: row.description,
                items: Vec::new(),
            });
        }
        let title = match (row.show_title, row.number) {
            (Some(show), Some(number)) => format!("{show}: Season {number}"),
            _ => row.title,
        };
        if let Some(order) = collection.orders.last_mut() {
            order.items.push(OrderedTitle {
                id: row.item,
                kind,
                title,
                year: row.date.as_deref().and_then(|d| d.get(..4)?.parse().ok()),
                first_episode: row.first_episode,
                last_episode: row.last_episode,
            });
        }
    }
    Ok(ViewingOrders { collections })
}
