//! The graph view.
//!
//! Edges are drawn on a braille canvas, which gives twice the horizontal and
//! four times the vertical resolution of text cells and so keeps long diagonal
//! links smooth. Nodes are *not*: they're single text glyphs drawn on top at
//! cell resolution.
//!
//! Splitting the two is what makes the view readable. A node rasterized into
//! braille is a blob one or two cells across, and two of those blobs sitting
//! next to each other merge into a single shape, so a cluster of notes reads as
//! one smear rather than as five notes. One glyph per node can never merge with
//! its neighbour, and the glyph itself carries the node's degree and kind.
//!
//! Labels are drawn only where there's room, because a graph with every label
//! shown is unreadable past a few dozen notes — the same reason Obsidian fades
//! labels out as you zoom away.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::canvas::{Canvas, Context, Line as CanvasLine};
use ratatui::widgets::{Paragraph, Widget};
use unicode_width::UnicodeWidthStr;

use emeraldian_core::graph::{Edge, Node, NodeKind, Vec2};
use emeraldian_theme::Palette;

use crate::app::{App, Focus, GraphView, Regions};
use crate::ui::truncate;

/// Never draw more labels than this; past it the view is noise.
const MAX_LABELS: usize = 60;
/// Braille dots per cell, horizontally and vertically.
const DOTS_X: f64 = 2.0;
const DOTS_Y: f64 = 4.0;
/// Simulation steps run per drawn frame while the layout is still settling.
///
/// More than one, because most of the layout has already run by the time the
/// first frame is drawn and the remainder should finish in about a second. At
/// one step per 33ms frame that tail stretches into minutes of drift.
const STEPS_PER_FRAME: usize = 2;

/// The mark that stands for a node.
///
/// Notes get heavier as they gain links, which is how Obsidian sizes them and
/// what lets you find the hubs at a glance. A link with no note behind it is
/// hollow — Obsidian's own distinction, and the fastest way to spot the notes
/// you meant to write.
fn glyph(node: &Node) -> char {
    match node.kind {
        NodeKind::Unresolved | NodeKind::Attachment => '○',
        NodeKind::Tag => '◆',
        NodeKind::Note(_) => match node.degree {
            0 => '·',
            1..=2 => '•',
            3..=5 => '●',
            _ => '◉',
        },
    }
}

pub fn draw(
    frame: &mut Frame,
    app: &mut App,
    palette: &Palette,
    area: Rect,
    regions: &mut Regions,
) {
    // A save from the graph may update several tabs. Relayout once on redraw.
    if app
        .graph
        .as_ref()
        .is_some_and(|g| g.revision != app.index.revision())
    {
        app.refresh_graph();
    }
    let Some(graph) = app.graph.as_mut() else {
        Paragraph::new(Line::from(Span::styled(
            " press Ctrl+G to build the graph",
            Style::default().fg(palette.text_faint),
        )))
        .render(area, frame.buffer_mut());
        return;
    };

    // Keep stepping until settled; an idle graph costs nothing.
    //
    // Several steps a frame rather than one: the layout is mostly done before
    // the first frame, so what's left is a short tail that should finish in a
    // second or two. Stretching it over one step per 33ms frame turns the
    // remainder into a minute of drift.
    for _ in 0..STEPS_PER_FRAME {
        if graph.simulation.is_settled() {
            break;
        }
        graph.simulation.step();
        // The layout spreads as it settles, so the extent measured when it
        // opened is too small by the time it stops. Refitting once here — and
        // not every frame — is what keeps the picture framed without making it
        // rescale under the user on every tick.
        if graph.simulation.is_settled() {
            graph.refit_span();
        }
    }

    let focused = app.focus == Focus::Graph;

    // The legend gets a row of its own rather than being painted over the
    // canvas, so a node never ends up half-hidden behind it.
    let legend_row = Rect {
        y: area.y + area.height.saturating_sub(1),
        height: area.height.min(1),
        ..area
    };
    let canvas_area = Rect {
        height: area.height.saturating_sub(1),
        ..area
    };
    if canvas_area.height == 0 || canvas_area.width == 0 {
        return;
    }

    let (x_bounds, y_bounds) = viewport(graph, canvas_area);
    regions.graph = Some((canvas_area, x_bounds, y_bounds));
    regions.graph_cells = std::mem::take(&mut app.regions.graph_cells);
    regions.graph_cells.clear();

    let simulation = &graph.simulation;
    let selected = graph.selected;

    let canvas = Canvas::default()
        .background_color(palette.graph_bg)
        .marker(Marker::Braille)
        .x_bounds(x_bounds)
        .y_bounds(y_bounds)
        .paint(|ctx: &mut Context| {
            // Only edges live on the canvas; nodes are drawn as glyphs
            // afterwards, over the top.
            //
            // The selection's links are drawn in a second pass rather than
            // coloured differently in one. A braille cell keeps a single
            // colour — the last one written — so an ordinary edge crossing a
            // highlighted one would rub the highlight out wherever they meet,
            // which is precisely where a reader is looking.
            let touches_selection =
                |edge: &Edge| selected == Some(edge.from) || selected == Some(edge.to);

            for pass in [false, true] {
                for edge in simulation
                    .graph
                    .edges
                    .iter()
                    .filter(|edge| touches_selection(edge) == pass)
                {
                    let (Some(a), Some(b)) = (
                        simulation.graph.nodes.get(edge.from),
                        simulation.graph.nodes.get(edge.to),
                    ) else {
                        continue;
                    };
                    ctx.draw(&CanvasLine {
                        x1: f64::from(a.pos.x),
                        y1: f64::from(a.pos.y),
                        x2: f64::from(b.pos.x),
                        y2: f64::from(b.pos.y),
                        color: if pass {
                            palette.graph_edge_active
                        } else {
                            palette.graph_edge
                        },
                    });
                }
            }
        });

    frame.render_widget(canvas, canvas_area);

    draw_nodes(
        frame,
        app,
        palette,
        canvas_area,
        x_bounds,
        y_bounds,
        &mut regions.graph_cells,
    );
    draw_legend(frame, app, palette, legend_row, focused);
}

/// The canvas bounds for the current pan and zoom.
///
/// A braille dot is half a cell wide and a quarter of a cell tall, and terminal
/// cells are about twice as tall as they are wide, so dots come out square.
/// Scaling both axes by the same factor is what keeps the layout from being
/// stretched, and fitting the span into whichever axis is shorter in dots is
/// what keeps every node on screen.
///
/// The span comes from [`GraphView::span`] rather than from live bounds, so a
/// resize reframes the graph but a still-settling layout doesn't rescale it.
fn viewport(graph: &GraphView, area: Rect) -> ([f64; 2], [f64; 2]) {
    let dots_x = f64::from(area.width.max(1)) * DOTS_X;
    let dots_y = f64::from(area.height.max(1)) * DOTS_Y;
    let dot = f64::from(graph.span.max(1.0)) / dots_x.min(dots_y) / f64::from(graph.zoom.max(0.01));

    let half_x = dot * dots_x / 2.0;
    let half_y = dot * dots_y / 2.0;
    let center = graph.center;

    (
        [f64::from(center.x) - half_x, f64::from(center.x) + half_x],
        [f64::from(center.y) - half_y, f64::from(center.y) + half_y],
    )
}

/// Resolve collisions once. The mouse and label layout use the same cells
/// as the painted nodes, even when hundreds of notes share a pixel.
fn draw_nodes(
    frame: &mut Frame,
    app: &App,
    palette: &Palette,
    area: Rect,
    xb: [f64; 2],
    yb: [f64; 2],
    cells: &mut Vec<usize>,
) {
    let Some(view) = &app.graph else { return };
    let graph = &view.simulation.graph;
    let mut neighbor = vec![false; graph.nodes.len()];
    if let Some(i) = view.selected {
        for &n in graph.neighbors(i) {
            neighbor[n] = true;
        }
    }
    let priority = |i: usize| (view.selected == Some(i), neighbor[i], graph.nodes[i].degree);
    let width = usize::from(area.width);
    cells.resize(width * usize::from(area.height), 0);
    let offset = |x: u16, y: u16| usize::from(y - area.y) * width + usize::from(x - area.x);
    for (i, n) in graph.nodes.iter().enumerate() {
        if let Some((x, y)) = project(n.pos, area, xb, yb) {
            let slot = &mut cells[offset(x, y)];
            if *slot == 0 || priority(i) > priority(*slot - 1) {
                *slot = i + 1;
            }
        }
    }
    let mut labels = Vec::new();
    for (pos, &id) in cells.iter().enumerate() {
        let Some(i) = id.checked_sub(1) else { continue };
        let (x, y) = (area.x + (pos % width) as u16, area.y + (pos / width) as u16);
        let node = &graph.nodes[i];
        let selected = view.selected == Some(i);
        let color = if selected {
            palette.graph_node_focused
        } else if neighbor[i] {
            palette.graph_node_neighbor
        } else {
            match node.kind {
                NodeKind::Note(_) => palette.graph_node,
                NodeKind::Unresolved | NodeKind::Attachment => palette.graph_node_unresolved,
                NodeKind::Tag => palette.graph_node_tag,
            }
        };
        let cell = &mut frame.buffer_mut()[(x, y)];
        cell.set_char(glyph(node)).set_fg(color);
        if selected {
            cell.set_style(Style::default().add_modifier(Modifier::BOLD));
        }
        if app.config.graph.show_labels {
            labels.push((i, x, y));
        }
    }

    // Sort visible cells only. Try the opposite side when another node,
    // a label or the edge of the pane blocks the usual row below the glyph.
    labels.sort_unstable_by_key(|&(i, _, _)| std::cmp::Reverse(priority(i)));
    let mut drawn = 0;
    for (i, x, y) in labels {
        if drawn >= MAX_LABELS {
            break;
        }
        let selected = view.selected == Some(i);
        let label = truncate(
            &graph.nodes[i].label,
            usize::from(area.width.min(if selected { 32 } else { 18 })),
        );
        let len = label.width() as u16;
        if len == 0 {
            continue;
        }
        let left = x.saturating_sub(len / 2).clamp(area.x, area.right() - len);
        let candidates = [
            (left, y + 1),
            (left, y.saturating_sub(1)),
            (x + 2, y),
            (x.saturating_sub(len + 1), y),
        ];
        for (lx, ly) in candidates {
            if lx < area.x
                || lx.saturating_add(len) > area.right()
                || ly < area.y
                || ly >= area.bottom()
            {
                continue;
            }
            let start = offset(lx, ly);
            let span = &mut cells[start..start + usize::from(len)];
            if span.iter().any(|&v| v != 0) {
                continue;
            }
            span.fill(i + 1);
            let style = if selected {
                Style::default()
                    .fg(palette.graph_label_focused)
                    .add_modifier(Modifier::BOLD)
            } else if neighbor[i] {
                Style::default().fg(palette.graph_node_neighbor)
            } else {
                Style::default().fg(palette.graph_label)
            };
            frame
                .buffer_mut()
                .set_stringn(lx, ly, &label, len as usize, style);
            drawn += 1;
            break;
        }
    }
}

/// Maps a graph position to a terminal cell, or `None` if off-screen.
///
/// This has to agree with the canvas *exactly*, because edges are painted by
/// the canvas and nodes are drawn by hand on top of them. The canvas resolves a
/// point to a braille dot by rounding into a grid one dot short of the full
/// resolution, then divides that dot index down to a cell. Scaling straight to
/// cells instead disagrees by up to a whole cell — increasingly so toward the
/// right and bottom edges — which is what left edges ending beside their nodes
/// rather than on them.
pub(super) fn project(
    pos: Vec2,
    area: Rect,
    x_bounds: [f64; 2],
    y_bounds: [f64; 2],
) -> Option<(u16, u16)> {
    let x_span = x_bounds[1] - x_bounds[0];
    let y_span = y_bounds[1] - y_bounds[0];
    if x_span <= 0.0 || y_span <= 0.0 {
        return None;
    }

    let fx = (f64::from(pos.x) - x_bounds[0]) / x_span;
    // Canvas y grows upward, terminal rows grow downward.
    let fy = 1.0 - (f64::from(pos.y) - y_bounds[0]) / y_span;
    if !(0.0..=1.0).contains(&fx) || !(0.0..=1.0).contains(&fy) {
        return None;
    }

    // Mirrors `ratatui`'s `Painter::get_point`: dots across the area, less one,
    // rounded — then `Grid::paint` divides the dot index by the dots per cell.
    let cell = |fraction: f64, cells: u16, dots_per_cell: f64| -> u16 {
        let dots = f64::from(cells) * dots_per_cell;
        let dot = (fraction * (dots - 1.0)).round().max(0.0);
        (dot / dots_per_cell) as u16
    };

    Some((
        area.x + cell(fx, area.width, DOTS_X).min(area.width.saturating_sub(1)),
        area.y + cell(fy, area.height, DOTS_Y).min(area.height.saturating_sub(1)),
    ))
}

fn draw_legend(frame: &mut Frame, app: &App, palette: &Palette, area: Rect, focused: bool) {
    let Some(graph) = app.graph.as_ref() else {
        return;
    };
    if area.height == 0 || area.width == 0 {
        return;
    }

    let nodes = graph.simulation.graph.nodes.len();
    let edges = graph.simulation.graph.edges.len();
    let mut text = format!(
        " {nodes} node{}  {edges} link{}  ·  {:.0}%",
        if nodes == 1 { "" } else { "s" },
        if edges == 1 { "" } else { "s" },
        graph.zoom * 100.0
    );
    if let Some(selected) = graph
        .selected
        .and_then(|i| graph.simulation.graph.nodes.get(i))
    {
        let name = match selected.kind {
            NodeKind::Note(id) => app
                .index
                .note(id)
                .map_or(selected.label.as_str(), |n| n.meta.rel.as_str()),
            _ => &selected.label,
        };
        text = format!(
            " {}  ·  {} linked  ·{}",
            truncate(name, 24),
            selected.degree,
            text
        );
    }
    if graph.local_root.is_some() {
        text = format!(" local {}  ·{}", app.config.graph.local_depth, text);
    }
    if app.active().is_some_and(|tab| tab.is_modified()) {
        text = format!(" ^S update links  ·{text}");
    }
    if !graph.simulation.is_settled() {
        text.push_str("  ·  settling…");
    }
    // The key list lives in the hint bar; repeating it here just crowds the
    // canvas.
    let width = area.width as usize;
    let padded = format!("{text:<width$}");
    frame.buffer_mut().set_string(
        area.x,
        area.y,
        truncate(&padded, width),
        Style::default()
            .fg(if focused {
                palette.text_muted
            } else {
                palette.text_faint
            })
            .bg(palette.graph_bg),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projection_maps_bounds_corners_to_screen_corners() {
        let area = Rect::new(0, 0, 100, 50);
        let x = [-10.0, 10.0];
        let y = [-5.0, 5.0];

        let top_left = project(Vec2::new(-10.0, 5.0), area, x, y).expect("in bounds");
        assert_eq!(top_left, (0, 0));

        let bottom_right = project(Vec2::new(10.0, -5.0), area, x, y).expect("in bounds");
        assert_eq!(bottom_right, (99, 49));
    }

    /// The cell the canvas actually paints a point into.
    ///
    /// Rendered rather than recomputed: the whole bug this guards against was
    /// a second copy of the canvas's arithmetic drifting from the original, so
    /// the test asks the canvas instead of trusting a formula.
    fn painted_cell(pos: Vec2, area: Rect, x_bounds: [f64; 2], y_bounds: [f64; 2]) -> (u16, u16) {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::widgets::canvas::Points;

        let mut terminal =
            Terminal::new(TestBackend::new(area.width, area.height)).expect("test terminal");
        terminal
            .draw(|frame| {
                let canvas = Canvas::default()
                    .marker(Marker::Braille)
                    .x_bounds(x_bounds)
                    .y_bounds(y_bounds)
                    .paint(|ctx| {
                        ctx.draw(&Points {
                            coords: &[(f64::from(pos.x), f64::from(pos.y))],
                            color: ratatui::style::Color::White,
                        });
                    });
                frame.render_widget(canvas, area);
            })
            .expect("draw a frame");

        let buffer = terminal.backend().buffer().clone();
        for y in 0..area.height {
            for x in 0..area.width {
                if buffer[(x, y)].symbol() != " " {
                    return (x, y);
                }
            }
        }
        panic!("the canvas painted nothing for {pos:?}");
    }

    #[test]
    fn nodes_land_on_the_cell_the_canvas_paints_their_edges_into() {
        // Nodes are glyphs drawn over edges the canvas painted, so the two have
        // to resolve a world position to the same cell. They used to disagree
        // by up to a cell, worse toward the right and bottom, which left edges
        // stopping beside their node instead of at it.
        let area = Rect::new(0, 0, 80, 24);
        let x_bounds = [-100.0, 100.0];
        let y_bounds = [-100.0, 100.0];

        for (x, y) in [
            (-100.0, 100.0),
            (0.0, 0.0),
            (100.0, -100.0),
            (49.5, -73.25),
            (-31.0, 12.5),
            (99.0, 99.0),
        ] {
            let pos = Vec2::new(x, y);
            assert_eq!(
                project(pos, area, x_bounds, y_bounds).expect("in bounds"),
                painted_cell(pos, area, x_bounds, y_bounds),
                "node glyph and edge endpoint disagree at {pos:?}"
            );
        }
    }

    #[test]
    fn projection_rejects_off_screen_points() {
        let area = Rect::new(0, 0, 100, 50);
        assert!(project(Vec2::new(999.0, 0.0), area, [-10.0, 10.0], [-5.0, 5.0]).is_none());
    }

    #[test]
    fn projection_handles_a_degenerate_viewport() {
        let area = Rect::new(0, 0, 100, 50);
        assert!(project(Vec2::default(), area, [0.0, 0.0], [0.0, 0.0]).is_none());
    }

    #[test]
    fn a_note_gets_heavier_as_it_gains_links() {
        let note = |degree| Node {
            label: "n".into(),
            kind: NodeKind::Note(0),
            pos: Vec2::default(),
            vel: Vec2::default(),
            degree,
            pinned: false,
        };
        // The ramp has to be strictly increasing, or degree stops being
        // readable off the glyph.
        let marks: Vec<char> = [0, 1, 3, 30].into_iter().map(|d| glyph(&note(d))).collect();
        assert_eq!(marks, vec!['\u{b7}', '\u{2022}', '\u{25cf}', '\u{25c9}']);
    }

    #[test]
    fn a_link_with_no_note_behind_it_is_hollow() {
        let unresolved = Node {
            label: "Ghost".into(),
            kind: NodeKind::Unresolved,
            pos: Vec2::default(),
            vel: Vec2::default(),
            degree: 1,
            pinned: false,
        };
        assert_eq!(glyph(&unresolved), '\u{25cb}');
    }
}
