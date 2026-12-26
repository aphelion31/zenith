//! SQL expressions: the results of other queries as tables of a throwaway in-memory SQLite.
//!
//! The statement is read only as a subquery of a single statement, so it cannot attach files,
//! change settings or write. Time and memory are capped.

use std::time::{Duration, Instant};

use futures_util::TryStreamExt as _;
use sqlx::{
    Column as _, ConnectOptions as _, Row as _, SqliteConnection, TypeInfo as _, ValueRef as _,
    sqlite::{SqliteConnectOptions, SqliteRow},
};

use crate::frame::{Field, Frame, Values};

const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_ROWS: usize = 10_000;
const MAX_INPUT_CELLS: usize = 200_000;
const MAX_TEXT_BYTES: usize = 16 << 20;

#[derive(Clone)]
enum Cell {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
}

fn cell(values: &Values, row: usize) -> Cell {
    match values {
        Values::Time(v) => v[row].map_or(Cell::Null, Cell::Integer),
        Values::Number(v) => v[row].map_or(Cell::Null, Cell::Real),
        Values::Text(v) => v[row].clone().map_or(Cell::Null, Cell::Text),
        Values::Bool(v) => v[row].map_or(Cell::Null, |b| Cell::Integer(i64::from(b))),
        Values::Json(v) | Values::Nested(v) => Cell::Text(v[row].to_string()),
    }
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// All frames of one query as one long table: their columns by name, labels as columns.
fn table(frames: &[Frame]) -> (Vec<String>, Vec<String>, Vec<Vec<Cell>>) {
    let mut columns: Vec<String> = Vec::new();
    let mut times: Vec<String> = Vec::new();
    let add = |columns: &mut Vec<String>, name: &str| {
        // SQLite does not tell names apart by case.
        columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case(name))
            .unwrap_or_else(|| {
                columns.push(name.to_owned());
                columns.len() - 1
            })
    };
    let mut rows = Vec::new();
    let mut cells = 0;
    for frame in frames {
        let height = frame.fields.first().map_or(0, |f| f.values.len());
        let mut fixed = Vec::new();
        let mut moving = Vec::new();
        for field in &frame.fields {
            let name = field.name.to_ascii_lowercase();
            let at = add(&mut columns, &name);
            if matches!(field.values, Values::Time(_)) {
                times.push(name);
            }
            moving.push((at, &field.values));
            for (label, value) in &field.labels {
                fixed.push((add(&mut columns, label), Cell::Text(value.clone())));
            }
        }
        cells += height * (moving.len() + fixed.len());
        if cells > MAX_INPUT_CELLS {
            break;
        }
        for row in 0..height {
            let mut out = vec![Cell::Null; columns.len()];
            for (at, value) in &fixed {
                out[*at] = value.clone();
            }
            for (at, values) in &moving {
                out[*at] = cell(values, row);
            }
            rows.push(out);
        }
    }
    (columns, times, rows)
}

async fn load(
    conn: &mut SqliteConnection,
    name: &str,
    columns: &[String],
    rows: Vec<Vec<Cell>>,
) -> Result<(), sqlx::Error> {
    let names: Vec<String> = columns.iter().map(|c| quoted(c)).collect();
    let create = format!("CREATE TABLE {} ({})", quoted(name), names.join(", "));
    sqlx::query(&create).execute(&mut *conn).await?;
    let marks = vec!["?"; columns.len()].join(", ");
    let insert = format!("INSERT INTO {} VALUES ({marks})", quoted(name));
    for mut row in rows {
        row.resize(columns.len(), Cell::Null);
        let mut query = sqlx::query(&insert);
        for value in row {
            query = match value {
                Cell::Null => query.bind(None::<i64>),
                Cell::Integer(v) => query.bind(v),
                Cell::Real(v) => query.bind(v),
                Cell::Text(v) => query.bind(v),
            };
        }
        query.execute(&mut *conn).await?;
    }
    Ok(())
}

fn read(row: &SqliteRow, i: usize) -> Result<Cell, sqlx::Error> {
    let raw = row.try_get_raw(i)?;
    if raw.is_null() {
        return Ok(Cell::Null);
    }
    Ok(match raw.type_info().name() {
        "INTEGER" => Cell::Integer(row.try_get_unchecked(i)?),
        "REAL" => Cell::Real(row.try_get_unchecked(i)?),
        _ => Cell::Text(row.try_get_unchecked(i)?),
    })
}

/// Runs `statement` with every input available as a table named by its refId.
pub async fn run(statement: &str, inputs: &[(&str, &[Frame])]) -> Result<Vec<Frame>, String> {
    let statement = statement.trim().trim_end_matches(';');
    // The SQLite driver would run a second statement. A semicolon inside a string is refused too.
    if statement.contains(';') {
        return Err("Only one SQL statement is allowed".into());
    }
    let failed = |error: sqlx::Error| error.to_string();
    let mut conn = SqliteConnectOptions::new()
        .in_memory(true)
        .pragma("hard_heap_limit", "268435456")
        .connect()
        .await
        .map_err(failed)?;
    let mut times = Vec::new();
    for (name, frames) in inputs {
        let (columns, time_columns, rows) = table(frames);
        if columns.is_empty() {
            return Err(format!("Query {name} returned no data"));
        }
        times.extend(time_columns);
        load(&mut conn, name, &columns, rows).await.map_err(failed)?;
    }
    let deadline = Instant::now() + TIMEOUT;
    {
        let mut handle = conn.lock_handle().await.map_err(failed)?;
        handle.set_progress_handler(1000, move || Instant::now() < deadline);
        // No single value or row may be longer than the whole result.
        // SAFETY: the handle is an open connection, locked for this call.
        unsafe {
            libsqlite3_sys::sqlite3_limit(
                handle.as_raw_handle().as_ptr(),
                libsqlite3_sys::SQLITE_LIMIT_LENGTH,
                MAX_TEXT_BYTES as i32,
            );
        }
    }

    let wrapped = format!("SELECT * FROM (\n{statement}\n)");
    let mut rows = sqlx::query(&wrapped).fetch(&mut conn);
    let mut names = Vec::new();
    let mut columns: Vec<Vec<Cell>> = Vec::new();
    let mut count = 0;
    let mut bytes = 0;
    while let Some(row) = rows.try_next().await.map_err(failed)? {
        if count == MAX_ROWS {
            break;
        }
        if count == 0 {
            names = row.columns().iter().map(|c| c.name().to_owned()).collect();
            columns = vec![Vec::new(); names.len()];
        }
        for (i, column) in columns.iter_mut().enumerate() {
            let cell = read(&row, i).map_err(failed)?;
            if let Cell::Text(text) = &cell {
                bytes += text.len();
            }
            if bytes > MAX_TEXT_BYTES {
                return Err("The result is too large, select less".into());
            }
            column.push(cell);
        }
        count += 1;
    }
    let fields = names
        .into_iter()
        .zip(columns)
        .map(|(name, cells)| {
            let is_time = times.iter().any(|t| t.eq_ignore_ascii_case(&name));
            let values = if cells.iter().any(|c| matches!(c, Cell::Text(_))) {
                let text = |c| match c {
                    Cell::Null => None,
                    Cell::Integer(v) => Some(v.to_string()),
                    Cell::Real(v) => Some(v.to_string()),
                    Cell::Text(v) => Some(v),
                };
                Values::Text(cells.into_iter().map(text).collect())
            } else if is_time && cells.iter().all(|c| !matches!(c, Cell::Real(_))) {
                let time = |c| match c {
                    Cell::Integer(v) => Some(v),
                    _ => None,
                };
                Values::Time(cells.into_iter().map(time).collect())
            } else {
                let number = |c| match c {
                    Cell::Integer(v) => Some(v as f64),
                    Cell::Real(v) => Some(v),
                    _ => None,
                };
                Values::Number(cells.into_iter().map(number).collect())
            };
            Field::new(name, values)
        })
        .collect();
    Ok(vec![Frame::new("", fields)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn large_results_are_refused() {
        let frame = Frame::new(
            "a",
            vec![Field::new(
                "n",
                Values::Number((0..100).map(|n| Some(n.into())).collect()),
            )],
        );
        let input = [("a", std::slice::from_ref(&frame))];
        // Many large rows, then one value larger than the whole result may be.
        for statement in [
            "SELECT printf('%*c', 1000000, 'x') FROM a, a AS b",
            "SELECT zeroblob(100000000)",
        ] {
            let Err(error) = run(statement, &input).await else {
                panic!("{statement} was answered");
            };
            assert!(error.contains("too"), "{statement}: {error}");
        }
        // `printf` answers an over-long result with an error or with nothing, never with the text.
        if let Ok(frames) = run("SELECT printf('%*c', 100000000, 'x') AS t", &input).await {
            let size = frames[0].to_json("A").to_string().len();
            assert!(size < 1000, "{size}");
        }
    }
}
