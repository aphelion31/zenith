//! Charts as server-rendered SVG: line, bar, stat and table from one series type.
//! Dependencies: askama (templates/chart.html). Main: `Chart::render`. Side effects: None.

use askama::Template;

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Line,
    Bar,
    Stat,
    Table,
}

/// Points are (Unix seconds, value). `None` (or NaN, infinity) is a gap and is drawn as one.
pub struct Series {
    pub name: String,
    pub points: Vec<(i64, Option<f64>)>,
}

pub struct Chart {
    /// Unique on the page, it prefixes element ids.
    pub id: String,
    pub title: String,
    pub unit: String,
    pub kind: Kind,
    pub series: Vec<Series>,
}

impl Chart {
    pub fn render(&self) -> askama::Result<String> {
        Ok(String::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-24 00:00:00 UTC.
    const T0: i64 = 1_798_070_400;

    fn chart(kind: Kind, values: &[Option<f64>]) -> Chart {
        Chart {
            id: "c1".into(),
            title: "Response time".into(),
            unit: "ms".into(),
            kind,
            series: vec![Series {
                name: "api".into(),
                points: values
                    .iter()
                    .enumerate()
                    .map(|(i, v)| (T0 + 60 * i as i64, *v))
                    .collect(),
            }],
        }
    }

    #[test]
    fn line_has_ticks_unit_legend_and_a_text_alternative() {
        let html = chart(Kind::Line, &[Some(10.0), Some(90.0), Some(40.0)])
            .render()
            .unwrap();
        for part in [
            "role=\"img\"",
            "<title",
            "<desc",
            "api: lowest 10 ms, highest 90 ms, latest 40 ms",
            "Unit: ms",
            ">0</text>",
            ">100</text>",
            ">00:00</text>",
            ">00:02</text>",
            "class=\"legend\"",
            "<table",
            "UTC",
        ] {
            assert!(html.contains(part), "missing {part} in {html}");
        }
        assert!(!html.contains("style="), "the CSP forbids inline style");
    }

    #[test]
    fn a_missing_value_breaks_the_line_and_is_marked() {
        let html = chart(
            Kind::Line,
            &[Some(1.0), Some(2.0), None, Some(3.0), Some(f64::NAN), Some(4.0)],
        )
        .render()
        .unwrap();
        let path = html.split(" d=\"").nth(1).unwrap().split('"').next().unwrap();
        assert_eq!(path.matches('M').count(), 3, "{path}");
        assert_eq!(html.matches("class=\"gap\"").count(), 2);
        assert!(html.contains("2 gaps without data"));
        assert!(html.contains("No data</td>"));
        assert!(!html.contains("NaN"));
    }

    #[test]
    fn bars_start_at_zero_and_skip_missing_values() {
        let html = chart(Kind::Bar, &[Some(5.0), None, Some(8.0)]).render().unwrap();
        assert_eq!(html.matches("<rect class=\"bar ").count(), 2);
        assert!(html.contains(">0</text>"));
    }

    #[test]
    fn stat_shows_the_latest_value_or_says_there_is_none() {
        let html = chart(Kind::Stat, &[Some(5.0), Some(1234.5)]).render().unwrap();
        assert!(html.contains("1234.5") && html.contains("24 Dec 00:01 UTC"));
        let html = chart(Kind::Stat, &[Some(5.0), None]).render().unwrap();
        assert!(html.contains("No data") && !html.contains(">5<"));
    }

    #[test]
    fn table_is_shown_directly() {
        let html = chart(Kind::Table, &[Some(5.0)]).render().unwrap();
        assert!(html.contains("<table") && !html.contains("<svg") && !html.contains("<details"));
    }

    #[test]
    fn empty_and_all_missing_series_say_so() {
        for values in [&[][..], &[None, None][..]] {
            let html = chart(Kind::Line, values).render().unwrap();
            assert!(
                html.contains("No data for this period") && !html.contains("<svg"),
                "{html}"
            );
        }
    }

    #[test]
    fn flat_and_extreme_values_still_render() {
        for v in [0.0, 5.0, -5.0, 1e-9, 1e12, 1e308] {
            let html = chart(Kind::Line, &[Some(v), Some(v)]).render().unwrap();
            assert!(!html.contains("NaN") && !html.contains("inf%"), "{v}: {html}");
        }
    }

    #[test]
    fn names_are_escaped() {
        let mut c = chart(Kind::Line, &[Some(1.0)]);
        c.title = "<script>x</script>".into();
        c.series[0].name = "\"><img>".into();
        c.id = "a\"b)".into();
        let html = c.render().unwrap();
        assert!(!html.contains("<script>") && !html.contains("<img>") && !html.contains("a\"b)"));
    }
}
