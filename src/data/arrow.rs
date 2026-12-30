//! Reading Arrow IPC messages, the flatbuffer header and the body beside it, into the columns of a
//! frame. Only the column types a time series database answers with. Every read is checked: the
//! bytes come from another server.

use std::collections::HashMap;

use crate::frame::{Field, Values};

const BROKEN: &str = "The data source sent broken Arrow data";

fn take<const N: usize>(bytes: &[u8], at: usize) -> Result<[u8; N], String> {
    let found = at.checked_add(N).and_then(|end| bytes.get(at..end));
    found.and_then(|b| b.try_into().ok()).ok_or_else(|| BROKEN.to_owned())
}

/// A flatbuffer table.
#[derive(Clone, Copy)]
struct Table<'a> {
    buffer: &'a [u8],
    at: usize,
}

impl<'a> Table<'a> {
    fn follow(buffer: &'a [u8], at: usize) -> Result<usize, String> {
        let to = u32::from_le_bytes(take(buffer, at)?) as usize;
        at.checked_add(to).ok_or_else(|| BROKEN.into())
    }

    fn root(buffer: &'a [u8]) -> Result<Self, String> {
        let at = Self::follow(buffer, 0)?;
        Ok(Self { buffer, at })
    }

    /// Where the field is, if the table has it.
    fn slot(&self, index: usize) -> Result<Option<usize>, String> {
        let back = i32::from_le_bytes(take(self.buffer, self.at)?);
        let vtable = usize::try_from(self.at as i64 - i64::from(back)).map_err(|_| BROKEN)?;
        let size = usize::from(u16::from_le_bytes(take(self.buffer, vtable)?));
        let entry = 4 + 2 * index;
        if entry + 2 > size {
            return Ok(None);
        }
        let offset = usize::from(u16::from_le_bytes(take(self.buffer, vtable + entry)?));
        Ok((offset != 0).then(|| self.at + offset))
    }

    fn scalar<const N: usize>(&self, index: usize) -> Result<Option<[u8; N]>, String> {
        self.slot(index)?.map(|at| take(self.buffer, at)).transpose()
    }

    fn byte(&self, index: usize) -> Result<u8, String> {
        Ok(self.scalar::<1>(index)?.map_or(0, |b| b[0]))
    }

    fn short(&self, index: usize, default: i16) -> Result<i16, String> {
        Ok(self.scalar(index)?.map_or(default, i16::from_le_bytes))
    }

    fn int(&self, index: usize) -> Result<i32, String> {
        Ok(self.scalar(index)?.map_or(0, i32::from_le_bytes))
    }

    fn long(&self, index: usize) -> Result<i64, String> {
        Ok(self.scalar(index)?.map_or(0, i64::from_le_bytes))
    }

    fn table(&self, index: usize) -> Result<Option<Table<'a>>, String> {
        let Some(at) = self.slot(index)? else {
            return Ok(None);
        };
        let at = Self::follow(self.buffer, at)?;
        Ok(Some(Table {
            buffer: self.buffer,
            at,
        }))
    }

    /// Where the elements of a vector start, and how many there are.
    fn vector(&self, index: usize) -> Result<(usize, usize), String> {
        let Some(at) = self.slot(index)? else {
            return Ok((0, 0));
        };
        let at = Self::follow(self.buffer, at)?;
        let length = u32::from_le_bytes(take(self.buffer, at)?) as usize;
        if length > self.buffer.len() {
            return Err(BROKEN.into());
        }
        Ok((at + 4, length))
    }

    fn string(&self, index: usize) -> Result<String, String> {
        let (at, length) = self.vector(index)?;
        let bytes = self.buffer.get(at..at + length).ok_or(BROKEN)?;
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Null,
    Int {
        bits: i32,
        signed: bool,
    },
    Float {
        bytes: usize,
    },
    Text {
        wide: bool,
    },
    Bool,
    /// Ticks per millisecond, or milliseconds per tick when negative.
    Time {
        bytes: usize,
        unit: i64,
    },
}

struct Column {
    name: String,
    kind: Kind,
    /// The dictionary and the type of its indices.
    dictionary: Option<(i64, Kind)>,
}

fn int_kind(table: Option<Table>) -> Result<Kind, String> {
    match table {
        Some(table) => Ok(Kind::Int {
            bits: table.int(0)?,
            signed: table.byte(1)? != 0,
        }),
        None => Ok(Kind::Int { bits: 32, signed: true }),
    }
}

fn columns(schema: Table) -> Result<Vec<Column>, String> {
    let (start, count) = schema.vector(1)?;
    (0..count)
        .map(|i| {
            let at = Table::follow(schema.buffer, start + 4 * i)?;
            let field = Table {
                buffer: schema.buffer,
                at,
            };
            let name = field.string(0)?;
            let of = field.table(3)?;
            let unit = |default: i16| of.map_or(Ok(default), |t| t.short(0, default));
            let kind = match field.byte(2)? {
                1 => Kind::Null,
                2 => int_kind(of)?,
                3 if unit(0)? == 1 => Kind::Float { bytes: 4 },
                3 if unit(0)? == 2 => Kind::Float { bytes: 8 },
                5 => Kind::Text { wide: false },
                20 => Kind::Text { wide: true },
                6 => Kind::Bool,
                // Date: days, or milliseconds.
                8 if unit(1)? == 0 => Kind::Time {
                    bytes: 4,
                    unit: -86_400_000,
                },
                8 => Kind::Time { bytes: 8, unit: 1 },
                10 => Kind::Time {
                    bytes: 8,
                    unit: match unit(0)? {
                        0 => -1000,
                        1 => 1,
                        2 => 1000,
                        _ => 1_000_000,
                    },
                },
                _ => return Err(format!("Column '{name}' has a type that is not read yet")),
            };
            let dictionary = match field.table(4)? {
                Some(encoding) => Some((encoding.long(0)?, int_kind(encoding.table(1)?)?)),
                None => None,
            };
            Ok(Column { name, kind, dictionary })
        })
        .collect()
}

enum Cells {
    Number(Vec<Option<f64>>),
    Text(Vec<Option<String>>),
    Bool(Vec<Option<bool>>),
    Time(Vec<Option<i64>>),
}

impl Cells {
    fn of(kind: Kind) -> Self {
        match kind {
            Kind::Int { .. } | Kind::Float { .. } => Self::Number(Vec::new()),
            Kind::Null | Kind::Text { .. } => Self::Text(Vec::new()),
            Kind::Bool => Self::Bool(Vec::new()),
            Kind::Time { .. } => Self::Time(Vec::new()),
        }
    }
}

/// The buffers of one record batch, handed out in the order of the columns.
struct Batch<'a> {
    header: &'a [u8],
    body: &'a [u8],
    at: usize,
    left: usize,
}

impl<'a> Batch<'a> {
    fn buffer(&mut self) -> Result<&'a [u8], String> {
        self.left = self.left.checked_sub(1).ok_or(BROKEN)?;
        let offset = i64::from_le_bytes(take(self.header, self.at)?);
        let length = i64::from_le_bytes(take(self.header, self.at + 8)?);
        self.at += 16;
        let offset = usize::try_from(offset).map_err(|_| BROKEN)?;
        let end = usize::try_from(length).ok().and_then(|l| offset.checked_add(l));
        end.and_then(|end| self.body.get(offset..end))
            .ok_or_else(|| BROKEN.into())
    }
}

fn bit(map: &[u8], i: usize) -> bool {
    map.get(i / 8).is_some_and(|byte| byte >> (i % 8) & 1 == 1)
}

fn integer(data: &[u8], i: usize, bits: i32, signed: bool) -> Result<i128, String> {
    Ok(match (bits, signed) {
        (8, true) => i8::from_le_bytes(take(data, i)?).into(),
        (8, false) => u8::from_le_bytes(take(data, i)?).into(),
        (16, true) => i16::from_le_bytes(take(data, i * 2)?).into(),
        (16, false) => u16::from_le_bytes(take(data, i * 2)?).into(),
        (32, true) => i32::from_le_bytes(take(data, i * 4)?).into(),
        (32, false) => u32::from_le_bytes(take(data, i * 4)?).into(),
        (64, true) => i64::from_le_bytes(take(data, i * 8)?).into(),
        (64, false) => u64::from_le_bytes(take(data, i * 8)?).into(),
        _ => return Err(BROKEN.into()),
    })
}

/// Appends `rows` values of one column.
fn read(batch: &mut Batch, kind: Kind, rows: usize, into: &mut Cells) -> Result<(), String> {
    if matches!(kind, Kind::Null) {
        if let Cells::Text(cells) = into {
            cells.resize(cells.len() + rows, None);
        }
        return Ok(());
    }
    let valid = batch.buffer()?;
    // Without a map every value is there.
    let present = |i: usize| valid.is_empty() || bit(valid, i);
    match (kind, into) {
        (Kind::Int { bits, signed }, Cells::Number(cells)) => {
            let data = batch.buffer()?;
            for i in 0..rows {
                let value = present(i).then(|| integer(data, i, bits, signed)).transpose()?;
                cells.push(value.map(|v| v as f64));
            }
        }
        (Kind::Float { bytes }, Cells::Number(cells)) => {
            let data = batch.buffer()?;
            for i in 0..rows {
                cells.push(match (present(i), bytes) {
                    (false, _) => None,
                    (true, 4) => Some(f32::from_le_bytes(take(data, i * 4)?).into()),
                    (true, _) => Some(f64::from_le_bytes(take(data, i * 8)?)),
                });
            }
        }
        (Kind::Time { bytes, unit }, Cells::Time(cells)) => {
            let data = batch.buffer()?;
            for i in 0..rows {
                let value = present(i)
                    .then(|| integer(data, i, bytes as i32 * 8, true))
                    .transpose()?;
                cells.push(value.map(|v| {
                    let v = v as i64;
                    if unit < 0 {
                        v.saturating_mul(-unit)
                    } else {
                        v.div_euclid(unit)
                    }
                }));
            }
        }
        (Kind::Bool, Cells::Bool(cells)) => {
            let data = batch.buffer()?;
            cells.extend((0..rows).map(|i| present(i).then(|| bit(data, i))));
        }
        (Kind::Text { wide }, Cells::Text(cells)) => {
            let offsets = batch.buffer()?;
            let data = batch.buffer()?;
            let bits = if wide { 64 } else { 32 };
            for i in 0..rows {
                if !present(i) {
                    cells.push(None);
                    continue;
                }
                let from = usize::try_from(integer(offsets, i, bits, true)?).map_err(|_| BROKEN)?;
                let to = usize::try_from(integer(offsets, i + 1, bits, true)?).map_err(|_| BROKEN)?;
                let text = data.get(from..to).ok_or(BROKEN)?;
                cells.push(Some(String::from_utf8_lossy(text).into_owned()));
            }
        }
        _ => return Err(BROKEN.into()),
    }
    Ok(())
}

/// A stream of messages: a schema, then dictionaries and record batches.
#[derive(Default)]
pub(super) struct Reader {
    columns: Vec<Column>,
    cells: Vec<Cells>,
    dictionaries: HashMap<i64, Vec<Option<String>>>,
    rows: usize,
}

impl Reader {
    /// Takes one message. `most` bounds the rows kept, more are refused.
    pub fn message(&mut self, header: &[u8], body: &[u8], most: usize) -> Result<(), String> {
        let message = Table::root(header)?;
        let Some(content) = message.table(2)? else {
            return Ok(());
        };
        match message.byte(1)? {
            1 => {
                self.columns = columns(content)?;
                self.cells = self.columns.iter().map(|c| Cells::of(c.kind)).collect();
            }
            2 => self.dictionary(content, body, most)?,
            3 => self.batch(content, body, most)?,
            _ => {}
        }
        Ok(())
    }

    fn start<'a>(batch: Table<'a>, body: &'a [u8], most: usize) -> Result<(usize, Batch<'a>), String> {
        if batch.slot(3)?.is_some() {
            return Err("The data source compressed its Arrow data".into());
        }
        let rows = usize::try_from(batch.long(0)?).map_err(|_| BROKEN)?;
        if rows > most {
            return Err(format!("The answer has more than {most} rows"));
        }
        let (at, left) = batch.vector(2)?;
        Ok((
            rows,
            Batch {
                header: batch.buffer,
                body,
                at,
                left,
            },
        ))
    }

    fn dictionary(&mut self, content: Table, body: &[u8], most: usize) -> Result<(), String> {
        let id = content.long(0)?;
        let data = content.table(1)?.ok_or(BROKEN)?;
        let (rows, mut batch) = Self::start(data, body, most)?;
        let mut cells = Cells::Text(Vec::new());
        let wide = self
            .columns
            .iter()
            .find(|c| c.dictionary.is_some_and(|d| d.0 == id))
            .map(|c| match c.kind {
                Kind::Text { wide } => Ok(wide),
                _ => Err(format!("Column '{}' has a dictionary that is not of text", c.name)),
            })
            .ok_or(BROKEN)??;
        read(&mut batch, Kind::Text { wide }, rows, &mut cells)?;
        let Cells::Text(words) = cells else {
            return Err(BROKEN.into());
        };
        // A delta adds to the words already sent.
        if content.byte(2)? != 0 {
            self.dictionaries.entry(id).or_default().extend(words);
        } else {
            self.dictionaries.insert(id, words);
        }
        Ok(())
    }

    fn batch(&mut self, content: Table, body: &[u8], most: usize) -> Result<(), String> {
        let (rows, mut batch) = Self::start(content, body, most.saturating_sub(self.rows))?;
        self.rows += rows;
        for (column, cells) in self.columns.iter().zip(&mut self.cells) {
            let Some((id, index)) = column.dictionary else {
                read(&mut batch, column.kind, rows, cells)?;
                continue;
            };
            let mut indices = Cells::Number(Vec::new());
            read(&mut batch, index, rows, &mut indices)?;
            let (Cells::Number(indices), Cells::Text(cells)) = (indices, cells) else {
                return Err(BROKEN.into());
            };
            let words = self.dictionaries.get(&id).ok_or(BROKEN)?;
            for index in indices {
                cells.push(match index {
                    Some(index) => words.get(index as usize).ok_or(BROKEN)?.clone(),
                    None => None,
                });
            }
        }
        Ok(())
    }

    /// Reads a whole stream or file held in memory: each message is its length, its header and a
    /// body of the length the header names.
    pub fn read_all(mut self, bytes: &[u8], most: usize) -> Result<Vec<Field>, String> {
        // The file format is the stream behind eight bytes of magic, with a footer after its end.
        let mut at = if bytes.starts_with(b"ARROW1") { 8 } else { 0 };
        while at < bytes.len() {
            let mut length = u32::from_le_bytes(take(bytes, at)?);
            at += 4;
            if length == u32::MAX {
                length = u32::from_le_bytes(take(bytes, at)?);
                at += 4;
            }
            if length == 0 {
                break;
            }
            let end = at.checked_add(length as usize).ok_or(BROKEN)?;
            let header = bytes.get(at..end).ok_or(BROKEN)?;
            let body = usize::try_from(Table::root(header)?.long(3)?).map_err(|_| BROKEN)?;
            at = end.checked_add(body).ok_or(BROKEN)?;
            self.message(header, bytes.get(end..at).ok_or(BROKEN)?, most)?;
        }
        Ok(self.finish())
    }

    pub fn finish(self) -> Vec<Field> {
        let cells = self.cells.into_iter().map(|cells| match cells {
            Cells::Number(v) => Values::Number(v),
            Cells::Text(v) => Values::Text(v),
            Cells::Bool(v) => Values::Bool(v),
            Cells::Time(v) => Values::Time(v),
        });
        let names = self.columns.into_iter().map(|column| column.name);
        names
            .zip(cells)
            .map(|(name, values)| Field::new(name, values))
            .collect()
    }
}

/// Messages built by hand, also for the FlightSQL test.
#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Appends a table whose fields are `(index, bytes)`, offsets still zero. Returns where the
    /// table starts and where each field is.
    fn table(out: &mut Vec<u8>, fields: &[(usize, &[u8])]) -> (usize, Vec<usize>) {
        let slots = fields.iter().map(|f| f.0 + 1).max().unwrap_or(0);
        let vtable = out.len();
        let size: usize = 4 + fields.iter().map(|f| f.1.len()).sum::<usize>();
        let mut offsets = vec![0u16; slots];
        let mut next = 4;
        for (index, bytes) in fields {
            offsets[*index] = next as u16;
            next += bytes.len();
        }
        out.extend(((4 + 2 * slots) as u16).to_le_bytes());
        out.extend((size as u16).to_le_bytes());
        offsets.iter().for_each(|o| out.extend(o.to_le_bytes()));
        let at = out.len();
        out.extend(((at - vtable) as i32).to_le_bytes());
        let places = fields
            .iter()
            .map(|(_, bytes)| {
                let place = out.len();
                out.extend_from_slice(bytes);
                place
            })
            .collect();
        (at, places)
    }

    /// Makes the offset at `from` point to `to`.
    fn point(out: &mut [u8], from: usize, to: usize) {
        out[from..from + 4].copy_from_slice(&((to - from) as u32).to_le_bytes());
    }

    fn message(kind: u8, body: i64) -> (Vec<u8>, usize) {
        let mut out = vec![0; 4];
        let (at, places) = table(&mut out, &[(1, &[kind]), (2, &[0; 4]), (3, &body.to_le_bytes())]);
        point(&mut out, 0, at);
        (out, places[1])
    }

    /// One column `n` of 64 bit integers.
    pub(in super::super) fn schema() -> Vec<u8> {
        let (mut out, header) = message(1, 0);
        let (schema, places) = table(&mut out, &[(1, &[0; 4])]);
        point(&mut out, header, schema);
        let vector = out.len();
        out.extend(1u32.to_le_bytes());
        out.extend([0; 4]);
        point(&mut out, places[0], vector);
        let (field, parts) = table(&mut out, &[(0, &[0; 4]), (2, &[2]), (3, &[0; 4])]);
        point(&mut out, vector + 4, field);
        let name = out.len();
        out.extend(1u32.to_le_bytes());
        out.push(b'n');
        point(&mut out, parts[0], name);
        let (int, _) = table(&mut out, &[(0, &64i32.to_le_bytes()), (1, &[1])]);
        point(&mut out, parts[2], int);
        out
    }

    /// The values 7 and null.
    pub(in super::super) fn batch() -> (Vec<u8>, Vec<u8>) {
        let (mut out, header) = message(3, 24);
        let (batch, places) = table(&mut out, &[(0, &2i64.to_le_bytes()), (2, &[0; 4])]);
        point(&mut out, header, batch);
        let buffers = out.len();
        out.extend(2u32.to_le_bytes());
        for number in [0i64, 1, 8, 16] {
            out.extend(number.to_le_bytes());
        }
        point(&mut out, places[1], buffers);
        let mut body = vec![0b01, 0, 0, 0, 0, 0, 0, 0];
        body.extend(7i64.to_le_bytes());
        body.extend(0i64.to_le_bytes());
        (out, body)
    }

    #[test]
    fn a_stream_in_memory_is_read() {
        let (header, body) = batch();
        let mut bytes = Vec::new();
        for (header, body) in [(schema(), Vec::new()), (header, body)] {
            bytes.extend(u32::MAX.to_le_bytes());
            bytes.extend((header.len() as u32).to_le_bytes());
            bytes.extend(header);
            bytes.extend(body);
        }
        bytes.extend([0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0]);
        let fields = Reader::default().read_all(&bytes, 10).unwrap();
        assert!(matches!(&fields[0].values, Values::Number(v) if *v == [Some(7.0), None]));
        for cut in 1..bytes.len() - 8 {
            // Must not panic.
            let _ = Reader::default().read_all(&bytes[..cut], 10);
        }
    }

    #[test]
    fn a_batch_is_read_and_broken_bytes_are_refused() {
        let mut reader = Reader::default();
        reader.message(&schema(), &[], 10).unwrap();
        let (header, body) = batch();
        assert!(reader.message(&header, &body[..4], 10).is_err());
        let mut reader = Reader::default();
        reader.message(&schema(), &[], 10).unwrap();
        assert!(reader.message(&header, &body, 1).is_err());
        reader.message(&header, &body, 10).unwrap();
        let fields = reader.finish();
        assert_eq!(fields[0].name, "n");
        assert!(matches!(&fields[0].values, Values::Number(v) if *v == [Some(7.0), None]));
        for cut in 0..header.len() {
            let mut reader = Reader::default();
            reader.message(&schema(), &[], 10).unwrap();
            // Must not panic.
            let _ = reader.message(&header[..cut], &body, 10);
        }
    }
}
