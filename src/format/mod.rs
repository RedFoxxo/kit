//! Answers as compact text: paging, colors, sizes, text in reading order.

pub mod js;

use crate::figma::store::FigmaFile;
use crate::figma::types::{Color, Node, Paint};

/// Characters per tool response (~5K tokens). Bigger results are paged, never cut mid-line.
pub const PAGE_CHARS: usize = 20_000;

/// Lines from `offset` until the character budget, with a footer telling how to get
/// the rest. A single line longer than the budget is shortened.
pub fn paginate(lines: &[String], offset: usize, limit: usize) -> String {
    // Some clients refuse an empty text answer.
    if offset >= lines.len() {
        return format!("[no more lines; {} total]", lines.len());
    }
    let mut out: Vec<String> = Vec::new();
    let mut used = 0;
    let mut index = offset;
    while index < lines.len() {
        let mut line = lines[index].clone();
        if js::units(&line) > limit {
            line = format!("{}…", js::slice_units(&line, limit - 1));
        }
        let size = js::units(&line);
        if !out.is_empty() && used + size + 1 > limit {
            break;
        }
        out.push(line);
        used += size + 1;
        index += 1;
    }
    if index < lines.len() {
        out.push(format!(
            "[more: lines {}–{index} of {} shown; call again with offset={index}]",
            offset + 1,
            lines.len()
        ));
    }
    out.join("\n")
}

/// Visible unless Figma says `visible: false`.
pub fn is_visible(node: &Node) -> bool {
    node.visible != Some(false)
}

/// A color channel as `Math.round(v * 255).toString(16)`, two digits, uppercase.
fn channel(v: f64) -> String {
    let n = js::round(v * 255.0);
    let digits = if n.is_finite() {
        let n = n as i64;
        if n < 0 {
            format!("-{:x}", -n)
        } else {
            format!("{n:x}")
        }
    } else {
        js::num(n)
    };
    format!("{digits:0>2}").to_uppercase()
}

pub fn hex(color: &Color, opacity: f64) -> String {
    let alpha = color.a.unwrap_or(1.0) * opacity;
    let part = |v: Option<f64>| channel(v.unwrap_or(f64::NAN));
    let mut out = format!("#{}{}{}", part(color.r), part(color.g), part(color.b));
    if alpha < 0.995 {
        out.push_str(&channel(alpha));
    }
    out
}

/// `#RRGGBB` for a solid paint, the gradient/image type otherwise.
pub fn paint(p: &Paint) -> String {
    match (&p.color, p.kind.as_str()) {
        (Some(color), "SOLID") => hex(color, p.opacity.unwrap_or(1.0)),
        _ => p.kind.to_lowercase(),
    }
}

/// `W×H` from the bounding box, empty without one.
pub fn size(node: &Node) -> String {
    match &node.absolute_bounding_box {
        Some(b) => format!(
            "{}×{}",
            js::num(js::round(b.width.unwrap_or(f64::NAN))),
            js::num(js::round(b.height.unwrap_or(f64::NAN)))
        ),
        None => String::new(),
    }
}

/// Text with whitespace collapsed, shortened past `max` characters.
pub fn clean_text(text: &str, max: usize) -> String {
    let flat = js::collapse(text);
    if js::units(&flat) > max {
        format!("{}…", js::slice_units(&flat, max - 1))
    } else {
        flat
    }
}

/// Visible text of a subtree in reading order (top to bottom, then left to right,
/// rows within 8px treated as one), each distinct string once.
pub fn texts_of(file: &FigmaFile, root: usize) -> Vec<String> {
    let mut found: Vec<(String, f64, f64)> = Vec::new();
    let mut stack = vec![root];
    // Depth-first in document order: children pushed in reverse.
    while let Some(at) = stack.pop() {
        let node = file.node(at);
        if !is_visible(node) {
            continue;
        }
        // Text layers, and FigJam notes and shapes, which carry their text the same way.
        if let Some(chars) = node.characters.as_deref().filter(|c| !c.is_empty()) {
            let text = clean_text(chars, 300);
            if !text.is_empty() {
                let b = node.absolute_bounding_box.as_ref();
                let x = b.and_then(|b| b.x).unwrap_or(0.0);
                let y = b.and_then(|b| b.y).unwrap_or(0.0);
                found.push((text, x, y));
            }
        }
        stack.extend(file.children(at).iter().rev());
    }
    found.sort_by(|a, b| {
        let row = js::round(a.2 / 8.0) - js::round(b.2 / 8.0);
        let delta = if row != 0.0 { row } else { a.1 - b.1 };
        delta.partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut seen = std::collections::HashSet::new();
    found
        .into_iter()
        .filter_map(|(t, _, _)| seen.insert(t.clone()).then_some(t))
        .collect()
}

/// `encodeURIComponent`.
pub fn encode_component(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_at_line_boundaries_and_says_how_to_continue() {
        let all: Vec<String> = (0..10)
            .map(|i| format!("{:.<9}", format!("line {i}")))
            .collect();
        let first = paginate(&all, 0, 30);
        let shown: Vec<&str> = first.split('\n').collect();
        assert_eq!(
            shown[..3],
            all[..3].iter().map(String::as_str).collect::<Vec<_>>()[..]
        );
        assert!(first.contains("offset=3"));
        assert_eq!(paginate(&all, 9, 30), all[9]);
    }

    #[test]
    fn says_so_instead_of_answering_with_nothing_past_the_last_line() {
        let all = vec!["a".to_string(), "b".to_string()];
        assert_eq!(paginate(&all, 2, 30), "[no more lines; 2 total]");
        assert_eq!(paginate(&all, 40, 30), "[no more lines; 2 total]");
    }

    #[test]
    fn shortens_a_single_line_over_the_budget_instead_of_looping() {
        assert_eq!(
            paginate(&["x".repeat(50)], 0, 10),
            format!("{}…", "x".repeat(9))
        );
    }

    #[test]
    fn writes_colors_with_alpha_only_when_translucent() {
        let c = |r, g, b, a| Color {
            r: Some(r),
            g: Some(g),
            b: Some(b),
            a,
        };
        assert_eq!(hex(&c(1.0, 1.0, 1.0, None), 1.0), "#FFFFFF");
        assert_eq!(hex(&c(0.0, 0.0, 0.0, Some(0.5)), 1.0), "#00000080");
        assert_eq!(hex(&c(0.0, 0.0, 0.0, None), 0.996), "#000000");
    }
}
