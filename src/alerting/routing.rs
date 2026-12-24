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

#[derive(Default)]
pub struct Route {
    /// Empty means the receiver of the parent route.
    pub receiver: String,
    pub matchers: Vec<Matcher>,
    /// Also try the routes after this one.
    pub proceed: bool,
    pub routes: Vec<Route>,
}

impl Route {
    /// The deepest matching routes win. The root takes every alert no child wants, so none is lost.
    pub fn receivers(&self, labels: &Labels) -> Vec<&str> {
        self.collect(labels, &self.receiver)
    }

    fn collect<'a>(&'a self, labels: &Labels, inherited: &'a str) -> Vec<&'a str> {
        let receiver = if self.receiver.is_empty() {
            inherited
        } else {
            &self.receiver
        };
        let mut found = Vec::new();
        for route in &self.routes {
            if route.matchers.iter().all(|matcher| matcher.accepts(labels)) {
                found.extend(route.collect(labels, receiver));
                if !route.proceed {
                    break;
                }
            }
        }
        if found.is_empty() {
            found.push(receiver);
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(pairs: &[(&str, &str)]) -> Labels {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn route(receiver: &str, matcher: (&str, &str, &str), proceed: bool, routes: Vec<Route>) -> Route {
        let matchers = vec![Matcher::new(matcher.0, matcher.1, matcher.2).unwrap()];
        Route {
            receiver: receiver.into(),
            matchers,
            proceed,
            routes,
        }
    }

    #[test]
    fn the_deepest_match_wins_and_the_root_catches_the_rest() {
        let critical = route("pager", ("severity", "=", "critical"), false, vec![]);
        let quiet = route("", ("severity", "=", "info"), false, vec![]);
        let database = route("dba", ("team", "=", "db"), false, vec![critical, quiet]);
        let root = Route {
            receiver: "ops".into(),
            routes: vec![database],
            ..Default::default()
        };
        assert_eq!(
            root.receivers(&labels(&[("team", "db"), ("severity", "critical")])),
            ["pager"]
        );
        assert_eq!(
            root.receivers(&labels(&[("team", "db"), ("severity", "info")])),
            ["dba"]
        );
        assert_eq!(root.receivers(&labels(&[("team", "db")])), ["dba"]);
        assert_eq!(root.receivers(&labels(&[("team", "web")])), ["ops"]);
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
        assert_eq!(
            root.receivers(&labels(&[("env", "prod"), ("team", "web")])),
            ["audit", "web"]
        );
        assert_eq!(root.receivers(&labels(&[("env", "preprod"), ("team", "web")])), ["web"]);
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
