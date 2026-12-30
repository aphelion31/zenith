//! Inhibition rules: while an alert matching the source fires, matching targets are not sent. They
//! come from provisioning files.

use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use super::{
    notifier::Active,
    routing::{Labels, Matcher},
};

#[derive(Deserialize, Serialize)]
struct Condition {
    label: String,
    #[serde(rename = "type", default = "equals")]
    operator: String,
    value: String,
}

fn equals() -> String {
    "=".into()
}

#[derive(Deserialize, Serialize)]
pub struct Spec {
    source_matchers: Vec<Condition>,
    target_matchers: Vec<Condition>,
    /// Labels that source and target must share.
    #[serde(default)]
    equal: Vec<String>,
}

fn compile(conditions: &[Condition]) -> Option<Vec<Matcher>> {
    let made: Option<Vec<Matcher>> = conditions
        .iter()
        .map(|one| Matcher::new(&one.label, &one.operator, &one.value))
        .collect();
    // An empty list would match every alert.
    made.filter(|made| !made.is_empty())
}

fn matches(matchers: &[Matcher], labels: &Labels) -> bool {
    matchers.iter().all(|matcher| matcher.accepts(labels))
}

pub async fn provision(pool: &PgPool, org_id: i64, name: &str, entry: &serde_json::Value) -> anyhow::Result<()> {
    let spec: Spec = serde_json::from_value(entry.clone())?;
    anyhow::ensure!(
        compile(&spec.source_matchers).is_some() && compile(&spec.target_matchers).is_some(),
        "inhibition rule {name} needs source_matchers and target_matchers with working patterns"
    );
    sqlx::query(
        "INSERT INTO inhibition_rule (org_id, name, spec) VALUES ($1, $2, $3)
         ON CONFLICT (org_id, name) DO UPDATE SET spec = excluded.spec, imported_from = NULL",
    )
    .bind(org_id)
    .bind(name)
    .bind(sqlx::types::Json(spec))
    .execute(pool)
    .await?;
    Ok(())
}

/// Puts `rules` in place of those an earlier import under `source` brought. No rules removes them.
pub async fn replace(pool: &PgPool, org_id: i64, source: &str, rules: &[serde_json::Value]) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM inhibition_rule WHERE org_id = $1 AND imported_from = $2")
        .bind(org_id)
        .bind(source)
        .execute(&mut *tx)
        .await?;
    let mut n = 0;
    for rule in rules {
        // A name a file already uses is skipped.
        loop {
            let added = sqlx::query(
                "INSERT INTO inhibition_rule (org_id, name, spec, imported_from) VALUES ($1, $2, $3, $4)
                 ON CONFLICT (org_id, name) DO NOTHING",
            )
            .bind(org_id)
            .bind(format!("{source}/{n}"))
            .bind(rule)
            .bind(source)
            .execute(&mut *tx)
            .await?;
            n += 1;
            if added.rows_affected() == 1 {
                break;
            }
        }
    }
    tx.commit().await
}

/// Notes on each alert the rules that hold it back. An alert matching both sides of a rule does not
/// hold back another one doing so, or both would be lost.
pub async fn apply(pool: &PgPool, org_id: i64, alerts: &mut [Active]) -> Result<(), sqlx::Error> {
    let rules: Vec<(String, sqlx::types::Json<Spec>)> =
        sqlx::query_as("SELECT name, spec FROM inhibition_rule WHERE org_id = $1 ORDER BY name")
            .bind(org_id)
            .fetch_all(pool)
            .await?;
    for (name, spec) in rules {
        let (Some(source), Some(target)) = (compile(&spec.source_matchers), compile(&spec.target_matchers)) else {
            continue;
        };
        let firing: Vec<Labels> = alerts
            .iter()
            .filter(|one| one.alert.ends_at.is_none() && matches(&source, &one.alert.labels))
            .map(|one| one.alert.labels.clone())
            .collect();
        for one in &mut *alerts {
            let labels = &one.alert.labels;
            let both = matches(&source, labels);
            if matches(&target, labels)
                && firing.iter().any(|from| {
                    !(both && matches(&target, from))
                        && spec.equal.iter().all(|label| from.get(label) == labels.get(label))
                })
            {
                one.inhibitions.push(name.clone());
            }
        }
    }
    Ok(())
}
