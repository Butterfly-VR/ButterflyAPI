use bb8::PooledConnection;
use diesel::{ExpressionMethods, QueryDsl, delete};
use diesel_async::{
    AsyncConnection, AsyncPgConnection, RunQueryDsl,
    pooled_connection::AsyncDieselConnectionManager,
};

use crate::schema::{
    chat_session_messages, notifications, object_download_tokens, tokens, unverified_users, users,
};

pub async fn run_expiry_cleanup(
    conn: &mut PooledConnection<'_, AsyncDieselConnectionManager<AsyncPgConnection>>,
) {
    conn.transaction::<(), diesel::result::Error, _>(async |conn| {
        delete(users::table.filter(users::delete_at.le(diesel::dsl::now)))
            .execute(conn)
            .await?;

        delete(
            chat_session_messages::table
                .filter(chat_session_messages::delete_at.le(diesel::dsl::now)),
        )
        .execute(conn)
        .await?;

        delete(notifications::table.filter(notifications::expires.le(diesel::dsl::now)))
            .execute(conn)
            .await?;

        delete(unverified_users::table.filter(unverified_users::expires.le(diesel::dsl::now)))
            .execute(conn)
            .await?;

        delete(tokens::table.filter(tokens::expires.le(diesel::dsl::now)))
            .execute(conn)
            .await?;

        delete(
            object_download_tokens::table
                .filter(object_download_tokens::expiry.lt(diesel::dsl::now)),
        )
        .execute(conn)
        .await?;
        Ok(())
    })
    .await
    .unwrap();
}
