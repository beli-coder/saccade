//! Chart specs for ```saccade-plot fenced blocks in assistant messages.
//!
//! The model writes a small JSON document:
//!
//! ```json
//! {"title": "Position vs time", "x_label": "t (s)", "y_label": "x (m)",
//!  "series": [{"name": "cart", "points": [[0, 0], [1, 2.5]]}]}
//! ```
//!
//! The renderer draws it with egui_plot. Parsing and validation happen here so
//! malformed or oversized specs degrade to an explanatory note instead of an
//! allocation spike.

use serde::Deserialize;

pub const MAX_SERIES: usize = 8;
pub const MAX_POINTS_PER_SERIES: usize = 5_000;
pub const MAX_TOTAL_POINTS: usize = 20_000;
pub const MAX_LABEL_CHARS: usize = 80;

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct PlotSpec {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub x_label: Option<String>,
    #[serde(default)]
    pub y_label: Option<String>,
    #[serde(default)]
    pub series: Vec<Series>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Series {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub points: Vec<[f64; 2]>,
    /// Optional explicit RGB color `#RRGGBB`.
    #[serde(default)]
    pub color: Option<String>,
}

fn clean_label(s: &str) -> String {
    let t: String = s.chars().take(MAX_LABEL_CHARS).collect();
    t.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl PlotSpec {
    /// Parse and validate a fenced-block body.
    pub fn parse(body: &str) -> Result<PlotSpec, String> {
        if body.len() > 400_000 {
            return Err("plot spec is too large".into());
        }
        let mut spec: PlotSpec =
            serde_json::from_str(body).map_err(|e| format!("invalid plot JSON: {e}"))?;
        if spec.series.is_empty() {
            return Err("plot needs at least one series".into());
        }
        if spec.series.len() > MAX_SERIES {
            return Err(format!("plot has {} series (max {MAX_SERIES})", spec.series.len()));
        }
        let mut total = 0usize;
        for s in &mut spec.series {
            if s.points.len() > MAX_POINTS_PER_SERIES {
                return Err(format!(
                    "a series has {} points (max {MAX_POINTS_PER_SERIES})",
                    s.points.len()
                ));
            }
            total += s.points.len();
            if s.points.iter().any(|p| !p[0].is_finite() || !p[1].is_finite()) {
                return Err("plot points must be finite numbers".into());
            }
            s.name = s.name.as_deref().map(clean_label);
            s.color = s.color.as_deref().and_then(parse_hex_color).map(|c| c);
        }
        if total > MAX_TOTAL_POINTS {
            return Err(format!("plot has {total} points in total (max {MAX_TOTAL_POINTS})"));
        }
        spec.title = spec.title.as_deref().map(clean_label);
        spec.x_label = spec.x_label.as_deref().map(clean_label);
        spec.y_label = spec.y_label.as_deref().map(clean_label);
        Ok(spec)
    }
}

fn parse_hex_color(s: &str) -> Option<String> {
    let t = s.trim();
    let hex = t.strip_prefix('#')?;
    if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some(format!("#{hex}"))
}

/// Candidate fence languages that render as a chart.
pub const FENCE_LANGS: [&str; 2] = ["saccade-plot", "plot"];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_valid_spec() {
        let spec = PlotSpec::parse(
            r#"{"title":"  Position vs time ","x_label":"t (s)","y_label":"x (m)",
                "series":[{"name":"cart","points":[[0,0],[1,2.5],[2,4]]}]}"#,
        )
        .unwrap();
        assert_eq!(spec.title.as_deref(), Some("Position vs time"));
        assert_eq!(spec.series[0].points.len(), 3);
        assert_eq!(spec.series[0].points[1], [1.0, 2.5]);
    }

    #[test]
    fn rejects_bad_or_oversized_specs() {
        assert!(PlotSpec::parse("not json").is_err());
        assert!(PlotSpec::parse(r#"{"series":[]}"#).is_err());
        let huge: Vec<String> = (0..6000).map(|i| format!("[{i},0]")).collect();
        let body = format!(r#"{{"series":[{{"points":[{}]}}]}}"#, huge.join(","));
        assert!(PlotSpec::parse(&body).is_err());
        assert!(PlotSpec::parse(r#"{"series":[{"points":[[0,0],[1,"x"]]}]}"#).is_err());
    }

    #[test]
    fn accepts_a_flat_pair_and_colors() {
        let spec = PlotSpec::parse(
            r##"{"series":[{"points":[[0,0],[1,1]],"color":"#FF8800"},{"points":[[0,1],[0,2]],"color":"nope"}]}"##,
        )
        .unwrap();
        assert_eq!(spec.series[0].color.as_deref(), Some("#FF8800"));
        assert_eq!(spec.series[1].color, None);
        assert_eq!(spec.series[0].name, None);
    }
}
