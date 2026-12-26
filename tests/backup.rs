//! A backup of one server restored into another is the same server. Runs where
//! `ZENITH_TEST_PG_TOOLS` says pg_dump of the server's version is at hand, as in CI.
//! Dependencies: the built binary, the two scripts, PostgreSQL. Side effects: makes two databases.

use std::{path::Path, process::Command};

use sqlx::{Connection as _, PgConnection};

fn script(name: &str, folder: &Path, database: &str, files: &Path) -> bool {
    Command::new("sh")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts").join(name))
        .arg(folder)
        .env("ZENITH_DATABASE_URL", database)
        .env("ZENITH_PATHS_PROVISIONING", files)
        .env("ZENITH_SECRET_KEY", "test-secret-test-secret-test-secret")
        .env_remove("ZENITH_EXTERNAL_IMAGE_STORAGE_LOCAL_PATH")
        .status()
        .unwrap()
        .success()
}

fn zenith(database: &str, args: &[&str]) {
    let status = Command::new(env!("CARGO_BIN_EXE_zenith"))
        .args(args)
        .env("ZENITH_DATABASE_URL", database)
        .status()
        .unwrap();
    assert!(status.success(), "zenith {args:?}");
}

#[tokio::test]
async fn a_restored_backup_holds_what_the_server_held() {
    if std::env::var_os("ZENITH_TEST_PG_TOOLS").is_none() {
        eprintln!("ZENITH_TEST_PG_TOOLS is not set, nothing was checked");
        return;
    }
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL names the test server");
    let mut admin = PgConnection::connect(&url).await.unwrap();
    let mut database = async |part: &str| {
        let name = format!("zenith_backup_{part}_{}", std::process::id());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&mut admin)
            .await
            .unwrap();
        format!("{}/{name}", url.rsplit_once('/').unwrap().0)
    };
    let (old, new) = (database("old").await, database("new").await);
    let dir = std::env::temp_dir().join(format!("zenith-backup-{}", std::process::id()));
    let (kept, files, restored) = (dir.join("kept"), dir.join("files"), dir.join("restored"));
    std::fs::create_dir_all(files.join("alerting")).unwrap();
    std::fs::write(files.join("alerting/a.yaml"), "apiVersion: 1\n").unwrap();
    zenith(&old, &["migrate"]);
    zenith(&old, &["create-org", "Kept"]);

    assert!(script("backup.sh", &kept, &old, &files));
    let settings = std::fs::read_to_string(kept.join("settings.env")).unwrap();
    assert!(
        !settings.contains("test-secret") && !settings.contains("postgres://"),
        "{settings}"
    );
    let named = std::fs::read_to_string(kept.join("secrets-to-keep.txt")).unwrap();
    assert!(named.contains("ZENITH_SECRET_KEY"), "{named}");

    // A database in use is left alone.
    assert!(!script("restore.sh", &kept, &old, &restored));
    assert!(script("restore.sh", &kept, &new, &restored));
    assert_eq!(
        std::fs::read_to_string(restored.join("alerting/a.yaml")).unwrap(),
        "apiVersion: 1\n"
    );
    zenith(&new, &["migrate"]);
    let mut restored_to = PgConnection::connect(&new).await.unwrap();
    let found: i64 = sqlx::query_scalar("SELECT count(*) FROM org WHERE name = 'Kept'")
        .fetch_one(&mut restored_to)
        .await
        .unwrap();
    assert_eq!(found, 1);
    std::fs::remove_dir_all(dir).unwrap();
}
