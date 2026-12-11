use crate::ApiError;
use crate::AppState;
use crate::auth;
use crate::models::PublicUserInfo;
use crate::schema::instances;
use crate::schema::users;
use axum::Extension;
use axum::extract::Path;
use axum::extract::State;
use axum::http::StatusCode;
use axum::middleware;
use axum::{Json, Router, routing::get};
use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use serde::Deserialize;
use serde::Serialize;
use std::sync::Arc;
use uuid::Uuid;

const INSTANCE_API_ROUTE: &str = "/internal";
const INSTANCE_CLOSE_ROUTE: &str = constcat::concat!(INSTANCE_API_ROUTE, "/close_instance");
const INSTANCE_ID_ROUTE: &str = constcat::concat!(INSTANCE_API_ROUTE, "/instance_id");
const INSTANCE_USER_ROUTE: &str = constcat::concat!(INSTANCE_API_ROUTE, "/user/{user_id}");
const INSTANCE_OBJECT_ROUTE: &str = constcat::concat!(INSTANCE_API_ROUTE, "/object/{object_id}");
const INSTANCE_IDENTIFIER_VERIFY_ROUTE: &str =
    constcat::concat!(INSTANCE_API_ROUTE, "/verify_identifier/{identifier}");

pub async fn verify_instance_token() -> StatusCode {
    StatusCode::OK
}

#[derive(Serialize)]
pub struct InstanceId {
    id: Uuid,
}

pub async fn get_instance_id(Extension(id): Extension<Uuid>) -> Json<InstanceId> {
    Json(InstanceId { id })
}

pub async fn close_instance(
    State(state): State<Arc<AppState>>,
    Extension(id): Extension<Uuid>,
) -> Result<(), ApiError> {
    let mut conn = state.pool.get().await?;

    diesel::delete(instances::table)
        .filter(instances::id.eq(id))
        .execute(&mut conn)
        .await?;
    Ok(())
}

pub async fn get_user(
    State(state): State<Arc<AppState>>,
    Path(user_id): Path<Uuid>,
) -> Result<Json<PublicUserInfo>, ApiError> {
    let mut conn = state.pool.get().await?;

    let Some(user) = users::table
        .select(PublicUserInfo::as_select())
        .find(user_id)
        .first::<PublicUserInfo>(&mut conn)
        .await
        .optional()?
    else {
        return Err(ApiError::WithCode(StatusCode::NOT_FOUND));
    };

    Ok(Json(user))
}

pub async fn get_object(
    State(state): State<Arc<AppState>>,
    Path(object_id): Path<Uuid>,
) -> Result<Json<crate::objects::ObjectInfo>, ApiError> {
    let mut conn = state.pool.get().await?;

    crate::objects::get_object_info_from_id(&mut conn, object_id)
        .await
        .map(Json)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VerifyIdentifierResponse {
    user_id: Uuid,
}

async fn verify_identifier(
    Path(identifier): Path<String>,
    State(app_state): State<Arc<AppState>>,
) -> Result<Json<VerifyIdentifierResponse>, ApiError> {
    let mut conn = app_state.pool.get().await?;

    let mut out = [0u8; 8];
    if hex::decode_to_slice(identifier, &mut out).is_err() {
        return Err(ApiError::WithCode(StatusCode::BAD_REQUEST));
    }
    let identifier = out;

    let user_id = users::table
        .select(users::id)
        .filter(users::identifier.eq(&identifier))
        .first::<Uuid>(&mut conn)
        .await?;
    Ok(Json(VerifyIdentifierResponse { user_id }))
}

pub fn instance_api_router(app_state: Arc<AppState>) -> Router {
    Router::new()
        .route(INSTANCE_ID_ROUTE, get(get_instance_id))
        .route(INSTANCE_API_ROUTE, get(verify_instance_token))
        .route(INSTANCE_CLOSE_ROUTE, get(close_instance))
        .route(INSTANCE_USER_ROUTE, get(get_user))
        .route(INSTANCE_OBJECT_ROUTE, get(get_object))
        .route(INSTANCE_IDENTIFIER_VERIFY_ROUTE, get(verify_identifier))
        .layer(middleware::from_fn_with_state(
            app_state.clone(),
            auth::check_instance_auth,
        ))
        .with_state(app_state)
}
