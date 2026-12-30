use serde_json::{Value, json};
use sqlx::PgPool;

use super::purge;
use crate::tests::call;

async fn api(pool: &PgPool, role: &str, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    call(pool, method, path, Some(role), body).await
}

async fn gone(pool: &PgPool, uid: &str) {
    let body = json!({ "dashboard": { "uid": uid, "title": "Kept" } });
    assert_eq!(
        api(pool, "superadmin", "POST", "/api/dashboards/db", Some(body))
            .await
            .0,
        200
    );
    let path = format!("/api/dashboards/uid/{uid}");
    assert_eq!(api(pool, "superadmin", "DELETE", &path, None).await.0, 200);
    assert_eq!(api(pool, "superadmin", "GET", &path, None).await.0, 404);
}

#[sqlx::test]
async fn a_deleted_dashboard_comes_back_with_its_history(pool: PgPool) {
    gone(&pool, "one").await;
    let (_, found) = api(&pool, "superadmin", "GET", "/api/dashboards/trash", None).await;
    assert_eq!((&found[0]["uid"], &found[0]["daysLeft"]), (&json!("one"), &json!(30)));

    let restore = "/api/dashboards/trash/one/restore";
    assert_eq!(api(&pool, "user", "POST", restore, None).await.0, 403);
    assert_eq!(api(&pool, "superadmin", "POST", restore, None).await.0, 200);
    let (_, versions) = api(&pool, "superadmin", "GET", "/api/dashboards/uid/one/versions", None).await;
    assert_eq!(versions["versions"].as_array().unwrap().len(), 1);
    let (_, found) = api(&pool, "superadmin", "GET", "/api/dashboards/trash", None).await;
    assert_eq!(found, json!([]));
}

#[sqlx::test]
async fn it_goes_for_good_by_hand_or_after_30_days(pool: PgPool) {
    gone(&pool, "one").await;
    let path = "/api/dashboards/trash/one";
    assert_eq!(api(&pool, "user", "DELETE", path, None).await.0, 403);
    assert_eq!(api(&pool, "superadmin", "DELETE", path, None).await.0, 200);
    assert_eq!(api(&pool, "superadmin", "DELETE", path, None).await.0, 404);

    gone(&pool, "two").await;
    assert_eq!(purge(&pool).await.unwrap(), 0);
    sqlx::query("UPDATE deleted_dashboard SET deleted_at = now() - interval '31 days'")
        .execute(&pool)
        .await
        .unwrap();
    gone(&pool, "three").await;
    sqlx::query("UPDATE deleted_dashboard SET deleted_at = now() - interval '31 days'")
        .execute(&pool)
        .await
        .unwrap();
    // One row at a time still removes all that are due.
    sqlx::query("INSERT INTO server_setting (key, value) VALUES ('dashboard_cleanup.batch_size', '1')")
        .execute(&pool)
        .await
        .unwrap();
    let restore = "/api/dashboards/trash/two/restore";
    assert_eq!(api(&pool, "superadmin", "POST", restore, None).await.0, 404);
    assert_eq!(purge(&pool).await.unwrap(), 2);
}

#[sqlx::test]
async fn the_purge_waits_as_long_as_the_setting_says(pool: PgPool) {
    assert_eq!(super::interval(&pool).await.as_secs(), 3600);
    sqlx::query("INSERT INTO server_setting (key, value) VALUES ('dashboard_cleanup.interval', '2m')")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(super::interval(&pool).await.as_secs(), 120);
}
