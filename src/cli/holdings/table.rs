//! Rows of text from a broker's file, `.xlsx` or CSV.
//!
//! The file comes from outside: its size is limited, also of what is inside an `.xlsx`, and nothing
//! in it is run or followed. Formulas, links and macros are never looked at.

use super::{PasswordArgs, decrypt};
use crate::cli::error::bail_invalid;
use anyhow::{Context, Result};
use std::io::Read;
use std::path::Path;

/// The largest file that is read.
const MAX_FILE: usize = 10 * 1024 * 1024;
/// The most that all parts of an `.xlsx` together may unpack to, and that its cells may hold.
const MAX_UNPACKED: usize = 64 * 1024 * 1024;
const MAX_CELLS: usize = 1_000_000;
/// Wider than any broker's table. A cell further right is refused, so that it cannot ask for a huge row.
const MAX_COLUMNS: usize = 256;

/// One line of a table with its number in the file, counted from 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::cli) struct Row {
    pub number: usize,
    pub cells: Vec<String>,
}

impl Row {
    /// The trimmed text of a column, empty when the row is too short for it.
    pub fn cell(&self, column: usize) -> &str {
        self.cells.get(column).map_or("", |cell| cell.trim())
    }
}

/// The tables of the file at `path`: every sheet of an `.xlsx`, or the one table of a CSV file.
pub(super) fn read(path: &Path) -> Result<Vec<Vec<Row>>> {
    read_with_password(path, &PasswordArgs::default())
}

/// The tables of the file at `path`, decrypting password-protected `.xlsx` files in memory.
pub(super) fn read_with_password(path: &Path, password: &PasswordArgs) -> Result<Vec<Vec<Row>>> {
    read_with_secret_backend(path, password, &stockwise_venues::secrets::OsKeyring)
}

fn read_with_secret_backend(
    path: &Path,
    password: &PasswordArgs,
    backend: &dyn stockwise_venues::secrets::SecretBackend,
) -> Result<Vec<Vec<Row>>> {
    let shown = path.display().to_string();
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_FILE as u64 + 1).read_to_end(&mut bytes))
        .with_context(|| format!("cannot read `{shown}`"))?;
    if bytes.len() > MAX_FILE {
        bail_invalid!("`{shown}` is larger than {} MB", MAX_FILE / 1024 / 1024);
    }
    if decrypt::is_cfb(&bytes) {
        match decrypt::inspect_cfb(&bytes) {
            decrypt::CfbKind::Encrypted => {
                let secret = decrypt::resolve_password(
                    password.password_stdin,
                    password.password_keyring.as_deref(),
                    &shown,
                    backend,
                );
                let secret = match secret {
                    Ok(secret) => secret,
                    Err(why) => bail_invalid!("cannot open `{shown}`: {why}"),
                };
                let decrypted = match decrypt::decrypt_ooxml(&bytes, &secret) {
                    Ok(decrypted) => decrypted,
                    Err(why) => bail_invalid!("cannot open `{shown}`: {why}"),
                };
                return match parse(&decrypted) {
                    Ok(tables) => Ok(tables),
                    Err(why) => bail_invalid!("cannot use `{shown}`: {why}"),
                };
            }
            decrypt::CfbKind::LegacyOrOther => {
                bail_invalid!(
                    "cannot open `{shown}`: it is an old .xls file, not an .xlsx; \
                     open it in a spreadsheet program and save it as .xlsx or CSV"
                );
            }
            decrypt::CfbKind::Corrupt(msg) => {
                bail_invalid!("cannot open `{shown}`: {msg}; download it again");
            }
        }
    }
    match parse(&bytes) {
        Ok(tables) => Ok(tables),
        Err(why) => bail_invalid!("cannot use `{shown}`: {why}"),
    }
}

pub(super) fn parse(bytes: &[u8]) -> Result<Vec<Vec<Row>>, String> {
    if bytes.starts_with(b"PK\x03\x04") {
        return workbook(bytes, MAX_UNPACKED);
    }
    if bytes.starts_with(&[0xd0, 0xcf, 0x11, 0xe0]) {
        return Err(
            "it has a password or is an old .xls file; open it in a spreadsheet program (Groww's password is \
             your PAN in capitals) and save it as .xlsx without a password, or as CSV"
                .into(),
        );
    }
    if bytes.starts_with(b"%PDF") {
        return Err("it is a PDF; download the .xlsx or CSV file".into());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "it is neither .xlsx nor CSV text")?;
    csv(text.trim_start_matches('\u{feff}')).map(|rows| vec![rows])
}

const TOO_LARGE: &str = "it holds too large a table for a broker's file";
const DAMAGED: &str = "the file is damaged; download it again";

/// RFC 4180: a field in quotes may hold commas, line breaks and doubled quotes. Quotes anywhere else are
/// refused: `"10"0` must not become 100.
pub(super) fn csv(text: &str) -> Result<Vec<Row>, String> {
    #[derive(PartialEq)]
    enum Field {
        Plain,
        Quoted,
        /// After the quote that ends it.
        Closed,
    }
    let (mut rows, mut cells, mut cell) = (Vec::new(), Vec::new(), String::new());
    let (mut line, mut start, mut field, mut left) = (1, 1, Field::Plain, MAX_CELLS);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if field == Field::Quoted => {
                if chars.next_if_eq(&'"').is_some() {
                    cell.push('"');
                } else {
                    field = Field::Closed;
                }
            }
            c if field == Field::Quoted => {
                line += usize::from(c == '\n');
                cell.push(c);
            }
            ',' | '\n' => {
                spend(&mut left, 1)?;
                cells.push(std::mem::take(&mut cell));
                field = Field::Plain;
                if c == '\n' {
                    rows.push(Row {
                        number: start,
                        cells: std::mem::take(&mut cells),
                    });
                    line += 1;
                    start = line;
                }
            }
            '\r' if chars.peek() == Some(&'\n') => {}
            _ if field == Field::Closed => {
                return Err(format!("row {start} has text right after a closing quote"));
            }
            '"' if cell.is_empty() => field = Field::Quoted,
            '"' => {
                return Err(format!(
                    "row {start} has a quote inside a field without quotes"
                ));
            }
            c => cell.push(c),
        }
    }
    if field == Field::Quoted {
        return Err(format!("a quote that opens in row {start} is never closed"));
    }
    if !cells.is_empty() || !cell.is_empty() || field == Field::Closed {
        spend(&mut left, 1)?;
        cells.push(cell);
        rows.push(Row {
            number: start,
            cells,
        });
    }
    Ok(rows)
}

/// One file inside the zip archive.
struct Part<'a> {
    name: &'a str,
    deflated: bool,
    crc: u32,
    packed: &'a [u8],
}

fn u16_at(bytes: &[u8], at: usize) -> Option<usize> {
    let two = bytes.get(at..at.checked_add(2)?)?.try_into().ok()?;
    Some(u16::from_le_bytes(two).into())
}

fn u32_at(bytes: &[u8], at: usize) -> Option<usize> {
    let four = bytes.get(at..at.checked_add(4)?)?.try_into().ok()?;
    usize::try_from(u32::from_le_bytes(four)).ok()
}

/// What the archive lists at its end. `None` when it is cut off or damaged.
fn parts(zip: &[u8]) -> Option<Vec<Part<'_>>> {
    // The end record has 22 bytes and an optional comment.
    let last = zip.len().checked_sub(22)?;
    let end = (last.saturating_sub(0xffff)..=last)
        .rev()
        .find(|&at| zip[at..].starts_with(b"PK\x05\x06"))?;
    let mut at = u32_at(zip, end + 16)?;
    let mut parts = Vec::new();
    for _ in 0..u16_at(zip, end + 10)? {
        let entry = zip.get(at..)?;
        if !entry.starts_with(b"PK\x01\x02") {
            return None;
        }
        let name = entry.get(46..46 + u16_at(entry, 28)?)?;
        let local = zip.get(u32_at(entry, 42)?..)?;
        if !local.starts_with(b"PK\x03\x04") {
            return None;
        }
        let body = local.get(30 + u16_at(local, 26)? + u16_at(local, 28)?..)?;
        parts.push(Part {
            name: std::str::from_utf8(name).ok()?,
            deflated: match u16_at(entry, 10)? {
                0 => false,
                8 => true,
                _ => return None,
            },
            crc: u32::try_from(u32_at(entry, 16)?).ok()?,
            packed: body.get(..u32_at(entry, 20)?)?,
        });
        at += 46 + name.len() + u16_at(entry, 30)? + u16_at(entry, 32)?;
    }
    Some(parts)
}

/// The text of `part`, taken from what is `left` of the budget.
fn unpack(part: &Part<'_>, left: &mut usize) -> Result<String, String> {
    let mut out = Vec::new();
    // One byte past the budget tells "exactly at it" from "over it".
    let limit = *left as u64 + 1;
    let read = if part.deflated {
        flate2::read::DeflateDecoder::new(part.packed)
            .take(limit)
            .read_to_end(&mut out)
    } else {
        part.packed.take(limit).read_to_end(&mut out)
    };
    read.map_err(|_| DAMAGED)?;
    spend(left, out.len())?;
    let mut crc = flate2::Crc::new();
    crc.update(&out);
    if crc.sum() != part.crc {
        return Err(DAMAGED.into());
    }
    String::from_utf8(out).map_err(|_| DAMAGED.into())
}

/// Take `amount` from what is `left` of a limit.
fn spend(left: &mut usize, amount: usize) -> Result<(), String> {
    *left = left.checked_sub(amount).ok_or(TOO_LARGE)?;
    Ok(())
}

/// Every worksheet, in the order of their file names.
fn workbook(zip: &[u8], mut left: usize) -> Result<Vec<Vec<Row>>, String> {
    let parts = parts(zip).ok_or(DAMAGED)?;
    let mut shared = Vec::new();
    if let Some(part) = parts.iter().find(|p| p.name == "xl/sharedStrings.xml") {
        let xml = unpack(part, &mut left)?;
        let mut rest = xml.as_str();
        while let Some((_, item, after)) = element(rest, "si")? {
            shared.push(texts(item)?);
            rest = after;
        }
    }
    let mut sheets: Vec<&Part<'_>> = parts
        .iter()
        .filter(|p| p.name.starts_with("xl/worksheets/") && p.name.ends_with(".xml"))
        .collect();
    if sheets.is_empty() {
        return Err("it is no spreadsheet".into());
    }
    sheets.sort_by_key(|p| (p.name.len(), p.name));
    let mut cells = MAX_CELLS;
    sheets
        .into_iter()
        .map(|part| {
            let xml = unpack(part, &mut left)?;
            sheet_rows(&xml, &shared, &mut left, &mut cells)
        })
        .collect()
}

fn sheet_rows(
    xml: &str,
    shared: &[String],
    left: &mut usize,
    cells_left: &mut usize,
) -> Result<Vec<Row>, String> {
    let (mut rows, mut rest, mut number) = (Vec::new(), xml, 0);
    while let Some((tag, mut body, after)) = element(rest, "row")? {
        rest = after;
        number = attribute(tag, "r")
            .and_then(|r| r.parse().ok())
            .unwrap_or(number + 1);
        let mut cells: Vec<String> = Vec::new();
        while let Some((tag, content, after)) = element(body, "c")? {
            body = after;
            // A cell without a reference follows the one before it.
            let column = attribute(tag, "r").map_or(Some(cells.len()), column_index);
            let Some(column) = column.filter(|c| *c < MAX_COLUMNS) else {
                return Err(format!(
                    "row {number} has a cell in a column that is too far right"
                ));
            };
            let value = match attribute(tag, "t") {
                Some("inlineStr") => texts(content)?,
                kind => {
                    let value = element(content, "v")?.map_or("", |(_, value, _)| value);
                    if kind == Some("s") {
                        let index: usize = value.trim().parse().map_err(|_| DAMAGED)?;
                        shared.get(index).ok_or(DAMAGED)?.clone()
                    } else {
                        unescape(value)
                    }
                }
            };
            spend(left, value.len())?;
            if column >= cells.len() {
                spend(cells_left, column + 1 - cells.len())?;
                cells.resize(column + 1, String::new());
            }
            cells[column] = value;
        }
        rows.push(Row { number, cells });
    }
    Ok(rows)
}

/// The next `<name ...>...</name>` in `xml`: its attributes, its content and what follows it.
fn element<'a>(xml: &'a str, name: &str) -> Result<Option<(&'a str, &'a str, &'a str)>, String> {
    let (open, close) = (format!("<{name}"), format!("</{name}>"));
    let mut rest = xml;
    while let Some(at) = rest.find(&open) {
        rest = &rest[at + open.len()..];
        // `<row>` is not `<rowBreaks>`.
        if !rest.starts_with(|c: char| c == '>' || c == '/' || c.is_ascii_whitespace()) {
            continue;
        }
        let (tag, after) = rest.split_once('>').ok_or(DAMAGED)?;
        return Ok(Some(match tag.strip_suffix('/') {
            Some(tag) => (tag, "", after),
            None => {
                let (body, after) = after.split_once(&close).ok_or(DAMAGED)?;
                (tag, body, after)
            }
        }));
    }
    Ok(None)
}

fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    tag.split_ascii_whitespace().find_map(|pair| {
        let value = pair.strip_prefix(name)?.strip_prefix("=\"")?;
        value.strip_suffix('"')
    })
}

/// All `<t>` in `xml`: formatted text is split across several.
fn texts(xml: &str) -> Result<String, String> {
    let (mut out, mut rest) = (String::new(), xml);
    while let Some((_, text, after)) = element(rest, "t")? {
        out += &unescape(text);
        rest = after;
    }
    Ok(out)
}

/// `B12` is column 1.
fn column_index(reference: &str) -> Option<usize> {
    let letters = reference.bytes().take_while(u8::is_ascii_uppercase);
    let mut n: usize = 0;
    for letter in letters {
        n = n
            .checked_mul(26)?
            .checked_add(usize::from(letter - b'A') + 1)?;
    }
    n.checked_sub(1)
}

/// The five named entities and numbered ones. Anything else stays as it is.
fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('&') {
        out += before;
        // Looked for nearby only, so that a text full of `&` is not read over and over.
        let end = after.bytes().take(10).position(|b| b == b';');
        let known = end.and_then(|end| {
            let (name, after) = (&after[..end], &after[end + 1..]);
            let c = match name {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                _ => {
                    let code = name.strip_prefix('#')?;
                    let code = match code.strip_prefix('x') {
                        Some(hex) => u32::from_str_radix(hex, 16),
                        None => code.parse(),
                    };
                    char::from_u32(code.ok()?)?
                }
            };
            Some((c, after))
        });
        let (c, after) = known.unwrap_or(('&', after));
        out.push(c);
        rest = after;
    }
    out + rest
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::io::Write;

    /// A zip archive of deflated files.
    fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let (mut out, mut directory) = (Vec::new(), Vec::new());
        for (name, body) in files {
            let mut packer =
                flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
            packer.write_all(body).unwrap();
            let packed = packer.finish().unwrap();
            let mut crc = flate2::Crc::new();
            crc.update(body);
            let offset = out.len() as u32;
            let mut about = vec![20, 0, 0, 0, 8, 0, 0, 0, 0, 0];
            about.extend(crc.sum().to_le_bytes());
            about.extend((packed.len() as u32).to_le_bytes());
            about.extend((body.len() as u32).to_le_bytes());
            about.extend((name.len() as u16).to_le_bytes());
            about.extend([0, 0]);
            out.extend(b"PK\x03\x04");
            out.extend(&about);
            out.extend(name.as_bytes());
            out.extend(packed);
            directory.extend(b"PK\x01\x02\x14\0");
            directory.extend(&about);
            directory.extend([0; 10]);
            directory.extend(offset.to_le_bytes());
            directory.extend(name.as_bytes());
        }
        let (at, count) = (out.len() as u32, (files.len() as u16).to_le_bytes());
        out.extend(&directory);
        out.extend(b"PK\x05\x06\0\0\0\0");
        out.extend(count);
        out.extend(count);
        out.extend((directory.len() as u32).to_le_bytes());
        out.extend(at.to_le_bytes());
        out.extend([0, 0]);
        out
    }

    /// An `.xlsx` with one sheet, its text in the shared list as spreadsheet programs write it.
    /// Cells that are numbers are stored as numbers, and empty ones are left out.
    pub fn xlsx(rows: &[&[&str]]) -> Vec<u8> {
        let (mut shared, mut sheet) = (String::new(), String::new());
        let mut count = 0;
        for (r, row) in rows.iter().enumerate() {
            sheet += &format!("<row r=\"{}\">", r + 1);
            for (c, cell) in row.iter().enumerate().filter(|(_, cell)| !cell.is_empty()) {
                let at = format!("{}{}", char::from(b'A' + c as u8), r + 1);
                if cell.parse::<rust_decimal::Decimal>().is_ok() {
                    sheet += &format!("<c r=\"{at}\"><v>{cell}</v></c>");
                } else {
                    sheet += &format!("<c r=\"{at}\" t=\"s\"><v>{count}</v></c>");
                    shared += &format!("<si><t>{}</t></si>", cell.replace('&', "&amp;"));
                    count += 1;
                }
            }
            sheet += "</row>";
        }
        zip(&[
            (
                "xl/sharedStrings.xml",
                format!("<sst>{shared}</sst>").as_bytes(),
            ),
            (
                "xl/worksheets/sheet1.xml",
                format!("<worksheet><sheetData>{sheet}</sheetData></worksheet>").as_bytes(),
            ),
        ])
    }

    fn sheet(xml: &str) -> Result<Vec<Vec<Row>>, String> {
        parse(&zip(&[("xl/worksheets/sheet1.xml", xml.as_bytes())]))
    }

    fn cells(rows: &[Row]) -> Vec<(usize, Vec<&str>)> {
        rows.iter()
            .map(|row| (row.number, row.cells.iter().map(String::as_str).collect()))
            .collect()
    }

    #[test]
    fn csv_keeps_quoted_commas_and_the_line_numbers() {
        let text = "\u{feff}Name,\"2,41,004.00\"\r\n\r\n\"two\nlines\",\"say \"\"hi\"\"\"\nlast,";
        let tables = parse(text.as_bytes()).unwrap();
        assert_eq!(
            cells(&tables[0]),
            [
                (1, vec!["Name", "2,41,004.00"]),
                (2, vec![""]),
                (3, vec!["two\nlines", "say \"hi\""]),
                (5, vec!["last", ""]),
            ]
        );
        let err = parse(b"a,b\n\"open,c\nd").unwrap_err();
        assert!(err.contains("row 2"), "{err}");
    }

    #[test]
    fn a_quote_that_does_not_enclose_a_whole_field_is_refused() {
        // Joined, the first one would be 100 shares.
        for line in [
            "\"10\"0,x",
            "\"10\"\"0\" ,x",
            "1\"0,x",
            "\"10\"\rx",
            " \"10\",x",
        ] {
            let err = parse(format!("a,b\n{line}\n").as_bytes()).unwrap_err();
            assert!(
                err.contains("row 2") && !err.contains("10"),
                "{line}: {err}"
            );
        }
        let whole = parse(b"\"1\",\"2\"\r\n\"3\"\n\"\",\"4\"").unwrap();
        assert_eq!(
            cells(&whole[0]),
            [(1, vec!["1", "2"]), (2, vec!["3"]), (3, vec!["", "4"])]
        );
    }

    #[test]
    fn every_cell_of_a_csv_file_counts_towards_the_limit() {
        for (text, fits) in [
            ("\n".repeat(MAX_CELLS), true),
            ("\n".repeat(MAX_CELLS + 1), false),
            (",".repeat(MAX_CELLS - 1), true),
            (",".repeat(MAX_CELLS), false),
        ] {
            assert_eq!(csv(&text).is_ok(), fits, "{:?}", &text[..1]);
        }
    }

    #[test]
    fn a_workbook_gives_text_numbers_and_gaps_with_the_row_numbers() {
        let shared = "<sst><si><t>A &amp; B</t></si><si/><si><r><t>Rich</t></r><r><t xml:space=\"preserve\"> text</t></r></si></sst>";
        let xml = "<worksheet><rowBreaks/><sheetData><row r=\"2\"><c r=\"A2\" t=\"s\"><v>0</v></c><c r=\"C2\" s=\"1\"><f>1+1</f><v>2.5</v></c></row>\
                   <row r=\"3\"/><row r=\"7\" spans=\"1:3\"><c t=\"s\"><v>2</v></c><c><v>7</v></c><c r=\"D7\" t=\"inlineStr\"><is><t>&#8377;&lt;5</t></is></c><c r=\"E7\" s=\"3\"/></row></sheetData></worksheet>";
        let tables = parse(&zip(&[
            ("xl/worksheets/sheet1.xml", xml.as_bytes()),
            ("xl/sharedStrings.xml", shared.as_bytes()),
            ("xl/externalLinks/externalLink1.xml", b"<never read>"),
        ]))
        .unwrap();
        assert_eq!(
            cells(&tables[0]),
            [
                (2, vec!["A & B", "", "2.5"]),
                (3, vec![]),
                (7, vec!["Rich text", "7", "", "₹<5", ""]),
            ]
        );
        assert_eq!(
            cells(&parse(&xlsx(&[&["Name", "", "5"], &["R&D"]])).unwrap()[0]),
            [(1, vec!["Name", "", "5"]), (2, vec!["R&D"])]
        );
    }

    #[test]
    fn a_workbook_cannot_ask_for_more_than_the_limits() {
        // A megabyte of zeros packs into about a thousand bytes.
        let bomb = zip(&[("xl/worksheets/sheet1.xml", &vec![b'0'; 1 << 20])]);
        let err = workbook(&bomb, 1 << 19).unwrap_err();
        assert!(err.contains("too large"), "{err}");

        let far = "<row r=\"1\"><c r=\"ZZZZZZZZZZZZZZZZZZZZ1\"><v>1</v></c></row>";
        assert!(sheet(far).unwrap_err().contains("column"));

        // One long shared text that many cells repeat.
        let shared = format!("<si><t>{}</t></si>", "x".repeat(1000));
        let row = format!(
            "<row>{}</row>",
            "<c t=\"s\"><v>0</v></c>".repeat(MAX_COLUMNS)
        );
        let repeated = zip(&[
            ("xl/sharedStrings.xml", shared.as_bytes()),
            ("xl/worksheets/sheet1.xml", row.as_bytes()),
        ]);
        assert!(workbook(&repeated, 1 << 20).is_ok());
        let err = workbook(&repeated, 100_000).unwrap_err();
        assert!(err.contains("too large"), "{err}");
    }

    #[test]
    fn a_damaged_file_is_refused_and_never_read_in_part() {
        let whole = xlsx(&[&["Name", "5"], &["Other", "6"]]);
        assert!(parse(&whole).is_ok());
        // Cut anywhere, or with one byte changed inside the packed data.
        for end in 4..whole.len() {
            assert!(parse(&whole[..end]).is_err(), "cut at {end}");
        }
        let mut changed = whole.clone();
        changed[60] ^= 0x55;
        assert!(parse(&changed).is_err());
        assert!(sheet("<row r=\"1\"><c r=\"A1\"><v>1</v></c>").is_err());
        assert!(sheet("<row r=\"1\"><c t=\"s\"><v>4</v></c></row>").is_err());
        assert!(parse(&zip(&[("other.xml", b"x")])).is_err());
    }

    #[test]
    fn other_kinds_of_file_say_what_to_download() {
        for (bytes, want) in [
            (&b"%PDF-1.7"[..], "PDF"),
            (&[0xd0, 0xcf, 0x11, 0xe0, 0xa1][..], "password"),
            (&[0xff, 0xfe, 0x41][..], "neither"),
        ] {
            let err = parse(bytes).unwrap_err();
            assert!(err.contains(want), "{err}");
        }
    }

    #[test]
    fn read_with_secret_backend_decrypts_xlsx_and_classifies_cfb_errors() {
        use stockwise_venues::secrets::{MemoryKeyring, SecretBackend};

        let dir = std::env::temp_dir().join(format!(
            "stockwise-enc-table-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let plain = xlsx(&[&["Symbol", "Qty"], &["INFY", "10"]]);
        let enc = decrypt::tests::build_agile_for_test(
            &plain,
            "ABCDE1234F",
            decrypt::tests::TestHash::Sha512,
        );
        let enc_path = dir.join("enc.xlsx");
        std::fs::write(&enc_path, &enc).unwrap();

        let kr = MemoryKeyring::new();
        kr.set(&decrypt::keyring_account("groww"), "ABCDE1234F")
            .unwrap();
        let args = PasswordArgs {
            password_stdin: false,
            password_keyring: Some("groww".into()),
        };
        let tables = read_with_secret_backend(&enc_path, &args, &kr).unwrap();
        assert_eq!(
            cells(&tables[0]),
            [(1, vec!["Symbol", "Qty"]), (2, vec!["INFY", "10"])]
        );

        let wrong_kr = MemoryKeyring::new();
        wrong_kr
            .set(&decrypt::keyring_account("groww"), "WRONGBAD99")
            .unwrap();
        let err = read_with_secret_backend(&enc_path, &args, &wrong_kr).unwrap_err();
        let json: serde_json::Value =
            serde_json::from_str(&crate::cli::error::json_error(&err)).unwrap();
        assert_eq!(json["error"]["code"], "invalid_input");
        assert!(
            json["error"]["message"]
                .as_str()
                .unwrap()
                .contains("wrong password")
        );
        assert!(!err.to_string().contains("WRONGBAD99"));

        let xls_path = dir.join("legacy.xls");
        std::fs::write(
            &xls_path,
            decrypt::tests::build_cfb(&[("Workbook", b"old")]),
        )
        .unwrap();
        let err = read_with_secret_backend(&xls_path, &PasswordArgs::default(), &kr).unwrap_err();
        assert!(err.to_string().contains("old .xls"), "{err}");
        assert!(!err.to_string().contains("without a password"), "{err}");

        let bad_path = dir.join("bad.xlsx");
        let mut bad = vec![0u8; 512];
        bad[..8].copy_from_slice(&decrypt::CFB_SIGNATURE);
        bad[30..32].copy_from_slice(&9u16.to_le_bytes());
        bad[32..34].copy_from_slice(&6u16.to_le_bytes());
        bad[44..48].copy_from_slice(&u32::MAX.to_le_bytes());
        std::fs::write(&bad_path, &bad).unwrap();
        let err = read_with_secret_backend(&bad_path, &PasswordArgs::default(), &kr).unwrap_err();
        assert!(err.to_string().contains("damaged"), "{err}");
        assert!(!err.to_string().contains("without a password"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
