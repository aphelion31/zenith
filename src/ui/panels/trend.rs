//! Lines over a number that is not time, such as a sequence or a load level.
//! Dependencies: xychart. Main: `draw`. Side effects: None.

use super::{Panel, xychart};

pub fn draw(panel: &Panel) -> askama::Result<String> {
    xychart::render(panel, true, None)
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
        assert!(html.contains("d=\"M0.0 1000.0L1000.0 0.0\""), "{html}");
        assert!(html.find("<td>1</td>").unwrap() < html.find("<td>2</td>").unwrap());
    }
}
