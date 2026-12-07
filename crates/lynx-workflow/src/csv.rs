//! Comma-separated text, as RFC 4180 has it: quotes around a cell that holds a
//! comma, a quote (doubled) or a line break; CRLF or LF between records.

/// One record and the line of the file it starts on (the first line is 1).
pub(crate) struct Record {
    pub line: u64,
    pub cells: Vec<String>,
}

/// Every record of `text`, blank lines left out. The error says what is wrong
/// and where, without quoting the text.
pub(crate) fn parse(text: &str) -> Result<Vec<Record>, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut records = Vec::new();
    let mut cells: Vec<String> = Vec::new();
    let mut cell = String::new();
    let mut line = 1u64;
    let mut started = line;
    let mut quoted = false;
    // A quote closed and nothing but a comma or a line end may follow.
    let mut closed = false;
    // The record holds something, so a blank line is told from a cell left empty.
    let mut any = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            match c {
                '"' if chars.peek() == Some(&'"') => {
                    chars.next();
                    cell.push('"');
                }
                '"' => {
                    quoted = false;
                    closed = true;
                }
                '\n' => {
                    line += 1;
                    cell.push('\n');
                }
                other => cell.push(other),
            }
            continue;
        }
        match c {
            ',' => {
                cells.push(std::mem::take(&mut cell));
                closed = false;
                any = true;
            }
            '\r' if chars.peek() == Some(&'\n') => {}
            '\n' | '\r' => {
                if any || !cell.is_empty() || closed {
                    cells.push(std::mem::take(&mut cell));
                    records.push(Record {
                        line: started,
                        cells: std::mem::take(&mut cells),
                    });
                }
                closed = false;
                any = false;
                line += 1;
                started = line;
            }
            '"' if cell.is_empty() && !closed => {
                quoted = true;
                any = true;
            }
            '"' => return Err(format!("line {line}: a quote in the middle of a cell")),
            _ if closed => return Err(format!("line {line}: text after the closing quote of a cell")),
            other => {
                cell.push(other);
                any = true;
            }
        }
    }
    if quoted {
        return Err(format!("line {started}: a quote that is never closed"));
    }
    if any || !cell.is_empty() || closed {
        cells.push(cell);
        records.push(Record { line: started, cells });
    }
    Ok(records)
}

/// A cell for a spreadsheet to open. One that starts like a formula is made text,
/// because a spreadsheet would run it, even after spaces some of them skip.
pub(crate) fn write_cell(out: &mut String, cell: &str) {
    let skipped = cell.trim_start_matches(|c: char| c == ' ' || (c.is_control() && c != '\t' && c != '\r'));
    let formula =
        (cell.starts_with(['\t', '\r']) || skipped.starts_with(['=', '+', '-', '@'])) && cell.parse::<f64>().is_err();
    let cell = if formula { format!("'{cell}") } else { cell.to_owned() };
    if cell.contains([',', '"', '\n', '\r']) {
        out.push('"');
        out.push_str(&cell.replace('"', "\"\""));
        out.push('"');
    } else {
        out.push_str(&cell);
    }
}

/// One CSV line, ending in CRLF, for a spreadsheet to open: a cell that starts
/// like a formula is made text with a leading `'`.
pub fn write_record<'a>(out: &mut String, cells: impl IntoIterator<Item = &'a str>) {
    for (i, cell) in cells.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_cell(out, cell);
    }
    out.push_str("\r\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cells(text: &str) -> Vec<Vec<String>> {
        parse(text).unwrap().into_iter().map(|r| r.cells).collect()
    }

    #[test]
    fn plain_quoted_and_empty_cells() {
        assert_eq!(
            cells("a,b\r\n1,\"x,\"\"y\"\"\"\n,\n"),
            [["a", "b"], ["1", "x,\"y\""], ["", ""]]
        );
    }

    #[test]
    fn a_quoted_line_break_stays_in_the_cell_and_counts_as_a_line() {
        let records = parse("a\n\"x\ny\"\nb").unwrap();
        assert_eq!(records[1].cells, ["x\ny"]);
        assert_eq!((records[1].line, records[2].line), (2, 4));
    }

    #[test]
    fn blank_lines_and_a_byte_order_mark_are_skipped() {
        assert_eq!(cells("\u{feff}a\n\n\nb"), [["a"], ["b"]]);
    }

    #[test]
    fn broken_quoting_is_refused() {
        assert!(parse("a,\"b").is_err());
        assert!(parse("a,b\"c").is_err());
        assert!(parse("a,\"b\"c").is_err());
    }

    #[test]
    fn a_formula_is_made_text_but_a_number_is_not() {
        let mut out = String::new();
        write_record(&mut out, ["=1+1", "-5", "a,b", "ok", "  @SUM(A1)", "\u{1}+1", "\tx"]);
        assert_eq!(out, "'=1+1,-5,\"a,b\",ok,'  @SUM(A1),'\u{1}+1,'\tx\r\n");
    }
}
