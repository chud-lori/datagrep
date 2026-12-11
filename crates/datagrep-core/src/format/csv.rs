use std::borrow::Cow;
use std::io::{self, Write};

use super::{Row, RowSink, Summary};

#[derive(Debug)]
pub struct CsvSink<W: Write> {
    out: W,
    delim: u8,
}

impl<W: Write> CsvSink<W> {
    pub fn csv(out: W) -> Self {
        Self { out, delim: b',' }
    }

    pub fn tsv(out: W) -> Self {
        Self { out, delim: b'\t' }
    }
}

impl<W: Write + Send> RowSink for CsvSink<W> {
    fn start(&mut self, columns: &[String]) -> io::Result<()> {
        for (i, col) in columns.iter().enumerate() {
            write_csv_field(&mut self.out, self.delim, col, i == 0)?;
        }
        if !columns.is_empty() {
            self.out.write_all(b"\r\n")?;
        }
        Ok(())
    }

    fn write_rows(&mut self, rows: &[Row]) -> io::Result<()> {
        for row in rows {
            for (i, cell) in row.iter().enumerate() {
                let text = cell.display_text();
                write_csv_field(
                    &mut self.out,
                    self.delim,
                    text.as_deref().unwrap_or(""),
                    i == 0,
                )?;
            }
            self.out.write_all(b"\r\n")?;
        }
        self.out.flush()
    }

    fn finish(&mut self, _summary: &Summary) -> io::Result<()> {
        self.out.flush()
    }
}

// A spreadsheet runs a cell starting with one of these as a formula; plain numbers are left alone.
fn defuse_formula(field: &str) -> Cow<'_, str> {
    let trigger = field.starts_with(['=', '+', '-', '@', '\t', '\r']);
    if trigger && field.parse::<f64>().is_err() {
        Cow::Owned(format!("'{field}"))
    } else {
        Cow::Borrowed(field)
    }
}

fn write_csv_field<W: Write>(out: &mut W, delim: u8, field: &str, first: bool) -> io::Result<()> {
    if !first {
        out.write_all(&[delim])?;
    }
    let field = defuse_formula(field);
    let field = field.as_ref();
    let delim_char = delim as char;
    let needs_quoting =
        field.contains(delim_char) || field.contains('"') || field.contains(['\n', '\r']);
    if needs_quoting {
        out.write_all(b"\"")?;
        out.write_all(field.replace('"', "\"\"").as_bytes())?;
        out.write_all(b"\"")?;
    } else {
        out.write_all(field.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::CellText;

    fn render(rows: &[Vec<&str>]) -> String {
        let mut out = Vec::new();
        {
            let mut sink = CsvSink::csv(&mut out);
            sink.start(&["a".to_string(), "b".to_string()]).unwrap();
            let owned: Vec<Row> = rows
                .iter()
                .map(|r| r.iter().map(|s| CellText::Text(s.to_string())).collect())
                .collect();
            sink.write_rows(&owned).unwrap();
            sink.finish(&Summary {
                rows_shown: owned.len() as u64,
                note: None,
                affected: None,
            })
            .unwrap();
        }
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn plain_fields_are_unquoted() {
        assert_eq!(render(&[vec!["x", "y"]]), "a,b\r\nx,y\r\n");
    }

    #[test]
    fn fields_with_commas_or_quotes_are_quoted_and_escaped() {
        let out = render(&[vec!["a,b", "she said \"hi\""]]);
        assert_eq!(out, "a,b\r\n\"a,b\",\"she said \"\"hi\"\"\"\r\n");
    }

    #[test]
    fn formula_cells_are_prefixed_so_spreadsheets_show_them_as_text() {
        let out = render(&[
            vec!["=HYPERLINK(\"x\")", "+1+cmd"],
            vec!["-2+3", "@SUM(A1)"],
        ]);
        assert_eq!(
            out,
            "a,b\r\n\"'=HYPERLINK(\"\"x\"\")\",'+1+cmd\r\n'-2+3,'@SUM(A1)\r\n"
        );
        assert_eq!(render(&[vec!["\tx", "\rx"]]), "a,b\r\n'\tx,\"'\rx\"\r\n");
    }

    #[test]
    fn numbers_and_ordinary_text_are_not_prefixed() {
        assert_eq!(render(&[vec!["-5", "+1.5e3"]]), "a,b\r\n-5,+1.5e3\r\n");
        assert_eq!(render(&[vec!["a=b", "x-y"]]), "a,b\r\na=b,x-y\r\n");
    }

    #[test]
    fn null_and_absent_both_render_as_empty_field() {
        let mut out = Vec::new();
        let mut sink = CsvSink::csv(&mut out);
        sink.start(&["a".to_string()]).unwrap();
        sink.write_rows(&[vec![CellText::Null], vec![CellText::Absent]])
            .unwrap();
        sink.finish(&Summary {
            rows_shown: 2,
            note: None,
            affected: None,
        })
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "a\r\n\r\n\r\n");
    }

    #[test]
    fn tsv_uses_tab_delimiter() {
        let mut out = Vec::new();
        let mut sink = CsvSink::tsv(&mut out);
        sink.start(&["a".to_string(), "b".to_string()]).unwrap();
        sink.write_rows(&[vec![CellText::Text("1".into()), CellText::Text("2".into())]])
            .unwrap();
        sink.finish(&Summary {
            rows_shown: 1,
            note: None,
            affected: None,
        })
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "a\tb\r\n1\t2\r\n");
    }
}
