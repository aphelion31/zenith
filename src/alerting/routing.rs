//! Which contact points receive an alert: a tree of routes matched against its labels.

use std::collections::BTreeMap;

use regex::Regex;

pub type Labels = BTreeMap<String, String>;

pub enum Test {
    Is(String),
    IsNot(String),
    Like(Regex),
    NotLike(Regex),
}

pub struct Matcher {
    label: String,
    test: Test,
}

impl Matcher {
    /// Patterns must match the whole value, so `prod` does not match `preprod`.
    pub fn new(label: &str, operator: &str, value: &str) -> Option<Self> {
        let pattern = || Regex::new(&format!("^(?:{value})$")).ok();
        let test = match operator {
            "=" => Test::Is(value.into()),
            "!=" => Test::IsNot(value.into()),
            "=~" => Test::Like(pattern()?),
            "!~" => Test::NotLike(pattern()?),
            _ => return None,
        };
        Some(Self {
            label: label.into(),
            test,
        })
    }

    /// Reads `team="db"`, with or without the quotes.
    pub fn parse(text: &str) -> Option<Self> {
        let (label, operator, value) = Self::split(text)?;
        Self::new(label, operator, value)
    }

    /// The label, operator and value of `team="db"`, without checking the pattern.
    pub fn split(text: &str) -> Option<(&str, &str, &str)> {
        let at = text.find(['=', '!'])?;
        let (label, rest) = text.split_at(at);
        // The longer operators first, `=` is the start of `=~`.
        let operator = ["=~", "!~", "!=", "="]
            .into_iter()
            .find(|operator| rest.starts_with(operator))?;
        let value = rest[operator.len()..].trim();
        let unquoted = value.strip_prefix('"').and_then(|value| value.strip_suffix('"'));
        Some((label.trim(), operator, unquoted.unwrap_or(value))).filter(|found| !found.0.is_empty())
    }

    /// A label the alert does not have counts as empty.
    pub fn accepts(&self, labels: &Labels) -> bool {
        let value = labels.get(&self.label).map_or("", String::as_str);
        match &self.test {
            Test::Is(want) => value == want,
            Test::IsNot(want) => value != want,
            Test::Like(pattern) => pattern.is_match(value),
            Test::NotLike(pattern) => !pattern.is_match(value),
        }
    }
}

/// A checked policy. What the policy leaves open is already filled in from its parent.
#[derive(Default)]
pub struct Route {
    /// Tells the groups of different routes apart. Editing the matchers of a route starts new groups.
    pub id: String,
    pub receiver: String,
    /// Alerts with the same values for these labels share a message. `...` stands for all labels.
    pub group_by: Vec<String>,
    /// Seconds before the first message about a new group.
    pub wait: i64,
    /// Seconds between messages when the group changes.
    pub interval: i64,
    /// Seconds between messages when it does not.
    pub repeat: i64,
    /// Mute timings in which this route sends nothing.
    pub muted: Vec<String>,
    /// If any, the only mute timings in which it does send.
    pub active: Vec<String>,
    pub matchers: Vec<Matcher>,
    /// Also try the routes after this one.
    pub proceed: bool,
    pub routes: Vec<Route>,
}

impl Route {
    /// The deepest matching routes win. The root takes every alert no child wants, so none is lost.
    pub fn matching(&self, labels: &Labels) -> Vec<&Route> {
        let mut found = Vec::new();
        for route in &self.routes {
            if route.matchers.iter().all(|matcher| matcher.accepts(labels)) {
                found.extend(route.matching(labels));
                if !route.proceed {
                    break;
                }
            }
        }
        if found.is_empty() {
            found.push(self);
        }
        found
    }

    /// The labels that name the group this alert belongs to.
    pub fn group(&self, labels: &Labels) -> Labels {
        if self.group_by.iter().any(|label| label == "...") {
            return labels.clone();
        }
        let pick = |label: &String| Some((label.clone(), labels.get(label)?.clone()));
        self.group_by.iter().filter_map(pick).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(pairs: &[(&str, &str)]) -> Labels {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn receivers<'a>(root: &'a Route, pairs: &[(&str, &str)]) -> Vec<&'a str> {
        let labels = labels(pairs);
        root.matching(&labels)
            .into_iter()
            .map(|route| route.receiver.as_str())
            .collect()
    }

    fn route(receiver: &str, matcher: (&str, &str, &str), proceed: bool, routes: Vec<Route>) -> Route {
        let matchers = vec![Matcher::new(matcher.0, matcher.1, matcher.2).unwrap()];
        Route {
            receiver: receiver.into(),
            matchers,
            proceed,
            routes,
            ..Default::default()
        }
    }

    #[test]
    fn the_deepest_match_wins_and_the_root_catches_the_rest() {
        let critical = route("pager", ("severity", "=", "critical"), false, vec![]);
        let database = route("dba", ("team", "=", "db"), false, vec![critical]);
        let root = Route {
            receiver: "ops".into(),
            routes: vec![database],
            ..Default::default()
        };
        assert_eq!(receivers(&root, &[("team", "db"), ("severity", "critical")]), ["pager"]);
        assert_eq!(receivers(&root, &[("team", "db"), ("severity", "info")]), ["dba"]);
        assert_eq!(receivers(&root, &[("team", "db")]), ["dba"]);
        assert_eq!(receivers(&root, &[("team", "web")]), ["ops"]);
    }

    #[test]
    fn proceed_also_tries_the_next_route() {
        let audit = route("audit", ("env", "=~", "prod|staging"), true, vec![]);
        let web = route("web", ("team", "=", "web"), false, vec![]);
        let root = Route {
            receiver: "ops".into(),
            routes: vec![audit, web],
            ..Default::default()
        };
        assert_eq!(receivers(&root, &[("env", "prod"), ("team", "web")]), ["audit", "web"]);
        assert_eq!(receivers(&root, &[("env", "preprod"), ("team", "web")]), ["web"]);
    }

    #[test]
    fn a_group_is_named_by_the_labels_it_shares() {
        let alert = labels(&[("host", "a"), ("team", "db")]);
        let by = |names: &[&str]| Route {
            group_by: names.iter().map(|name| (*name).to_owned()).collect(),
            ..Default::default()
        };
        assert_eq!(by(&["team", "zone"]).group(&alert), labels(&[("team", "db")]));
        assert_eq!(by(&["..."]).group(&alert), alert);
        assert_eq!(by(&[]).group(&alert), Labels::new());
    }

    #[test]
    fn a_missing_label_is_empty_and_bad_input_is_refused() {
        assert!(Matcher::new("team", "!=", "db").unwrap().accepts(&labels(&[])));
        assert!(Matcher::new("team", "!~", "db.*").unwrap().accepts(&labels(&[])));
        assert!(!Matcher::new("team", "=~", "db.*").unwrap().accepts(&labels(&[])));
        assert!(Matcher::new("team", "=~", "(").is_none());
        assert!(Matcher::new("team", "~", "db").is_none());
    }
}
