//! The secrets page: adding and deleting, and no value ever written into it.

use sqlx::PgPool;

use crate::ui::dashboards::tests::send;

#[sqlx::test]
async fn secrets_are_added_and_deleted_without_being_shown(pool: PgPool) {
    let page = "/admin/secrets";
    assert_eq!(send(&pool, "user", page, None).await.0, 403);
    let keeper = "action=add-keeper&name=vault&url=https%3A%2F%2Fvault.example.com&token=t0ken";
    assert_eq!(send(&pool, "superadmin", page, Some(keeper)).await.0, 303);
    let value = "action=add-value&name=db&value=hunter2";
    assert_eq!(send(&pool, "superadmin", page, Some(value)).await.0, 303);
    let (status, _, html) = send(&pool, "superadmin", page, None).await;
    assert_eq!(status, 200);
    assert!(html.contains("vault.example.com") && html.contains(">db<"), "{html}");
    assert!(!html.contains("hunter2") && !html.contains("t0ken"), "{html}");
    for gone in ["action=remove-value&name=db", "action=remove-keeper&name=vault"] {
        assert_eq!(send(&pool, "superadmin", page, Some(gone)).await.0, 303);
    }
}
