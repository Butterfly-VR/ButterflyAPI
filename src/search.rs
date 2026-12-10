use crate::ApiError;
use crate::AppState;
use crate::auth;
use crate::models::ObjectPublicity;
use crate::models::PublicUserInfo;
use crate::schema::objects;
use crate::schema::tags;
use crate::schema::users;
use axum::Extension;
use axum::extract::Path;
use axum::extract::State;
use axum::http::StatusCode;
use axum::middleware;
use axum::{Json, Router, routing::get};
use diesel::prelude::*;
use diesel_async::AsyncPgConnection;
use diesel_async::RunQueryDsl;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use strum_macros::AsRefStr;
use strum_macros::EnumString;
use strum_macros::IntoStaticStr;
use uuid::Uuid;

const SEARCH_ROUTE: &str = "/search/{query}";

#[derive(Serialize)]
pub struct ShortObject {
    id: Uuid,
    name: String,
}

impl From<(Uuid, String)> for ShortObject {
    fn from((id, name): (Uuid, String)) -> Self {
        Self { id, name }
    }
}

#[derive(Serialize)]
pub struct SearchResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub users: Option<Vec<PublicUserInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worlds: Option<Vec<ShortObject>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatars: Option<Vec<ShortObject>>,
}

#[derive(PartialEq, Eq, Debug, Clone, Copy, EnumString, AsRefStr, IntoStaticStr)]
pub enum FilterObjectTypes {
    World,
    Avatar,
    User,
}

#[derive(Debug, Clone, Copy)]
pub enum SortTypes {
    Name,
    CreatedAt,
    UpdatedAt,
    WeeklyUses,
}

#[derive(Debug, Clone, Copy)]
pub enum Filter {
    Invalid,
    Is(FilterObjectTypes),
    Creator(Uuid),
    SortBy(SortTypes),
}

fn parse_filters(filters_map: HashMap<&str, &str>) -> Vec<Filter> {
    let mut filters = Vec::with_capacity(filters_map.len());

    for filter in filters_map {
        match filter {
            ("is", type_str) => match type_str {
                "user" => filters.push(Filter::Is(FilterObjectTypes::User)),
                "world" => filters.push(Filter::Is(FilterObjectTypes::World)),
                "avatar" => filters.push(Filter::Is(FilterObjectTypes::Avatar)),
                _ => filters.push(Filter::Invalid),
            },

            ("creator", id) => {
                if let Ok(user) = Uuid::parse_str(id) {
                    filters.push(Filter::Creator(user));
                } else {
                    filters.push(Filter::Invalid);
                }
            }

            ("sort", sort) => match sort {
                "name" => filters.push(Filter::SortBy(SortTypes::Name)),
                "created_at" => filters.push(Filter::SortBy(SortTypes::CreatedAt)),
                "updated_at" => filters.push(Filter::SortBy(SortTypes::UpdatedAt)),
                "weekly_uses" => filters.push(Filter::SortBy(SortTypes::WeeklyUses)),
                _ => filters.push(Filter::Invalid),
            },

            _ => filters.push(Filter::Invalid),
        }
    }
    filters
}

pub async fn search(
    State(app_state): State<Arc<AppState>>,
    Path(query): Path<String>,
    Extension(user): Extension<Uuid>,
) -> Result<Json<SearchResult>, ApiError> {
    let (term, filters) = query
        .split_once('&')
        .ok_or(ApiError::WithCode(StatusCode::BAD_REQUEST))?;

    let filters = filters.split(',').filter(|x| !x.is_empty());

    let filters: HashMap<&str, &str> = filters
        .into_iter()
        .filter_map(|x| x.split_once(':'))
        .collect();

    let filters = parse_filters(filters);

    let mut conn = app_state.pool.get().await?;

    let mut search_result = SearchResult {
        users: None,
        worlds: None,
        avatars: None,
    };

    for filter in &filters {
        match filter {
            Filter::Is(FilterObjectTypes::User) => {
                search_result.users = Some(search_users(&filters, term, &mut conn).await);
                break;
            }
            Filter::Is(FilterObjectTypes::World) => {
                search_result.worlds = Some(
                    search_objects(FilterObjectTypes::World, &filters, term, &mut conn, user).await,
                );
                break;
            }
            Filter::Is(FilterObjectTypes::Avatar) => {
                search_result.avatars = Some(
                    search_objects(FilterObjectTypes::Avatar, &filters, term, &mut conn, user)
                        .await,
                );
                break;
            }
            _ => {}
        }
    }

    Ok(Json(search_result))
}

pub async fn search_objects(
    object_type: FilterObjectTypes,
    filters: &[Filter],
    search_term: &str,
    conn: &mut AsyncPgConnection,
    user: Uuid,
) -> Vec<ShortObject> {
    let mut query = objects::table
        .select((objects::id, objects::name))
        .distinct_on(objects::id)
        .left_join(tags::table)
        .inner_join(users::table.on(users::id.eq(objects::creator)))
        .filter(
            objects::name
                .like(format!("%{search_term}%"))
                .or(objects::description.like(format!("%{search_term}%")))
                .or(tags::tag.eq(search_term))
                .or(users::username.like(format!("%{search_term}%"))),
        )
        .filter(objects::object_type.eq(object_type.as_ref()))
        .filter(
            objects::publicity
                .eq(ObjectPublicity::Public.as_ref())
                .or(objects::creator.eq(user)),
        )
        .filter(objects::verified.eq(true).or(objects::creator.eq(user)))
        .filter(objects::delete_at.is_null())
        .limit(500)
        .into_boxed();

    for filter in filters {
        match filter {
            Filter::Creator(owner) => {
                query = query.filter(users::id.eq(owner));
            }
            Filter::SortBy(sort_type) => match sort_type {
                SortTypes::Name => {
                    query = query.order(objects::name.asc());
                }
                SortTypes::CreatedAt => {
                    query = query.order(objects::created_at.desc());
                }
                _ => {}
            },
            _ => {}
        }
    }
    query
        .load::<(Uuid, String)>(conn)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(ShortObject::from)
        .collect()
}

pub async fn search_users(
    filters: &[Filter],
    search_term: &str,
    conn: &mut AsyncPgConnection,
) -> Vec<PublicUserInfo> {
    let mut query = users::table
        .select(PublicUserInfo::as_select())
        .distinct_on(users::id)
        .filter(users::username.like(format!("%{search_term}%")))
        .limit(100)
        .into_boxed();
    for filter in filters {
        match filter {
            Filter::SortBy(sort_type) => match sort_type {
                SortTypes::Name => {
                    query = query.order(users::username.asc());
                }
                _ => {}
            },
            _ => {}
        }
    }
    query.load::<PublicUserInfo>(conn).await.unwrap_or_default()
}

pub fn search_router(app_state: Arc<AppState>) -> Router {
    Router::new()
        .route(SEARCH_ROUTE, get(search))
        .layer(middleware::from_fn_with_state(
            app_state.clone(),
            auth::check_auth,
        ))
        .with_state(app_state)
}
