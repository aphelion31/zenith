//! What a contact point is told: one group of alerts that belong together.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::routing::Labels;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Firing,
    Resolved,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Alert {
    pub status: Status,
    pub labels: Labels,
    pub annotations: Labels,
    pub starts_at: DateTime<Utc>,
    /// None while the alert fires.
    pub ends_at: Option<DateTime<Utc>>,
    pub value: Option<f64>,
    /// The same for every message about this alert.
    pub fingerprint: String,
    /// The page of the rule.
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Notification {
    /// The name of the contact point.
    pub receiver: String,
    /// Resolved once no alert in the group fires.
    pub status: Status,
    pub group_labels: Labels,
    /// Labels and annotations that all alerts share.
    pub common_labels: Labels,
    pub common_annotations: Labels,
    pub alerts: Vec<Alert>,
    /// The page that lists the alerts.
    pub url: String,
    /// The panel picture, for the senders that show one. Not part of the JSON.
    #[serde(skip)]
    pub image: Option<Image>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    pub png: Vec<u8>,
    /// Set when the picture was uploaded to a storage.
    pub url: Option<String>,
}
