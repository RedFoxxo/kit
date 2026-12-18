//! The read tools: outline, text, search, comments, structure, styles, render, bridge.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::json;

use crate::figma::http::{MAX_DOWNLOAD, get_json};
use crate::figma::refs::{parse_file_key, parse_node_id};
use crate::figma::store::{FigmaFile, is_container, private_dir, safe_name};
use crate::figma::types::{Comment, CommentResponse, Node};
use crate::format::{clean_text, encode_component, is_visible, js, paint, size, texts_of};
use crate::tools::live;
use crate::tools::plugin::{outdated, plugin_for, refused_note};
use crate::tools::respond::{
    Content, ToolResult, failure, file_arg, file_header, lines, offset_arg, open_file, resolve_ids,
};
use crate::tools::{Ctx, Tool, handler};

pub fn tools() -> Vec<Tool> {
    vec![
        outline(),
        frame_text(),
        search(),
        comments(),
        structure(),
        styles(),
        render(),
        bridge(),
    ]
}

macro_rules! try_answer {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(answer) => return answer,
        }
    };
}

fn indent(depth: usize) -> String {
    "  ".repeat(depth)
}

// ---- read_outline ----

/// Node types listed as screens; anything else beside them is an annotation.
/// Slides and FigJam boards have their own: slides, and the notes that carry a board's text.
const LISTED: [&str; 14] = [
    "CANVAS",
    "SECTION",
    "FRAME",
    "COMPONENT",
    "COMPONENT_SET",
    "INSTANCE",
    "GROUP",
    "SLIDE_GRID",
    "SLIDE_ROW",
    "SLIDE",
    "STICKY",
    "SHAPE_WITH_TEXT",
    "CODE_BLOCK",
    "TABLE",
];

fn outline() -> Tool {
    Tool {
        name: "read_outline",
        description: "Start here. Pages, sections and screens (top-level frames) of a file with ids, names and sizes; screen contents are not expanded. Cheap: text only.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "file": file_arg(),
                    "page": { "description": "Only this page (name or id)", "type": "string" },
                    "offset": offset_arg(),
                },
                "required": ["file"],
            })
        },
        handler: handler!(|ctx, args| {
            let file = args.str("file");
            let page = args.opt_str("page");
            let f = match page {
                None => try_answer!(live::open(ctx, file, json!({ "detail": "outline" })).await),
                // Live, the page names come first so that only the pages asked for are loaded in Figma.
                Some(_) => match live::read(ctx, file, json!({ "detail": "pages" })).await {
                    Some(index) => {
                        let ids: Vec<String> = pick_pages(&index, page)
                            .iter()
                            .map(|&p| index.node(p).id.clone())
                            .collect();
                        if ids.is_empty() {
                            index
                        } else {
                            let params = json!({ "detail": "outline", "ids": ids });
                            try_answer!(live::open(ctx, file, params).await)
                        }
                    }
                    None => try_answer!(open_file(ctx, file).await),
                },
            };
            let pages = pick_pages(&f, page);
            if pages.is_empty() {
                let all: Vec<String> = f
                    .pages()
                    .iter()
                    .map(|&p| format!("{} \"{}\"", f.node(p).id, f.node(p).name))
                    .collect();
                return lines(
                    &[
                        file_header(&f),
                        format!(
                            "No page \"{}\". Pages: {}",
                            page.unwrap_or(""),
                            all.join(", ")
                        ),
                    ],
                    0,
                );
            }
            let mut out = vec![file_header(&f)];
            for p in pages {
                outline_walk(&f, p, 0, &mut out);
            }
            lines(&out, args.offset())
        }),
    }
}

/// The plugin's `read` parameters for these nodes (ids it can use; none means only the file's pages are asked for).
fn node_params(detail: &str, inputs: &[String], depth: Option<usize>) -> serde_json::Value {
    let mut ids: Vec<String> = Vec::new();
    for id in inputs.iter().filter_map(|i| parse_node_id(i)) {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    if ids.is_empty() {
        return json!({ "detail": "pages" });
    }
    let mut params = json!({ "detail": detail, "ids": ids });
    if let Some(depth) = depth {
        params["depth"] = json!(depth);
    }
    params
}

/// The pages a `page` argument (name or id) names; all of them without it.
fn pick_pages(f: &FigmaFile, page: Option<&str>) -> Vec<usize> {
    let wanted = page.map(|p| js::fold(js::trim(p)));
    f.pages()
        .iter()
        .copied()
        .filter(|&p| match (&wanted, page) {
            (Some(w), Some(raw)) => {
                f.node(p).id == js::trim(raw) || js::fold(js::trim(&f.node(p).name)) == *w
            }
            _ => true,
        })
        .collect()
}

fn outline_walk(f: &FigmaFile, at: usize, depth: usize, out: &mut Vec<String>) {
    let node = f.node(at);
    let hidden = if is_visible(node) { "" } else { " hidden" };
    let container = is_container(&node.kind);
    let dims = if container {
        String::new()
    } else {
        format!(" {}", size(node))
    };
    let kind = if node.kind == "CANVAS" {
        "PAGE"
    } else {
        &node.kind
    };
    out.push(format!(
        "{}{kind} {} \"{}\"{dims}{hidden}",
        indent(depth),
        node.id,
        js::trim(&node.name)
    ));
    if !container {
        return;
    }
    let children = f.children(at);
    // Loose shapes and text next to screens are annotations; count them instead of listing.
    for &child in children {
        if LISTED.contains(&f.node(child).kind.as_str()) {
            outline_walk(f, child, depth + 1, out);
        }
    }
    let loose = children
        .iter()
        .filter(|&&c| !LISTED.contains(&f.node(c).kind.as_str()))
        .count();
    if loose > 0 {
        out.push(format!(
            "{}(+{loose} loose layers: shapes, text, images)",
            indent(depth + 1)
        ));
    }
}

// ---- read_frame_text ----

pub struct ScreenText {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub location: String,
    pub texts: Vec<String>,
}

/// One line per screen. With three or more screens, text found on most of them
/// (header, footer, menu) is printed once up front and left out of each screen.
pub fn screen_text_lines(screens: &[ScreenText]) -> Vec<String> {
    let mut out = Vec::new();
    let mut shared: Vec<&str> = Vec::new();
    if screens.len() >= 3 {
        let mut counts: Vec<(&str, usize)> = Vec::new();
        let mut at: HashMap<&str, usize> = HashMap::new();
        for s in screens {
            for t in &s.texts {
                match at.get(t.as_str()) {
                    Some(&i) => counts[i].1 += 1,
                    None => {
                        at.insert(t, counts.len());
                        counts.push((t, 1));
                    }
                }
            }
        }
        let threshold = 3.max(screens.len().div_ceil(2));
        shared = counts
            .into_iter()
            .filter(|(_, n)| *n >= threshold)
            .map(|(t, _)| t)
            .collect();
        if !shared.is_empty() {
            out.push(format!(
                "Shared by most screens, left out below: {}",
                shared.join(" · ")
            ));
        }
    }
    for s in screens {
        let own: Vec<&str> = s
            .texts
            .iter()
            .map(String::as_str)
            .filter(|t| !shared.contains(t))
            .collect();
        let place = if s.location.is_empty() {
            String::new()
        } else {
            format!(" — {}", s.location)
        };
        out.push(format!("## {} {} \"{}\"{place}", s.id, s.kind, s.name));
        out.push(if own.is_empty() {
            "(no own text)".into()
        } else {
            own.join(" · ")
        });
    }
    out
}

fn frame_text() -> Tool {
    Tool {
        name: "read_frame_text",
        description: "Visible text of screens or any nodes, in reading order, joined by \" · \". The cheapest way to know what a screen shows: prefer it to renders. Header/footer text repeated across 3+ screens is printed once.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "file": file_arg(),
                    "ids": { "minItems": 1, "type": "array", "items": { "type": "string" }, "description": "Node ids (80:5478 or 80-5478) or node URLs" },
                    "offset": offset_arg(),
                },
                "required": ["file", "ids"],
            })
        },
        handler: handler!(|ctx, args| {
            let inputs = args.strings("ids").unwrap_or_default();
            let f = try_answer!(
                live::open(ctx, args.str("file"), node_params("text", &inputs, None)).await
            );
            let (ids, problems) = resolve_ids(&f, &inputs);
            let screens: Vec<ScreenText> = ids
                .iter()
                .map(|id| {
                    let at = f.find(id).expect("resolved");
                    let node = f.node(at);
                    ScreenText {
                        id: id.clone(),
                        kind: node.kind.clone(),
                        name: js::trim(&node.name).to_string(),
                        location: f.location(at),
                        texts: texts_of(&f, at),
                    }
                })
                .collect();
            let mut out = vec![file_header(&f)];
            out.extend(problems.iter().map(|p| format!("! {p}")));
            out.extend(screen_text_lines(&screens));
            lines(&out, args.offset())
        }),
    }
}

// ---- read_search ----

fn search() -> Tool {
    Tool {
        name: "read_search",
        description: "Find screens by text or layer name (case and accent insensitive). Returns matches grouped by screen with ids, to read next with read_frame_text.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "file": file_arg(),
                    "query": { "type": "string", "minLength": 1 },
                    "limit": { "description": "Max matches (default 50)", "type": "integer", "minimum": 1, "maximum": 200 },
                    "offset": offset_arg(),
                },
                "required": ["file", "query"],
            })
        },
        handler: handler!(|ctx, args| {
            let f =
                try_answer!(live::open(ctx, args.str("file"), json!({ "detail": "text" })).await);
            let limit = args.opt_num("limit").unwrap_or(50.0) as usize;
            let mut out = vec![file_header(&f)];
            out.extend(search_lines(&f, args.str("query"), limit));
            lines(&out, args.offset())
        }),
    }
}

/// A node counts as shown when it and everything above it is visible.
fn is_shown(f: &FigmaFile, at: usize) -> bool {
    let mut current = Some(at);
    while let Some(node) = current {
        if !is_visible(f.node(node)) {
            return false;
        }
        current = f.parent(node);
    }
    true
}

fn search_lines(f: &FigmaFile, query: &str, limit: usize) -> Vec<String> {
    let needle = js::fold(js::trim(query));
    let mut by_screen: Vec<(String, Vec<String>)> = Vec::new();
    let (mut matches, mut more) = (0, 0);
    let folded = f.folded();
    for at in f.all() {
        let node = f.node(at);
        if node.kind == "DOCUMENT" || !is_shown(f, at) {
            continue;
        }
        // Any node with `characters`: text layers, FigJam notes and shapes with text.
        let in_text = folded[at]
            .text
            .as_deref()
            .is_some_and(|c| c.contains(&needle));
        let in_name = !in_text && folded[at].name.contains(&needle);
        if !in_text && !in_name {
            continue;
        }
        if matches >= limit {
            more += 1;
            continue;
        }
        matches += 1;
        let key = f
            .frame_of(at)
            .map(|s| f.node(s).id.clone())
            .unwrap_or_else(|| "(page level)".into());
        let hit = if in_text {
            format!(
                "{} {} \"{}\"",
                node.kind,
                node.id,
                clean_text(node.characters.as_deref().unwrap_or(""), 120)
            )
        } else {
            format!(
                "{} {} named \"{}\"",
                node.kind,
                node.id,
                clean_text(&node.name, 120)
            )
        };
        match by_screen.iter_mut().find(|(k, _)| *k == key) {
            Some((_, hits)) => hits.push(hit),
            None => by_screen.push((key, vec![hit])),
        }
    }
    if matches == 0 {
        return vec![format!("No text or layer name contains \"{query}\".")];
    }
    let mut out = Vec::new();
    for (screen_id, hits) in by_screen {
        out.push(match f.find(&screen_id) {
            Some(s) => {
                let screen = f.node(s);
                format!(
                    "## {} {} \"{}\" — {}",
                    screen.id,
                    screen.kind,
                    js::trim(&screen.name),
                    f.location(s)
                )
            }
            None => format!("## {screen_id}"),
        });
        out.extend(hits.into_iter().map(|h| format!("- {h}")));
    }
    if more > 0 {
        out.push(format!(
            "[{more} more matches not shown; raise limit or narrow the query]"
        ));
    }
    out
}

// ---- read_comments ----

fn comments() -> Tool {
    Tool {
        name: "read_comments",
        description: "Comment threads of a file, newest first, each with the screen it is pinned to. Filter by node ids to get only comments on those nodes or inside them.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "file": file_arg(),
                    "ids": { "description": "Only comments on these nodes or their children", "type": "array", "items": { "type": "string" } },
                    "resolved": { "description": "Include resolved threads (default false)", "type": "boolean" },
                    "offset": offset_arg(),
                },
                "required": ["file"],
            })
        },
        handler: handler!(|ctx, args| {
            let f = try_answer!(open_file(ctx, args.str("file")).await);
            let response = match get_json::<CommentResponse>(
                &*ctx.http,
                &format!("/v1/files/{}/comments", f.key),
            )
            .await
            {
                Ok(r) => r,
                Err(e) => return failure("Could not read comments", Some(&e)),
            };
            let scope = args.strings("ids").map(|ids| resolve_ids(&f, &ids));
            let mut out = vec![file_header(&f)];
            if let Some((_, problems)) = &scope {
                out.extend(problems.iter().map(|p| format!("! {p}")));
            }
            let within = scope.as_ref().map(|(ids, _)| ids.as_slice());
            out.extend(comment_lines(
                &f,
                &response.comments,
                within,
                args.opt_bool("resolved").unwrap_or(false),
            ));
            lines(&out, args.offset())
        }),
    }
}

fn some_text(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|s| !s.is_empty())
}

pub fn comment_lines(
    f: &FigmaFile,
    comments: &[Comment],
    within: Option<&[String]>,
    resolved: bool,
) -> Vec<String> {
    let mut replies: Vec<(&str, Vec<&Comment>)> = Vec::new();
    for c in comments {
        if let Some(parent) = some_text(&c.parent_id) {
            match replies.iter_mut().find(|(p, _)| *p == parent) {
                Some((_, list)) => list.push(c),
                None => replies.push((parent, vec![c])),
            }
        }
    }
    let is_inside = |node_id: Option<&str>| -> bool {
        let Some(within) = within else { return true };
        let mut current = node_id.filter(|id| !id.is_empty()).map(String::from);
        while let Some(id) = current {
            if within.contains(&id) {
                return true;
            }
            current = f
                .find(&id)
                .and_then(|at| f.parent(at))
                .map(|p| f.node(p).id.clone());
        }
        false
    };
    let mut roots: Vec<&Comment> = comments
        .iter()
        .filter(|c| {
            some_text(&c.parent_id).is_none()
                && (resolved || some_text(&c.resolved_at).is_none())
                && is_inside(c.client_meta.as_ref().and_then(|m| m.node_id.as_deref()))
        })
        .collect();
    roots.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    if roots.is_empty() {
        return vec!["No comments.".into()];
    }

    let mut out = Vec::new();
    for c in roots {
        let node_id = c.client_meta.as_ref().and_then(|m| some_text(&m.node_id));
        let on = match node_id {
            None => "canvas".to_string(),
            Some(id) => {
                let screen = f.find(id).map(|at| f.frame_of(at).unwrap_or(at));
                match screen {
                    Some(s) => {
                        format!("{id} in {} \"{}\"", f.node(s).id, js::trim(&f.node(s).name))
                    }
                    None => id.to_string(),
                }
            }
        };
        let mut thread: Vec<&Comment> = replies
            .iter()
            .find(|(p, _)| *p == c.id)
            .map(|(_, l)| l.clone())
            .unwrap_or_default();
        thread.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        for (i, x) in std::iter::once(c).chain(thread).enumerate() {
            let lead = if i == 0 {
                format!("[{on}]")
            } else {
                "  ↳".into()
            };
            let state = if i == 0 && some_text(&c.resolved_at).is_some() {
                " (resolved)"
            } else {
                ""
            };
            let handle = x
                .user
                .as_ref()
                .and_then(|u| u.handle.as_deref())
                .unwrap_or("?");
            out.push(format!(
                "{lead} {handle} {} (#{}): {}{state}",
                js::slice_units(&x.created_at, 10),
                x.id,
                clean_text(&x.message, 600)
            ));
        }
    }
    out
}

// ---- read_structure ----

/// One compact line of layout and style facts for a node.
pub fn describe(f: &FigmaFile, node: &Node) -> String {
    let mut parts = vec![format!(
        "{} {} \"{}\"",
        node.kind,
        node.id,
        clean_text(&node.name, 80)
    )];
    let dims = size(node);
    if !dims.is_empty() {
        parts.push(dims);
    }
    if let Some(mode) = node
        .layout_mode
        .as_deref()
        .filter(|m| !m.is_empty() && *m != "NONE")
    {
        let pad = [
            node.padding_top,
            node.padding_right,
            node.padding_bottom,
            node.padding_left,
        ]
        .map(|p| p.unwrap_or(0.0));
        let pad_text = if pad.iter().all(|p| *p == pad[0]) {
            js::num(pad[0])
        } else {
            pad.map(js::num).join(",")
        };
        let align: Vec<&str> = [
            node.primary_axis_align_items.as_deref(),
            node.counter_axis_align_items.as_deref(),
        ]
        .into_iter()
        .flatten()
        .filter(|a| !a.is_empty())
        .collect();
        let align = if align.is_empty() {
            String::new()
        } else {
            format!(" {}", align.join("/").to_lowercase())
        };
        let axis = match mode {
            "HORIZONTAL" => "row",
            "VERTICAL" => "col",
            _ => "grid",
        };
        parts.push(format!(
            "auto-{axis} gap {} pad {pad_text}{align}",
            js::num(node.item_spacing.unwrap_or(0.0))
        ));
    }
    let sizing = [
        node.layout_sizing_horizontal.as_deref(),
        node.layout_sizing_vertical.as_deref(),
    ];
    if sizing
        .iter()
        .any(|s| s.is_some_and(|s| !s.is_empty() && s != "FIXED"))
    {
        parts.push(format!(
            "size {}",
            sizing
                .map(|s| s.unwrap_or("FIXED").to_lowercase())
                .join("/")
        ));
    }
    let style_name = |role: &str| -> Option<&str> {
        let (_, id) = node.styles.as_ref()?.iter().find(|(r, _)| r == role)?;
        f.styles.get(id).map(|s| s.name.as_str())
    };
    let visible_paints = |paints: &Option<Vec<crate::figma::types::Paint>>| -> Vec<String> {
        paints
            .iter()
            .flatten()
            .filter(|p| p.visible != Some(false))
            .map(paint)
            .collect()
    };
    let fills = visible_paints(&node.fills);
    if !fills.is_empty() {
        parts.push(format!(
            "fill {}",
            style_name("fill")
                .map(String::from)
                .unwrap_or_else(|| fills.join("+"))
        ));
    }
    let strokes = visible_paints(&node.strokes);
    if !strokes.is_empty() {
        parts.push(format!(
            "stroke {}/{}",
            style_name("stroke")
                .map(String::from)
                .unwrap_or_else(|| strokes.join("+")),
            js::num(node.stroke_weight.unwrap_or(1.0))
        ));
    }
    if let Some(r) = node.corner_radius.filter(|r| *r != 0.0 && !r.is_nan()) {
        parts.push(format!("r{}", js::num(r)));
    }
    if let Some(o) = node.opacity.filter(|o| *o < 1.0) {
        parts.push(format!("opacity {}", js::to_fixed(o, 2)));
    }
    let effects: Vec<String> = node
        .effects
        .iter()
        .flatten()
        .filter(|e| e.visible != Some(false))
        .map(|e| e.kind.to_lowercase())
        .collect();
    if !effects.is_empty() {
        parts.push(format!(
            "effect {}",
            style_name("effect")
                .map(String::from)
                .unwrap_or_else(|| effects.join("+"))
        ));
    }
    if node.kind == "TEXT" {
        let font = style_name("text").map(String::from).unwrap_or_else(|| {
            let s = node.style.clone().unwrap_or_default();
            [
                s.font_family,
                s.font_size.map(js::num),
                s.font_weight.map(js::num),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ")
        });
        parts.push(format!(
            "text \"{}\" {font}",
            clean_text(node.characters.as_deref().unwrap_or(""), 120)
        ));
    }
    if let Some(component) = node
        .component_id
        .as_deref()
        .and_then(|id| f.components.get(id))
    {
        parts.push(format!("component \"{}\"", component.name));
    }
    if !is_visible(node) {
        parts.push("hidden".into());
    }
    parts.join(" · ")
}

fn structure() -> Tool {
    Tool {
        name: "read_structure",
        description: "Layer tree of a node for implementing it: one line per layer with size, auto layout, fills, strokes, radius, text style and component. Hidden layers skipped. Bounded by depth and node count.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "file": file_arg(),
                    "id": { "type": "string", "description": "Node id or node URL" },
                    "depth": { "description": "Levels below the node (default 4)", "type": "integer", "minimum": 1, "maximum": 12 },
                    "maxNodes": { "description": "Stop after this many lines (default 150)", "type": "integer", "minimum": 1, "maximum": 1000 },
                    "offset": offset_arg(),
                },
                "required": ["file", "id"],
            })
        },
        handler: handler!(|ctx, args| {
            let limits = (
                args.opt_num("depth").unwrap_or(4.0) as usize,
                args.opt_num("maxNodes").unwrap_or(150.0) as usize,
            );
            let input = args.str("id").to_string();
            // One level more than shown: the layers at the limit say how many children they have.
            let params = node_params("full", std::slice::from_ref(&input), Some(limits.0 + 1));
            let f = try_answer!(live::open(ctx, args.str("file"), params).await);
            let (ids, problems) = resolve_ids(&f, &[input]);
            let Some(root) = ids.first().and_then(|id| f.find(id)) else {
                let mut out = vec![file_header(&f)];
                out.extend(problems.iter().map(|p| format!("! {p}")));
                return lines(&out, 0);
            };
            let location = f.location(root);
            let mut out = vec![
                file_header(&f),
                format!(
                    "in {}",
                    if location.is_empty() {
                        "document"
                    } else {
                        &location
                    }
                ),
            ];
            let (mut shown, mut skipped) = (0, 0);
            structure_walk(&f, root, 0, limits, &mut shown, &mut skipped, &mut out);
            if skipped > 0 {
                out.push(format!(
                    "[{skipped} more layers not shown; raise maxNodes or read a child]"
                ));
            }
            lines(&out, args.offset())
        }),
    }
}

fn structure_walk(
    f: &FigmaFile,
    at: usize,
    level: usize,
    (max_depth, max_nodes): (usize, usize),
    shown: &mut usize,
    skipped: &mut usize,
    out: &mut Vec<String>,
) {
    if *shown >= max_nodes {
        *skipped += 1;
        return;
    }
    *shown += 1;
    let node = f.node(at);
    out.push(format!("{}{}", indent(level), describe(f, node)));
    let children: Vec<usize> = f
        .children(at)
        .iter()
        .copied()
        .filter(|&c| is_visible(f.node(c)))
        .collect();
    if children.is_empty() {
        return;
    }
    if level >= max_depth {
        out.push(format!(
            "{}(+{} children; read_structure on {} for more)",
            indent(level + 1),
            children.len(),
            node.id
        ));
        return;
    }
    for c in children {
        structure_walk(f, c, level + 1, (max_depth, max_nodes), shown, skipped, out);
    }
}

// ---- read_styles ----

fn styles() -> Tool {
    Tool {
        name: "read_styles",
        description: "List a file's design tokens: local variables per collection with a value per mode, Figma styles (colors, text, effects, grids) with their values, and components and component sets with keys. Use it before implementing or editing, to reuse tokens and to get a componentKey for write_create; for the styles of one node, use read_structure. Variables need the kit bridge plugin in the file: without it the answer says so and lists the rest.",
        schema: || json!({ "type": "object", "properties": { "file": file_arg(), "offset": offset_arg() }, "required": ["file"] }),
        handler: handler!(|ctx, args| {
            let f = try_answer!(open_file(ctx, args.str("file")).await);
            let mut out = vec![file_header(&f)];
            out.extend(variable_lines(ctx, args.str("file")).await);
            out.extend(style_lines(&f));
            lines(&out, args.offset())
        }),
    }
}

#[derive(Debug, Default, Deserialize)]
struct Collection {
    #[serde(default)]
    name: String,
    #[serde(default)]
    modes: Vec<String>,
    #[serde(default)]
    variables: Vec<Variable>,
}

#[derive(Debug, Default, Deserialize)]
struct Variable {
    #[serde(default)]
    name: String,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    values: Vec<String>,
}

/// Variables come from the plugin: Figma's REST variables API needs an Enterprise plan.
async fn variable_lines(ctx: &Ctx, file: &str) -> Vec<String> {
    if ctx.bridge.connections().is_empty() {
        return vec![
            "Variables: not read (run the kit bridge plugin in this file to include them).".into(),
        ];
    }
    let Ok((connection, _)) = plugin_for(ctx, file).await else {
        return vec![
            "Variables: not read (the kit bridge plugin is not running in this file).".into(),
        ];
    };
    let collections: Vec<Collection> = match connection
        .request("variables", json!({}), Duration::from_secs(30))
        .await
    {
        Ok(v) => serde_json::from_value(v).unwrap_or_default(),
        Err(e) => return vec![format!("Variables: not read ({e}).")],
    };
    if collections.is_empty() {
        return vec!["No variables.".into()];
    }
    let mut out = Vec::new();
    for c in collections {
        out.push(format!(
            "VARIABLES \"{}\" modes: {}",
            c.name,
            c.modes.join(" | ")
        ));
        for v in c.variables {
            out.push(format!(
                "  {} \"{}\" {}",
                v.kind,
                v.name,
                v.values.join(" | ")
            ));
        }
    }
    out
}

fn style_lines(f: &FigmaFile) -> Vec<String> {
    // A style's value is read from the first node that uses it.
    let mut sample: HashMap<&str, usize> = HashMap::new();
    for at in f.all() {
        for (_, id) in f.node(at).styles.iter().flatten() {
            sample.entry(id.as_str()).or_insert(at);
        }
    }

    let mut out = Vec::new();
    let mut styles: Vec<(&String, &crate::figma::types::StyleMeta)> = f.styles.iter().collect();
    styles.sort_by(|(_, a), (_, b)| {
        js::collate(&a.style_type, &b.style_type).then_with(|| js::collate(&a.name, &b.name))
    });
    for (id, meta) in &styles {
        let node = sample.get(id.as_str()).map(|&at| f.node(at));
        let value = match (node, meta.style_type.as_str()) {
            (Some(n), "FILL") => n
                .fills
                .iter()
                .flatten()
                .map(paint)
                .collect::<Vec<_>>()
                .join("+"),
            (Some(n), "TEXT") => {
                let s = n.style.clone().unwrap_or_default();
                let line = s
                    .line_height_px
                    .filter(|l| *l != 0.0 && !l.is_nan())
                    .map(|l| js::num(js::round(l)))
                    .unwrap_or_else(|| "auto".into());
                format!(
                    "{} {}/{line} w{}",
                    s.font_family.as_deref().unwrap_or("?"),
                    s.font_size.map(js::num).unwrap_or_else(|| "?".into()),
                    s.font_weight.map(js::num).unwrap_or_else(|| "?".into())
                )
            }
            (Some(n), "EFFECT") => n
                .effects
                .iter()
                .flatten()
                .map(|e| match e.radius.filter(|r| *r != 0.0 && !r.is_nan()) {
                    Some(r) => format!("{} {}", e.kind.to_lowercase(), js::num(r)),
                    None => e.kind.to_lowercase(),
                })
                .collect::<Vec<_>>()
                .join("+"),
            (Some(_), "GRID") => "grid".into(),
            _ => "(unused in this file)".into(),
        };
        let description = match meta.description.as_deref().filter(|d| !d.is_empty()) {
            Some(d) => format!(" — {}", clean_text(d, 120)),
            None => String::new(),
        };
        out.push(format!(
            "{} \"{}\" {value}{description}",
            meta.style_type, meta.name
        ));
    }
    if styles.is_empty() {
        out.push("No styles.".into());
    }

    let sets = &f.component_sets;
    for (set_id, set) in sets {
        let variants: Vec<&str> = f
            .components
            .values()
            .filter(|c| c.component_set_id.as_deref() == Some(set_id.as_str()))
            .map(|c| c.name.as_str())
            .collect();
        out.push(format!(
            "COMPONENT_SET {set_id} \"{}\" key {}: {}",
            set.name,
            set.key,
            variants.join(" | ")
        ));
    }
    for (id, c) in &f.components {
        let loose = c
            .component_set_id
            .as_deref()
            .is_none_or(|s| s.is_empty() || !sets.contains_key(s));
        if loose {
            out.push(format!("COMPONENT {id} \"{}\" key {}", c.name, c.key));
        }
    }
    if f.components.is_empty() {
        out.push("No components.".into());
    }
    out
}

// ---- read_render ----

/// Image tokens as Anthropic counts them: pixels / 750 (images over ~1.15 MP are downscaled first).
pub fn image_tokens(width: f64, height: f64) -> f64 {
    let scale = 1f64
        .min((1_150_000.0 / (width * height)).sqrt())
        .min(1568.0 / width.max(height));
    ((width * scale * (height * scale)) / 750.0).ceil()
}

#[derive(Debug, Default, Deserialize)]
struct LiveRender {
    #[serde(default)]
    data: String,
    #[serde(default)]
    width: f64,
    #[serde(default)]
    height: f64,
    #[serde(default)]
    name: String,
}

#[derive(Debug, Default, Deserialize)]
struct Images {
    #[serde(default)]
    images: HashMap<String, Option<String>>,
}

fn render() -> Tool {
    Tool {
        name: "read_render",
        description: "Picture of one node. Costly: an image stays in context for the rest of the conversation (~1.4K tokens at 1024px). Use only for layout questions text cannot answer; render the smallest child that shows it, not whole screens. Live (edits show at once) when the kit bridge plugin runs in the file.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "file": file_arg(),
                    "id": { "type": "string", "description": "Node id or node URL" },
                    "maxEdge": { "description": "Longest side in pixels (default 1024)", "type": "integer", "minimum": 64, "maximum": 2048 },
                    "format": { "description": "png (default) for UI, jpg for photos", "type": "string", "enum": ["png", "jpg"] },
                },
                "required": ["file", "id"],
            })
        },
        handler: handler!(|ctx, args| {
            let (file, id) = (args.str("file"), args.str("id"));
            let edge = args.opt_num("maxEdge").unwrap_or(1024.0);
            let fmt = args.opt_str("format").unwrap_or("png");
            let mime_type = if fmt == "png" {
                "image/png"
            } else {
                "image/jpeg"
            }
            .to_string();

            // Live from the editor: no REST call, no rate limit, and edits just made are already there.
            let live = if ctx.bridge.connections().is_empty() {
                None
            } else {
                plugin_for(ctx, file).await.ok()
            };
            if let (Some((connection, _)), Some(live_id)) = (live, parse_node_id(id)) {
                let params = json!({ "id": live_id, "maxEdge": edge as u64, "format": fmt });
                return match connection
                    .request("render", params, Duration::from_secs(120))
                    .await
                {
                    Ok(v) => {
                        let r: LiveRender = serde_json::from_value(v).unwrap_or_default();
                        let note = format!(
                            "{live_id} \"{}\" {}×{} {fmt} (live), ~{} tokens",
                            js::trim(&r.name),
                            js::num(r.width),
                            js::num(r.height),
                            js::num(image_tokens(r.width, r.height))
                        );
                        ToolResult {
                            content: vec![
                                Content::Text(note),
                                Content::Image {
                                    data: r.data,
                                    mime_type,
                                },
                            ],
                            is_error: false,
                        }
                    }
                    Err(e) => failure(format!("Plugin error: {e}"), None),
                };
            }

            let Some(key) = parse_file_key(file) else {
                return failure(format!("Not a Figma file URL or key: {file}"), None);
            };
            let Some(node_id) = parse_node_id(id) else {
                return failure(format!("not a node id: {id}"), None);
            };
            // Only this node is asked of Figma, not the whole file, unless the file is already loaded.
            let info = match ctx.files.node_info(&key, &node_id).await {
                Ok(info) => info,
                Err(e) => return failure(format!("Could not load file {key}"), Some(&e)),
            };
            let Some((node_name, w, h)) = info.node else {
                return failure(format!("no node {node_id} in \"{}\"", info.file_name), None);
            };
            if w <= 0.0 || h <= 0.0 {
                return failure(format!("Node {node_id} has no size to render"), None);
            }
            let scale = 2f64.min(0.01f64.max(edge / w.max(h)));
            let scale_text = js::to_fixed(scale, 3);
            let (width, height) = (js::round(w * scale), js::round(h * scale));

            // Renders are cached per file version; a new version clears them (FileStore).
            let dir = ctx.files.dir(&key).join("renders");
            let id_part: String = node_id
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            let path = dir.join(format!(
                "{}_{id_part}_{scale_text}.{fmt}",
                safe_name(&info.version)
            ));
            let data = match tokio::fs::read(&path).await {
                Ok(data) => data,
                Err(_) => {
                    let query = format!(
                        "ids={}&scale={scale_text}&format={fmt}",
                        encode_component(&node_id)
                    );
                    let images =
                        match get_json::<Images>(&*ctx.http, &format!("/v1/images/{key}?{query}"))
                            .await
                        {
                            Ok(i) => i,
                            Err(e) => {
                                return failure(format!("Could not render {node_id}"), Some(&e));
                            }
                        };
                    let Some(url) = images
                        .images
                        .get(&node_id)
                        .cloned()
                        .flatten()
                        .filter(|u| !u.is_empty())
                    else {
                        return failure(
                            format!(
                                "Figma returned no image for {node_id} (empty or invisible node)"
                            ),
                            None,
                        );
                    };
                    let download = match ctx.http.bytes(&url, MAX_DOWNLOAD).await {
                        Ok(d) => d,
                        Err(e) => {
                            return failure(
                                format!("Could not download the render of {node_id}"),
                                Some(&e),
                            );
                        }
                    };
                    if private_dir(&dir).is_ok() {
                        // Written aside and renamed, so a parallel render never reads half a picture.
                        let aside = path.with_extension(format!("tmp{}", std::process::id()));
                        if tokio::fs::write(&aside, &download.data).await.is_ok()
                            && tokio::fs::rename(&aside, &path).await.is_err()
                        {
                            let _ = tokio::fs::remove_file(&aside).await;
                        }
                    }
                    download.data
                }
            };
            let note = format!(
                "{node_id} \"{}\" {}×{} {fmt}, ~{} tokens",
                js::trim(&node_name),
                js::num(width),
                js::num(height),
                js::num(image_tokens(width, height))
            );
            ToolResult {
                content: vec![
                    Content::Text(note),
                    Content::Image {
                        data: STANDARD.encode(data),
                        mime_type,
                    },
                ],
                is_error: false,
            }
        }),
    }
}

// ---- read_bridge ----

fn bridge() -> Tool {
    Tool {
        name: "read_bridge",
        description: "Status of the kit bridge plugin, which editing needs: the files open in Figma with the plugin running, their current page, the selected nodes (ids to read or edit \"what I selected\"), and the round trip time.",
        schema: || json!({ "type": "object", "properties": {} }),
        handler: handler!(|ctx, args| {
            let bridge = &ctx.bridge;
            let Some(port) = bridge.port() else {
                let problem = bridge.problem().unwrap_or_else(|| "not started".into());
                return lines(&[format!("Bridge not listening: {problem}.")], 0);
            };
            let mut out = vec![format!("Bridge listening on port {port}.")];
            let connections = bridge.connections();
            if connections.is_empty() {
                out.push(format!(
                    "No plugin connected. In Figma open the file, then Plugins → Development → kit bridge (import it once from the manifest kit prints with `kit plugin`).{}",
                    refused_note(bridge)
                ));
                return lines(&out, 0);
            }
            for c in connections {
                let started = Instant::now();
                let info = c
                    .request("info", json!({}), Duration::from_secs(5))
                    .await
                    .and_then(|v| {
                        serde_json::from_value::<crate::bridge::PluginInfo>(v)
                            .map_err(|e| e.to_string())
                    });
                match info {
                    Ok(info) => {
                        c.set_info(info.clone());
                        let elapsed = started.elapsed().as_millis();
                        out.push(format!(
                            "- \"{}\" key {} · page {} \"{}\" · {} selected · user {} · plugin {} · {elapsed} ms{}",
                            info.file_name,
                            info.file_key.as_deref().unwrap_or("(not available)"),
                            info.page.id,
                            info.page.name,
                            js::num(info.selection),
                            info.user.as_deref().unwrap_or("?"),
                            info.plugin_version,
                            if outdated(&info) { " · OUTDATED: run `kit plugin`, then relaunch the plugin" } else { "" }
                        ));
                        let selected = info.selected.as_deref().unwrap_or_default();
                        for n in selected {
                            let dims = match n.width {
                                Some(w) => format!(
                                    " {}×{}",
                                    js::num(w),
                                    n.height.map(js::num).unwrap_or_else(|| "undefined".into())
                                ),
                                None => String::new(),
                            };
                            out.push(format!(
                                "  · selected {} {} \"{}\"{dims}",
                                n.id, n.kind, n.name
                            ));
                        }
                        if info.selected.is_some() && info.selection > selected.len() as f64 {
                            out.push(format!(
                                "  · (+{} more selected)",
                                js::num(info.selection - selected.len() as f64)
                            ));
                        }
                    }
                    Err(e) => out.push(format!(
                        "- a plugin connected since {} failed: {e}",
                        js::iso(c.since_ms())
                    )),
                }
            }
            lines(&out, 0)
        }),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    /// A file from the nested nodes of one page.
    fn file_of(children: Value) -> FigmaFile {
        let raw = json!({
            "name": "Board", "version": "1",
            "document": { "id": "0:0", "type": "DOCUMENT", "children": [
                { "id": "0:1", "name": "Page", "type": "CANVAS", "children": children }
            ] }
        });
        FigmaFile::new("KEY", serde_json::from_value(raw).unwrap(), false)
    }

    #[test]
    fn reads_slides_and_figjam_notes_like_screens_and_text() {
        let f = file_of(json!([
            { "id": "1:1", "name": "", "type": "SLIDE_GRID", "children": [
                { "id": "1:2", "name": "", "type": "SLIDE_ROW", "children": [
                    { "id": "1:3", "name": "Intro", "type": "SLIDE", "children": [
                        { "id": "1:4", "name": "Title", "type": "TEXT", "characters": "Welcome" }
                    ] }
                ] }
            ] },
            { "id": "2:1", "name": "Idea", "type": "STICKY", "characters": "Ship it" },
            { "id": "2:2", "name": "Hidden", "type": "FRAME", "visible": false, "children": [
                { "id": "2:3", "name": "inner", "type": "STICKY", "characters": "Ship it too" }
            ] }
        ]));
        let mut outline = Vec::new();
        outline_walk(&f, f.find("0:1").unwrap(), 0, &mut outline);
        let outline = outline.join("\n");
        assert!(outline.contains("SLIDE 1:3 \"Intro\""), "{outline}");
        assert!(outline.contains("STICKY 2:1"), "{outline}");
        assert!(!outline.contains("loose"), "{outline}");
        // The slide, not the grid or the row, is the screen.
        let slide = f.frame_of(f.find("1:4").unwrap()).unwrap();
        assert_eq!(f.node(slide).id, "1:3");
        assert_eq!(texts_of(&f, f.find("2:1").unwrap()), ["Ship it"]);
        // A note inside a hidden frame is hidden too.
        let found = search_lines(&f, "ship", 10).join("\n");
        assert!(found.contains("STICKY 2:1"), "{found}");
        assert!(!found.contains("2:3"), "{found}");
    }

    #[test]
    fn prints_text_shared_by_most_screens_once() {
        let screen = |id: &str, texts: &[&str]| ScreenText {
            id: id.into(),
            kind: "FRAME".into(),
            name: id.into(),
            location: String::new(),
            texts: texts.iter().map(|t| t.to_string()).collect(),
        };
        let screens = vec![
            screen("a", &["Footer", "own a"]),
            screen("b", &["Footer", "own b"]),
            screen("c", &["Footer", "own c"]),
            screen("d", &["own d"]),
        ];
        let out = screen_text_lines(&screens);
        assert_eq!(out[0], "Shared by most screens, left out below: Footer");
        assert!(out.contains(&"own a".to_string()));
        assert_eq!(out.iter().filter(|l| l.contains("Footer")).count(), 1);
        let two = screen_text_lines(&[screen("a", &["Footer"]), screen("b", &["Footer"])]);
        assert_eq!(two.iter().filter(|l| *l == "Footer").count(), 2);
    }

    #[test]
    fn counts_image_tokens_after_the_downscale() {
        assert_eq!(image_tokens(1000.0, 750.0), 1000.0);
        assert!(image_tokens(4000.0, 3000.0) <= 1534.0);
    }

    #[test]
    fn encodes_node_ids_for_the_image_api() {
        assert_eq!(encode_component("I1:2;3:4"), "I1%3A2%3B3%3A4");
    }
}
