//! Whole dashboards, written as other systems export them, through the pages and the picture
//! route. Every expected value is worked out by hand from the fixture.

use super::*;

macro_rules! fixture {
    ($name:literal) => {
        (
            $name,
            include_str!(concat!("../../../tests/fixtures/dashboards/", $name, ".json")),
        )
    };
}

/// What a panel is expected to say: its title, texts it holds, texts it must not hold.
type Panel = (&'static str, &'static [&'static str], &'static [&'static str]);

fn plain(html: &str) -> String {
    let mut out = String::new();
    let mut tag = false;
    for c in html.chars() {
        match c {
            '<' => tag = true,
            '>' => {
                tag = false;
                out.push(' ');
            }
            c if !tag => out.push(c),
            _ => {}
        }
    }
    decode(&out.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn decode(text: &str) -> String {
    let mut out = text.to_owned();
    for (from, to) in [
        ("&#34;", "\""),
        ("&#39;", "'"),
        ("&#60;", "<"),
        ("&#62;", ">"),
        ("&#38;", "&"),
    ] {
        out = out.replace(from, to);
    }
    out
}

/// The markup of the panel with this title.
fn section<'a>(html: &'a str, title: &str) -> Option<&'a str> {
    // A chart writes its own heading, other panels get one from the grid.
    if let Some(at) = html.find(&format!(">{title}</h3>")) {
        let rest = &html[at..];
        return Some(&rest[..rest.find("</figure>").unwrap_or(rest.len())]);
    }
    let at = html.find(&format!(">{title}</h2>"))?;
    let rest = &html[at..];
    let end = ["<h2", "</section"].iter().filter_map(|mark| rest.find(mark)).min();
    Some(&rest[..end.unwrap_or(rest.len())])
}

fn check(html: &str, uid: &str, panels: &[Panel], wrong: &mut Vec<String>) {
    for (title, has, lacks) in panels {
        let Some(part) = section(html, title) else {
            let found: Vec<&str> = html
                .split("</h")
                .filter_map(|part| part.rsplit('>').next())
                .filter(|t| !t.is_empty())
                .take(40)
                .collect();
            wrong.push(format!("{uid}: no panel {title:?} among {found:?}"));
            continue;
        };
        // Both the words a reader gets and the attributes, for addresses and classes.
        let (words, markup) = (plain(part), decode(part));
        for wanted in *has {
            if !words.contains(wanted) && !markup.contains(wanted) {
                let links: Vec<&str> = markup
                    .split("href=\"")
                    .skip(1)
                    .filter_map(|p| p.split('"').next())
                    .collect();
                wrong.push(format!("{uid} / {title}: lacks {wanted:?} in {words:?} {links:?}"));
            }
        }
        for unwanted in *lacks {
            if words.contains(unwanted) {
                wrong.push(format!("{uid} / {title}: holds {unwanted:?} in {words:?}"));
            }
        }
    }
}

async fn page_of(pool: &PgPool, uid: &str) -> String {
    let (status, _, html) = send(pool, "superadmin", &format!("/d/{uid}/x"), None).await;
    assert_eq!(status, 200, "{uid}: {html}");
    html
}

async fn prepare(pool: &PgPool) {
    source(pool).await;
    let other = json!({ "name": "Other data", "uid": "other", "type": "testdata" });
    let (status, out) = call(pool, "POST", "/api/datasources", ADMIN, Some(other)).await;
    assert_eq!(status, 200, "{out}");
    let model = json!({ "type": "singlestat", "title": "From library", "valueName": "avg",
        "targets": [{ "refId": "A", "scenarioId": "csv_metric_values", "stringInput": "2,4" }] });
    let element = json!({ "name": "Shared", "kind": 1, "uid": "lib-old", "model": model });
    let (status, out) = call(pool, "POST", "/api/library-elements", ADMIN, Some(element)).await;
    assert_eq!(status, 200, "{out}");
}

/// Saves the fixture, reads its page and draws every panel as a picture.
async fn show(pool: &PgPool, (uid, text): (&str, &str), wrong: &mut Vec<String>) -> String {
    let board: Value = serde_json::from_str(text).unwrap();
    save(pool, board.clone()).await;
    let html = page_of(pool, uid).await;
    if html.contains("class=\"failure\"") {
        let at = html.find("class=\"failure\"").unwrap_or_default();
        let shown: String = html[at..].chars().take(200).collect();
        wrong.push(format!("{uid}: a panel fails: {}", plain(&shown)));
    }
    let rows = board["rows"].as_array().into_iter().flatten();
    let inside = rows.flat_map(|row| row["panels"].as_array().into_iter().flatten());
    let panels = board["panels"].as_array().into_iter().flatten().chain(inside);
    for id in panels.filter(|p| p["type"] != "row").filter_map(|p| p["id"].as_u64()) {
        let path = format!("/render/d-solo/{uid}/x?panelId={id}&width=600&height=300");
        let (status, _, body) = send(pool, "superadmin", &path, None).await;
        if status != 200 || !body.contains("PNG") {
            let shown: String = body.chars().take(120).collect();
            wrong.push(format!("{uid}: picture of panel {id} is {status} {shown}"));
        }
    }
    html
}

/// Rows of the data table of a panel, without its heading.
fn rows_of(html: &str, title: &str) -> usize {
    let part = section(html, title).unwrap_or_default();
    part.split("<tbody>")
        .nth(1)
        .map_or(0, |body| body.matches("<tr").count())
}

#[sqlx::test]
async fn old_shapes_show_what_their_options_say(pool: PgPool) {
    prepare(&pool).await;
    let mut wrong = Vec::new();

    let html = show(&pool, fixture!("rows-singlestat"), &mut wrong).await;
    check(
        &html,
        "rows-singlestat",
        &[
            // (10 + 20 + 90) / 3, between the thresholds 30 and 80.
            ("Average load", &["40.0%", "level-warn"], &[]),
            ("Worker state", &["Stopped"], &[]),
            // 1 + 2 + 3 lies in 5 to 10.
            ("Queue", &["Busy"], &[]),
            (
                "Old table",
                &["Server", "web", "0.5 B", "1.2 KiB"],
                &["secret", "alpha"],
            ),
        ],
        &mut wrong,
    );
    assert!(plain(&html).contains("Numbers"), "the row heading");

    let html = show(&pool, fixture!("graph-angular"), &mut wrong).await;
    check(
        &html,
        "graph-angular",
        &[
            // The largest of 1, 5, 3 and their mean, in bytes.
            ("Traffic", &["5 B", "3 B", "Threshold", "legend-table"], &[]),
            // The last value of each series.
            (
                "Latest per series",
                &["north", "south", "<td>7</td>", "<td>2</td>"],
                &[],
            ),
            // 1, 1, 2 and 3: two, one and one reading per step.
            ("Spread", &["1 to 2 2 2 to 3 1 3 to 4 1"], &[]),
        ],
        &mut wrong,
    );

    let html = show(&pool, fixture!("rows-collapsed-repeated"), &mut wrong).await;
    let words = plain(&html);
    for wanted in [
        "Zone east",
        "Zone west",
        "Hosts in east",
        "Hosts in west",
        "Hidden away",
    ] {
        if !words.contains(wanted) {
            wrong.push(format!("rows-collapsed-repeated: lacks {wanted:?}"));
        }
    }

    let html = show(&pool, fixture!("old-plugins"), &mut wrong).await;
    check(
        &html,
        "old-plugins",
        &[
            ("Old mappings", &["Three"], &[]),
            ("Old ranges", &["Forties"], &[]),
            ("Old pie", &["apples", "pears", " 4", " 6"], &[]),
            ("Old states", &["state"], &[]),
            ("Old plugin stat", &[" 8"], &[]),
            ("Styled table", &["2 KiB"], &[]),
        ],
        &mut wrong,
    );
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[sqlx::test]
async fn current_dashboards_show_what_their_options_say(pool: PgPool) {
    prepare(&pool).await;
    let mut wrong = Vec::new();

    let html = show(&pool, fixture!("every-kind"), &mut wrong).await;
    let board: Value = serde_json::from_str(fixture!("every-kind").1).unwrap();
    for panel in board["panels"].as_array().unwrap() {
        let title = panel["title"].as_str().unwrap();
        check(&html, "every-kind", &[(title.to_owned().leak(), &[], &[])], &mut wrong);
    }
    check(
        &html,
        "every-kind",
        &[("Kind text", &["Runbook", "Ayu"], &["**", "##"])],
        &mut wrong,
    );

    let html = show(&pool, fixture!("transform-join"), &mut wrong).await;
    // Ordered staff, region, sales, then sales divided by staff. Sorted by area.
    check(
        &html,
        "transform-join",
        &[(
            "Joined",
            &["People", "Area", "Each", "2 north 10 5", "4 south 20 5"],
            &["region", "staff"],
        )],
        &mut wrong,
    );

    let html = show(&pool, fixture!("transform-group"), &mut wrong).await;
    check(
        &html,
        "transform-group",
        &[
            // red: 5 + 11 over 2 rows, blue: 7 over 1.
            ("Grouped", &["red 16 2", "blue 7 1"], &[]),
            // The largest and the mean of 2, 4, 9.
            ("Reduced", &["alpha 9 5"], &[]),
            // Above 6 are blue 7 and red 11, the limit keeps the first.
            ("Filtered", &["blue 7"], &["11", " red "]),
            ("Configured", &["30%", "Scale from 0 to 60."], &["ceiling"]),
        ],
        &mut wrong,
    );

    let html = show(&pool, fixture!("overrides-mappings"), &mut wrong).await;
    check(
        &html,
        "overrides-mappings",
        &[
            (
                "Mapped",
                &["Item", "a Ready 15 25.0% Unset", "bee-b Broken Excellent 50.0% on"],
                &[],
            ),
            (
                "Regexp override",
                &["Disk", "1.50 kB", "net_a", "2.50 K"],
                &["disk_a", "A:"],
            ),
            ("No value", &["nothing yet"], &[]),
        ],
        &mut wrong,
    );

    let html = show(&pool, fixture!("table-cells"), &mut wrong).await;
    check(
        &html,
        "table-cells",
        &[(
            "Cells",
            &[
                "web one",
                "80",
                "Inspect",
                "/h/web",
                "https://example.com/a.png",
                "<svg",
                "hi",
            ],
            &[],
        )],
        &mut wrong,
    );
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[sqlx::test]
async fn variables_repeats_sources_and_times_apply(pool: PgPool) {
    prepare(&pool).await;
    let mut wrong = Vec::new();

    let html = show(&pool, fixture!("variables"), &mut wrong).await;
    check(
        &html,
        "variables",
        &[
            (
                "Load of prod at jkt",
                &[
                    "prod node",
                    " 75",
                    "Open prod node",
                    "env=prod&v=75&var-nodes=n1&var-nodes=n3",
                ],
                &["$", "[["],
            ),
            ("Per node n1 + n3", &["n1|n3"], &["${"]),
            ("Note", &["Env prod", "site jkt"], &["$"]),
        ],
        &mut wrong,
    );
    let markup = decode(&html);
    for wanted in ["Nodes n1,n3", "Runbook prod", "/run/prod"] {
        if !markup.contains(wanted) {
            wrong.push(format!("variables: lacks {wanted:?}"));
        }
    }

    let html = show(&pool, fixture!("repeats"), &mut wrong).await;
    let words = plain(&html);
    for wanted in [
        "Row for n1",
        "Row for n3",
        "Inside n1",
        "Inside n3",
        "Other",
        "Across n1",
        "Across n3",
    ] {
        if !words.contains(wanted) {
            wrong.push(format!("repeats: lacks {wanted:?}"));
        }
    }
    for unwanted in ["Inside n2", "Across n2", "Row for n2"] {
        if words.contains(unwanted) {
            wrong.push(format!("repeats: holds {unwanted:?}"));
        }
    }

    let html = show(&pool, fixture!("library-mixed"), &mut wrong).await;
    check(
        &html,
        "library-mixed",
        &[
            // The mean of 2 and 4, from the panel the library holds.
            ("From library", &[" 3"], &[]),
            ("Mixed", &["first 1", "second 2"], &[]),
            ("Borrowed", &["first", ">B<"], &[]),
        ],
        &mut wrong,
    );

    let html = show(&pool, fixture!("timeless"), &mut wrong).await;
    check(
        &html,
        "timeless",
        &[
            // The people column of each row, named by its town.
            (
                "Stat per row",
                &["Bogor", "Depok", "Bekasi", "11", "25", "7"],
                &["No data"],
            ),
            (
                "Bars per row",
                &["Bogor", "Depok", "Bekasi", "11", "25", "7"],
                &["No data"],
            ),
            // 11 + 25 + 7
            ("Sum of column", &["43"], &[]),
            ("Text categories", &["Bogor", "Depok", "Bekasi"], &["No data"]),
            ("Largest", &[" 5"], &["No data"]),
        ],
        &mut wrong,
    );

    // A public link draws the same names and rows.
    let path = "/api/dashboards/uid/timeless/public-dashboards";
    let (status, link) = call(&pool, "POST", path, ADMIN, Some(json!({ "isEnabled": true }))).await;
    assert_eq!(status, 200, "{link}");
    let path = format!("/public-dashboards/{}", link["accessToken"].as_str().unwrap());
    let (status, _, public) = send(&pool, "user", &path, None).await;
    assert_eq!(status, 200, "{public}");
    check(
        &public,
        "timeless, public",
        &[("Stat per row", &["Bogor", "Depok", "11", "25"], &["No data"])],
        &mut wrong,
    );

    let html = show(&pool, fixture!("time-overrides"), &mut wrong).await;
    // One reading per step over the panel's own time: an hour of 10 minutes, six hours of one
    // hour, two hours of 30 minutes. One more when now falls on a step.
    for (title, least) in [("Recent", 6), ("Whole", 6), ("Shifted", 4)] {
        let rows = rows_of(&html, title);
        if rows != least && rows != least + 1 {
            wrong.push(format!("time-overrides / {title}: {rows} rows, expected {least}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
