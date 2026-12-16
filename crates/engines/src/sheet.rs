//! Spreadsheets: CSV -> XLSX (`rust_xlsxwriter`, constant memory) and XLSX/XLS/ODS -> CSV,
//! one CSV per worksheet (`calamine`, cached values: formulas are not evaluated).

use crate::text::{self, DecodeReader};
use crate::{EngineError, Input, Options, Outcome, Output, Progress, io_code};
use calamine::{Data, Reader, SheetType};
use spindle_core::safety::{Caps, Declared, precheck};
use spindle_core::{ErrorCode, Format};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Excel's sheet limits.
pub const MAX_ROWS: u64 = 1_048_576;
pub const MAX_COLS: usize = 16_384;
const MAX_CELL_CHARS: usize = 32_767;
const OLE2: &[u8] = &[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

fn corrupt(detail: impl Into<String>) -> EngineError {
    EngineError::new(ErrorCode::CorruptFile, detail)
}

fn too_large(detail: impl Into<String>) -> EngineError {
    EngineError::new(ErrorCode::SafetyRefused, detail)
}

fn io_err(e: io::Error) -> EngineError {
    EngineError::new(io_code(&e), e.to_string())
}

// ---------- CSV -> XLSX ----------

/// Counts bytes read, for progress.
struct Counting<R> {
    inner: R,
    read: Arc<AtomicU64>,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

/// CSV -> XLSX. One worksheet, named `options.title` (the file's name; Excel does the same
/// when it opens a CSV), cells as text unless they are plain numbers that survive the trip.
pub fn csv_to_xlsx(
    mut input: Box<dyn Input>,
    options: &Options,
    output: Box<dyn Output>,
    progress: &mut dyn Progress,
) -> Result<Outcome, EngineError> {
    let total = input.seek(SeekFrom::End(0)).map_err(io_err)?.max(1);
    input.rewind().map_err(io_err)?;
    let mut head = Vec::with_capacity(text::SNIFF_LEN);
    (&mut input).take(text::SNIFF_LEN as u64).read_to_end(&mut head).map_err(io_err)?;
    input.rewind().map_err(io_err)?;
    let encoding = text::sniff(&head);
    let sample = text::decode_sample(&head, encoding);
    let complete = head.len() < text::SNIFF_LEN;
    let (delimiter, sep_line) = delimiter(&sample, complete);

    let read = Arc::new(AtomicU64::new(0));
    let source = DecodeReader::new(Counting { inner: BufReader::new(input), read: read.clone() }, encoding);
    let mut csv =
        csv::ReaderBuilder::new().delimiter(delimiter).has_headers(false).flexible(true).from_reader(source);

    let mut book = rust_xlsxwriter::Workbook::new();
    let sheet = book.add_worksheet_with_constant_memory().map_err(xlsx_err)?;
    sheet.set_name(sheet_name(options.get("title").and_then(|v| v.as_str()))).map_err(xlsx_err)?;

    let mut record = csv::StringRecord::new();
    let mut row: u64 = 0;
    let mut first = true;
    loop {
        match csv.read_record(&mut record) {
            Ok(true) => {}
            Ok(false) => break,
            Err(e) => {
                return Err(match e.kind() {
                    csv::ErrorKind::Io(io) => EngineError::new(io_code(io), e.to_string()),
                    _ => corrupt(e.to_string()),
                });
            }
        }
        if std::mem::take(&mut first) && sep_line {
            continue; // Excel's `sep=;` hint line
        }
        if row >= MAX_ROWS {
            return Err(too_large(format!("more than {MAX_ROWS} rows (Excel's limit)")));
        }
        if record.len() > MAX_COLS {
            return Err(too_large(format!("{} columns (Excel's limit is {MAX_COLS})", record.len())));
        }
        for (col, field) in record.iter().enumerate() {
            if field.is_empty() {
                continue;
            }
            let (r, c) = (row as u32, col as u16);
            match number(field) {
                Some(n) => sheet.write_number(r, c, n).map(drop),
                None if field.chars().count() > MAX_CELL_CHARS => {
                    return Err(too_large(format!(
                        "a cell on row {} is longer than {MAX_CELL_CHARS} characters (Excel's limit)",
                        row + 1
                    )));
                }
                // Text stays text: a cell starting with `=` is never a formula.
                None => sheet.write_string(r, c, field).map(drop),
            }
            .map_err(xlsx_err)?;
        }
        row += 1;
        if row.is_multiple_of(4096) {
            progress.percent(90.0 * read.load(Ordering::Relaxed) as f32 / total as f32);
        }
    }
    let mut output = output;
    book.save_to_writer(&mut output).map_err(xlsx_err)?;
    output.flush().map_err(io_err)?;
    progress.percent(100.0);
    Ok(Outcome { method: format!("rust_xlsxwriter ({} rows, {})", row, encoding.name()), gpu_failed: None })
}

fn xlsx_err(e: rust_xlsxwriter::XlsxError) -> EngineError {
    match e {
        rust_xlsxwriter::XlsxError::IoError(io) => io_err(io),
        other => EngineError::new(ErrorCode::IoError, other.to_string()),
    }
}

/// A cell that is a plain number Excel will show exactly as written: no leading `+` or
/// zeros (`007`, ZIP codes, phone numbers stay text), at most 15 significant digits (long
/// IDs stay text), no thousands separators or locale commas.
fn number(s: &str) -> Option<f64> {
    let b = s.as_bytes();
    let digits_from = |mut i: usize| {
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        (i, i - start)
    };
    let mut i = usize::from(b.first() == Some(&b'-'));
    let int_start = i;
    let (end, int_len) = digits_from(i);
    if int_len == 0 || (int_len > 1 && b[int_start] == b'0') {
        return None;
    }
    i = end;
    let mut significant = int_len;
    if b.get(i) == Some(&b'.') {
        let (end, frac) = digits_from(i + 1);
        if frac == 0 {
            return None;
        }
        significant += frac;
        i = end;
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(b.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let (end, exp) = digits_from(i);
        if exp == 0 {
            return None;
        }
        i = end;
    }
    if i != b.len() || significant > 15 {
        return None;
    }
    s.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// The delimiter from a decoded sample: the candidate that splits the most lines into the
/// same number of fields (`,` wins ties). Honours Excel's `sep=X` first line, which then
/// isn't data. `complete`: the sample is the whole file (else its last line may be cut).
fn delimiter(sample: &str, complete: bool) -> (u8, bool) {
    let first = sample.lines().next().unwrap_or("");
    if let Some(rest) = first.strip_prefix("sep=")
        && let [d] = rest.trim_end().as_bytes()
    {
        return (*d, true);
    }
    let mut lines: Vec<&str> = sample.lines().filter(|l| !l.is_empty()).take(51).collect();
    if !complete && lines.len() > 1 {
        lines.pop();
    }
    let count = |line: &str, d: u8| {
        let mut quoted = false;
        line.bytes()
            .filter(|&b| {
                if b == b'"' {
                    quoted = !quoted;
                }
                !quoted && b == d
            })
            .count()
    };
    let mut best = (b',', 0usize, 0usize);
    for d in *b",;\t|" {
        let counts: Vec<usize> = lines.iter().map(|l| count(l, d)).collect();
        let Some(&n) = counts.first() else { break };
        if n == 0 {
            continue;
        }
        let same = counts.iter().filter(|&&c| c == n).count();
        if (same, n) > (best.1, best.2) {
            best = (d, same, n);
        }
    }
    (best.0, false)
}

/// A valid Excel worksheet name from the file's name: no `[]:*?/\`, not blank, max 31
/// characters, not starting or ending with `'`.
fn sheet_name(title: Option<&str>) -> String {
    let cleaned: String = title
        .unwrap_or("")
        .chars()
        .map(|c| if "[]:*?/\\".contains(c) || c.is_control() { '_' } else { c })
        .take(31)
        .collect();
    let cleaned = cleaned.trim().trim_matches('\'').trim().to_owned();
    if cleaned.is_empty() || cleaned.eq_ignore_ascii_case("history") { "Sheet1".to_owned() } else { cleaned }
}

// ---------- XLSX / XLS / ODS -> CSV ----------

/// Where each sheet's CSV goes: called once per worksheet with its name and how many there
/// are (the caller names the files; engines never do).
pub type OpenSheet<'a> = dyn FnMut(&str, usize) -> io::Result<Box<dyn Write>> + 'a;

/// Every worksheet of the workbook to CSV: UTF-8 with BOM (Excel opens it right), CRLF,
/// cached values, dates as ISO 8601, cells kept where they were (leading empty rows and
/// columns stay). Chart and macro sheets have no cells and are skipped.
pub fn sheets_to_csv(
    mut input: Box<dyn Input>,
    format: Format,
    caps: &Caps,
    open: &mut OpenSheet<'_>,
    progress: &mut dyn Progress,
) -> Result<Outcome, EngineError> {
    let mut magic = [0u8; 8];
    let got = input.read(&mut magic).map_err(io_err)?;
    input.rewind().map_err(io_err)?;
    if format != Format::Xls && magic[..got] == *OLE2 {
        // An encrypted OOXML package (see `core::format`).
        return Err(EngineError::new(ErrorCode::PasswordRequired, "encrypted workbook"));
    }
    if matches!(format, Format::Xlsx | Format::Ods) {
        zip_precheck(&mut input, caps)?;
    }
    let input = BufReader::new(input);
    match format {
        Format::Xlsx => {
            let book = calamine::open_workbook_from_rs::<calamine::Xlsx<_>, _>(input).map_err(open_err)?;
            dump(book, open, progress)
        }
        Format::Xls => {
            let book = calamine::open_workbook_from_rs::<calamine::Xls<_>, _>(input).map_err(open_err)?;
            dump(book, open, progress)
        }
        Format::Ods => {
            let book = calamine::open_workbook_from_rs::<calamine::Ods<_>, _>(input).map_err(open_err)?;
            dump(book, open, progress)
        }
        other => {
            Err(EngineError::new(ErrorCode::UnsupportedFormat, format!("{} is not a workbook", other.ext())))
        }
    }
}

/// XLSX/ODS are ZIPs: the archive caps apply before anything is decompressed. Understated
/// headers are caught by the zip crate calamine reads through: it refuses to inflate past an
/// entry's declared size (corrupt_file; `tests/safety` bomb-understated.xlsx). calamine keeps
/// sheets in memory, so the worker's memory limit is the last line.
fn zip_precheck(input: &mut Box<dyn Input>, caps: &Caps) -> Result<(), EngineError> {
    let archive_bytes = input.seek(SeekFrom::End(0)).map_err(io_err)?;
    input.rewind().map_err(io_err)?;
    let mut zip = zip::ZipArchive::new(&mut *input).map_err(|e| corrupt(format!("zip: {e}")))?;
    let mut declared = Declared { entries: zip.len() as u64, total_uncompressed: 0, archive_bytes };
    for i in 0..zip.len() {
        let entry = zip.by_index_raw(i).map_err(|e| corrupt(format!("zip entry {i}: {e}")))?;
        declared.total_uncompressed = declared.total_uncompressed.saturating_add(entry.size());
    }
    drop(zip);
    input.rewind().map_err(io_err)?;
    precheck(&declared, caps).map_err(|e| EngineError::new(e.code(), e.to_string()))
}

fn open_err<E: std::error::Error + 'static>(e: E) -> EngineError {
    let any: &dyn std::any::Any = &e;
    let password = matches!(any.downcast_ref::<calamine::XlsError>(), Some(calamine::XlsError::Password))
        || matches!(any.downcast_ref::<calamine::OdsError>(), Some(calamine::OdsError::Password));
    if password {
        EngineError::new(ErrorCode::PasswordRequired, e.to_string())
    } else {
        corrupt(e.to_string())
    }
}

fn dump<RS, R>(
    mut book: R,
    open: &mut OpenSheet<'_>,
    progress: &mut dyn Progress,
) -> Result<Outcome, EngineError>
where
    RS: Read + Seek,
    R: Reader<RS>,
    R::Error: std::error::Error + 'static,
{
    let names: Vec<String> = book
        .sheets_metadata()
        .iter()
        .filter(|s| s.typ == SheetType::WorkSheet)
        .map(|s| s.name.clone())
        .collect();
    if names.is_empty() {
        return Err(EngineError::new(ErrorCode::UnsupportedFormat, "the workbook has no worksheets"));
    }
    let mut cells = 0u64;
    for (i, name) in names.iter().enumerate() {
        let range = book.worksheet_range(name).map_err(open_err)?;
        let out = open(name, names.len()).map_err(io_err)?;
        cells += write_csv(&range, out).map_err(io_err)?;
        progress.percent(100.0 * (i + 1) as f32 / names.len() as f32);
    }
    Ok(Outcome { method: format!("calamine ({} sheet(s), {cells} cells)", names.len()), gpu_failed: None })
}

/// One sheet as CSV; returns the number of non-empty cells.
fn write_csv(range: &calamine::Range<Data>, mut out: Box<dyn Write>) -> io::Result<u64> {
    out.write_all(b"\xEF\xBB\xBF")?;
    let mut w = csv::WriterBuilder::new().terminator(csv::Terminator::CRLF).flexible(true).from_writer(out);
    let Some((row0, col0)) = range.start() else {
        w.flush()?;
        return Ok(0); // empty sheet: an empty CSV
    };
    let (height, width) = range.get_size();
    let total_cols = col0 as usize + width;
    let blank = vec![""; total_cols];
    for _ in 0..row0 {
        w.write_record(&blank)?;
    }
    let mut cells = 0u64;
    let mut fields: Vec<String> = Vec::with_capacity(total_cols);
    for row in range.rows().take(height) {
        fields.clear();
        fields.resize(col0 as usize, String::new());
        for cell in row {
            let s = cell_text(cell);
            cells += u64::from(!s.is_empty());
            fields.push(s);
        }
        w.write_record(&fields)?;
    }
    w.flush()?;
    Ok(cells)
}

fn cell_text(cell: &Data) -> String {
    match cell {
        Data::Empty => String::new(),
        Data::String(s) | Data::DateTimeIso(s) | Data::DurationIso(s) => s.clone(),
        Data::Int(i) => i.to_string(),
        Data::Float(f) => float(*f),
        Data::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_owned(),
        Data::Error(e) => e.to_string(),
        Data::DateTime(dt) => {
            let v = dt.as_f64();
            if dt.is_duration() {
                let secs = (v * 86_400.0).round() as i64;
                let sign = if secs < 0 { "-" } else { "" };
                let s = secs.abs();
                return format!("{sign}{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60);
            }
            let (y, mo, d, h, mi, s, ms) = dt.to_ymd_hms_milli();
            let date = format!("{y:04}-{mo:02}-{d:02}");
            let time = if ms > 0 {
                format!("{h:02}:{mi:02}:{s:02}.{ms:03}")
            } else {
                format!("{h:02}:{mi:02}:{s:02}")
            };
            if v.fract() == 0.0 {
                date
            } else if v < 1.0 {
                time
            } else {
                format!("{date} {time}")
            }
        }
    }
}

/// A float as Excel shows it in General format: at most 15 significant digits, so
/// 0.1 + 0.2 is `0.3`, not `0.30000000000000004`.
fn float(f: f64) -> String {
    if !f.is_finite() {
        return f.to_string();
    }
    let rounded: f64 = format!("{f:.14e}").parse().unwrap_or(f);
    let s = rounded.to_string();
    if s == "-0" { "0".to_owned() } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn numbers_only_when_they_round_trip() {
        for (s, n) in [
            ("0", 0.0),
            ("42", 42.0),
            ("-3.25", -3.25),
            ("1e3", 1000.0),
            ("0.5", 0.5),
            ("123456789012345", 123456789012345.0),
        ] {
            assert_eq!(number(s), Some(n), "{s}");
        }
        for s in [
            "007",
            "+1",
            "1,5",
            "1 000",
            ".5",
            "5.",
            "1e",
            "1234567890123456",
            "12-34",
            "",
            "-",
            "NaN",
            "inf",
            "0x10",
            "1.0.0",
        ] {
            assert_eq!(number(s), None, "{s}");
        }
    }

    #[test]
    fn delimiter_sniffing() {
        assert_eq!(delimiter("a,b,c\n1,2,3\n", true), (b',', false));
        assert_eq!(delimiter("Name;Preis\nKäse;1,50\nBrot;2,20\n", true), (b';', false));
        assert_eq!(delimiter("a\tb\n1\t2\n", true), (b'\t', false));
        assert_eq!(delimiter("sep=;\na;b\n", true), (b';', true));
        // Commas inside quotes don't count.
        assert_eq!(delimiter("\"a,b,c\";d\n\"e,f\";g\n", true), (b';', false));
        // One column: default comma.
        assert_eq!(delimiter("alone\nhere\n", true), (b',', false));
    }

    #[test]
    fn sheet_names_follow_excel_rules() {
        assert_eq!(sheet_name(Some("Q1 [draft]: a/b")), "Q1 _draft__ a_b");
        assert_eq!(sheet_name(Some("")), "Sheet1");
        assert_eq!(sheet_name(None), "Sheet1");
        assert_eq!(sheet_name(Some("History")), "Sheet1");
        assert_eq!(sheet_name(Some(&"x".repeat(40))).len(), 31);
        assert_eq!(sheet_name(Some("हिंदी शीट")), "हिंदी शीट");
    }

    #[test]
    fn floats_like_excel_general() {
        assert_eq!(float(0.1 + 0.2), "0.3");
        assert_eq!(float(42.0), "42");
        assert_eq!(float(-0.0), "0");
        assert_eq!(float(1.5e-7), "0.00000015");
    }

    struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn csv_to_xlsx_bytes(csv: &[u8]) -> Vec<u8> {
        let out = Arc::new(std::sync::Mutex::new(Cursor::new(Vec::new())));
        struct Shared(Arc<std::sync::Mutex<Cursor<Vec<u8>>>>);
        impl Read for Shared {
            fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
                self.0.lock().unwrap().read(b)
            }
        }
        impl Write for Shared {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().write(b)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        impl Seek for Shared {
            fn seek(&mut self, p: SeekFrom) -> io::Result<u64> {
                self.0.lock().unwrap().seek(p)
            }
        }
        let mut opts = Options::new();
        opts.insert("title".into(), "Données".into());
        csv_to_xlsx(
            Box::new(Cursor::new(csv.to_vec())),
            &opts,
            Box::new(Shared(out.clone())),
            &mut |_p: f32| {},
        )
        .unwrap();
        out.lock().unwrap().get_ref().clone()
    }

    fn xlsx_to_csvs(xlsx: Vec<u8>) -> Vec<(String, usize, String)> {
        let mut got = Vec::new();
        type Sheets = Vec<(String, usize, Arc<std::sync::Mutex<Vec<u8>>>)>;
        let sheets: Arc<std::sync::Mutex<Sheets>> = Default::default();
        let s2 = sheets.clone();
        let mut open = move |name: &str, n: usize| -> io::Result<Box<dyn Write>> {
            let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
            s2.lock().unwrap().push((name.to_owned(), n, buf.clone()));
            Ok(Box::new(Buf(buf)))
        };
        sheets_to_csv(
            Box::new(Cursor::new(xlsx)),
            Format::Xlsx,
            &Caps::default(),
            &mut open,
            &mut |_p: f32| {},
        )
        .unwrap();
        for (name, n, buf) in sheets.lock().unwrap().iter() {
            got.push((name.clone(), *n, String::from_utf8(buf.lock().unwrap().clone()).unwrap()));
        }
        got
    }

    #[test]
    fn csv_round_trip_keeps_text_and_numbers() {
        let csv = "sep=;\nid;zip;amount;note\n1;00742;12.5;=SUM(A1)\n2;10115;-3;\"a;b\"\n".as_bytes();
        let back = xlsx_to_csvs(csv_to_xlsx_bytes(csv));
        assert_eq!(back.len(), 1);
        let (name, count, text) = &back[0];
        assert_eq!((name.as_str(), *count), ("Données", 1));
        assert_eq!(text, "\u{feff}id,zip,amount,note\r\n1,00742,12.5,=SUM(A1)\r\n2,10115,-3,a;b\r\n");
    }

    #[test]
    fn windows_1252_csv() {
        let back = xlsx_to_csvs(csv_to_xlsx_bytes(b"Name;Ort\r\nM\xFCller;K\xF6ln\r\n"));
        assert_eq!(back[0].2, "\u{feff}Name,Ort\r\nMüller,Köln\r\n");
    }

    #[test]
    fn encrypted_ooxml_needs_a_password() {
        let mut fake = OLE2.to_vec();
        fake.resize(4096, 0);
        let mut open = |_: &str, _: usize| -> io::Result<Box<dyn Write>> { unreachable!() };
        let e = sheets_to_csv(
            Box::new(Cursor::new(fake)),
            Format::Xlsx,
            &Caps::default(),
            &mut open,
            &mut |_p: f32| {},
        )
        .unwrap_err();
        assert_eq!(e.code, ErrorCode::PasswordRequired);
    }

    #[test]
    fn not_a_workbook_is_corrupt() {
        let mut open = |_: &str, _: usize| -> io::Result<Box<dyn Write>> { unreachable!() };
        let e = sheets_to_csv(
            Box::new(Cursor::new(b"PK\x03\x04junk".to_vec())),
            Format::Xlsx,
            &Caps::default(),
            &mut open,
            &mut |_p: f32| {},
        )
        .unwrap_err();
        assert_eq!(e.code, ErrorCode::CorruptFile);
    }
}
