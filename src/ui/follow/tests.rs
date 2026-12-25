use super::*;
use crate::{tests::call, ui::dashboards::tests::send};

const ADMIN: Option<&str> = Some("superadmin");

fn vars(pairs: &[(&str, &str)]) -> Vars {
    Vars(pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect())
}

fn text(name: &str, values: &[&str]) -> Field {
    Field::new(
        name,
        Values::Text(values.iter().map(|v| Some((*v).to_owned())).collect()),
    )
}

#[test]
fn names_are_filled_in_every_way_a_query_may_write_them() {
    let row = vars(&[("host", "web 1"), ("__span.tags.http.status", "500"), ("empty", "")]);
    let fill = |template: &str| filled(template, &row, |_, v| v.to_owned());
    for template in [
        "$host",
        "${host}",
        "[[host]]",
        "${host:raw}",
        "${__data.fields.host}",
        "${__data.fields[\"host\"]}",
    ] {
        assert_eq!(fill(template).as_deref(), Some("web 1"), "{template}");
    }
    assert_eq!(fill("${__span.tags[\"http.status\"]}").as_deref(), Some("500"));
    // What the source fills in itself stays, and so does a group of label_replace.
    let kept = "rate(x{a=\"$1\"}[$__rate_interval]) ${__from}";
    assert_eq!(fill(kept).as_deref(), Some(kept));
    for template in ["$nobody", "${empty}", "${__span.tags.nobody}", "$__tags"] {
        assert_eq!(fill(template), None, "{template}");
    }
}

#[test]
fn a_value_cannot_leave_its_quotes() {
    let row = vars(&[("v", r#"a"} or {b='`"#), ("s", r"x\' OR 1=1"), ("n", "7")]);
    let fill = |kind: &str, template: &str| filled(template, &row, |b, v| quoted(kind, b, v)).unwrap();
    assert_eq!(fill("loki", r#"{x="$v"}"#), r#"{x="a\"} or {b='`"}"#);
    assert_eq!(fill("loki", "{x=`$v`}"), r#"{x=`a"} or {b='`}"#);
    assert_eq!(fill("postgres", "n = $n and s = '$s'"), r"n = 7 and s = 'x\'' OR 1=1'");
    assert_eq!(fill("mysql", "s = '$s'"), r"s = 'x\\'' OR 1=1'");
    // The first value does not open or close quotes for the second.
    assert_eq!(fill("postgres", "'$s' '$s'"), r"'x\'' OR 1=1' 'x\'' OR 1=1'");
}

#[test]
fn a_correlation_reads_more_names_out_of_a_value() {
    let read = |stored: Value, field: &str, value: &str| {
        let mut found = Reading::of(&stored, field).unwrap().read(&vars(&[(field, value)]));
        found.sort();
        found
    };
    let named = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
    };
    let regex = |expression: &str| json!({ "type": "regex", "expression": expression });
    assert_eq!(
        read(
            json!({ "type": "logfmt" }),
            "msg",
            "host=srv001 endpoint=/test app=\"my foo\""
        ),
        named(&[("app", "my foo"), ("endpoint", "/test"), ("host", "srv001")])
    );
    assert_eq!(
        read(regex(r"/\w+ (\w+)/"), "employee", "John Doe"),
        named(&[("employee", "Doe")])
    );
    let mut mapped = regex(r"/(\w+) (\w+)/");
    mapped["mapValue"] = json!("name");
    assert_eq!(read(mapped, "employee", "John Doe"), named(&[("name", "John")]));
    assert_eq!(
        read(regex(r"(?<first>\w+) (?<last>\w+)"), "employee", "John Doe"),
        named(&[("first", "John"), ("last", "Doe")])
    );
    // A lookahead, as the documentation of trace correlations uses one.
    let mut tag = regex(r#"{(?=[^\}]*\bkey":"service.name")[^\}]*\bvalue":"(.*?)".*}"#);
    tag["mapValue"] = json!("service");
    let tags = r#"[{"key":"host","value":"h1"},{"key":"service.name","value":"api"}]"#;
    assert_eq!(read(tag, "serviceTags", tags), named(&[("service", "api")]));
    assert!(Reading::of(&regex("("), "x").is_none());
}

/// A source of each kind with links to the others, and the rules of the one asked.
async fn linked(pool: &PgPool, uid: &str, settings: Value) -> Follow {
    for (name, kind, settings) in [
        ("loki", "loki", json!({})),
        ("prom", "prometheus", json!({})),
        ("pyro", "grafana-pyroscope-datasource", json!({})),
        ("tempo", "tempo", json!({})),
        (uid, if uid == "lines" { "loki" } else { "tempo" }, settings),
    ] {
        let body =
            json!({ "name": name, "uid": name, "type": kind, "url": "http://127.0.0.1:9", "jsonData": settings });
        let (status, said) = call(pool, "POST", "/api/datasources", ADMIN, Some(body)).await;
        assert_eq!(status, 200, "{said}");
    }
    let (org_id, account_id): (i64, i64) = sqlx::query_as(
        "SELECT org_id, account_id FROM org_member m JOIN account a ON a.id = m.account_id WHERE m.role = 'Admin' LIMIT 1",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let me = Session {
        account_id,
        org_id,
        org_role: "Admin".into(),
        is_admin: true,
        email: String::new(),
        name: String::new(),
    };
    let queries = [json!({ "refId": "A", "datasource": { "uid": uid } })];
    let range = Range { from: 1000, to: 2000 };
    load(pool, &me, &queries, range, Some("/z"), true).await.unwrap()
}

#[sqlx::test]
async fn fields_are_read_out_of_lines_and_lead_to_their_trace(pool: PgPool) {
    let settings = json!({ "derivedFields": [
        { "name": "TraceID", "matcherRegex": "trace_id=(\\w+)", "url": "${__value.raw}", "datasourceUid": "tempo",
          "urlDisplayLabel": "Open the trace" },
        { "name": "User", "matcherType": "label", "matcherRegex": "user[_]?id", "targetBlank": true,
          "url": "https://people.example/${__value.raw}" },
        { "name": "Script", "matcherRegex": "(\\w+)", "url": "javascript:alert(${__value.raw})" },
    ] });
    let follow = linked(&pool, "lines", settings).await;
    let mut line = text("Line", &["done trace_id=abc", "nothing"]);
    line.labels.insert("user_id".into(), "u/1".into());
    let time = Field::new("Time", Values::Time(vec![Some(1), Some(2)]));
    let mut results = BTreeMap::from([("A".to_owned(), Ok(vec![Frame::new("", vec![time, line])]))]);
    derive(&follow, &mut results);
    let frame = &results["A"].as_ref().unwrap()[0];
    let names: Vec<&str> = frame.fields.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["Time", "Line", "TraceID", "User", "Script"]);
    type Found = (String, String, Option<(String, String, bool)>);
    let of = |row: usize| -> Vec<Found> {
        let found = follow.row("A", frame, row).into_iter();
        found
            .map(|f| (f.field, f.value, f.jump.map(|j| (j.url, j.title, j.new_tab))))
            .collect()
    };
    let user = (
        "User".into(),
        "u/1".into(),
        Some((
            "https://people.example/u%2F1".into(),
            "https://people.example/u%2F1".into(),
            true,
        )),
    );
    let first = of(0);
    let trace = "/z/explore?source=tempo&q=abc&view=table&from=1000&to=2000";
    assert_eq!(
        first[0],
        (
            "TraceID".into(),
            "abc".into(),
            Some((trace.into(), "Open the trace".into(), false))
        )
    );
    assert_eq!(first[1], user);
    assert_eq!(
        first[2],
        ("Script".into(), "done".into(), None),
        "a script is no address"
    );
    assert_eq!(of(1)[0], user, "a line without an id has no trace");
}

#[sqlx::test]
async fn a_span_leads_to_its_logs_metrics_and_profiles(pool: PgPool) {
    let settings = json!({
        "tracesToLogsV2": { "datasourceUid": "loki", "spanStartTimeShift": "-1m", "spanEndTimeShift": "5s",
            "tags": [{ "key": "service.name", "value": "app" }, { "key": "k8s.pod" }, { "key": "nobody" }],
            "filterByTraceID": true, "filterBySpanID": true },
        "tracesToMetrics": { "datasourceUid": "prom", "queries": [
            { "name": "Rate", "query": "rate(calls{$__tags, path=\"${__span.tags[\"http.path\"]}\"}[5m])" },
            { "query": "x{y=\"${__span.tags.nobody}\"}" },
        ] },
        "tracesToProfiles": { "datasourceUid": "pyro", "profileTypeId": "cpu", "customQuery": true, "query": "a=\"b\"" },
    });
    let follow = linked(&pool, "spans", settings).await;
    let tags = r#"[{"key":"http.path","value":"/a\"b"},{"key":"pyroscope.profile.id","value":"p1"}]"#;
    let frame = Frame::new(
        "Trace",
        vec![
            text("traceID", &["t1", "t1"]),
            text("spanID", &["s1", "s2"]),
            text("operationName", &["GET", "db"]),
            text("serviceName", &["api", "db"]),
            text("serviceTags", &[r#"[{"key":"k8s.pod","value":"p-0"}]"#, "[]"]),
            text("tags", &[tags, "[]"]),
            Field::new("startTime", Values::Number(vec![Some(100_000.0); 2])),
            Field::new("duration", Values::Number(vec![Some(2500.5); 2])),
        ],
    );
    let jumps = follow.span("A", &frame, 0, ("api: GET", 9.0));
    let said: Vec<(String, String)> = jumps
        .into_iter()
        .map(|j| (j.title, j.url.replace("/z/explore?source=", "")))
        .collect();
    let q = |query: &str| encode(query);
    assert_eq!(said[0].0, "Logs for this span");
    let lines = r#"{app="api", k8s_pod="p-0"} |= "t1" |= "s1""#;
    assert_eq!(said[0].1, format!("loki&q={}&view=logs&from=40000&to=107501", q(lines)));
    assert_eq!(said[1].0, "Rate");
    let rate = r#"rate(calls{service="api", path="/a\"b"}[5m])"#;
    assert!(
        said[1]
            .1
            .starts_with(&format!("prom&q={}&view=chart&from=-20000&to=222501", q(rate))),
        "{said:?}"
    );
    assert_eq!(said[2].0, "Profiles for this span");
    assert!(
        said[2].1.contains("spanSelector=p1") && said[2].1.contains(&q("{a=\"b\"}")),
        "{said:?}"
    );
    assert_eq!(said.len(), 3, "a query with an unknown tag is no link: {said:?}");
    // The other span has no profile and no path.
    let other = follow.span("A", &frame, 1, ("api: GET", 9.0));
    assert_eq!(other.len(), 1);
}

#[sqlx::test]
async fn a_correlation_is_a_link_in_explore(pool: PgPool) {
    for body in [
        json!({ "name": "Demo", "uid": "demo", "type": "testdata" }),
        json!({ "name": "Loki", "uid": "loki", "type": "loki", "url": "http://127.0.0.1:9" }),
    ] {
        assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    }
    let of = "/api/datasources/uid/demo/correlations";
    for body in [
        json!({ "targetUID": "loki", "label": "Lines of ${host}", "type": "query", "config": { "type": "query",
            "field": "host", "target": { "expr": "{host=\"${short}\", n=\"${n}\"}" },
            "transformations": [{ "type": "regex", "expression": "(\\w+)\\.", "mapValue": "short" }] } }),
        json!({ "label": "Page", "type": "external", "config": { "type": "external", "field": "host",
            "target": { "url": "https://hosts.example/?h=${__value.raw}" } } }),
        json!({ "targetUID": "loki", "label": "Never", "type": "query",
            "config": { "type": "query", "field": "host", "target": { "expr": "$nobody" } } }),
    ] {
        assert_eq!(call(&pool, "POST", of, ADMIN, Some(body)).await.0, 200);
    }
    let table = "/explore?source=demo&view=table&from=1000&to=2000&f.scenarioId=csv_content&f.csvContent=host%2Cn%0Aweb.local%2C1";
    let (status, _, html) = send(&pool, "superadmin", table, None).await;
    assert_eq!(status, 200);
    let url = format!(
        "/explore?source=loki&q={}&view=logs&from=1000&to=2000",
        encode("{host=\"web\", n=\"1\"}")
    );
    let html = html.replace("&#38;", "&").replace("&amp;", "&");
    assert!(html.contains(&url) && html.contains("Lines of web.local"), "{html}");
    assert!(html.contains("https://hosts.example/?h=web.local"), "{html}");
    assert!(!html.contains("Never"), "{html}");
}
