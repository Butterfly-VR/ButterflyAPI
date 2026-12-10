use bb8::PooledConnection;
use diesel::{ExpressionMethods, delete};
use diesel_async::{
    AsyncPgConnection, RunQueryDsl, pooled_connection::AsyncDieselConnectionManager,
};
use tracing::trace;
use uuid::Uuid;

use crate::{models::ObjectType, schema::objects};

pub async fn run_delete_objects(
    conn: &mut PooledConnection<'_, AsyncDieselConnectionManager<AsyncPgConnection>>,
    s3_client: aws_sdk_s3::Client,
) {
    const OBJECT_IMAGE_SUFFIX: &str = "-images";
    const SERVER_VARIANT_SUFFIX: &str = "-server";

    let object_list: Vec<(String, Uuid)> = delete(objects::table)
        .filter(objects::delete_at.le(diesel::dsl::now))
        .returning((objects::object_type, objects::id))
        .get_results::<(String, Uuid)>(conn)
        .await
        .unwrap();

    for (object_type, id) in object_list {
        trace!("deleting object {:?} from S3", id);
        let object_type: ObjectType = object_type.as_str().try_into().unwrap();

        let base_bucket: &str = object_type.into();
        let key = id;
        s3_client
            .delete_object()
            .bucket(base_bucket)
            .key(key)
            .send()
            .await
            .unwrap();

        let bucket = base_bucket.to_string() + OBJECT_IMAGE_SUFFIX;
        s3_client
            .delete_object()
            .bucket(bucket)
            .key(key)
            .send()
            .await
            .unwrap();

        let bucket = base_bucket.to_string() + SERVER_VARIANT_SUFFIX;
        s3_client
            .delete_object()
            .bucket(bucket)
            .key(key)
            .send()
            .await
            .unwrap();
    }
}
