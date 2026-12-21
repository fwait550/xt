use super::Point;
use crate::grid::Grid;
use crate::model::Row;

const WORD_CHARS: &str = "@-./_~?&=%+#";

pub(super) fn point_in_range(point: Point, range: (Point, Point)) -> bool {
    !point.before(range.0) && !range.1.before(point)
}

pub(super) fn union_ranges(a: (Point, Point), b: (Point, Point)) -> (Point, Point) {
    let start = if a.0.before(b.0) { a.0 } else { b.0 };
    let end = if a.1.before(b.1) { b.1 } else { a.1 };
    (start, end)
}

fn glyph_is_word(grid: &Grid, row_idx: usize, row: &Row, lead: usize, total: usize) -> bool {
    let Some(cell) = row.cells.get(lead) else {
        return false;
    };
    if cell.ch.is_alphanumeric() || WORD_CHARS.contains(cell.ch) {
        return true;
    }
    if cell.ch != ':' {
        return false;
    }
    // Check the two physical cells after ':' in reading order. A one-column
    // window can require crossing two wrapped boundaries for "://".
    let mut y = row_idx;
    let mut start = lead + 1;
    let mut need = 2usize;
    let mut scratch = Row::default();
    loop {
        let wrapped = {
            let current = if y == row_idx {
                row
            } else {
                grid.absolute_row(y, &mut scratch)
            };
            while start < current.cells.len() {
                if current.cells[start].ch != '/' {
                    return false;
                }
                need -= 1;
                if need == 0 {
                    return true;
                }
                start += 1;
            }
            current.wrapped
        };
        if !wrapped || y + 1 >= total {
            return false;
        }
        y += 1;
        start = 0;
    }
}

fn scan_word(grid: &Grid, start: Point, total: usize, scratch: &mut Row) -> (Point, Point) {
    let mut first = start;
    let mut row_idx = start.y;
    let mut first_row = true;
    loop {
        let row = grid.absolute_row(row_idx, scratch);
        if row.cells.is_empty() {
            break;
        }
        let mut cur;
        if first_row {
            cur = start.x;
            first_row = false;
        } else {
            if !row.wrapped {
                break;
            }
            let mut p = row.cells.len();
            while p > 0 && row.cells[p - 1].width == 0 {
                p -= 1;
            }
            if p == 0 {
                break;
            }
            cur = p - 1;
            if !glyph_is_word(grid, row_idx, row, cur, total) {
                break;
            }
        }
        while cur > 0 {
            let mut p = cur - 1;
            while p > 0 && row.cells[p].width == 0 {
                p -= 1;
            }
            if row.cells[p].width == 0 || !glyph_is_word(grid, row_idx, row, p, total) {
                break;
            }
            cur = p;
        }
        first = Point { x: cur, y: row_idx };
        if cur != 0 || row_idx == 0 {
            break;
        }
        row_idx -= 1;
    }

    let mut last_y = start.y;
    let mut last_cell = start.x;
    let mut row_idx = start.y;
    let mut first_row = true;
    loop {
        let row = grid.absolute_row(row_idx, scratch);
        if row.cells.is_empty() {
            break;
        }
        let mut cur;
        if first_row {
            cur = start.x;
            first_row = false;
        } else {
            let mut p = 0;
            while p < row.cells.len() && row.cells[p].width == 0 {
                p += 1;
            }
            if p >= row.cells.len() || !glyph_is_word(grid, row_idx, row, p, total) {
                break;
            }
            cur = p;
        }
        let mut cell_x =
            (cur + usize::from(row.cells[cur].width.max(1)) - 1).min(row.cells.len() - 1);
        let mut at_end = true;
        loop {
            let mut p = cur + usize::from(row.cells[cur].width.max(1));
            while p < row.cells.len() && row.cells[p].width == 0 {
                p += 1;
            }
            if p >= row.cells.len() {
                break;
            }
            if !glyph_is_word(grid, row_idx, row, p, total) {
                at_end = false;
                break;
            }
            cur = p;
            cell_x = (cur + usize::from(row.cells[cur].width.max(1)) - 1).min(row.cells.len() - 1);
        }
        last_y = row_idx;
        last_cell = cell_x;
        if !at_end || !row.wrapped || row_idx + 1 >= total {
            break;
        }
        row_idx += 1;
    }
    (
        first,
        Point {
            x: last_cell,
            y: last_y,
        },
    )
}

pub(super) fn word_unit(grid: &Grid, point: Point) -> Option<(Point, Point)> {
    let total = grid.history_len().saturating_add(grid.rows);
    if total == 0 || point.y >= total {
        return None;
    }
    let mut scratch = Row::default();
    let (lead, is_word, end_x) = {
        let row = grid.absolute_row(point.y, &mut scratch);
        let cell = row.cells.get(point.x)?;
        let lead = if cell.width == 0 {
            if point.x == 0 {
                return None;
            }
            point.x - 1
        } else {
            point.x
        };
        let cell = row.cells.get(lead)?;
        if (cell.ch.is_whitespace() || cell.ch == '\0') && cell.extra.is_empty() {
            return None;
        }
        let is_word = glyph_is_word(grid, point.y, row, lead, total);
        let end_x = (lead + usize::from(cell.width.max(1)) - 1).min(row.cells.len() - 1);
        (lead, is_word, end_x)
    };
    let start = Point {
        x: lead,
        y: point.y,
    };
    if is_word {
        Some(scan_word(grid, start, total, &mut scratch))
    } else {
        Some((
            start,
            Point {
                x: end_x,
                y: point.y,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use crate::model::WindowSize;
    use crate::terminal::Terminal;

    fn terminal() -> Terminal {
        Terminal::new(WindowSize {
            num_cols: 1,
            num_lines: 5,
            cell_width: 8,
            cell_height: 16,
        })
    }

    #[test]
    fn colon_url_crosses_one_column_wraps() {
        let mut term = terminal();
        term.feed(b"a://b");
        term.start_word_selection(0, 1);
        assert_eq!(term.selection_text().as_deref(), Some("a://b"));
    }

    #[test]
    fn colon_url_rejects_hard_line_break() {
        let mut term = terminal();
        term.feed(b"a:/\r\n/b");
        term.start_word_selection(0, 1);
        assert_eq!(term.selection_text().as_deref(), Some(":"));
    }
}
