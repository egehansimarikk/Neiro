//! A read-only reader of SQLite database files, for the browsers' cookie stores: whole tables,
//! with the changes still in the write-ahead log. No SQL, no indexes, and nothing is written.
//! (Linking SQLite's C library would be a lot for reading two tables.)
//!
//! The format: <https://www.sqlite.org/fileformat2.html>. A damaged or half-written file gives
//! `None`, never a panic.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs,
    io::{self, Read as _},
    path::{Path, PathBuf},
};

const MAGIC: &[u8] = b"SQLite format 3\0";
/// Both byte orders of the log's checksums.
const WAL_MAGIC: u32 = 0x377f_0682;
const WAL_HEADER: usize = 32;
const FRAME_HEADER: usize = 24;
/// A cookie database is a few megabytes.
const MAX_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    /// Also the floating point numbers, which no column read here holds.
    Null,
    Integer(i64),
    Text(String),
    Blob(Vec<u8>),
}

pub struct Table {
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
}

impl Table {
    pub fn rows(&self) -> impl Iterator<Item = Row<'_>> {
        self.rows.iter().map(|values| Row {
            columns: &self.columns,
            values,
        })
    }
}

/// One row; a column that is missing or of another type reads as empty.
#[derive(Clone, Copy)]
pub struct Row<'a> {
    columns: &'a [String],
    values: &'a [Value],
}

impl<'a> Row<'a> {
    fn get(self, column: &str) -> Option<&'a Value> {
        let index = self.columns.iter().position(|c| c == column)?;
        // Columns added to the table later are not in older rows.
        self.values.get(index)
    }

    pub fn text(self, column: &str) -> &'a str {
        match self.get(column) {
            Some(Value::Text(text)) => text,
            _ => "",
        }
    }

    pub fn blob(self, column: &str) -> &'a [u8] {
        match self.get(column) {
            Some(Value::Blob(bytes)) => bytes,
            _ => &[],
        }
    }

    pub fn integer(self, column: &str) -> i64 {
        match self.get(column) {
            Some(Value::Integer(number)) => *number,
            _ => 0,
        }
    }
}

/// `<database>-wal`.
pub fn log_path(database: &Path) -> PathBuf {
    let mut path = OsString::from(database);
    path.push("-wal");
    path.into()
}

fn read(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_BYTES)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn be16(bytes: &[u8], at: usize) -> Option<usize> {
    let two = bytes.get(at..at.checked_add(2)?)?;
    Some(usize::from(u16::from_be_bytes(two.try_into().ok()?)))
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    let four = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(four.try_into().ok()?))
}

/// SQLite's variable-length integer: the value and how many bytes it took.
fn varint(bytes: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0;
    for (i, &byte) in bytes.iter().take(9).enumerate() {
        if i == 8 {
            return Some(((value << 8) | u64::from(byte), 9));
        }
        value = (value << 7) | u64::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

/// The values of one row.
fn record(payload: &[u8]) -> Option<Vec<Value>> {
    let (header, mut at) = varint(payload)?;
    let header = usize::try_from(header).ok()?;
    let mut body = header;
    let mut values = Vec::new();
    while at < header {
        let (kind, used) = varint(payload.get(at..)?)?;
        at += used;
        let length = match kind {
            0 | 8 | 9 => 0,
            1..=4 => kind,
            5 => 6,
            6 | 7 => 8,
            10 | 11 => return None,
            _ => (kind - 12) / 2,
        };
        let end = body.checked_add(usize::try_from(length).ok()?)?;
        let bytes = payload.get(body..end)?;
        body = end;
        values.push(match kind {
            0 | 7 => Value::Null,
            8 => Value::Integer(0),
            9 => Value::Integer(1),
            1..=6 => {
                let sign = if bytes.first()? & 0x80 == 0 { 0 } else { -1 };
                Value::Integer(bytes.iter().fold(sign, |n, &b| (n << 8) | i64::from(b)))
            }
            _ if kind % 2 == 0 => Value::Blob(bytes.to_vec()),
            _ => Value::Text(String::from_utf8_lossy(bytes).into_owned()),
        });
    }
    Some(values)
}

/// The column names in a `CREATE TABLE` statement.
fn columns(sql: &str) -> Option<Vec<String>> {
    let body = sql.get(sql.find('(')? + 1..sql.rfind(')')?)?;
    let mut depth = 0_i32;
    let parts = body.split(|c| {
        depth += match c {
            '(' => 1,
            ')' => -1,
            _ => 0,
        };
        c == ',' && depth == 0
    });
    Some(
        parts
            .filter_map(|part| {
                part.trim()
                    .split(|c: char| c.is_whitespace() || c == '(')
                    .next()
            })
            .filter(|word| {
                // These begin a constraint of the whole table, not a column.
                !["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"]
                    .iter()
                    .any(|keyword| word.eq_ignore_ascii_case(keyword))
            })
            .map(|word| word.trim_matches(['"', '`', '\'', '[', ']']).to_owned())
            .collect(),
    )
}

pub struct Database {
    file: Vec<u8>,
    log: Vec<u8>,
    /// Page number → where its newest committed copy is in the log.
    logged: HashMap<u32, usize>,
    page_size: usize,
    /// The page size less what is reserved at the end of each page.
    usable: usize,
}

impl Database {
    /// `None` for a file that is not a UTF-8 SQLite database.
    pub fn open(path: &Path) -> io::Result<Option<Self>> {
        // The log first: if it is folded into the database meanwhile, the database is newer.
        let log = match read(&log_path(path)) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
            other => other?,
        };
        Ok(Self::new(read(path)?, log))
    }

    fn new(file: Vec<u8>, log: Vec<u8>) -> Option<Self> {
        if !file.starts_with(MAGIC) || be32(&file, 56)? != 1 {
            return None;
        }
        let page_size = match be16(&file, 16)? {
            1 => 65_536,
            size => size,
        };
        let usable = page_size.checked_sub(usize::from(*file.get(20)?))?;
        if !page_size.is_power_of_two() || usable < 480 {
            return None;
        }
        let mut database = Self {
            file,
            log,
            logged: HashMap::new(),
            page_size,
            usable,
        };
        database.logged = database.committed().unwrap_or_default();
        Some(database)
    }

    /// The pages of the log's finished transactions.
    fn committed(&self) -> Option<HashMap<u32, usize>> {
        let log = &self.log;
        if be32(log, 0)? & !1 != WAL_MAGIC || usize::try_from(be32(log, 8)?).ok()? != self.page_size
        {
            return None;
        }
        let salts = log.get(16..24)?;
        let mut committed = HashMap::new();
        let mut open = Vec::new();
        let mut at = WAL_HEADER;
        while let Some(frame) = log.get(at..at + FRAME_HEADER + self.page_size) {
            // Left over from before the log was last restarted.
            if frame.get(8..16)? != salts {
                break;
            }
            open.push((be32(frame, 0)?, at + FRAME_HEADER));
            // The size of the database after a commit; zero inside a transaction.
            if be32(frame, 4)? != 0 {
                committed.extend(open.drain(..));
            }
            at += FRAME_HEADER + self.page_size;
        }
        Some(committed)
    }

    /// Page `number`, counted from 1.
    fn page(&self, number: u32) -> Option<&[u8]> {
        if let Some(&at) = self.logged.get(&number) {
            return self.log.get(at..at + self.page_size);
        }
        let index = usize::try_from(number.checked_sub(1)?).ok()?;
        let at = index.checked_mul(self.page_size)?;
        self.file.get(at..at.checked_add(self.page_size)?)
    }

    /// The whole record of the leaf cell at `at`, with what overflowed onto other pages.
    fn payload(&self, page: &[u8], at: usize) -> Option<Vec<u8>> {
        let (size, first) = varint(page.get(at..)?)?;
        let (_rowid, second) = varint(page.get(at + first..)?)?;
        let start = at + first + second;
        let size = usize::try_from(size)
            .ok()
            .filter(|&size| size as u64 <= MAX_BYTES)?;
        let most = self.usable - 35;
        let local = if size <= most {
            size
        } else {
            let least = (self.usable - 12) * 32 / 255 - 23;
            let fitting = least + (size - least) % (self.usable - 4);
            if fitting <= most { fitting } else { least }
        };
        let mut payload = page.get(start..start + local)?.to_vec();
        if local < size {
            let mut next = be32(page, start + local)?;
            while payload.len() < size {
                let overflow = self.page(next)?;
                next = be32(overflow, 0)?;
                let take = (size - payload.len()).min(self.usable - 4);
                payload.extend_from_slice(overflow.get(4..4 + take)?);
            }
        }
        Some(payload)
    }

    /// Every record of the table whose B-tree starts at page `root`.
    fn records(&self, root: u32) -> Option<Vec<Vec<Value>>> {
        let mut records = Vec::new();
        let mut pending = vec![root];
        let mut seen = HashSet::new();
        while let Some(number) = pending.pop() {
            // A page twice means the file is damaged (or changed while it was read).
            if !seen.insert(number) {
                return None;
            }
            let page = self.page(number)?;
            // The first page begins with the database's header.
            let start = if number == 1 { 100 } else { 0 };
            let (header, interior) = match page.get(start)? {
                0x05 => (12, true),
                0x0d => (8, false),
                _ => return None,
            };
            if interior {
                pending.push(be32(page, start + 8)?);
            }
            for cell in 0..be16(page, start + 3)? {
                let at = be16(page, start + header + 2 * cell)?;
                if interior {
                    pending.push(be32(page, at)?);
                } else {
                    records.push(record(&self.payload(page, at)?)?);
                }
            }
        }
        Some(records)
    }

    /// A whole table; `None` if there is none of that name or it cannot be read.
    pub fn table(&self, name: &str) -> Option<Table> {
        // `sqlite_schema`: type, name, tbl_name, rootpage, sql.
        let schema = self.records(1)?;
        let entry = schema.iter().find(|row| {
            matches!(row.as_slice(), [Value::Text(kind), Value::Text(found), ..]
                if kind == "table" && found == name)
        })?;
        let (Some(Value::Integer(root)), Some(Value::Text(sql))) = (entry.get(3), entry.get(4))
        else {
            return None;
        };
        Some(Table {
            columns: columns(sql)?,
            rows: self.records(u32::try_from(*root).ok()?)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Made with Python's `sqlite3`: 512-byte pages, 60 rows (so the table has interior pages),
    /// one value that overflows, then changes that are only in the log.
    const DATABASE: &[u8] = include_bytes!("testdata/firefox.sqlite");
    const LOG: &[u8] = include_bytes!("testdata/firefox.sqlite-wal");

    fn values(database: &Database) -> HashMap<String, String> {
        let table = database.table("moz_cookies").unwrap();
        table
            .rows()
            .map(|row| {
                let key = format!("{} {}", row.text("host"), row.text("name"));
                (key, row.text("value").to_owned())
            })
            .collect()
    }

    #[test]
    fn reads_a_table_with_what_is_only_in_the_log() {
        let before = values(&Database::new(DATABASE.to_vec(), Vec::new()).unwrap());
        assert_eq!(before[".youtube.com SID"], "old-sid");
        assert!(!before.contains_key(".youtube.com ADDED"));

        let after = values(&Database::new(DATABASE.to_vec(), LOG.to_vec()).unwrap());
        assert_eq!(after[".youtube.com SID"], "new-sid");
        assert_eq!(after[".youtube.com ADDED"], "later");
        assert_eq!(after[".youtube.com LONG"], "x".repeat(2000));
        assert_eq!(after[".other.example filler59"], "v59");
        assert_eq!(after.len(), before.len() + 1);
    }

    #[test]
    fn a_damaged_file_is_no_table_and_no_panic() {
        assert!(Database::new(b"not a database".to_vec(), Vec::new()).is_none());
        for length in (100..DATABASE.len()).step_by(97) {
            if let Some(database) = Database::new(DATABASE[..length].to_vec(), Vec::new()) {
                let _ = database.table("moz_cookies");
            }
        }
        for at in (100..DATABASE.len()).step_by(31) {
            let mut damaged = DATABASE.to_vec();
            damaged[at] ^= 0xff;
            if let Some(database) = Database::new(damaged, LOG.to_vec()) {
                let _ = database.table("moz_cookies");
            }
        }
    }

    #[test]
    fn reads_column_names_and_not_constraints() {
        let sql = "CREATE TABLE t(id INTEGER PRIMARY KEY, \"host\" TEXT DEFAULT '', \
                   n INTEGER, CONSTRAINT c UNIQUE (host, n), UNIQUE(n))";
        assert_eq!(columns(sql).unwrap(), ["id", "host", "n"]);
    }
}
