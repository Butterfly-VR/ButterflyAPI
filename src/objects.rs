use crate::ApiError;
use crate::AppState;
use crate::CacheEntry;
use crate::ErrorCode;
use crate::ErrorInfo;
use crate::auth::check_auth;
use crate::file_cache;
use crate::models;
use crate::models::Bucket;
use crate::models::Object;
use crate::models::ObjectPublicity;
use crate::schema::licenses;
use crate::schema::objects;
use crate::schema::tags;
use crate::schema::users;
use aws_sdk_s3::Client;
use aws_sdk_s3::primitives::ByteStream;
use axum::Extension;
use axum::body::Body;
use axum::extract::Path;
use axum::extract::State;
use axum::http::StatusCode;
use axum::middleware;
use axum::{Json, Router, routing::get};
use bb8::PooledConnection;
use chrono::DateTime;
use chrono::Utc;
use diesel::dsl::sql;
use diesel::insert_into;
use diesel::prelude::*;
use diesel::sql_types::BigInt;
use diesel::update;
use diesel_async::AsyncConnection;
use diesel_async::AsyncPgConnection;
use diesel_async::RunQueryDsl;
use diesel_async::pooled_connection::AsyncDieselConnectionManager;
use futures_util::TryStreamExt;
use moka::future::Cache;
use serde::Deserialize;
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::spawn;
use uuid::Uuid;

const OBJECT_INFO_ROUTE: &str = "/{object_type}/{uuid}";
const OBJECT_DOWNLOAD_ROUTE: &str = constcat::concat!(OBJECT_INFO_ROUTE, "/epck");
const OBJECT_SERVER_VARIANT_DOWNLOAD_ROUTE: &str = constcat::concat!(OBJECT_INFO_ROUTE, "/server");
const OBJECT_IMAGE_ROUTE: &str = constcat::concat!(OBJECT_INFO_ROUTE, "/image");
const OBJECT_DELETE_ROUTE: &str = constcat::concat!(OBJECT_INFO_ROUTE, "/delete");
const MAX_TOTAL_UPLOADED_KB: i64 = 1024 * 1024;
const MAX_OBJECT_SIZE_KB: i64 = 1024 * 1024;
const MAX_OBJECTS_PER_USER: i64 = 100;

#[derive(Deserialize)]
pub struct ObjectUpload {
    name: String,
    description: String,
    tags: Vec<String>,
    flags: Vec<bool>,
    publicity: String,
    license: String,
    encryption_key: Vec<u8>,
    encryption_iv: Vec<u8>,
}

pub async fn create_or_update_object(
    State(state): State<Arc<AppState>>,
    Path((object_type, object_id)): Path<(models::ObjectType, Uuid)>,
    Extension(user_id): Extension<Uuid>,
    Json(json): Json<ObjectUpload>,
) -> Result<(), ApiError> {
    let mut conn = state.pool.get().await?;

    if json.name.len() < 6
        || json.name.len() > 32
        || json.description.len() > 4096
        || json.license.len() > 1024 * 1024 * 10
    {
        return Err(ApiError::WithResponse(
            StatusCode::BAD_REQUEST,
            Json(ErrorInfo {
                error_code: ErrorCode::BadRequestLength,
                error_message: Some(String::from(
                    "Name or description was wrong length. This shouldnt happen",
                )),
            }),
        ));
    }

    for tag in &json.tags {
        if tag.len() < 3 || tag.len() > 32 {
            return Err(ApiError::WithResponse(
                StatusCode::BAD_REQUEST,
                Json(ErrorInfo {
                    error_code: ErrorCode::BadRequestLength,
                    error_message: Some(format!(
                        "Tag {tag} was wrong length. This shouldnt happen",
                    )),
                }),
            ));
        }
    }

    conn.transaction(async |conn| {
    {
        if let Some(object) = get_object_from_id(conn, object_id).await? {
            if object.object_type != object_type.as_ref() {
                return Err(ApiError::WithResponse(
                    StatusCode::BAD_REQUEST,
                    Json(ErrorInfo {
                        error_code: ErrorCode::AlreadyExists,
                        error_message: Some(format!(
                            "Incorrect object type for object with id {object_id:?}. Expected {object_type:?}, got {:?}.",
                            object.object_type
                        )),
                    }),
                ));
            }
            modify_object(conn, object, object_id, user_id, json).await?;
        } else {
            create_object(conn, object_type, object_id, user_id, json).await?;
        }

        Ok(())
    }
    })
    .await
}

async fn create_object(
    conn: &mut PooledConnection<'_, AsyncDieselConnectionManager<AsyncPgConnection>>,
    object_type: models::ObjectType,
    object_id: Uuid,
    user_id: Uuid,
    json: ObjectUpload,
) -> Result<(), ApiError> {
    if get_user_object_count(conn, user_id).await? > MAX_OBJECTS_PER_USER {
        return Err(ApiError::WithResponse(
            StatusCode::BAD_REQUEST,
            Json(ErrorInfo {
                error_code: ErrorCode::InsufficientSpace,
                error_message: Some(
                    "You have reached the maximum number of objects per user".to_owned(),
                ),
            }),
        ));
    }

    if objects::table
        .count()
        .filter(objects::name.eq(&json.name))
        .first::<i64>(conn)
        .await?
        != 0
    {
        return Err(ApiError::WithResponse(
            StatusCode::BAD_REQUEST,
            Json(ErrorInfo {
                error_code: ErrorCode::AlreadyExists,
                error_message: Some("An object with that name already exists".to_owned()),
            }),
        ));
    }

    let license = if let Some(license_number) = get_license_from_text(conn, &json.license).await? {
        license_number
    } else {
        insert_into(licenses::table)
            .values((
                licenses::text.eq(&json.license),
                licenses::id.eq(uuid::Uuid::new_v4()),
            ))
            .returning(licenses::id)
            .get_result::<Uuid>(conn)
            .await?
    };

    let object = Object::new(
        object_id,
        json.name.clone(),
        json.description.clone(),
        json.flags.iter().map(|f| Some(*f)).collect::<Vec<_>>(),
        user_id,
        object_type.as_ref().to_string(),
        json.publicity.clone(),
        json.encryption_key.clone(),
        json.encryption_iv.clone(),
        license,
    );

    diesel::insert_into(objects::table)
        .values(object)
        .execute(conn)
        .await?;

    insert_into(tags::table)
        .values(
            &json
                .tags
                .iter()
                .map(|tag| (tags::tag.eq(tag), tags::object.eq(object_id)))
                .collect::<Vec<_>>(),
        )
        .execute(conn)
        .await?;
    Ok(())
}

async fn modify_object(
    conn: &mut PooledConnection<'_, AsyncDieselConnectionManager<AsyncPgConnection>>,
    object: Object,
    object_id: Uuid,
    user_id: Uuid,
    json: ObjectUpload,
) -> Result<(), ApiError> {
    if object.creator != user_id {
        return Err(ApiError::WithResponse(
            StatusCode::FORBIDDEN,
            Json(ErrorInfo {
                error_code: ErrorCode::InsufficientPermissions,
                error_message: Some("You do not have permission to edit this object.".to_owned()),
            }),
        ));
    }

    // delete all previous tags before readding
    // would probably be faster to get existing tags and only delete / insert the diff
    diesel::delete(tags::table)
        .filter(tags::object.eq(object_id))
        .execute(conn)
        .await?;

    let mut new_object: Object = object;

    new_object.name = json.name;
    new_object.description = json.description;
    new_object.publicity = json.publicity;
    new_object.flags = json.flags.into_iter().map(Some).collect();
    new_object.encryption_key = json.encryption_key;
    new_object.encryption_iv = json.encryption_iv;

    new_object.updated_at = Utc::now();

    // if users deletes and then uploads to same id, we need to clear delete at
    new_object.delete_at = None;

    if let Some(license_number) = get_license_from_text(conn, &json.license).await? {
        new_object.license = license_number;
    } else {
        new_object.license = insert_into(licenses::table)
            .values((
                licenses::text.eq(&json.license),
                licenses::id.eq(Uuid::new_v4()),
            ))
            .returning(licenses::id)
            .get_result::<Uuid>(conn)
            .await?;
    }

    insert_into(tags::table)
        .values(
            &json
                .tags
                .iter()
                .map(|tag| (tags::tag.eq(tag), tags::object.eq(object_id)))
                .collect::<Vec<_>>(),
        )
        .execute(conn)
        .await?;

    diesel::update(objects::table)
        .filter(objects::id.eq(object_id))
        .set(new_object)
        .execute(conn)
        .await?;
    Ok(())
}

#[derive(Serialize)]
pub struct ObjectInfo {
    pub id: Uuid,
    pub name: String,
    pub description: String,
    pub flags: Vec<bool>,
    pub updated_at: u64,
    pub created_at: u64,
    pub object_size: i64,
    pub image_size: i64,
    pub creator: Uuid,
    pub object_type: String,
    pub publicity: String,
    pub license: String,
    pub encryption_key: Vec<u8>,
    pub encryption_iv: Vec<u8>,
    pub tags: Vec<String>,
}

impl ObjectInfo {
    pub fn from_object(object: Object, license: String, tags: Vec<String>) -> Self {
        Self {
            id: object.id,
            name: object.name,
            description: object.description,
            flags: object
                .flags
                .iter()
                .map(|x| x.unwrap_or(false))
                .collect::<Vec<bool>>(),
            updated_at: object.updated_at.timestamp().unsigned_abs(), // should never be before the epoch
            created_at: object.created_at.timestamp().unsigned_abs(),
            object_size: object.object_size,
            image_size: object.image_size,
            creator: object.creator,
            object_type: object.object_type,
            publicity: object.publicity,
            license,
            encryption_iv: object.encryption_iv,
            encryption_key: object.encryption_key,
            tags,
        }
    }
}

pub async fn get_total_uploaded_kb(
    conn: &mut PooledConnection<'_, AsyncDieselConnectionManager<AsyncPgConnection>>,
    user_id: Uuid,
) -> Result<i64, ApiError> {
    let total_uploaded_objects_kb = objects::table
        .select(
            sql::<BigInt>("CAST(")
                .bind(diesel::dsl::sum(objects::object_size))
                .sql(" AS BIGINT)"),
        )
        .filter(objects::creator.eq(user_id))
        .filter(objects::publicity.ne(ObjectPublicity::Public.as_ref()))
        .first::<i64>(conn)
        .await
        .unwrap_or(0);
    let total_uploaded_images_kb = objects::table
        .select(
            sql::<BigInt>("CAST(")
                .bind(diesel::dsl::sum(objects::image_size))
                .sql(" AS BIGINT)"),
        )
        .filter(objects::creator.eq(user_id))
        .filter(objects::publicity.ne(ObjectPublicity::Public.as_ref()))
        .first::<i64>(conn)
        .await
        .unwrap_or(0);
    Ok(total_uploaded_objects_kb + total_uploaded_images_kb)
}

pub async fn get_license_from_text(
    conn: &mut PooledConnection<'_, AsyncDieselConnectionManager<AsyncPgConnection>>,
    text: &str,
) -> Result<Option<Uuid>, ApiError> {
    Ok(licenses::table
        .select(licenses::id)
        .filter(licenses::text.eq(text))
        .first::<Uuid>(conn)
        .await
        .optional()?)
}

pub async fn get_user_object_count(
    conn: &mut PooledConnection<'_, AsyncDieselConnectionManager<AsyncPgConnection>>,
    user_id: Uuid,
) -> Result<i64, ApiError> {
    Ok(objects::table
        .select(diesel::dsl::count(objects::id))
        .inner_join(users::table.on(users::id.eq(objects::creator)))
        .filter(users::id.eq(user_id))
        .first::<i64>(conn)
        .await
        .optional()?
        .unwrap_or(0))
}

pub async fn get_object_info_from_id(
    conn: &mut PooledConnection<'_, AsyncDieselConnectionManager<AsyncPgConnection>>,
    object_id: Uuid,
) -> Result<ObjectInfo, ApiError> {
    let object: Option<(Object, String)> = objects::table
        .inner_join(licenses::table)
        .select((Object::as_select(), licenses::text))
        .filter(objects::id.eq(object_id))
        .first::<(Object, String)>(conn)
        .await
        .optional()?;

    let Some((object, license)) = object else {
        return Err(ApiError::WithCode(StatusCode::NOT_FOUND));
    };

    let tags = tags::table
        .select(tags::tag)
        .filter(tags::object.eq(object.id))
        .load::<String>(conn)
        .await?;
    Ok(ObjectInfo::from_object(object, license, tags))
}

pub async fn get_object_from_id(
    conn: &mut PooledConnection<'_, AsyncDieselConnectionManager<AsyncPgConnection>>,
    object_id: Uuid,
) -> Result<Option<Object>, ApiError> {
    Ok(objects::table
        .inner_join(licenses::table)
        .select(Object::as_select())
        .filter(objects::id.eq(object_id))
        .first::<Object>(conn)
        .await
        .optional()?)
}

async fn try_get_object_from_cache(
    cache: &Cache<Uuid, CacheEntry>,
    conn: &mut PooledConnection<'_, AsyncDieselConnectionManager<AsyncPgConnection>>,
    object_id: Uuid,
) -> Result<Option<Body>, ApiError> {
    if let Some(cache_entry) = cache.get(&object_id).await {
        if objects::table
            .select(objects::updated_at)
            .find(object_id)
            .first::<DateTime<Utc>>(conn)
            .await?
            < cache_entry.cached_at
        {
            return Ok(Some(Body::from_stream(file_cache::CacheFileStream::new(
                cache_entry.file,
            ))));
        }
        cache.invalidate(&object_id).await;
    }
    Ok(None)
}

async fn get_s3_object_stream(
    s3_client: &aws_sdk_s3::Client,
    bucket: String,
    object_id: String,
) -> Result<Body, ApiError> {
    let x = s3_client
        .get_object()
        .bucket(bucket)
        .key(object_id)
        .send()
        .await?
        .body
        .into_async_read();
    Ok(Body::from_stream(tokio_util::io::ReaderStream::new(x)))
}

async fn delete_s3_object(
    s3_client: &aws_sdk_s3::Client,
    bucket: &str,
    object_id: String,
) -> Result<(), ApiError> {
    s3_client
        .delete_object()
        .bucket(bucket)
        .key(object_id)
        .send()
        .await?;
    Ok(())
}

async fn mark_object_updated(
    conn: &mut PooledConnection<'_, AsyncDieselConnectionManager<AsyncPgConnection>>,
    object_id: Uuid,
) -> Result<(), ApiError> {
    diesel::update(objects::table)
        .filter(objects::id.eq(&object_id))
        .set((objects::verified.eq(false),))
        .execute(conn)
        .await?;
    Ok(())
}

enum SizeTarget {
    Object,
    Image,
}

async fn update_object_size(
    s3_client: &aws_sdk_s3::Client,
    conn: &mut PooledConnection<'_, AsyncDieselConnectionManager<AsyncPgConnection>>,
    object_id: Uuid,
    enum_str: &str,
    target: SizeTarget,
) -> Result<(), ApiError> {
    match target {
        SizeTarget::Object => {
            diesel::update(objects::table)
                .filter(objects::id.eq(&object_id))
                .set((
                    objects::object_size.eq(s3_client
                        .head_object()
                        .bucket(enum_str)
                        .key(object_id.to_string())
                        .send()
                        .await?
                        .content_length()
                        .unwrap_or(MAX_OBJECT_SIZE_KB)),
                    objects::updated_at.eq(diesel::dsl::now),
                ))
                .execute(conn)
                .await?;
        }
        SizeTarget::Image => {
            diesel::update(objects::table)
                .filter(objects::id.eq(&object_id))
                .set((
                    objects::image_size.eq(s3_client
                        .head_object()
                        .bucket(enum_str)
                        .key(object_id.to_string())
                        .send()
                        .await?
                        .content_length()
                        .unwrap_or(MAX_OBJECT_SIZE_KB)),
                    objects::updated_at.eq(diesel::dsl::now),
                ))
                .execute(conn)
                .await?;
        }
    }
    Ok(())
}

pub async fn get_object_info(
    state: State<Arc<AppState>>,
    Extension(user): Extension<Uuid>,
    Path((object_type, object_id)): Path<(models::ObjectType, Uuid)>,
) -> Result<Json<ObjectInfo>, ApiError> {
    let mut conn = state.pool.get().await?;

    if let Some((object, license)) = objects::table
        .inner_join(licenses::table)
        .select((Object::as_select(), licenses::text))
        .filter(objects::id.eq(&object_id))
        .filter(objects::object_type.eq(object_type.as_ref()))
        .filter(objects::delete_at.is_null())
        .filter(objects::verified.eq(true).or(objects::creator.eq(user)))
        .first::<(Object, String)>(&mut conn)
        .await
        .optional()?
    {
        let tags = tags::table
            .select(tags::tag)
            .filter(tags::object.eq(object.id))
            .load::<String>(&mut conn)
            .await?;
        Ok(Json(ObjectInfo::from_object(object, license, tags)))
    } else {
        Err(ApiError::WithResponse(
            StatusCode::NOT_FOUND,
            Json(ErrorInfo {
                error_code: ErrorCode::DosentExist,
                error_message: None,
            }),
        ))
    }
}

pub async fn get_object_file(
    State(state): State<Arc<AppState>>,
    Path((object_type, object_id)): Path<(models::ObjectType, Uuid)>,
) -> Result<Body, ApiError> {
    let enum_str: &'static str = object_type.as_bucket_str(Bucket::Base);

    let mut conn = state.pool.get().await?;
    if let Some(body) = try_get_object_from_cache(&state.object_cache, &mut conn, object_id).await?
    {
        return Ok(body);
    }

    // todo: check if getting from s3 twice is actually faster than caching and then returning that cached file

    let thread_state = state.clone();
    std::mem::drop(spawn(async move {
        let _ = file_cache::cache_object(
            &thread_state.s3_client,
            &thread_state.object_cache,
            object_id,
            enum_str,
        )
        .await;
    }));

    get_s3_object_stream(
        &state.s3_client,
        enum_str.to_string(),
        object_id.to_string(),
    )
    .await
}

pub async fn change_object_file(
    state: State<Arc<AppState>>,
    Path((object_type, object_id)): Path<(models::ObjectType, Uuid)>,
    Extension(user_id): Extension<Uuid>,
    body: Body,
) -> Result<(), ApiError> {
    let mut conn = state.pool.get().await?;

    if let Some(object) = get_object_from_id(&mut conn, object_id).await?
        && object.object_type == object_type.as_ref()
    {
        if object.creator != user_id {
            return Err(ApiError::WithResponse(
                StatusCode::FORBIDDEN,
                Json(ErrorInfo {
                    error_code: ErrorCode::InsufficientPermissions,
                    error_message: Some("You do not own this object.".to_owned()),
                }),
            ));
        }

        state.object_cache.invalidate(&object_id).await;

        let enum_str: &'static str = object_type.as_bucket_str(Bucket::Base);
        let total_uploaded_kb = get_total_uploaded_kb(&mut conn, user_id).await?;

        // must be visible before upload starts
        mark_object_updated(&mut conn, object_id).await?;

        let stream = body.into_data_stream();
        upload_object_stream(
            &state.s3_client,
            enum_str,
            &object_id.to_string(),
            &mut tokio_util::io::StreamReader::new(stream.map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "no error handling here")
            })),
            (MAX_TOTAL_UPLOADED_KB - total_uploaded_kb).min(MAX_OBJECT_SIZE_KB),
        )
        .await?;

        if let Err(e) = update_object_size(
            &state.s3_client,
            &mut conn,
            object_id,
            enum_str,
            SizeTarget::Object,
        )
        .await
        {
            // delete the object from S3 if the transaction fails
            // discard error to avoid masking the original cause
            let _ = delete_s3_object(&state.s3_client, enum_str, object_id.to_string()).await;
            return Err(e);
        }

        state.server_variant_cache.invalidate(&object.id).await;

        let server_enum_str = object_type.as_bucket_str(Bucket::ServerVariant);

        delete_s3_object(&state.s3_client, server_enum_str, object_id.to_string()).await?;
    } else {
        return Err(ApiError::WithResponse(
            StatusCode::NOT_FOUND,
            Json(ErrorInfo {
                error_code: ErrorCode::DosentExist,
                error_message: None,
            }),
        ));
    }

    Ok(())
}

pub async fn get_object_server_variant_file(
    State(state): State<Arc<AppState>>,
    Path((object_type, object_id)): Path<(models::ObjectType, Uuid)>,
) -> Result<Body, ApiError> {
    let enum_str: &'static str = object_type.as_bucket_str(Bucket::ServerVariant);

    let mut conn = state.pool.get().await?;
    if let Some(body) =
        try_get_object_from_cache(&state.server_variant_cache, &mut conn, object_id).await?
    {
        return Ok(body);
    }

    // todo: check if getting from s3 twice is actually faster than caching and then returning that cached file

    let thread_state = state.clone();
    std::mem::drop(spawn(async move {
        let _ = file_cache::cache_object(
            &thread_state.s3_client,
            &thread_state.server_variant_cache,
            object_id,
            enum_str,
        )
        .await;
    }));

    get_s3_object_stream(
        &state.s3_client,
        enum_str.to_string(),
        object_id.to_string(),
    )
    .await
}

pub async fn get_object_image(
    State(state): State<Arc<AppState>>,
    Path((object_type, object_id)): Path<(models::ObjectType, Uuid)>,
) -> Result<Body, ApiError> {
    let enum_str: &'static str = object_type.as_bucket_str(Bucket::Image);

    let mut conn = state.pool.get().await?;
    if let Some(body) = try_get_object_from_cache(&state.image_cache, &mut conn, object_id).await? {
        return Ok(body);
    }

    // todo: check if getting from s3 twice is actually faster than caching and then returning that cached file

    let thread_state = state.clone();
    std::mem::drop(spawn(async move {
        let _ = file_cache::cache_object(
            &thread_state.s3_client,
            &thread_state.image_cache,
            object_id,
            enum_str,
        )
        .await;
    }));

    get_s3_object_stream(
        &state.s3_client,
        enum_str.to_string(),
        object_id.to_string(),
    )
    .await
}

pub async fn change_object_image(
    state: State<Arc<AppState>>,
    Path((object_type, object_id)): Path<(models::ObjectType, Uuid)>,
    Extension(user_id): Extension<Uuid>,
    body: Body,
) -> Result<(), ApiError> {
    let mut conn = state.pool.get().await?;

    if let Some(object) = get_object_from_id(&mut conn, object_id).await?
        && object.object_type == object_type.as_ref()
    {
        if object.creator != user_id {
            return Err(ApiError::WithResponse(
                StatusCode::FORBIDDEN,
                Json(ErrorInfo {
                    error_code: ErrorCode::InsufficientPermissions,
                    error_message: Some("You do not own this object.".to_owned()),
                }),
            ));
        }

        state.image_cache.invalidate(&object_id).await;

        let enum_str: &'static str = object_type.as_bucket_str(Bucket::Image);
        let total_uploaded_kb = get_total_uploaded_kb(&mut conn, user_id).await?;

        let stream = body.into_data_stream();
        upload_object_stream(
            &state.s3_client,
            enum_str,
            &object_id.to_string(),
            &mut tokio_util::io::StreamReader::new(stream.map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "no error handling here")
            })),
            (MAX_TOTAL_UPLOADED_KB - total_uploaded_kb).min(MAX_OBJECT_SIZE_KB),
        )
        .await?;

        if let Err(e) = update_object_size(
            &state.s3_client,
            &mut conn,
            object_id,
            enum_str,
            SizeTarget::Image,
        )
        .await
        {
            // delete the object from S3 if the transaction fails
            // discard error to avoid masking the original cause
            let _ = delete_s3_object(&state.s3_client, enum_str, object_id.to_string()).await;
            return Err(e);
        }
    } else {
        return Err(ApiError::WithResponse(
            StatusCode::NOT_FOUND,
            Json(ErrorInfo {
                error_code: ErrorCode::DosentExist,
                error_message: None,
            }),
        ));
    }

    Ok(())
}

pub async fn upload_object_stream<S: AsyncRead + Unpin + Send>(
    client: &Client,
    bucket: &str,
    key: &str,
    stream: &mut S,
    max_object_size: i64,
) -> Result<(), ApiError> {
    // 10MB
    const CHUNK_SIZE: usize = 10 * 1024 * 1024;
    const MAX_PUT_SIZE: usize = CHUNK_SIZE * 2;

    let max_object_size = usize::try_from(max_object_size).unwrap_or_default();

    // dont bother with multipart if smaller than MAX_PUT_SIZE
    let mut first_chunk = vec![0u8; MAX_PUT_SIZE];

    let mut total_read_size: usize = 0;
    loop {
        let read_size: usize = stream.read(&mut first_chunk[total_read_size..]).await?;
        if read_size == 0 {
            break;
        }
        total_read_size += read_size;

        if total_read_size == MAX_PUT_SIZE {
            break;
        }
    }
    first_chunk.truncate(total_read_size);

    if first_chunk.len() < MAX_PUT_SIZE {
        if first_chunk.len() / 1024 > max_object_size {
            return Err(ApiError::WithResponse(
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorInfo {
                    error_code: ErrorCode::InsufficientSpace,
                    error_message: Some(format!(
                        "Not enough space: {} kb available, {} kb required",
                        max_object_size,
                        first_chunk.len() / 1024
                    )),
                }),
            ));
        }
        client
            .put_object()
            .bucket(bucket)
            .key(key)
            .body(ByteStream::from(first_chunk))
            .send()
            .await?;
        return Ok(());
    }

    let mut object_size: usize = first_chunk.len();

    let multipart_upload = client
        .create_multipart_upload()
        .bucket(bucket)
        .key(key)
        .send()
        .await?;
    let upload_id = multipart_upload
        .upload_id
        .ok_or(ApiError::WithCode(StatusCode::INTERNAL_SERVER_ERROR))?;

    let mut parts: Vec<aws_sdk_s3::types::CompletedPart> = vec![];

    for chunk in first_chunk.as_chunks::<CHUNK_SIZE>().0 {
        object_size += CHUNK_SIZE;
        #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
        let part_number = parts.len() as i32 + 1;
        let part = client
            .upload_part()
            .bucket(bucket)
            .key(key)
            .part_number(part_number)
            .upload_id(&upload_id)
            .body(ByteStream::from(chunk.to_vec()))
            .send()
            .await?;
        let part = aws_sdk_s3::types::CompletedPart::builder()
            .e_tag(
                part.e_tag()
                    .ok_or(ApiError::WithCode(StatusCode::INTERNAL_SERVER_ERROR))?,
            )
            .part_number(part_number)
            .build();
        parts.push(part);
    }

    let remainder = first_chunk.as_chunks::<CHUNK_SIZE>().1;
    let remainder_len = remainder.len();
    let mut chunk = remainder.to_vec();
    chunk.resize(CHUNK_SIZE, 0);
    let mut total_read_size = remainder_len;

    loop {
        loop {
            let read_size: usize = stream.read(&mut chunk[total_read_size..]).await?;
            if read_size == 0 {
                break;
            }
            total_read_size += read_size;
            if total_read_size == CHUNK_SIZE {
                break;
            }
        }
        chunk.resize(total_read_size, 0);
        object_size += total_read_size;

        if object_size / 1024 > max_object_size {
            client
                .abort_multipart_upload()
                .bucket(bucket)
                .key(key)
                .upload_id(&upload_id)
                .send()
                .await?;
            return Err(ApiError::WithResponse(
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorInfo {
                    error_code: ErrorCode::InsufficientSpace,
                    error_message: Some(format!(
                        "Not enough space: {} kb available, {} kb required",
                        max_object_size,
                        object_size / 1024
                    )),
                }),
            ));
        }

        if chunk.is_empty() {
            break;
        }

        #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
        let part_number = parts.len() as i32 + 1;

        let part = client
            .upload_part()
            .bucket(bucket)
            .key(key)
            .part_number(part_number)
            .upload_id(&upload_id)
            .body(ByteStream::from(chunk))
            .send()
            .await?;
        let part = aws_sdk_s3::types::CompletedPart::builder()
            .e_tag(
                part.e_tag()
                    .ok_or(ApiError::WithCode(StatusCode::INTERNAL_SERVER_ERROR))?,
            )
            .part_number(part_number)
            .build();
        parts.push(part);

        chunk = vec![0u8; CHUNK_SIZE];
        total_read_size = 0;
    }

    let completed_multipart_upload = aws_sdk_s3::types::CompletedMultipartUpload::builder()
        .set_parts(Some(parts))
        .build();
    if client
        .complete_multipart_upload()
        .bucket(bucket)
        .key(key)
        .upload_id(&upload_id)
        .multipart_upload(completed_multipart_upload)
        .send()
        .await
        .is_err()
    {
        client
            .abort_multipart_upload()
            .bucket(bucket)
            .key(key)
            .upload_id(&upload_id)
            .send()
            .await?;
        return Err(ApiError::WithCode(StatusCode::INTERNAL_SERVER_ERROR));
    }

    Ok(())
}

pub async fn delete_object(
    state: State<Arc<AppState>>,
    Path((object_type, object_id)): Path<(models::ObjectType, Uuid)>,
    Extension(user_id): Extension<Uuid>,
) -> Result<(), ApiError> {
    const DELETION_GRACE_PERIOD: Duration = Duration::from_hours(24 * 7);

    let mut conn = state.pool.get().await?;

    if let Some(object) = objects::table
        .select(Object::as_select())
        .filter(objects::id.eq(&object_id))
        .filter(objects::object_type.eq(object_type.as_ref()))
        .filter(objects::delete_at.is_null())
        .first::<Object>(&mut conn)
        .await
        .optional()?
    {
        if object.creator == user_id {
            update(objects::table)
                .filter(objects::id.eq(&object_id))
                .set((
                    objects::delete_at.eq(Utc::now() + DELETION_GRACE_PERIOD),
                    objects::updated_at.eq(Utc::now()),
                ))
                .execute(&mut conn)
                .await?;
            Ok(())
        } else {
            Err(ApiError::WithResponse(
                StatusCode::FORBIDDEN,
                Json(ErrorInfo {
                    error_code: ErrorCode::InsufficientPermissions,
                    error_message: Some("You are not authorized to delete this object".to_string()),
                }),
            ))
        }
    } else {
        Err(ApiError::WithResponse(
            StatusCode::NOT_FOUND,
            Json(ErrorInfo {
                error_code: ErrorCode::DosentExist,
                error_message: Some("This object does not exist".to_string()),
            }),
        ))
    }
}

pub fn objects_router(app_state: Arc<AppState>) -> Router {
    Router::new()
        .route(
            OBJECT_INFO_ROUTE,
            get(get_object_info).post(create_or_update_object),
        )
        .route(
            OBJECT_DOWNLOAD_ROUTE,
            get(get_object_file).post(change_object_file),
        )
        .route(
            OBJECT_SERVER_VARIANT_DOWNLOAD_ROUTE,
            get(get_object_server_variant_file),
        )
        .route(
            OBJECT_IMAGE_ROUTE,
            get(get_object_image).post(change_object_image),
        )
        .route(OBJECT_DELETE_ROUTE, get(delete_object))
        .layer(middleware::from_fn_with_state(
            app_state.clone(),
            check_auth,
        ))
        .with_state(app_state)
}
