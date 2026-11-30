//! What the HWP 5.x and HWPX readers share: their sections (page, header, footer and blocks)
//! into a [`Document`] of the shared model, and from there into the app's.

use std::sync::Arc;

use craft_wordmodel::props::{Border, BorderStyle, Borders};
use craft_wordmodel::section::HeaderSet;
use craft_wordmodel::{Block, Document, PartKind, Rgb, SectionProps};

use crate::model::{self, Cell, FBlock, FTable, Flow, Para};

/// Read `bytes` with `parse` onto the app's `page` and bring the result into the app's model.
pub(crate) fn import_on(
    bytes: &[u8],
    page: &wordcraft_doc::SectionProps,
    parse: fn(&[u8]) -> Result<Vec<Section>, String>,
) -> Result<wordcraft_doc::Document, String> {
    model::begin_import();
    let sections = parse(bytes)?;
    let doc = to_doc(sections, &crate::odt::shared_section(page));
    wordcraft_docx::from_shared_model(doc).map_err(|e| e.to_string())
}

/// Hangul's character width (장평, percent of the face's width) and letter spacing (자간, percent
/// of the size) of text formatted `fmt`, as the model's scale and spacing. Forms narrow their text
/// with them to fit a cell, so without them lines break where the file's don't. Values outside
/// what Hangul offers (50 to 200, and -50 to 50) are left out.
pub(crate) fn char_width(fmt: &mut model::Fmt, ratio: Option<i64>, spacing: Option<i64>) {
    let ratio = ratio.filter(|r| (50..=200).contains(r) && *r != 100);
    let spacing = spacing.filter(|s| (-50..=50).contains(s) && *s != 0);
    if ratio.is_none() && spacing.is_none() {
        return;
    }
    let size = fmt.size.unwrap_or(10.0);
    let extra = fmt.extra.get_or_insert_with(Default::default);
    extra.scale = ratio.map(|r| r as f32);
    extra.spacing = spacing.map(|s| size * s as f32 / 100.0);
}

/// Hangul's hanging indent as the model's. With a negative first-line indent Hangul starts the
/// first line at the left margin and moves the lines after it in by the indent; the model starts
/// the first line that far left of the margin. So the margin moves in by the indent, which leaves
/// every line where Hangul puts it (a numbered item no longer starts outside its table cell).
pub(crate) fn hanging(mut spacing: model::Spacing) -> model::Spacing {
    if let Some(first) = spacing.first.filter(|f| *f < 0.0) {
        spacing.left = Some(spacing.left.unwrap_or(0.0) - first);
    }
    spacing
}

/// The model's left margin and first-line indent as Hangul's: the reverse of [`hanging`].
pub(crate) fn hanging_out(left: Option<f32>, first: Option<f32>) -> Option<f32> {
    match first.filter(|f| *f < 0.0) {
        Some(first) => Some(left.unwrap_or(0.0) + first),
        None => left,
    }
}

/// A border fill of Hangul, as a table cell uses it: the background and the four lines.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BorderFill {
    pub shading: Option<Rgb>,
    /// Every side is set, the ones without a line with [`BorderStyle::None`], so a cell says
    /// which of its lines are not drawn.
    pub borders: Option<Borders>,
}

/// One line of a border fill, `width_mm` wide. Black is the model's automatic colour.
pub(crate) fn border_line(style: BorderStyle, width_mm: f32, color: Option<Rgb>) -> Border {
    let width = if width_mm.is_finite() { (width_mm * 72.0 / 25.4).clamp(Border::THINNEST, 12.0) } else { Border::THINNEST };
    Border { style, width, color: color.filter(|c| *c != Rgb(0, 0, 0)), space: 0.0 }
}

/// The four lines of a border fill, given in Hangul's order (left, right, top, bottom).
pub(crate) fn cell_borders([left, right, top, bottom]: [Border; 4]) -> Borders {
    Borders { top: Some(top), left: Some(left), bottom: Some(bottom), right: Some(right), between: None, inside_v: None }
}

/// A cell's padding from Hangul's (left, right, top, bottom) in HWPUNIT, as the model's (top,
/// left, bottom, right) in points. Padding wider than an inch is not a cell's (a broken file).
pub(crate) fn cell_margins([left, right, top, bottom]: [i64; 4]) -> Option<[f32; 4]> {
    let pt = |v: i64| (0..=7200).contains(&v).then(|| v as f32 / 100.0);
    Some([pt(top)?, pt(left)?, pt(bottom)?, pt(right)?])
}

/// Add `table` to `out`. Hangul anchors each table in a paragraph of its own; the document model
/// joins tables that touch into one, so a table right after another gets an empty paragraph
/// between them.
pub(crate) fn push_table(out: &mut Vec<FBlock>, table: FTable) {
    if matches!(out.last(), Some(FBlock::Table(_))) {
        out.push(FBlock::Para(Para::default()));
    }
    out.push(FBlock::Table(table));
}

/// Most rows and columns a table keeps (hostile files).
pub(crate) const MAX_TABLE_ROWS: usize = 4096;
pub(crate) const MAX_TABLE_COLS: usize = 63;

/// Most covered places a table's row spans make (hostile files); spans past it are cut.
const MAX_COVERED: usize = 1 << 17;

/// The widths of a table's columns from its cells' widths, points. Hangul gives every cell its
/// width, and a form's grid has columns no cell sits in alone (each is under a merged cell in
/// every row), so the widths of single cells are not enough: each cell says how far apart the
/// column edges at its two sides are, and the edges follow from one another, starting at the
/// left. `None` when some edge can't be reached that way, or the widths disagree by more than a
/// point.
fn column_widths(cells: &[(usize, usize, Cell)]) -> Option<Vec<f32>> {
    let spans: Vec<(usize, usize, f32)> = cells
        .iter()
        .filter_map(|(_, c, cell)| {
            Some((*c, c + cell.colspan.clamp(1, MAX_TABLE_COLS as u32) as usize, cell.width.filter(|w| w.is_finite() && *w > 0.0)?))
        })
        .filter(|(_, end, _)| *end <= MAX_TABLE_COLS)
        .collect();
    let cols = spans.iter().map(|(_, end, _)| *end).max()?;
    let mut edges: Vec<Option<f32>> = vec![None; cols + 1];
    edges[0] = Some(0.0);
    loop {
        let mut changed = false;
        for (start, end, width) in &spans {
            match (edges[*start], edges[*end]) {
                (Some(a), None) => (edges[*end], changed) = (Some(a + width), true),
                (None, Some(b)) => (edges[*start], changed) = (Some(b - width), true),
                (Some(a), Some(b)) if (b - a - width).abs() > 1.0 => return None,
                _ => {}
            }
        }
        if !changed {
            break;
        }
    }
    let edges: Vec<f32> = edges.into_iter().collect::<Option<_>>()?;
    let widths: Vec<f32> = edges.windows(2).map(|e| e[1] - e[0]).collect();
    widths.iter().all(|w| *w > 0.0).then_some(widths)
}

/// A table from cells placed by address (row, column), as Hangul stores them. A row lists only
/// the cells that start in it, so a row under several row spans can hold cells far apart; the
/// places spans from above cover become covered cells, leaving each row's grid in order.
pub(crate) fn table_from_grid(cells: Vec<(usize, usize, Cell)>) -> Option<FTable> {
    let cells: Vec<_> = cells.into_iter().filter(|(r, c, _)| *r < MAX_TABLE_ROWS && *c < MAX_TABLE_COLS).collect();
    let rows = cells.iter().map(|(r, _, _)| r + 1).max()?;
    let widths = column_widths(&cells);
    let mut grid: Vec<Vec<(usize, Cell)>> = vec![Vec::new(); rows];
    let mut covered = 0usize;
    for (r, c, cell) in &cells {
        let span = cell.rowspan.clamp(1, MAX_TABLE_ROWS as u32) as usize;
        for below in grid.iter_mut().skip(r + 1).take(span - 1) {
            covered += 1;
            if covered > MAX_COVERED {
                break;
            }
            below.push((*c, Cell { covered: true, colspan: cell.colspan, blocks: vec![FBlock::Para(Para::default())], ..Default::default() }));
        }
    }
    for (r, c, cell) in cells {
        if let Some(row) = grid.get_mut(r) {
            row.push((c, cell));
        }
    }
    let mut table = FTable::default();
    for mut row in grid {
        row.sort_by_key(|(c, _)| *c);
        // Two cells claiming one place (a broken file): the first keeps it.
        row.dedup_by_key(|(c, _)| *c);
        if !row.is_empty() {
            table.rows.push(row.into_iter().map(|(_, cell)| cell).collect());
        }
    }
    match widths {
        Some(widths) => table.widths = widths,
        None => {
            // Only a cell in one column gives that column's width.
            table.rows.iter_mut().flatten().filter(|cell| cell.colspan > 1).for_each(|cell| cell.width = None);
            table.widths_from_cells();
        }
    }
    Some(table)
}

/// Largest stream or zip entry inflated (hostile files).
pub(crate) const MAX_PART: usize = 256 << 20;

/// Most sections read; later ones are left out.
pub(crate) const MAX_SECTIONS: usize = 10_000;

/// One section of a Hangul document as read.
#[derive(Clone, Debug, Default)]
pub(crate) struct Section {
    /// Its page, when the section defines one (a section without keeps the one before it).
    pub page: Option<SectionProps>,
    pub blocks: Vec<FBlock>,
    pub header: Option<Vec<FBlock>>,
    pub footer: Option<Vec<FBlock>>,
}

/// `sections` as a document. Each section but the last ends with a paragraph carrying its page
/// (an empty one after a closing table); headers and footers carry on into the sections after
/// theirs until one sets its own, as in Hangul.
/// Hangul draws a table's columns as wide as the file says, whatever the cells hold; fitting
/// them to their content narrows a form's label columns and widens the ones with long text.
fn keep_column_widths(blocks: &mut [Arc<Block>]) {
    for block in blocks.iter_mut().filter(|b| matches!(&***b, Block::Table(_))) {
        if let Block::Table(table) = Arc::make_mut(block) {
            table.props.fixed = true;
            for cell in table.rows.iter_mut().flat_map(|row| &mut row.cells) {
                keep_column_widths(&mut cell.blocks);
            }
        }
    }
}

pub(crate) fn to_doc(sections: Vec<Section>, default_page: &SectionProps) -> Document {
    let count = sections.len();
    let mut flow = Flow::default();
    let mut page = default_page.clone();
    let (mut header, mut footer) = (None, None);
    let mut bands = Vec::with_capacity(count);
    for (i, s) in sections.into_iter().enumerate() {
        if let Some(p) = s.page {
            page = p;
        }
        header = s.header.or(header);
        footer = s.footer.or(footer);
        bands.push((header.clone(), footer.clone()));
        let mut blocks = s.blocks;
        if i + 1 < count {
            if !matches!(blocks.last(), Some(FBlock::Para(_))) {
                blocks.push(FBlock::Para(Para::default()));
            }
            if let Some(FBlock::Para(p)) = blocks.last_mut() {
                p.section = Some(Box::new(page.clone()));
            }
        }
        flow.blocks.extend(blocks);
    }
    let mut doc = model::to_doc_in(&flow, page);
    keep_column_widths(&mut doc.body);
    let mut sets = Vec::with_capacity(bands.len());
    for (h, f) in bands {
        let mut set = |kind, blocks: Option<Vec<FBlock>>| {
            let mut s = HeaderSet::default();
            if let Some(b) = blocks {
                let blocks = model::part_blocks(&mut doc, &b);
                s.default = Some(doc.add_part(kind, blocks));
            }
            s
        };
        let headers = set(PartKind::Header, h);
        let footers = set(PartKind::Footer, f);
        sets.push((headers, footers));
    }
    let mut sets = sets.into_iter();
    for b in &mut doc.body {
        if let Block::Para(p) = &**b
            && p.section.is_some()
            && let Block::Para(p) = Arc::make_mut(b)
            && let Some(s) = p.section.as_deref_mut()
            && let Some((h, f)) = sets.next()
        {
            (s.headers, s.footers) = (h, f);
        }
    }
    if let Some((h, f)) = sets.next() {
        (doc.last_section.headers, doc.last_section.footers) = (h, f);
    }
    doc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(row: usize, col: usize, colspan: u32, width: f32) -> (usize, usize, Cell) {
        (row, col, Cell { colspan, width: Some(width), ..Default::default() })
    }

    /// A form's grid: the middle column edge is only reached through merged cells, never by a
    /// cell sitting in one column.
    #[test]
    fn column_widths_come_from_merged_cells_too() {
        let cells = vec![cell(0, 0, 2, 50.0), cell(0, 2, 1, 30.0), cell(1, 0, 1, 20.0), cell(1, 1, 2, 60.0)];
        let widths = column_widths(&cells).expect("every edge is reachable");
        assert_eq!(widths.len(), 3);
        assert!(widths[1] > widths[0] && widths[1] >= widths[2] - 0.01, "{widths:?}");
        let table = table_from_grid(cells).expect("a table");
        assert_eq!(table.widths, widths);
        // Widths that can't all hold fall back to what single cells say.
        assert_eq!(column_widths(&[cell(0, 0, 2, 50.0), cell(1, 0, 2, 80.0)]), None);
    }

    /// A hanging paragraph's lines stay where Hangul puts them, and writing it back gives the
    /// file's margin again.
    #[test]
    fn a_hanging_indent_moves_the_margin_in_and_back_out() {
        let read = hanging(model::Spacing { left: Some(8.0), first: Some(-12.0), ..Default::default() });
        let (left, first) = (read.left.expect("a margin"), read.first.expect("an indent"));
        assert!(left + first >= 8.0 - 0.01, "the first line is not left of the file's margin: {left} {first}");
        assert_eq!(hanging_out(read.left, read.first), Some(8.0));
        // A first line moved in keeps its margin.
        assert_eq!(hanging(model::Spacing { left: Some(8.0), first: Some(12.0), ..Default::default() }).left, Some(8.0));
    }
}
