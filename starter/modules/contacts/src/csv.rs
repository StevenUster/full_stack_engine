//! Just enough CSV for the export and the import: fields are quoted when
//! they hold the delimiter, a quote or a line break, and quotes inside are
//! doubled.

/// One line, without the line break.
pub fn write_row(fields: &[&str], delimiter: char) -> String {
    fields
        .iter()
        .map(|field| {
            if field.contains([delimiter, '"', '\n', '\r']) {
                format!("\"{}\"", field.replace('"', "\"\""))
            } else {
                (*field).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(&delimiter.to_string())
}

/// The fields of one line written by [`write_row`] (or a spreadsheet).
pub fn read_row(line: &str, delimiter: char) -> Vec<String> {
    let mut fields = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                field.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            c if c == delimiter && !quoted => fields.push(std::mem::take(&mut field)),
            c => field.push(c),
        }
    }
    fields.push(field);
    fields
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_round_trip() {
        let fields = ["Ada", "a@b.c", "Lovelace; Babbage \"Engines\""];
        let line = write_row(&fields, ';');
        assert_eq!(line, "Ada;a@b.c;\"Lovelace; Babbage \"\"Engines\"\"\"");
        assert_eq!(read_row(&line, ';'), fields);
        assert_eq!(read_row("a,,c", ','), ["a", "", "c"]);
    }
}
