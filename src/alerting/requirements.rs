//! Labels and annotations an org requires of its alert rules.
//! Dependencies: rules. Side effects: stores rule_requirements.

use std::collections::BTreeMap;

use sqlx::PgPool;

/// Required label names and annotation names.
pub type Required = (Vec<String>, Vec<String>);

pub async fn read(pool: &PgPool, org_id: i64) -> Result<Required, sqlx::Error> {
    let found = sqlx::query_as("SELECT labels, annotations FROM rule_requirements WHERE org_id = $1")
        .bind(org_id)
        .fetch_optional(pool)
        .await?;
    Ok(found.unwrap_or_default())
}

/// The caller checks that this is an Admin of the org. Rules already stored stay as they are.
pub async fn save(pool: &PgPool, org_id: i64, (labels, annotations): Required) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO rule_requirements (org_id, labels, annotations) VALUES ($1, $2, $3)
         ON CONFLICT (org_id) DO UPDATE SET labels = excluded.labels, annotations = excluded.annotations",
    )
    .bind(org_id)
    .bind(labels)
    .bind(annotations)
    .execute(pool)
    .await
    .map(drop)
}

/// What a rule lacks, as one sentence.
pub fn missing(
    (labels, annotations): &Required,
    has_labels: &BTreeMap<String, String>,
    has_annotations: &BTreeMap<String, String>,
) -> Option<String> {
    let lacks = |kind: &str, wanted: &[String], has: &BTreeMap<String, String>| {
        wanted
            .iter()
            .filter(|name| has.get(*name).is_none_or(|value| value.trim().is_empty()))
            .map(|name| format!("{kind} {name}"))
            .collect::<Vec<_>>()
    };
    let mut found = lacks("the label", labels, has_labels);
    found.extend(lacks("the annotation", annotations, has_annotations));
    (!found.is_empty()).then(|| format!("Alert rules here need {}", found.join(", ")))
}
