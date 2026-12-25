//! Frontend bootstrap data for the signed-in Orbit user.

#[cfg(test)]
mod tests {
    use crate::tests::call;
    use serde_json::json;
    use sqlx::PgPool;

    #[sqlx::test]
    async fn boot_data_and_settings_are_private_and_consistent(pool: PgPool) {
        assert_eq!(call(&pool, "GET", "/bootdata", None, None).await.0, 401);
        assert_eq!(call(&pool, "GET", "/api/frontend/settings", None, None).await.0, 401);
        let (status, boot) = call(&pool, "GET", "/bootdata", Some("user"), None).await;
        assert_eq!(status, 200);
        assert_eq!(boot["user"]["isSignedIn"], true);
        assert_eq!(boot["user"]["orgRole"], "Viewer");
        assert!(boot["navTree"].is_array());
        assert!(boot["settings"]["datasources"].is_object());
        assert_eq!(boot["settings"]["newsFeedEnabled"], false);
        assert_eq!(boot["settings"]["pluginAdminEnabled"], false);
        let (status, settings) = call(&pool, "GET", "/api/frontend/settings", Some("user"), None).await;
        assert_eq!(status, 200);
        assert_eq!(settings["buildInfo"], boot["settings"]["buildInfo"]);
        assert_eq!(settings["grafanaJavascriptAgent"]["enabled"], json!(false));
    }
}
