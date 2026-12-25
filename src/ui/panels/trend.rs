//! Lines over a number that is not time, such as a sequence or a load level. Drawn by the chart
//! over time, so that it has every option of that one.
//! Dependencies: xychart, chart, options. Main: `draw`. Side effects: None.

use super::{Panel, xychart};
use crate::ui::{
    chart::{ALONG, Chart, Kind, Series},
    options::Options,
};

pub fn draw(panel: &Panel) -> askama::Result<String> {
    let (lines, cut) = xychart::series(panel, true);
    let mut options = Options::read(panel.json).with(panel.frames, panel.page.root.as_deref());
    options.style.along = Some(lines.first().map(|l| l.x.clone()).unwrap_or_default());
    let mut series: Vec<Series> = lines
        .into_iter()
        .map(|line| Series {
            row_of: None,
            name: line.name,
            // The chart places whole numbers, so x is kept to the thousandth.
            points: line
                .points
                .into_iter()
                .map(|(x, y)| (x, Some(y)))
                .chain(line.missing.into_iter().map(|x| (x, None)))
                .map(|(x, y)| ((x * ALONG).round() as i64, y))
                .collect(),
        })
        .collect();
    super::transformed(panel.json, &mut series);
    let html = Chart {
        id: panel.id.into(),
        title: panel.title.into(),
        unit: panel.unit.into(),
        kind: Kind::Line,
        series,
        options,
    }
    .render()?;
    Ok(match cut {
        true => html + r#"<p class="muted">Some are left out: at most 8 series of 1000 points are drawn.</p>"#,
        false => html,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::ui::panels::xychart::tests::{column, drawn};

    #[test]
    fn joins_points_in_the_order_of_x() {
        let html = drawn(
            draw,
            json!({}),
            vec![column("step", &[2.0, 1.0]), column("v", &[20.0, 10.0])],
        );
        assert!(html.contains("class=\"line") && !html.contains("UTC"), "{html}");
        assert!(html.contains(">step</span></th>"), "{html}");
        assert!(html.find(">1</th>").unwrap() < html.find(">2</th>").unwrap());
    }
}
