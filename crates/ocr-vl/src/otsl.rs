//! OTSL table markup, as PaddleOCR-VL emits it for `Table Recognition:`.
//!
//! One token per grid cell, rows ended by `<nl>`:
//! `<fcel>` filled cell (its text follows), `<ecel>` empty cell, `<lcel>` merged with the cell on
//! the left, `<ucel>` merged with the cell above, `<xcel>` merged both ways (inside a 2D span).

use pipeline_core::{TableCell, TableData};

#[derive(Debug, Clone, Copy, PartialEq)]
enum Tok {
    F,
    E,
    L,
    U,
    X,
}

/// Parse OTSL into a table. `None` when the text holds no OTSL cell tokens (the caller keeps
/// the raw text). Ragged rows are padded with empty cells; a truncated last row is kept.
pub fn parse_otsl(s: &str) -> Option<TableData> {
    if !s.contains("<fcel>") && !s.contains("<ecel>") {
        return None;
    }
    // Rows of (token, text).
    let mut rows: Vec<Vec<(Tok, String)>> = vec![Vec::new()];
    let mut rest = s;
    while let Some(start) = rest.find('<') {
        // Raw text up to the next tag (cells are trimmed at the end).
        if let Some(last) = rows.last_mut().and_then(|r| r.last_mut()) {
            last.1.push_str(&rest[..start]);
        }
        let Some(end) = rest[start..].find('>') else {
            rest = ""; // truncated output: drop the partial tag
            break;
        };
        let tag = &rest[start + 1..start + end];
        rest = &rest[start + end + 1..];
        let tok = match tag {
            "fcel" => Tok::F,
            "ecel" => Tok::E,
            "lcel" => Tok::L,
            "ucel" => Tok::U,
            "xcel" => Tok::X,
            "nl" => {
                rows.push(Vec::new());
                continue;
            }
            _ => {
                // Not a table tag (e.g. `<` inside cell text): keep it as text.
                if let Some(last) = rows.last_mut().and_then(|r| r.last_mut()) {
                    last.1.push('<');
                    last.1.push_str(tag);
                    last.1.push('>');
                }
                continue;
            }
        };
        rows.last_mut().unwrap().push((tok, String::new()));
    }
    if let Some(last) = rows.last_mut().and_then(|r| r.last_mut()) {
        last.1.push_str(rest);
    }
    rows.retain(|r| !r.is_empty());
    let n_rows = rows.len();
    let n_cols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    if n_rows == 0 || n_cols == 0 {
        return None;
    }
    let at = |r: usize, c: usize| rows.get(r).and_then(|row| row.get(c)).map(|x| x.0).unwrap_or(Tok::E);

    let mut cells = Vec::new();
    for (r, row) in rows.iter().enumerate() {
        for c in 0..n_cols {
            let (tok, text) = row.get(c).map(|(t, s)| (*t, s.as_str())).unwrap_or((Tok::E, ""));
            if !matches!(tok, Tok::F | Tok::E) {
                continue; // covered by a span
            }
            let mut col_span = 1;
            while c + col_span < n_cols && matches!(at(r, c + col_span), Tok::L) {
                col_span += 1;
            }
            let mut row_span = 1;
            while r + row_span < n_rows && matches!(at(r + row_span, c), Tok::U) {
                row_span += 1;
            }
            cells.push(TableCell { row: r, col: c, row_span, col_span, text: text.trim().to_string() });
        }
    }
    Some(TableData { n_rows, n_cols, cells })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_grid() {
        let t = parse_otsl("<fcel>a<fcel>b<nl><fcel>1<ecel><nl>").unwrap();
        assert_eq!((t.n_rows, t.n_cols), (2, 2));
        assert_eq!(t.grid(), vec![vec!["a", "b"], vec!["1", ""]]);
        assert_eq!(t.to_markdown(), "| a | b |\n| --- | --- |\n| 1 |  |");
    }

    #[test]
    fn spans() {
        // "(A)" spans two rows; "h" spans two columns.
        let t = parse_otsl("<fcel>(A)<fcel>h<lcel><nl><ucel><fcel>1<fcel>2<nl>").unwrap();
        let a = &t.cells[0];
        assert_eq!((a.text.as_str(), a.row_span, a.col_span), ("(A)", 2, 1));
        let h = t.cells.iter().find(|c| c.text == "h").unwrap();
        assert_eq!(h.col_span, 2);
        assert_eq!(t.cells.len(), 4);
        assert_eq!(
            t.to_html(),
            "<table><tr><td rowspan=\"2\">(A)</td><td colspan=\"2\">h</td></tr><tr><td>1</td><td>2</td></tr></table>"
        );
    }

    #[test]
    fn truncated_and_ragged() {
        let t = parse_otsl("<fcel>a<fcel>b<fcel>c<nl><fcel>1<ucel").unwrap();
        assert_eq!((t.n_rows, t.n_cols), (2, 3));
        assert_eq!(t.grid()[1], vec!["1", "", ""]);
    }

    #[test]
    fn latex_and_angle_brackets_in_cells() {
        let t = parse_otsl(r"<fcel>\(d_{k}\)<fcel>a <b> c<nl>").unwrap();
        assert_eq!(t.grid()[0], vec![r"\(d_{k}\)", "a <b> c"]);
    }

    #[test]
    fn not_otsl() {
        assert!(parse_otsl("just text").is_none());
    }
}
