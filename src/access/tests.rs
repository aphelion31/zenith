use serde_json::{Value, json};
use sqlx::PgPool;

use super::testing::*;
use crate::{sso, tests::call};

async fn service_account(pool: &PgPool, role: &str) -> (i64, i64, String) {
    service_account_named(pool, role, "CI bot").await
}

async fn service_account_named(pool: &PgPool, role: &str, name: &str) -> (i64, i64, String) {
    let body = json!({ "name": name, "role": role });
    let id = root(pool, "POST", "/api/serviceaccounts", body).await["id"]
        .as_i64()
        .unwrap();
    let path = format!("/api/serviceaccounts/{id}/tokens");
    let token = root(pool, "POST", &path, json!({ "name": "one" })).await;
    let key = token["key"].as_str().unwrap().to_owned();
    (id, token["id"].as_i64().unwrap(), key)
}

#[sqlx::test]
async fn a_token_signs_in_as_its_service_account_and_is_stored_hashed(pool: PgPool) {
    let (id, _, key) = service_account(&pool, "Editor").await;
    assert!(key.starts_with("zth_") && key.len() == 4 + 64, "{key}");
    let (status, me) = bearer(&pool, "GET", "/api/user", &key).await;
    assert_eq!((status, &me["id"], &me["orgRole"]), (200, &json!(id), &json!("Editor")));
    assert_eq!(me["isGrafanaAdmin"], false);
    let stored: Vec<u8> = sqlx::query_scalar("SELECT token_hash FROM service_token")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, <sha2::Sha256 as sha2::Digest>::digest(&key).to_vec());
    let path = format!("/api/serviceaccounts/{id}/tokens");
    let listed = root(&pool, "GET", &path, Value::Null).await;
    assert!(listed[0]["lastUsedAt"].is_string() && !listed.to_string().contains(&key));
    // No same-origin check without a cookie.
    let headers = [
        ("authorization", &*format!("Bearer {key}")),
        ("origin", "https://elsewhere.example"),
    ];
    assert_eq!(send(&pool, "POST", "/api/user/using/1", &headers).await.0, 200);
}

#[sqlx::test]
async fn bad_expired_revoked_and_disabled_tokens_are_refused(pool: PgPool) {
    let (id, token_id, key) = service_account(&pool, "Viewer").await;
    assert_eq!(bearer(&pool, "GET", "/api/user", "zth_nope").await.0, 401);
    let account = format!("/api/serviceaccounts/{id}");
    root(&pool, "PATCH", &account, json!({ "isDisabled": true })).await;
    assert_eq!(bearer(&pool, "GET", "/api/user", &key).await.0, 401);
    root(&pool, "PATCH", &account, json!({ "isDisabled": false })).await;
    assert_eq!(bearer(&pool, "GET", "/api/user", &key).await.0, 200);
    sqlx::query("UPDATE service_token SET expires_at = now()")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(bearer(&pool, "GET", "/api/user", &key).await.0, 401);
    sqlx::query("UPDATE service_token SET expires_at = NULL")
        .execute(&pool)
        .await
        .unwrap();
    root(&pool, "DELETE", &format!("{account}/tokens/{token_id}"), Value::Null).await;
    assert_eq!(bearer(&pool, "GET", "/api/user", &key).await.0, 401);
    let body = json!({ "name": "soon", "secondsToLive": 60 });
    root(&pool, "POST", &format!("{account}/tokens"), body).await;
    let listed = root(&pool, "GET", &format!("{account}/tokens"), Value::Null).await;
    assert!(listed[0]["expiration"].is_string() && listed[0]["hasExpired"] == false);
}

#[sqlx::test]
async fn a_ticket_and_a_token_together_are_refused(pool: PgPool) {
    let (_, _, key) = service_account(&pool, "Admin").await;
    let now = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap().as_secs();
    let ticket = sso::tests::sign(sso::tests::SECRET, &sso::tests::claims("superadmin", now + 60));
    let headers = [("authorization", &*format!("Bearer {key}")), (sso::HEADER, &*ticket)];
    assert_eq!(send(&pool, "GET", "/api/user", &headers).await.0, 400);
}

#[sqlx::test]
async fn service_accounts_are_managed_by_admins_of_their_org_only(pool: PgPool) {
    let (id, token_id, _) = service_account(&pool, "Viewer").await;
    viewer(&pool).await;
    let account = format!("/api/serviceaccounts/{id}");
    let tokens = format!("{account}/tokens");
    let token = format!("{tokens}/{token_id}");
    let found = root(&pool, "GET", "/api/serviceaccounts/search?query=ci", Value::Null).await;
    assert_eq!(
        (&found["totalCount"], &found["serviceAccounts"][0]["tokens"]),
        (&json!(1), &json!(1))
    );
    let routes = [
        ("GET", "/api/serviceaccounts/search", Value::Null),
        ("POST", "/api/serviceaccounts", json!({ "name": "x" })),
        ("GET", &account, Value::Null),
        ("PATCH", &account, json!({ "role": "Admin" })),
        ("DELETE", &account, Value::Null),
        ("GET", &tokens, Value::Null),
        ("POST", &tokens, json!({ "name": "x" })),
        ("DELETE", &token, Value::Null),
    ];
    for (method, path, body) in &routes {
        assert_eq!(
            status(&pool, method, path, USER, body.clone()).await,
            403,
            "{method} {path}"
        );
    }
    other_org(&pool).await;
    for (method, path, body) in &routes[2..] {
        assert_eq!(
            status(&pool, method, path, ROOT, body.clone()).await,
            404,
            "{method} {path}"
        );
    }
    assert_eq!(
        root(&pool, "GET", "/api/serviceaccounts/search", Value::Null).await["totalCount"],
        0
    );
}

#[sqlx::test]
async fn last_seen_is_worded_as_upstream_words_it(pool: PgPool) {
    viewer(&pool).await;
    for (age, words) in [
        ("0 seconds", "< 1 minute"),
        ("1 minute", "1 minute"),
        ("11 minutes", "11 minutes"),
        ("2 hours", "2 hours"),
        ("1 day", "1 day"),
        ("70 days", "2 months"),
        ("800 days", "2 years"),
    ] {
        sqlx::query("UPDATE account SET last_seen_at = now() - $1::interval WHERE email = 'user@example.com'")
            .bind(age)
            .execute(&pool)
            .await
            .unwrap();
        let listed = root(&pool, "GET", "/api/org/users?query=user@", Value::Null).await;
        assert_eq!(listed[0]["lastSeenAtAge"], words, "{age}");
    }
}

#[sqlx::test]
async fn members_are_listed_changed_and_removed_by_admins_only(pool: PgPool) {
    let id = viewer(&pool).await;
    service_account(&pool, "Admin").await;
    let member = format!("/api/org/users/{id}");
    for (method, path, body) in [
        ("GET", "/api/org/users", Value::Null),
        ("GET", "/api/org/users/lookup", Value::Null),
        (
            "POST",
            "/api/org/users",
            json!({ "loginOrEmail": "user@example.com", "role": "Admin" }),
        ),
        ("PATCH", &member, json!({ "role": "Admin" })),
        ("DELETE", &member, Value::Null),
        ("GET", "/api/orgs/1/users", Value::Null),
        ("PATCH", &format!("/api/orgs/1/users/{id}"), json!({ "role": "Admin" })),
    ] {
        assert_eq!(status(&pool, method, path, USER, body).await, 403, "{method} {path}");
    }
    let listed = root(&pool, "GET", "/api/org/users?query=user@", Value::Null).await;
    assert_eq!(
        (&listed[0]["userId"], &listed[0]["role"]),
        (&json!(id), &json!("Viewer"))
    );
    let all = root(&pool, "GET", "/api/org/users", Value::Null).await;
    assert_eq!(
        all.as_array().unwrap().len(),
        2,
        "service accounts are not members: {all}"
    );
    let paged = root(&pool, "GET", "/api/orgs/1/users/search?perpage=1&page=2", Value::Null).await;
    assert_eq!(
        (&paged["totalCount"], paged["orgUsers"].as_array().unwrap().len()),
        (&json!(2), 1)
    );
    root(&pool, "PATCH", &member, json!({ "role": "Editor" })).await;
    assert_eq!(
        status(&pool, "PATCH", &member, ROOT, json!({ "role": "Owner" })).await,
        400
    );
    root(&pool, "DELETE", &member, Value::Null).await;
    assert_eq!(status(&pool, "GET", "/api/user", USER, Value::Null).await, 403);
    let add = json!({ "loginOrEmail": "user@example.com", "role": "Viewer" });
    root(&pool, "POST", "/api/org/users", add.clone()).await;
    assert_eq!(status(&pool, "POST", "/api/org/users", ROOT, add).await, 409);
    let ghost = json!({ "loginOrEmail": "ghost@example.com", "role": "Viewer" });
    assert_eq!(status(&pool, "POST", "/api/org/users", ROOT, ghost).await, 404);
    other_org(&pool).await;
    assert_eq!(
        status(&pool, "PATCH", &member, ROOT, json!({ "role": "Admin" })).await,
        404
    );
    assert_eq!(status(&pool, "DELETE", &member, ROOT, Value::Null).await, 404);
}

#[sqlx::test]
async fn an_org_never_loses_its_last_admin(pool: PgPool) {
    let id = viewer(&pool).await;
    let member = format!("/api/orgs/1/users/{id}");
    root(&pool, "PATCH", &member, json!({ "role": "Admin" })).await;
    // A service account with the Admin role does not count.
    service_account(&pool, "Admin").await;
    for (method, path, body) in [
        ("PATCH", member.clone(), json!({ "role": "Viewer" })),
        ("DELETE", member.clone(), Value::Null),
        ("DELETE", format!("/api/org/users/{id}"), Value::Null),
        ("POST", format!("/api/admin/users/{id}/disable"), Value::Null),
        ("DELETE", format!("/api/admin/users/{id}"), Value::Null),
    ] {
        assert_eq!(status(&pool, method, &path, ROOT, body).await, 409, "{method} {path}");
    }
    let second = json!({ "email": "Two@example.com", "name": "Two" });
    let two = root(&pool, "POST", "/api/admin/users", second).await["id"]
        .as_i64()
        .unwrap();
    root(
        &pool,
        "PATCH",
        &format!("/api/orgs/1/users/{two}"),
        json!({ "role": "Admin" }),
    )
    .await;
    root(&pool, "DELETE", &member, Value::Null).await;
}

#[sqlx::test]
async fn the_superadmin_manages_users(pool: PgPool) {
    let id = viewer(&pool).await;
    let one = format!("/api/admin/users/{id}");
    let new = json!({ "email": "new@example.com" });
    for (method, path, body) in [
        ("POST", "/api/admin/users", new.clone()),
        ("DELETE", &one, Value::Null),
        ("POST", &format!("{one}/disable"), Value::Null),
        ("POST", &format!("{one}/enable"), Value::Null),
        ("GET", "/api/users", Value::Null),
        ("GET", "/api/users/search", Value::Null),
        ("GET", "/api/users/lookup?loginOrEmail=user@example.com", Value::Null),
        ("GET", &format!("/api/users/{id}"), Value::Null),
        ("GET", &format!("/api/users/{id}/orgs"), Value::Null),
        ("GET", &format!("/api/users/{id}/teams"), Value::Null),
    ] {
        assert_eq!(status(&pool, method, path, USER, body).await, 403, "{method} {path}");
    }
    root(&pool, "POST", "/api/admin/users", new.clone()).await;
    assert_eq!(status(&pool, "POST", "/api/admin/users", ROOT, new).await, 409);
    assert_eq!(
        root(&pool, "GET", "/api/users", Value::Null)
            .await
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        root(&pool, "GET", "/api/users/search?query=new", Value::Null).await["totalCount"],
        1
    );
    let found = root(
        &pool,
        "GET",
        "/api/users/lookup?loginOrEmail=user@example.com",
        Value::Null,
    )
    .await;
    assert_eq!(found["id"], id);
    assert_eq!(
        root(&pool, "GET", &format!("/api/users/{id}/orgs"), Value::Null).await[0]["role"],
        "Viewer"
    );
    root(&pool, "POST", &format!("{one}/disable"), Value::Null).await;
    assert_eq!(status(&pool, "GET", "/api/user", USER, Value::Null).await, 403);
    assert_eq!(
        root(&pool, "GET", &format!("/api/users/{id}"), Value::Null).await["isDisabled"],
        true
    );
    root(&pool, "POST", &format!("{one}/enable"), Value::Null).await;
    assert_eq!(status(&pool, "GET", "/api/user", USER, Value::Null).await, 200);
    let own = call(&pool, "GET", "/api/user", ROOT, None).await.1["id"]
        .as_i64()
        .unwrap();
    let path = format!("/api/admin/users/{own}");
    assert_eq!(status(&pool, "DELETE", &path, ROOT, Value::Null).await, 400);
    root(&pool, "DELETE", &one, Value::Null).await;
    assert_eq!(
        status(&pool, "GET", &format!("/api/users/{id}"), ROOT, Value::Null).await,
        404
    );
}

#[sqlx::test]
async fn teams_and_their_members(pool: PgPool) {
    let id = viewer(&pool).await;
    let new = json!({ "name": "SRE", "email": "sre@example.com" });
    let team = root(&pool, "POST", "/api/teams", new.clone()).await["teamId"]
        .as_i64()
        .unwrap();
    assert_eq!(status(&pool, "POST", "/api/teams", ROOT, new).await, 409);
    let one = format!("/api/teams/{team}");
    let members = format!("{one}/members");
    let member = format!("{members}/{id}");
    let routes = [
        ("GET", one.clone(), Value::Null),
        ("PUT", one.clone(), json!({ "name": "Ops" })),
        ("DELETE", one.clone(), Value::Null),
        ("GET", members.clone(), Value::Null),
        ("POST", members.clone(), json!({ "userId": id })),
        (
            "PUT",
            members.clone(),
            json!({ "members": ["user@example.com"], "admins": [] }),
        ),
        ("PUT", member.clone(), json!({ "permission": 4 })),
        ("DELETE", member.clone(), Value::Null),
    ];
    for (method, path, body) in &routes {
        assert_eq!(
            status(&pool, method, path, USER, body.clone()).await,
            403,
            "{method} {path}"
        );
    }
    for path in ["/api/teams/search", "/api/teams"] {
        let method = if path == "/api/teams" { "POST" } else { "GET" };
        assert_eq!(status(&pool, method, path, USER, json!({ "name": "x" })).await, 403);
    }
    root(&pool, "POST", &members, json!({ "userId": id })).await;
    assert_eq!(
        status(&pool, "POST", &members, ROOT, json!({ "userId": id })).await,
        409
    );
    assert_eq!(
        status(&pool, "POST", &members, ROOT, json!({ "userId": 999 })).await,
        404
    );
    root(&pool, "PUT", &member, json!({ "permission": 4 })).await;
    assert_eq!(root(&pool, "GET", &members, Value::Null).await[0]["permission"], 4);
    let found = root(&pool, "GET", "/api/teams/search?query=sr", Value::Null).await;
    assert_eq!(
        (&found["totalCount"], &found["teams"][0]["memberCount"]),
        (&json!(1), &json!(1))
    );
    let mine = call(&pool, "GET", "/api/user/teams", USER, None).await.1;
    assert_eq!(mine[0]["name"], "SRE");
    assert_eq!(
        root(&pool, "GET", &format!("/api/users/{id}/teams"), Value::Null).await[0]["id"],
        team
    );
    root(
        &pool,
        "PUT",
        &members,
        json!({ "members": [], "admins": ["user@example.com"] }),
    )
    .await;
    assert_eq!(root(&pool, "GET", &members, Value::Null).await[0]["permission"], 4);
    root(&pool, "DELETE", &member, Value::Null).await;
    assert_eq!(status(&pool, "DELETE", &member, ROOT, Value::Null).await, 404);
    root(&pool, "PUT", &one, json!({ "name": "Ops" })).await;
    assert_eq!(root(&pool, "GET", &one, Value::Null).await["name"], "Ops");
    // Leaving the org leaves the team.
    root(&pool, "POST", &members, json!({ "userId": id })).await;
    root(&pool, "DELETE", &format!("/api/org/users/{id}"), Value::Null).await;
    assert_eq!(root(&pool, "GET", &members, Value::Null).await, json!([]));
    other_org(&pool).await;
    for (method, path, body) in &routes {
        assert_eq!(
            status(&pool, method, path, ROOT, body.clone()).await,
            404,
            "{method} {path}"
        );
    }
}

#[sqlx::test]
async fn custom_roles_are_assigned_to_users_teams_and_service_accounts(pool: PgPool) {
    let id = viewer(&pool).await;
    let (bot, _, key) = service_account(&pool, "Viewer").await;
    let team = root(&pool, "POST", "/api/teams", json!({ "name": "SRE" })).await["teamId"]
        .as_i64()
        .unwrap();
    let new = json!({ "name": "team-reader", "uid": "reader",
        "permissions": [{ "action": "teams:read", "scope": "teams:*" }] });
    root(&pool, "POST", "/api/access-control/roles", new.clone()).await;
    assert_eq!(
        status(&pool, "POST", "/api/access-control/roles", ROOT, new.clone()).await,
        409
    );
    let role = "/api/access-control/roles/reader";
    let assignments = format!("{role}/assignments");
    let user_roles = format!("/api/access-control/users/{id}/roles");
    let team_roles = format!("/api/access-control/teams/{team}/roles");
    let writes = [
        ("POST", "/api/access-control/roles".to_owned(), new),
        ("PUT", role.to_owned(), json!({ "name": "r" })),
        ("DELETE", role.to_owned(), Value::Null),
        ("PUT", assignments.clone(), json!({ "users": [id] })),
        ("POST", user_roles.clone(), json!({ "roleUid": "reader" })),
        ("PUT", user_roles.clone(), json!({ "roleUids": ["reader"] })),
        ("DELETE", format!("{user_roles}/reader"), Value::Null),
        ("POST", team_roles.clone(), json!({ "roleUid": "reader" })),
        ("PUT", team_roles.clone(), json!({ "roleUids": ["reader"] })),
        ("DELETE", format!("{team_roles}/reader"), Value::Null),
    ];
    for (method, path, body) in &writes {
        assert_eq!(
            status(&pool, method, path, USER, body.clone()).await,
            403,
            "{method} {path}"
        );
    }
    assert_eq!(status(&pool, "GET", "/api/teams/search", USER, Value::Null).await, 403);

    // Through the user.
    root(&pool, "POST", &user_roles, json!({ "roleUid": "reader" })).await;
    assert_eq!(status(&pool, "GET", "/api/teams/search", USER, Value::Null).await, 200);
    assert_eq!(
        status(&pool, "POST", "/api/teams", USER, json!({ "name": "x" })).await,
        403
    );
    assert_eq!(root(&pool, "GET", &user_roles, Value::Null).await[0]["uid"], "reader");
    let search = json!({ "userIds": [id] });
    let found = root(&pool, "POST", "/api/access-control/users/roles/search", search).await;
    assert_eq!(found[id.to_string()][0]["name"], "team-reader");
    root(&pool, "DELETE", &format!("{user_roles}/reader"), Value::Null).await;
    assert_eq!(status(&pool, "GET", "/api/teams/search", USER, Value::Null).await, 403);

    // Through a team.
    root(&pool, "PUT", &team_roles, json!({ "roleUids": ["reader"] })).await;
    root(
        &pool,
        "POST",
        &format!("/api/teams/{team}/members"),
        json!({ "userId": id }),
    )
    .await;
    assert_eq!(status(&pool, "GET", "/api/teams/search", USER, Value::Null).await, 200);
    assert_eq!(root(&pool, "GET", &team_roles, Value::Null).await[0]["uid"], "reader");
    let search = json!({ "teamIds": [team] });
    let found = root(&pool, "POST", "/api/access-control/teams/roles/search", search).await;
    assert_eq!(found[team.to_string()][0]["uid"], "reader");
    root(&pool, "DELETE", &format!("{team_roles}/reader"), Value::Null).await;

    // On a service account.
    assert_eq!(bearer(&pool, "GET", "/api/teams/search", &key).await.0, 403);
    root(
        &pool,
        "PUT",
        &assignments,
        json!({ "service_accounts": [bot], "teams": [team] }),
    )
    .await;
    assert_eq!(bearer(&pool, "GET", "/api/teams/search", &key).await.0, 200);
    let held = root(&pool, "GET", &assignments, Value::Null).await;
    assert_eq!(
        (&held["service_accounts"], &held["teams"], &held["users"]),
        (&json!([bot]), &json!([team]), &json!([]))
    );
    assert_eq!(
        status(&pool, "PUT", &assignments, ROOT, json!({ "users": [999] })).await,
        404
    );

    root(
        &pool,
        "PUT",
        role,
        json!({ "name": "team-reader", "displayName": "Readers", "permissions": [] }),
    )
    .await;
    let read = root(&pool, "GET", role, Value::Null).await;
    assert_eq!(
        (&read["displayName"], &read["version"], &read["permissions"]),
        (&json!("Readers"), &json!(2), &json!([]))
    );
    assert_eq!(
        root(&pool, "GET", "/api/access-control/status", Value::Null).await["enabled"],
        true
    );

    other_org(&pool).await;
    assert_eq!(
        root(&pool, "GET", "/api/access-control/roles", Value::Null).await,
        json!([])
    );
    for (method, path) in [
        ("GET", role),
        ("GET", &assignments),
        ("DELETE", role),
        ("GET", &user_roles),
        ("GET", &team_roles),
    ] {
        assert_eq!(
            status(&pool, method, path, ROOT, Value::Null).await,
            404,
            "{method} {path}"
        );
    }
    assert_eq!(status(&pool, "PUT", role, ROOT, json!({ "name": "r" })).await, 404);
}

#[sqlx::test]
async fn only_a_superadmin_makes_global_roles_and_assigned_roles_need_force(pool: PgPool) {
    let id = viewer(&pool).await;
    root(
        &pool,
        "PATCH",
        &format!("/api/org/users/{id}"),
        json!({ "role": "Admin" }),
    )
    .await;
    let global = json!({ "name": "g", "uid": "g", "global": true });
    assert_eq!(
        status(&pool, "POST", "/api/access-control/roles", USER, global.clone()).await,
        403
    );
    root(&pool, "POST", "/api/access-control/roles", global).await;
    let role = "/api/access-control/roles/g";
    assert_eq!(status(&pool, "PUT", role, USER, json!({ "name": "g" })).await, 403);
    assert_eq!(status(&pool, "DELETE", role, USER, Value::Null).await, 403);
    root(
        &pool,
        "POST",
        &format!("/api/access-control/users/{id}/roles"),
        json!({ "roleUid": "g" }),
    )
    .await;
    assert_eq!(status(&pool, "DELETE", role, ROOT, Value::Null).await, 409);
    root(&pool, "DELETE", &format!("{role}?force=true"), Value::Null).await;
}

#[sqlx::test]
async fn quotas_limit_what_an_org_and_a_user_may_hold(pool: PgPool) {
    let id = viewer(&pool).await;
    for (method, path, body) in [
        ("GET", "/api/org/quotas".to_owned(), Value::Null),
        ("GET", "/api/orgs/1/quotas".to_owned(), Value::Null),
        ("PUT", "/api/orgs/1/quotas/team".to_owned(), json!({ "limit": 1 })),
        ("GET", format!("/api/admin/users/{id}/quotas"), Value::Null),
        (
            "PUT",
            format!("/api/admin/users/{id}/quotas/org_user"),
            json!({ "limit": 1 }),
        ),
    ] {
        assert_eq!(status(&pool, method, &path, USER, body).await, 403, "{method} {path}");
    }
    assert_eq!(
        status(&pool, "PUT", "/api/orgs/1/quotas/unknown", ROOT, json!({ "limit": 1 })).await,
        404
    );
    assert_eq!(
        status(&pool, "PUT", "/api/orgs/999/quotas/team", ROOT, json!({ "limit": 1 })).await,
        404
    );
    for target in ["team", "service_account", "api_key"] {
        root(
            &pool,
            "PUT",
            &format!("/api/orgs/1/quotas/{target}"),
            json!({ "limit": 1 }),
        )
        .await;
    }
    root(&pool, "POST", "/api/teams", json!({ "name": "one" })).await;
    assert_eq!(
        status(&pool, "POST", "/api/teams", ROOT, json!({ "name": "two" })).await,
        403
    );
    let (bot, _, _) = service_account(&pool, "Viewer").await;
    assert_eq!(
        status(&pool, "POST", "/api/serviceaccounts", ROOT, json!({ "name": "b" })).await,
        403
    );
    let tokens = format!("/api/serviceaccounts/{bot}/tokens");
    assert_eq!(
        status(&pool, "POST", &tokens, ROOT, json!({ "name": "two" })).await,
        403
    );
    let listed = root(&pool, "GET", "/api/org/quotas", Value::Null).await;
    let team = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|q| q["target"] == "team")
        .unwrap();
    assert_eq!((&team["limit"], &team["used"]), (&json!(1), &json!(1)));

    other_org(&pool).await;
    let add = json!({ "loginOrEmail": "user@example.com", "role": "Viewer" });
    root(
        &pool,
        "PUT",
        &format!("/api/admin/users/{id}/quotas/org_user"),
        json!({ "limit": 1 }),
    )
    .await;
    assert_eq!(status(&pool, "POST", "/api/org/users", ROOT, add.clone()).await, 403);
    let mine = call(&pool, "GET", "/api/user/quotas", USER, None).await.1;
    assert_eq!((&mine[0]["limit"], &mine[0]["used"]), (&json!(1), &json!(1)));
    root(
        &pool,
        "PUT",
        &format!("/api/admin/users/{id}/quotas/org_user"),
        json!({ "limit": -1 }),
    )
    .await;
    root(&pool, "PUT", "/api/orgs/2/quotas/org_user", json!({ "limit": 1 })).await;
    assert_eq!(status(&pool, "POST", "/api/org/users", ROOT, add).await, 403);
}

#[sqlx::test]
async fn the_superadmin_reads_and_fills_any_org(pool: PgPool) {
    let id = viewer(&pool).await;
    let org = other_org(&pool).await;
    let users = format!("/api/orgs/{org}/users");
    let add = json!({ "loginOrEmail": "user@example.com", "role": "Editor" });
    assert_eq!(status(&pool, "POST", &users, USER, add.clone()).await, 403);
    assert_eq!(
        status(&pool, "DELETE", &format!("{users}/{id}"), USER, Value::Null).await,
        403
    );
    root(&pool, "POST", &users, add).await;
    assert_eq!(
        root(&pool, "GET", &users, Value::Null).await.as_array().unwrap().len(),
        2
    );
    let found = root(&pool, "GET", "/api/org/users/lookup?query=user@&limit=1", Value::Null).await;
    assert_eq!(found[0]["userId"], id);
    let quotas = root(&pool, "GET", &format!("/api/orgs/{org}/quotas"), Value::Null).await;
    let members = quotas
        .as_array()
        .unwrap()
        .iter()
        .find(|q| q["target"] == "org_user")
        .unwrap();
    assert_eq!((&members["limit"], &members["used"]), (&json!(-1), &json!(2)));
    let mine = root(&pool, "GET", &format!("/api/admin/users/{id}/quotas"), Value::Null).await;
    assert_eq!(mine[0]["used"], 2);
}

#[sqlx::test]
async fn accounts_that_made_content_can_still_be_deleted(pool: PgPool) {
    let id = viewer(&pool).await;
    root(
        &pool,
        "PATCH",
        &format!("/api/org/users/{id}"),
        json!({ "role": "Editor" }),
    )
    .await;
    let folder = json!({ "title": "Mine", "uid": "mine" });
    assert_eq!(status(&pool, "POST", "/api/folders", USER, folder).await, 200);
    let (bot, _, key) = service_account(&pool, "Editor").await;
    let headers = [
        ("authorization", &*format!("Bearer {key}")),
        ("content-type", "application/json"),
    ];
    assert_eq!(send(&pool, "GET", "/api/user", &headers).await.0, 200);
    sqlx::query("UPDATE folder SET updated_by = $1")
        .bind(bot)
        .execute(&pool)
        .await
        .unwrap();

    root(&pool, "DELETE", &format!("/api/serviceaccounts/{bot}"), Value::Null).await;
    assert_eq!(bearer(&pool, "GET", "/api/user", &key).await.0, 401);
    root(&pool, "DELETE", &format!("/api/admin/users/{id}"), Value::Null).await;
    assert_eq!(
        status(&pool, "GET", &format!("/api/users/{id}"), ROOT, Value::Null).await,
        404
    );
    // The content and its author stay, and both logins are free again.
    assert_eq!(
        root(&pool, "GET", "/api/folders/mine", Value::Null).await["title"],
        "Mine"
    );
    assert_ne!(viewer(&pool).await, id);
    service_account(&pool, "Editor").await;
}

async fn source(pool: &PgPool, uid: &str) {
    let body = json!({ "name": uid, "uid": uid, "type": "testdata" });
    root(pool, "POST", "/api/datasources", body).await;
}

fn query(uid: &str) -> Value {
    json!({ "queries": [{ "refId": "A", "datasource": { "uid": uid } }], "from": "now-1h", "to": "now" })
}

#[sqlx::test]
async fn a_data_source_with_its_own_list_is_closed_to_everyone_else(pool: PgPool) {
    let id = viewer(&pool).await;
    source(&pool, "open").await;
    source(&pool, "closed").await;
    let path = "/api/access-control/datasources/closed";
    let listed = root(&pool, "GET", path, Value::Null).await;
    assert_eq!(listed.as_array().map(Vec::len), Some(2), "{listed}");
    for role in ["Viewer", "Editor"] {
        let permission = json!({ "permission": "" });
        root(&pool, "POST", &format!("{path}/builtInRoles/{role}"), permission).await;
    }
    let ask = |uid| status(&pool, "POST", "/api/ds/query", USER, query(uid));
    assert_eq!((ask("open").await, ask("closed").await), (200, 403));
    let seen = status(&pool, "GET", "/api/datasources/uid/closed", USER, Value::Null).await;
    assert_eq!(seen, 404);
    let proxied = status(&pool, "GET", "/api/datasources/proxy/uid/closed/x", USER, Value::Null).await;
    assert_eq!(proxied, 403);

    let permission = json!({ "permission": "Edit" });
    root(&pool, "POST", &format!("{path}/users/{id}"), permission).await;
    assert_eq!(ask("closed").await, 200);
    let body = json!({ "name": "renamed", "uid": "closed", "type": "testdata" });
    let changed = status(&pool, "PUT", "/api/datasources/uid/closed", USER, body).await;
    assert_eq!(changed, 200);
    // Edit on it does not give the right to hand out permissions.
    assert_eq!(status(&pool, "GET", path, USER, Value::Null).await, 403);
}

#[sqlx::test]
async fn alert_rules_cannot_read_or_write_a_closed_data_source(pool: PgPool) {
    viewer(&pool).await;
    source(&pool, "open").await;
    source(&pool, "closed").await;
    let only_admins = json!({ "permissions": [
        { "builtInRole": "Viewer", "permission": "" }, { "builtInRole": "Editor", "permission": "" }
    ] });
    root(&pool, "POST", "/api/access-control/datasources/closed", only_admins).await;
    root(
        &pool,
        "POST",
        "/api/folders",
        json!({ "uid": "infra", "title": "Infra" }),
    )
    .await;
    let edit = json!({ "items": [{ "role": "Viewer", "permission": 2 }] });
    root(&pool, "POST", "/api/folders/infra/permissions", edit).await;

    let rule = |uid: &str, from: &str, to: Option<&str>| {
        json!({
            "uid": uid, "folderUID": "infra", "ruleGroup": "g", "title": uid, "condition": "A",
            "data": [{ "refId": "A", "datasourceUid": from }],
            "record": to.map(|to| json!({ "metric": "m", "from": "A", "target_datasource_uid": to })),
        })
    };
    let one = "/api/v1/provisioning/alert-rules";
    let group = "/api/v1/provisioning/folder/infra/rule-groups/g";
    for (from, to, codes) in [
        ("open", None, (201, 200)),
        ("closed", None, (403, 403)),
        ("open", Some("closed"), (403, 403)),
    ] {
        let alone = status(&pool, "POST", one, USER, rule("a", from, to)).await;
        let body = json!({ "interval": 60, "rules": [rule("b", from, to)] });
        let grouped = status(&pool, "PUT", group, USER, body).await;
        assert_eq!((alone, grouped), codes, "{from} {to:?}");
    }
}

#[sqlx::test]
async fn permissions_of_another_org_are_not_found_and_bad_entries_are_refused(pool: PgPool) {
    let id = viewer(&pool).await;
    source(&pool, "mine").await;
    let path = "/api/access-control/datasources/mine";
    let bad = [
        json!({ "permissions": [{ "permission": "Query" }] }),
        json!({ "permissions": [{ "userId": id, "permission": "Owner" }] }),
        json!({ "permissions": [{ "builtInRole": "Root", "permission": "Query" }] }),
    ];
    for body in bad {
        assert_eq!(status(&pool, "POST", path, ROOT, body).await, 400);
    }
    let change = json!({ "permissions": [{ "userId": id, "permission": "Edit" }] });
    assert_eq!(status(&pool, "POST", path, USER, change.clone()).await, 403);
    other_org(&pool).await;
    assert_eq!(status(&pool, "GET", path, ROOT, Value::Null).await, 404);
    assert_eq!(status(&pool, "POST", path, ROOT, change).await, 404);
    let unknown = "/api/access-control/nothing/1";
    assert_eq!(status(&pool, "GET", unknown, ROOT, Value::Null).await, 404);
}

#[sqlx::test]
async fn folder_permissions_keep_the_defaults_and_show_what_is_inherited(pool: PgPool) {
    let id = viewer(&pool).await;
    root(&pool, "POST", "/api/folders", json!({ "uid": "f1", "title": "One" })).await;
    let path = "/api/access-control/folders/f1";
    let permission = json!({ "permission": "Admin" });
    root(&pool, "POST", &format!("{path}/users/{id}"), permission).await;
    let listed = root(&pool, "GET", path, Value::Null).await;
    assert_eq!(listed.as_array().map(Vec::len), Some(3), "{listed}");
    let board = json!({ "dashboard": { "uid": "d1", "title": "Board" }, "folderUid": "f1" });
    root(&pool, "POST", "/api/dashboards/db", board).await;
    let listed = root(&pool, "GET", "/api/access-control/dashboards/d1", Value::Null).await;
    assert_eq!(listed[0]["isInherited"], true, "{listed}");
    let described = root(&pool, "GET", "/api/access-control/teams/description", Value::Null).await;
    assert_eq!(described["permissions"], json!(["Member", "Admin"]));
}

#[sqlx::test]
async fn team_admins_and_service_account_editors_manage_only_theirs(pool: PgPool) {
    let id = viewer(&pool).await;
    let team = root(&pool, "POST", "/api/teams", json!({ "name": "ops" })).await["teamId"]
        .as_i64()
        .unwrap();
    let path = format!("/api/teams/{team}");
    let body = json!({ "name": "ops2" });
    assert_eq!(status(&pool, "PUT", &path, USER, body.clone()).await, 403);
    let grant = format!("/api/access-control/teams/{team}/users/{id}");
    root(&pool, "POST", &grant, json!({ "permission": "Admin" })).await;
    assert_eq!(status(&pool, "PUT", &path, USER, body).await, 200);

    let (account, _, _) = service_account(&pool, "Viewer").await;
    let tokens = format!("/api/serviceaccounts/{account}/tokens");
    let token = json!({ "name": "mine" });
    assert_eq!(status(&pool, "POST", &tokens, USER, token.clone()).await, 403);
    let grant = format!("/api/access-control/serviceaccounts/{account}/users/{id}");
    root(&pool, "POST", &grant, json!({ "permission": "Edit" })).await;
    assert_eq!(status(&pool, "POST", &tokens, USER, token).await, 200);
    // It cannot be used to get more than the own role.
    let account = format!("/api/serviceaccounts/{account}");
    let raise = json!({ "role": "Admin" });
    assert_eq!(status(&pool, "PATCH", &account, USER, raise).await, 403);
}

#[sqlx::test]
async fn a_global_role_binding_holds_in_every_org(pool: PgPool) {
    let id = viewer(&pool).await;
    let new = json!({ "name": "team-reader", "uid": "everywhere", "global": true,
        "permissions": [{ "action": "teams:read", "scope": "teams:*" }] });
    root(&pool, "POST", "/api/access-control/roles", new).await;
    let path = "/api/access-control/roles/everywhere/global-bindings";
    let body = json!({ "users": [id] });
    assert_eq!(status(&pool, "PUT", path, USER, body.clone()).await, 403);
    assert_eq!(
        status(&pool, "PUT", path, ROOT, json!({ "users": [id, 999] })).await,
        400
    );
    assert_eq!(status(&pool, "GET", "/api/teams/search", USER, Value::Null).await, 403);
    root(&pool, "PUT", path, body).await;
    assert_eq!(root(&pool, "GET", path, Value::Null).await, json!({ "users": [id] }));
    assert_eq!(status(&pool, "GET", "/api/teams/search", USER, Value::Null).await, 200);

    // Another org, joined as a Viewer, gets it too.
    let org = root(&pool, "POST", "/api/orgs", json!({ "name": "Other" })).await["orgId"].clone();
    let member = json!({ "loginOrEmail": "user@example.com", "role": "Viewer" });
    root(&pool, "POST", &format!("/api/orgs/{org}/users"), member).await;
    let switch = format!("/api/user/using/{org}");
    assert_eq!(status(&pool, "POST", &switch, USER, Value::Null).await, 200);
    assert_eq!(status(&pool, "GET", "/api/teams/search", USER, Value::Null).await, 200);

    let role = "/api/access-control/roles/everywhere";
    assert_eq!(status(&pool, "DELETE", role, ROOT, Value::Null).await, 409);
    root(&pool, "PUT", path, json!({ "users": [] })).await;
    assert_eq!(status(&pool, "GET", "/api/teams/search", USER, Value::Null).await, 403);
}

#[sqlx::test]
async fn hidden_users_are_left_out_of_member_lists(pool: PgPool) {
    root(&pool, "GET", "/api/user", Value::Null).await;
    let id = viewer(&pool).await;
    root(
        &pool,
        "PATCH",
        &format!("/api/org/users/{id}"),
        json!({ "role": "Admin" }),
    )
    .await;
    sqlx::query("INSERT INTO server_setting (key, value) VALUES ('users.hidden_users', 'Superadmin@example.com')")
        .execute(&pool)
        .await
        .unwrap();
    let seen = crate::tests::call(&pool, "GET", "/api/org/users", Some("user"), None)
        .await
        .1;
    assert!(!seen.to_string().contains("superadmin@example.com"), "{seen}");
    let all = root(&pool, "GET", "/api/org/users", Value::Null).await;
    assert!(all.to_string().contains("superadmin@example.com"), "{all}");
}

#[sqlx::test]
async fn a_custom_role_opens_what_a_permission_list_keeps_away(pool: PgPool) {
    let id = viewer(&pool).await;
    source(&pool, "closed").await;
    let only_admins = json!({ "permissions": [
        { "builtInRole": "Viewer", "permission": "" }, { "builtInRole": "Editor", "permission": "" }
    ] });
    root(&pool, "POST", "/api/access-control/datasources/closed", only_admins).await;
    for (uid, parent) in [("top", None), ("below", Some("top"))] {
        let folder = json!({ "uid": uid, "title": uid, "parentUid": parent });
        root(&pool, "POST", "/api/folders", folder).await;
    }
    let nobody = json!({ "items": [] });
    root(&pool, "POST", "/api/folders/top/permissions", nobody).await;
    let board = json!({ "dashboard": { "uid": "board", "title": "Board" }, "folderUid": "below" });
    root(&pool, "POST", "/api/dashboards/db", board).await;

    let sees = async || {
        [
            status(&pool, "POST", "/api/ds/query", USER, query("closed")).await == 200,
            status(&pool, "GET", "/api/folders/below", USER, Value::Null).await == 200,
            status(&pool, "GET", "/api/dashboards/uid/board", USER, Value::Null).await == 200,
        ]
    };
    assert_eq!(sees().await, [false; 3]);
    let roles = format!("/api/access-control/users/{id}/roles");
    for (action, scope, expected) in [
        ("datasources:query", "datasources:uid:other", [false; 3]),
        ("datasources:query", "datasources:uid:closed", [true, false, false]),
        ("folders:read", "folders:uid:top", [false, true, false]),
        ("dashboards:read", "folders:uid:top", [false, false, true]),
        ("dashboards:read", "dashboards:uid:board", [false, false, true]),
    ] {
        let role = json!({ "name": "opener", "uid": "opener", "permissions": [{ "action": action, "scope": scope }] });
        root(&pool, "POST", "/api/access-control/roles", role).await;
        root(&pool, "POST", &roles, json!({ "roleUid": "opener" })).await;
        assert_eq!(sees().await, expected, "{action} {scope}");
        root(
            &pool,
            "DELETE",
            "/api/access-control/roles/opener?force=true",
            Value::Null,
        )
        .await;
    }
    let board = json!({ "dashboard": { "uid": "board", "title": "Mine" }, "folderUid": "below", "overwrite": true });
    assert_ne!(status(&pool, "POST", "/api/dashboards/db", USER, board).await, 200);
    let role = json!({ "name": "w", "permissions": [{ "action": "dashboards:write" }] });
    assert_eq!(
        status(&pool, "POST", "/api/access-control/roles", ROOT, role).await,
        400
    );
}

#[sqlx::test]
async fn people_and_teams_are_filtered_by_the_documented_parameters(pool: PgPool) {
    let me = viewer(&pool).await;
    let users = root(&pool, "GET", &format!("/api/org/users?userId={me}"), Value::Null).await;
    assert_eq!(users.as_array().map(Vec::len), Some(1), "{users}");
    assert_eq!(users[0]["uid"], me.to_string());
    let found = root(&pool, "GET", &format!("/api/users/{me}"), Value::Null).await;
    assert_eq!(found["authLabels"], json!([]), "{found}");
    for name in ["Core", "Core two"] {
        root(&pool, "POST", "/api/teams", json!({ "name": name })).await;
    }
    let teams = root(&pool, "GET", "/api/teams/search?name=Core", Value::Null).await;
    assert_eq!(teams["totalCount"], 1, "{teams}");
    let teams = root(&pool, "GET", "/api/teams/search?teamId=999999", Value::Null).await;
    assert_eq!(teams["totalCount"], 0, "{teams}");
    let accounts = root(
        &pool,
        "GET",
        "/api/serviceaccounts/search?expiredTokens=true",
        Value::Null,
    )
    .await;
    assert_eq!(accounts["totalCount"], 0, "{accounts}");
}

#[sqlx::test]
async fn role_lists_leave_hidden_roles_out_and_roles_can_be_given_everywhere(pool: PgPool) {
    let id = viewer(&pool).await;
    for new in [
        json!({ "name": "open", "uid": "open", "global": true }),
        json!({ "name": "secret", "uid": "secret", "hidden": true }),
    ] {
        root(&pool, "POST", "/api/access-control/roles", new).await;
    }
    let names = |found: Value| -> Vec<Value> {
        let list = found.as_array().cloned().unwrap_or_default();
        list.into_iter().map(|role| role["name"].clone()).collect()
    };
    let roles = "/api/access-control/roles";
    assert_eq!(names(root(&pool, "GET", roles, Value::Null).await), ["open"]);
    let all = root(&pool, "GET", &format!("{roles}?includeHidden=true"), Value::Null).await;
    assert_eq!(names(all), ["open", "secret"]);

    let held = format!("/api/access-control/users/{id}/roles");
    root(&pool, "POST", &held, json!({ "roleUid": "secret" })).await;
    root(&pool, "PUT", &held, json!({ "roleUids": [] })).await;
    let all = root(&pool, "GET", &format!("{held}?includeHidden=true"), Value::Null).await;
    assert_eq!(
        names(all),
        ["secret"],
        "a hidden role stays unless hidden ones are included"
    );
    root(&pool, "PUT", &held, json!({ "roleUids": [], "includeHidden": true })).await;

    root(&pool, "POST", &held, json!({ "roleUid": "open", "global": true })).await;
    let bindings = format!("{roles}/open/global-bindings");
    assert_eq!(
        root(&pool, "GET", &bindings, Value::Null).await,
        json!({ "users": [id] })
    );
    assert_eq!(names(root(&pool, "GET", &held, Value::Null).await), ["open"]);
    root(&pool, "DELETE", &format!("{held}/open?global=true"), Value::Null).await;
    assert_eq!(root(&pool, "GET", &bindings, Value::Null).await, json!({ "users": [] }));
}

/// Calls as a person of this address, who signs in through Orbit like anyone else.
async fn as_person(pool: &PgPool, email: &str, method: &str, path: &str) -> (u16, Value) {
    let now = chrono::Utc::now().timestamp() as u64;
    let mut claims = sso::tests::claims("user", now + 60);
    claims["email"] = json!(email);
    let token = sso::tests::sign(sso::tests::SECRET, &claims);
    send(pool, method, path, &[(sso::HEADER, &token)]).await
}

#[sqlx::test]
async fn an_invitation_is_taken_at_the_first_sign_in_and_can_be_revoked(pool: PgPool) {
    let other = other_org(&pool).await;
    let ask = |email: &str| json!({ "loginOrEmail": email, "role": "Editor" });
    root(&pool, "POST", "/api/org/invites", ask("New@Example.com")).await;
    let gone = root(&pool, "POST", "/api/org/invites", ask("gone@example.com")).await["inviteId"]
        .as_i64()
        .unwrap();
    let listed = root(&pool, "GET", "/api/org/invites", Value::Null).await;
    assert_eq!(listed[1]["email"], "new@example.com", "{listed}");
    root(&pool, "PATCH", &format!("/api/org/invites/{gone}/revoke"), Value::Null).await;
    assert_eq!(
        status(&pool, "POST", "/api/org/invites", ROOT, ask("not an address")).await,
        400
    );
    assert_eq!(status(&pool, "GET", "/api/org/invites", USER, Value::Null).await, 403);

    let (code, me) = as_person(&pool, "new@example.com", "GET", "/api/user").await;
    assert_eq!(
        (code, &me["orgId"], &me["orgRole"]),
        (200, &json!(other), &json!("Editor")),
        "{me}"
    );
    let (_, me) = as_person(&pool, "gone@example.com", "GET", "/api/user").await;
    assert_eq!((&me["orgId"], &me["orgRole"]), (&json!(1), &json!("Viewer")), "{me}");
    assert_eq!(root(&pool, "GET", "/api/org/invites", Value::Null).await, json!([]));
}

#[sqlx::test]
async fn a_team_owns_folders(pool: PgPool) {
    let account = viewer(&pool).await;
    let team = root(&pool, "POST", "/api/teams", json!({ "name": "Web", "folder": true })).await["teamId"]
        .as_i64()
        .unwrap();
    let owned = format!("/api/folders?ownerTeam={team}");
    let found = root(&pool, "GET", &owned, Value::Null).await;
    assert_eq!(
        (&found[0]["title"], &found[0]["ownerTeamId"]),
        (&json!("Web"), &json!(team)),
        "{found}"
    );
    let mine = || call(&pool, "GET", "/api/folders?ownerTeam=mine", USER, None);
    assert_eq!(mine().await.1, json!([]));
    root(
        &pool,
        "POST",
        &format!("/api/teams/{team}/members"),
        json!({ "userId": account }),
    )
    .await;
    let (_, found) = mine().await;
    assert_eq!(found[0]["title"], "Web", "{found}");
    // The team may change what its folder holds.
    let uid = found[0]["uid"].as_str().unwrap().to_owned();
    let (_, folder) = call(&pool, "GET", &format!("/api/folders/{uid}"), USER, None).await;
    assert_eq!(folder["ownerTeamId"], team);

    let plain = json!({ "uid": "plain", "title": "Plain", "ownerTeamId": team });
    assert_eq!(root(&pool, "POST", "/api/folders", plain).await["ownerTeamId"], team);
    let kept = json!({ "title": "Still plain", "overwrite": true });
    assert_eq!(
        root(&pool, "PUT", "/api/folders/plain", kept).await["ownerTeamId"],
        team
    );
    let none = json!({ "ownerTeamId": 0, "overwrite": true });
    assert!(root(&pool, "PUT", "/api/folders/plain", none).await["ownerTeamId"].is_null());
    let unknown = json!({ "ownerTeamId": team + 99, "overwrite": true });
    assert_eq!(status(&pool, "PUT", "/api/folders/plain", ROOT, unknown).await, 400);
    root(&pool, "DELETE", &format!("/api/teams/{team}"), Value::Null).await;
    assert_eq!(
        root(&pool, "GET", "/api/folders?ownerTeam=mine", Value::Null).await,
        json!([])
    );
}

#[sqlx::test]
async fn the_users_pages_find_what_they_ask_for(pool: PgPool) {
    viewer(&pool).await;
    let found = root(
        &pool,
        "GET",
        "/api/org/users/search?perpage=1&page=2&accesscontrol=true",
        Value::Null,
    )
    .await;
    assert_eq!(
        (&found["totalCount"], &found["perPage"]),
        (&json!(2), &json!(1)),
        "{found}"
    );
    assert_eq!(found["orgUsers"].as_array().unwrap().len(), 1);
    assert_eq!(
        found["orgUsers"][0]["accessControl"]["org.users:write"], true,
        "{found}"
    );
    assert_eq!(
        status(&pool, "GET", "/api/org/users/search", USER, Value::Null).await,
        403
    );

    let ask = json!({ "loginOrEmail": "new@example.com", "role": "Viewer" });
    root(&pool, "POST", "/api/org/invites", ask).await;
    assert_eq!(root(&pool, "GET", "/api/org/invites", Value::Null).await[0]["url"], "/");

    let sessions = "/api/admin/users/1/auth-tokens";
    assert_eq!(root(&pool, "GET", sessions, Value::Null).await, json!([]));
    for (method, path) in [
        ("GET", sessions),
        ("POST", "/api/admin/users/1/logout"),
        ("POST", "/api/admin/users/1/revoke-auth-token"),
    ] {
        assert_eq!(status(&pool, method, path, USER, json!({})).await, 403, "{path}");
    }
    assert_eq!(
        status(&pool, "POST", "/api/admin/users/1/logout", ROOT, json!({})).await,
        400
    );
}

#[sqlx::test]
async fn a_team_may_edit_a_service_account_without_gaining_more(pool: PgPool) {
    let id = viewer(&pool).await;
    let team = root(&pool, "POST", "/api/teams", json!({ "name": "ops" })).await["teamId"]
        .as_i64()
        .unwrap();
    root(
        &pool,
        "POST",
        &format!("/api/teams/{team}/members"),
        json!({ "userId": id }),
    )
    .await;
    let (account, _, key) = service_account(&pool, "Viewer").await;
    let (grants, tokens) = (
        format!("/api/access-control/serviceaccounts/{account}"),
        format!("/api/serviceaccounts/{account}/tokens"),
    );
    let finite = json!({ "name": "short", "secondsToLive": 3600 });
    assert_eq!(status(&pool, "POST", &tokens, USER, finite.clone()).await, 403);
    let edit = json!({ "permission": "Edit" });
    let to_team = format!("{grants}/teams/{team}");
    assert_eq!(status(&pool, "POST", &to_team, USER, edit.clone()).await, 403);
    root(&pool, "POST", &to_team, edit).await;
    assert_eq!(status(&pool, "POST", &tokens, USER, finite).await, 200);
    let listed = root(&pool, "GET", &tokens, Value::Null).await;
    assert!(
        listed[1]["secondsUntilExpiration"].as_f64().unwrap() > 3000.0,
        "{listed}"
    );
    let shown = root(&pool, "GET", &grants, Value::Null).await.to_string();
    assert!(shown.contains("\"teamId\""), "{shown}");
    // Editing the account gives no say over who else may, and raises nobody.
    let more = json!({ "permission": "Admin" });
    assert_eq!(status(&pool, "POST", &to_team, USER, more).await, 403);
    let account = format!("/api/serviceaccounts/{account}");
    assert_eq!(
        status(&pool, "PATCH", &account, USER, json!({ "role": "Editor" })).await,
        403
    );
    // What a token may do can be asked with the token itself.
    let (code, actions) = bearer(&pool, "GET", "/api/access-control/user/actions", &key).await;
    assert_eq!(code, 200, "{actions}");
    assert!(actions.get("serviceaccounts:write").is_none(), "{actions}");
}

#[sqlx::test]
async fn a_custom_role_lets_a_viewer_manage_silences_and_nothing_more(pool: PgPool) {
    let id = viewer(&pool).await;
    let silences = "/api/alertmanager/grafana/api/v2/silences";
    let silence = json!({ "matchers": [{ "name": "a", "value": "b", "isRegex": false }],
        "startsAt": "2030-01-01T00:00:00Z", "endsAt": "2031-01-01T00:00:00Z", "createdBy": "x", "comment": "x" });
    let point = json!({ "uid": "hook", "name": "hook", "type": "webhook",
        "settings": { "url": "http://127.0.0.1/x" } });
    let points = "/api/v1/provisioning/contact-points";
    assert_eq!(status(&pool, "POST", silences, USER, silence.clone()).await, 403);
    let role = json!({ "name": "silencer", "uid": "silencer",
        "permissions": [{ "action": "alert.silences:create" }] });
    root(&pool, "POST", "/api/access-control/roles", role).await;
    let give = json!({ "roleUid": "silencer" });
    root(&pool, "POST", &format!("/api/access-control/users/{id}/roles"), give).await;

    let (code, made) = call(&pool, "POST", silences, USER, Some(silence)).await;
    assert_eq!(code, 200, "{made}");
    // Creating a silence is not ending one, nor touching where alerts go.
    let one = format!(
        "/api/alertmanager/grafana/api/v2/silence/{}",
        made["silenceID"].as_str().unwrap()
    );
    assert_eq!(status(&pool, "DELETE", &one, USER, Value::Null).await, 403);
    let basic = "/api/access-control/roles/basic_viewer";
    let more = json!({ "permissions": [{ "action": "users:write" }] });
    let (code, said) = call(&pool, "PUT", basic, ROOT, Some(more)).await;
    assert_eq!(code, 400, "{said}");
    assert!(said["message"].as_str().unwrap().contains("basic role"), "{said}");
    assert_eq!(status(&pool, "DELETE", basic, ROOT, Value::Null).await, 400);
    assert_eq!(status(&pool, "POST", points, USER, point).await, 403);
}

#[sqlx::test]
async fn an_editor_changes_only_the_data_source_they_were_given(pool: PgPool) {
    let id = viewer(&pool).await;
    sqlx::query("UPDATE org_member SET role = 'Editor' WHERE account_id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let source =
        json!({ "uid": "one", "name": "one", "type": "prometheus", "url": "http://127.0.0.1:1", "access": "proxy" });
    assert_eq!(
        status(&pool, "POST", "/api/datasources", USER, source.clone()).await,
        403
    );
    root(&pool, "POST", "/api/datasources", source.clone()).await;
    let one = "/api/datasources/uid/one";
    let correlations = "/api/datasources/uid/one/correlations";
    let link = json!({ "label": "l", "type": "query", "targetUID": "one", "config": { "field": "f", "target": {} } });
    assert_eq!(status(&pool, "PUT", one, USER, source.clone()).await, 403);
    assert_eq!(status(&pool, "DELETE", one, USER, Value::Null).await, 403);
    assert_eq!(status(&pool, "POST", correlations, USER, link.clone()).await, 403);
    let (_, shown) = call(&pool, "GET", "/api/datasources/uid/one?accesscontrol=true", USER, None).await;
    assert!(shown["accessControl"]["datasources:write"].is_null(), "{shown}");
    assert_eq!(
        status(&pool, "GET", "/api/org/preferences", USER, Value::Null).await,
        403
    );
    // What an Editor keeps.
    assert_eq!(
        status(&pool, "GET", "/api/v1/provisioning/policies", USER, Value::Null).await,
        200
    );

    let row: i64 = sqlx::query_scalar("SELECT id FROM data_source WHERE uid = 'one'")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO resource_acl (org_id, kind, resource_id, account_id, permission)
         SELECT org_id, 'datasources', $1, $2, 2 FROM data_source WHERE id = $1",
    )
    .bind(row)
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(status(&pool, "POST", correlations, USER, link).await, 200);
    assert_eq!(status(&pool, "PUT", one, USER, source).await, 200);
}

/// Takes the actions from the basic role, through the API.
async fn take(pool: &PgPool, role: &str, gone: &[&str]) {
    let path = format!("/api/access-control/roles/basic_{role}");
    let mut held = root(pool, "GET", &path, Value::Null).await;
    held["permissions"]
        .as_array_mut()
        .unwrap()
        .retain(|p| !gone.contains(&p["action"].as_str().unwrap()));
    root(pool, "PUT", &path, held).await;
}

#[sqlx::test]
async fn an_action_taken_from_editors_stays_only_where_it_was_given(pool: PgPool) {
    let id = viewer(&pool).await;
    sqlx::query("UPDATE org_member SET role = 'Editor' WHERE account_id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    for uid in ["a", "b"] {
        root(&pool, "POST", "/api/folders", json!({ "uid": uid, "title": uid })).await;
    }
    let items = json!({ "items": [{ "role": "Editor", "permission": 2 }] });
    root(&pool, "POST", "/api/folders/a/permissions", items).await;
    let board =
        |folder: &str| json!({ "folderUid": folder, "dashboard": { "uid": format!("in-{folder}"), "title": folder } });
    let save = "/api/dashboards/db";
    assert_eq!(status(&pool, "POST", save, USER, board("b")).await, 200);

    take(&pool, "editor", &["dashboards:write", "dashboards:create"]).await;
    assert_eq!(status(&pool, "POST", save, USER, board("a")).await, 200);
    let mut again = board("b");
    again["overwrite"] = json!(true);
    assert_eq!(status(&pool, "POST", save, USER, again.clone()).await, 403);
    // Reading stays, and the frontend is told what is left.
    assert_eq!(
        status(&pool, "GET", "/api/dashboards/uid/in-b", USER, Value::Null).await,
        200
    );
    let (_, told) = call(&pool, "GET", "/api/access-control/user/actions", USER, None).await;
    assert!(
        told["dashboards:write"].is_null() && told["dashboards:read"] == true,
        "{told}"
    );
    // The superadmin loses nothing.
    assert_eq!(status(&pool, "POST", save, ROOT, again.clone()).await, 200);

    // What is read is filtered too.
    take(&pool, "editor", &["dashboards:read"]).await;
    let (_, found) = call(&pool, "GET", "/api/search?type=dash-db", USER, None).await;
    assert!(!found.to_string().contains("in-b"), "{found}");
    assert_eq!(
        status(&pool, "GET", "/api/dashboards/uid/in-b", USER, Value::Null).await,
        404
    );

    let reset = "/api/access-control/roles/hard-reset";
    assert_eq!(status(&pool, "POST", reset, USER, Value::Null).await, 403);
    root(&pool, "POST", reset, Value::Null).await;
    assert_eq!(status(&pool, "POST", save, USER, again).await, 200);
}

#[sqlx::test]
async fn an_action_taken_from_a_role_holds_for_its_tokens(pool: PgPool) {
    let (_, _, key) = service_account(&pool, "Viewer").await;
    let list = "/api/playlists";
    assert_eq!(bearer(&pool, "GET", list, &key).await.0, 200);
    take(&pool, "viewer", &["playlists:read"]).await;
    assert_eq!(bearer(&pool, "GET", list, &key).await.0, 403);
    // Every role has its own set.
    let (_, _, editor) = service_account_named(&pool, "Editor", "second").await;
    assert_eq!(bearer(&pool, "GET", list, &editor).await.0, 200);
}

#[sqlx::test]
async fn only_the_superadmin_changes_the_admin_role_which_keeps_managing_roles(pool: PgPool) {
    let id = viewer(&pool).await;
    sqlx::query("UPDATE org_member SET role = 'Admin' WHERE account_id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let path = "/api/access-control/roles/basic_admin";
    let held = root(&pool, "GET", path, Value::Null).await;
    assert_eq!(status(&pool, "PUT", path, USER, held).await, 403);
    let none = json!({ "permissions": [] });
    assert_eq!(status(&pool, "PUT", path, ROOT, none).await, 400);
}

#[sqlx::test]
async fn a_custom_role_gives_rule_actions_in_its_folder_only(pool: PgPool) {
    let id = viewer(&pool).await;
    for uid in ["a", "b"] {
        root(&pool, "POST", "/api/folders", json!({ "uid": uid, "title": uid })).await;
    }
    let source = json!({ "uid": "one", "name": "one", "type": "prometheus", "url": "http://127.0.0.1:1",
        "access": "proxy" });
    root(&pool, "POST", "/api/datasources", source).await;
    let rule = |folder: &str| {
        json!({ "uid": format!("in-{folder}"), "folderUID": folder, "ruleGroup": "g", "title": folder,
            "condition": "A", "data": [{ "refId": "A", "datasourceUid": "one", "model": {} }] })
    };
    let rules = "/api/v1/provisioning/alert-rules";
    assert_eq!(status(&pool, "POST", rules, USER, rule("a")).await, 403);

    let role = json!({ "name": "rule maker", "uid": "maker", "permissions": [
        { "action": "alert.rules:create", "scope": "folders:uid:a" },
        { "action": "alert.rules:read", "scope": "folders:uid:a" }] });
    root(&pool, "POST", "/api/access-control/roles", role).await;
    let give = json!({ "roleUid": "maker" });
    root(&pool, "POST", &format!("/api/access-control/users/{id}/roles"), give).await;

    assert_eq!(status(&pool, "POST", rules, USER, rule("a")).await, 201);
    assert_eq!(status(&pool, "POST", rules, USER, rule("b")).await, 403);
    // Creating is neither changing nor deleting.
    let one = "/api/v1/provisioning/alert-rules/in-a";
    assert_eq!(status(&pool, "PUT", one, USER, rule("a")).await, 403);
    assert_eq!(status(&pool, "DELETE", one, USER, Value::Null).await, 403);
    assert_eq!(status(&pool, "GET", one, USER, Value::Null).await, 200);
}

#[sqlx::test]
async fn what_is_not_about_a_taken_action_stays_open_outside_the_api(pool: PgPool) {
    root(
        &pool,
        "POST",
        "/api/dashboards/db",
        json!({ "dashboard": { "uid": "one", "title": "one" } }),
    )
    .await;
    viewer(&pool).await;
    let short = root(&pool, "POST", "/api/short-urls", json!({ "path": "d/one" })).await;
    let goto = format!("/goto/{}", short["uid"].as_str().unwrap());
    let picture = "/render/d/one/one";
    let open = ["/bootdata", "/avatar/0", goto.as_str()];
    let mut before = Vec::new();
    for path in open.iter().chain([&picture]) {
        before.push(status(&pool, "GET", path, USER, Value::Null).await);
    }
    take(&pool, "viewer", &["playlists:read"]).await;
    for (path, before) in open.iter().chain([&picture]).zip(before) {
        assert_ne!(before, 403, "{path}");
        assert_eq!(status(&pool, "GET", path, USER, Value::Null).await, before, "{path}");
    }
    take(&pool, "viewer", &["dashboards:read"]).await;
    let code = status(&pool, "GET", picture, USER, Value::Null).await;
    assert!(code == 403 || code == 404, "{code}");
}

#[sqlx::test]
async fn a_permission_on_one_contact_point_changes_that_one_only(pool: PgPool) {
    let id = viewer(&pool).await;
    let point = |uid: &str, name: &str| json!({ "uid": uid, "name": name, "type": "webhook", "settings": { "url": "http://127.0.0.1:1" } });
    let points = "/api/v1/provisioning/contact-points";
    for name in ["ops", "dev"] {
        assert_eq!(status(&pool, "POST", points, ROOT, point(name, name)).await, 202);
    }
    let ops = "/api/v1/provisioning/contact-points/ops";
    let dev = "/api/v1/provisioning/contact-points/dev";
    assert_eq!(status(&pool, "PUT", ops, USER, point("ops", "ops")).await, 403);

    // `ops` in the base64 of the resource name.
    let permissions = "/api/access-control/receivers/b3Bz";
    let give = json!({ "permissions": [{ "userId": id, "permission": "Edit" }] });
    assert_eq!(status(&pool, "POST", permissions, USER, give.clone()).await, 403);
    root(&pool, "POST", permissions, give).await;

    assert_eq!(status(&pool, "PUT", ops, USER, point("ops", "ops")).await, 202);
    assert_eq!(status(&pool, "PUT", dev, USER, point("dev", "dev")).await, 403);
    assert_eq!(status(&pool, "DELETE", dev, USER, Value::Null).await, 403);
    // No renaming into another one, nor a new one.
    assert_eq!(status(&pool, "PUT", ops, USER, point("ops", "dev")).await, 403);
    assert_eq!(status(&pool, "POST", points, USER, point("new", "new")).await, 403);
    // Editing is not saying who else may.
    let more = json!({ "permissions": [{ "builtInRole": "Viewer", "permission": "Edit" }] });
    assert_eq!(status(&pool, "POST", permissions, USER, more).await, 403);

    // A contact point made again under the name starts without them.
    let gone = status(&pool, "DELETE", ops, ROOT, Value::Null).await;
    assert!(gone < 300, "{gone}");
    assert_eq!(status(&pool, "POST", points, ROOT, point("ops", "ops")).await, 202);
    assert_eq!(status(&pool, "PUT", ops, USER, point("ops", "ops")).await, 403);
}

#[sqlx::test]
async fn an_admin_who_lost_writing_notifications_changes_no_contact_point(pool: PgPool) {
    let id = viewer(&pool).await;
    sqlx::query("UPDATE org_member SET role = 'Admin' WHERE account_id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let body = json!({ "uid": "ops", "name": "ops", "type": "webhook", "settings": { "url": "http://127.0.0.1:1" } });
    let made = status(&pool, "POST", "/api/v1/provisioning/contact-points", ROOT, body.clone()).await;
    assert_eq!(made, 202);
    let base = "/apis/notifications.alerting.grafana.app/v1beta1/namespaces/default/receivers";
    let ops = format!("{base}/b3Bz");
    let marks = |of: &Value| {
        ["canWrite", "canDelete", "canAdmin"]
            .map(|may| of["metadata"]["annotations"][format!("grafana.com/access/{may}")] == "true")
    };
    let before = call(&pool, "GET", &ops, USER, None).await.1;
    assert_eq!(marks(&before), [true; 3]);

    take(&pool, "admin", &["alert.notifications:write"]).await;
    let after = call(&pool, "GET", &ops, USER, None).await.1;
    assert_eq!(marks(&after), [false; 3]);
    let one = "/api/v1/provisioning/contact-points/ops";
    assert_eq!(status(&pool, "PUT", one, USER, body.clone()).await, 403);
    assert_eq!(status(&pool, "DELETE", one, USER, Value::Null).await, 403);
    assert_eq!(status(&pool, "PUT", &ops, USER, after.clone()).await, 403);
    let trial = json!({ "integration": { "type": "webhook", "settings": { "url": "http://127.0.0.1:1" } } });
    assert_eq!(status(&pool, "POST", &format!("{ops}/test"), USER, trial).await, 403);
}

/// An Editor whose org took rule actions away, with a role that gives them back in folder `a` only,
/// and one rule in each of the folders `a` and `b`.
async fn rules_in_two_folders(pool: &PgPool, gone: &[&str], back: &[&str]) {
    let id = viewer(pool).await;
    sqlx::query("UPDATE org_member SET role = 'Editor' WHERE account_id = $1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    let source = json!({ "uid": "one", "name": "one", "type": "prometheus", "url": "http://127.0.0.1:1",
        "access": "proxy" });
    root(pool, "POST", "/api/datasources", source).await;
    for uid in ["a", "b"] {
        root(pool, "POST", "/api/folders", json!({ "uid": uid, "title": uid })).await;
        let (code, made) = call(
            pool,
            "POST",
            "/api/v1/provisioning/alert-rules",
            ROOT,
            Some(rule_in(uid)),
        )
        .await;
        assert_eq!(code, 201, "{made}");
    }
    take(pool, "editor", gone).await;
    let permissions: Vec<Value> = back
        .iter()
        .map(|action| json!({ "action": action, "scope": "folders:uid:a" }))
        .collect();
    let role = json!({ "name": "back", "uid": "back", "permissions": permissions });
    root(pool, "POST", "/api/access-control/roles", role).await;
    let give = json!({ "roleUid": "back" });
    root(pool, "POST", &format!("/api/access-control/users/{id}/roles"), give).await;
}

fn rule_in(folder: &str) -> Value {
    json!({ "uid": format!("in-{folder}"), "folderUID": folder, "ruleGroup": "g", "title": format!("rule-{folder}"),
        "condition": "A", "data": [{ "refId": "A", "datasourceUid": "one", "model": {} }] })
}

#[sqlx::test]
async fn reading_given_back_in_one_folder_shows_the_rules_of_that_folder_only(pool: PgPool) {
    rules_in_two_folders(&pool, &["alert.rules:read"], &["alert.rules:read"]).await;
    for path in [
        "/api/v1/provisioning/alert-rules",
        "/api/v1/provisioning/alert-rules/export?format=json",
        "/api/ruler/grafana/api/v1/rules",
        "/api/prometheus/grafana/api/v1/rules",
    ] {
        let (code, found) = call(&pool, "GET", path, USER, None).await;
        let found = found.to_string();
        assert!(
            code == 200 && found.contains("rule-a") && !found.contains("rule-b"),
            "{path}: {code} {found}"
        );
    }
    for path in ["/api/v1/rules/in-b/versions", "/api/v1/provisioning/alert-rules/in-b"] {
        let code = status(&pool, "GET", path, USER, Value::Null).await;
        assert!(code == 403 || code == 404, "{path}: {code}");
    }
    let (_, history) = call(&pool, "GET", "/api/v1/rules/history", USER, None).await;
    assert!(!history.to_string().contains("rule-b"), "{history}");
}

#[sqlx::test]
async fn search_hides_titles_without_rule_read_permission(pool: PgPool) {
    rules_in_two_folders(&pool, &["alert.rules:read"], &["alert.rules:read"]).await;
    let query = json!({"apiVersion":"search.grafana.app/v0alpha1", "kind":"SearchQuery"});
    let path = "/apis/rules.alerting.grafana.app/v0alpha1/namespaces/default/searchAlertRules";
    let (code, found) = call(&pool, "POST", path, USER, Some(query.clone())).await;
    assert_eq!(code, 200, "{found}");
    assert_eq!(found["metadata"]["totalHits"], 1, "{found}");
    assert!(found.to_string().contains("rule-a"), "{found}");
    assert!(!found.to_string().contains("rule-b"), "{found}");
    let hidden =
        json!({"apiVersion":"search.grafana.app/v0alpha1", "kind":"SearchQuery", "where":{"text":{"value":"rule-b"}}});
    let (code, found) = call(&pool, "POST", path, USER, Some(hidden)).await;
    assert_eq!(code, 200, "{found}");
    assert_eq!(found["metadata"]["totalHits"], 0, "{found}");
    assert!(!found.to_string().contains("rule-b"), "{found}");
}

#[sqlx::test]
async fn moving_a_rule_needs_delete_where_it_was_and_create_where_it_goes(pool: PgPool) {
    rules_in_two_folders(&pool, &["alert.rules:delete"], &["alert.rules:delete"]).await;
    let mut moved = rule_in("b");
    moved["folderUID"] = json!("a");
    let one = "/api/v1/provisioning/alert-rules/in-b";
    assert_eq!(status(&pool, "PUT", one, USER, moved.clone()).await, 403);
    let group = "/api/v1/provisioning/folder/a/rule-groups/g";
    let body = json!({ "interval": 60, "rules": [rule_in("a"), moved] });
    assert_eq!(status(&pool, "PUT", group, USER, body).await, 403);
    // Out of the folder where delete was given back is fine.
    let mut out = rule_in("a");
    out["folderUID"] = json!("b");
    assert_eq!(
        status(&pool, "PUT", "/api/v1/provisioning/alert-rules/in-a", USER, out).await,
        200
    );
}

#[sqlx::test]
async fn a_rule_action_needs_the_folder_to_be_visible(pool: PgPool) {
    rules_in_two_folders(&pool, &["alert.rules:read"], &["alert.rules:read"]).await;
    let nobody = json!({ "items": [{ "role": "Admin", "permission": 4 }] });
    root(&pool, "POST", "/api/folders/a/permissions", nobody).await;
    let (_, found) = call(&pool, "GET", "/api/v1/provisioning/alert-rules", USER, None).await;
    assert!(!found.to_string().contains("rule-a"), "{found}");
}

#[sqlx::test]
async fn deleting_a_group_and_replacing_one_ask_for_their_own_actions(pool: PgPool) {
    rules_in_two_folders(&pool, &["alert.rules:create"], &["alert.rules:create"]).await;
    // Replacing creates, which was given back in `a` only. Deleting does not.
    let save = "/api/ruler/grafana/api/v1/rules/b";
    let body = json!({ "name": "g", "interval": "1m", "rules": [] });
    assert_eq!(status(&pool, "POST", save, USER, body).await, 403);
    // The rules were made through provisioning, which locks them against the ruler.
    sqlx::query("DELETE FROM alert_provenance")
        .execute(&pool)
        .await
        .unwrap();
    let group = "/api/ruler/grafana/api/v1/rules/b/g";
    assert_eq!(status(&pool, "DELETE", group, USER, Value::Null).await, 202);
}

#[sqlx::test]
async fn a_folder_scoped_role_silences_the_rules_of_that_folder_only(pool: PgPool) {
    let id = viewer(&pool).await;
    let source = json!({ "uid": "one", "name": "one", "type": "prometheus", "url": "http://127.0.0.1:1",
        "access": "proxy" });
    root(&pool, "POST", "/api/datasources", source).await;
    for uid in ["a", "b"] {
        root(&pool, "POST", "/api/folders", json!({ "uid": uid, "title": uid })).await;
        let rules = "/api/v1/provisioning/alert-rules";
        assert_eq!(status(&pool, "POST", rules, ROOT, rule_in(uid)).await, 201);
    }
    let silence = |rule: &str| {
        json!({ "matchers": [{ "name": "__alert_rule_uid__", "value": rule, "isRegex": false }],
            "startsAt": "2030-01-01T00:00:00Z", "endsAt": "2031-01-01T00:00:00Z", "comment": "work" })
    };
    let silences = "/api/alertmanager/grafana/api/v2/silences";
    assert_eq!(status(&pool, "POST", silences, USER, silence("in-a")).await, 403);

    let role = json!({ "name": "quiet", "uid": "quiet", "permissions": [
        { "action": "alert.silences:create", "scope": "folders:uid:a" },
        { "action": "alert.silences:write", "scope": "folders:uid:a" }] });
    root(&pool, "POST", "/api/access-control/roles", role).await;
    let give = json!({ "roleUid": "quiet" });
    root(&pool, "POST", &format!("/api/access-control/users/{id}/roles"), give).await;

    let (code, made) = call(&pool, "POST", silences, USER, Some(silence("in-a"))).await;
    assert_eq!(code, 200, "{made}");
    assert_eq!(status(&pool, "POST", silences, USER, silence("in-b")).await, 403);
    // A silence that is not about one rule stays with the org role.
    let mut general = silence("in-a");
    general["matchers"] = json!([{ "name": "team", "value": "db", "isRegex": false }]);
    assert_eq!(status(&pool, "POST", silences, USER, general.clone()).await, 403);
    // Nor is the silence of another folder taken over or ended.
    let (_, theirs) = call(&pool, "POST", silences, ROOT, Some(silence("in-b"))).await;
    let mut taken = silence("in-a");
    taken["id"] = theirs["silenceID"].clone();
    assert_eq!(status(&pool, "POST", silences, USER, taken).await, 403);
    let end = |made: &Value| {
        format!(
            "/api/alertmanager/grafana/api/v2/silence/{}",
            made["silenceID"].as_str().unwrap()
        )
    };
    assert_eq!(status(&pool, "DELETE", &end(&theirs), USER, Value::Null).await, 403);
    assert_eq!(status(&pool, "DELETE", &end(&made), USER, Value::Null).await, 200);
}

#[sqlx::test]
async fn reading_silences_taken_away_is_not_given_back_by_a_permission_elsewhere(pool: PgPool) {
    let id = viewer(&pool).await;
    root(&pool, "POST", "/api/folders", json!({ "uid": "a", "title": "a" })).await;
    let give = json!({ "items": [{ "userId": id, "permission": 2 }] });
    root(&pool, "POST", "/api/folders/a/permissions", give).await;
    let silences = "/api/alertmanager/grafana/api/v2/silences";
    assert_eq!(status(&pool, "GET", silences, USER, Value::Null).await, 200);
    take(
        &pool,
        "viewer",
        &["alert.silences:read", "alert.instances.external:read"],
    )
    .await;
    assert_eq!(status(&pool, "GET", silences, USER, Value::Null).await, 403);
}

#[sqlx::test]
async fn a_silence_offers_what_its_folder_role_or_the_org_role_still_allows(pool: PgPool) {
    let id = viewer(&pool).await;
    let source = json!({ "uid": "one", "name": "one", "type": "prometheus", "url": "http://127.0.0.1:1",
        "access": "proxy" });
    root(&pool, "POST", "/api/datasources", source).await;
    root(&pool, "POST", "/api/folders", json!({ "uid": "a", "title": "a" })).await;
    let rules = "/api/v1/provisioning/alert-rules";
    assert_eq!(status(&pool, "POST", rules, ROOT, rule_in("a")).await, 201);
    let silence = json!({ "matchers": [{ "name": "__alert_rule_uid__", "value": "in-a" }],
        "startsAt": "2030-01-01T00:00:00Z", "endsAt": "2031-01-01T00:00:00Z", "comment": "work" });
    let silences = "/api/alertmanager/grafana/api/v2/silences";
    let made = root(&pool, "POST", silences, silence).await;
    let one = format!(
        "/api/alertmanager/grafana/api/v2/silence/{}?accesscontrol=true",
        made["silenceID"].as_str().unwrap()
    );
    let may = |of: Value| {
        [
            of["accessControl"]["create"] == true,
            of["accessControl"]["write"] == true,
        ]
    };
    assert_eq!(may(call(&pool, "GET", &one, USER, None).await.1), [false; 2]);

    let role = json!({ "name": "quiet", "uid": "quiet", "permissions": [
        { "action": "alert.silences:create", "scope": "folders:uid:a" },
        { "action": "alert.silences:write", "scope": "folders:uid:a" }] });
    root(&pool, "POST", "/api/access-control/roles", role).await;
    let given = format!("/api/access-control/users/{id}/roles");
    root(&pool, "POST", &given, json!({ "roleUid": "quiet" })).await;
    assert_eq!(may(call(&pool, "GET", &one, USER, None).await.1), [true; 2]);

    // An Editor who lost both is offered neither, without the role of the folder.
    root(&pool, "DELETE", &format!("{given}/quiet"), Value::Null).await;
    sqlx::query("UPDATE org_member SET role = 'Editor' WHERE account_id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    take(&pool, "editor", &["alert.silences:create", "alert.silences:write"]).await;
    assert_eq!(may(call(&pool, "GET", &one, USER, None).await.1), [false; 2]);
}
