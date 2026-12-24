//! SQL over Arrow FlightSQL, how InfluxDB Cloud Serverless and Dedicated answer SQL.

use super::{
    DataSource, Secrets,
    arrow::Reader,
    grpc::{self, bytes_field, int_field},
    http, limits,
};
use crate::frame::Field;

const SERVICE: &str = "arrow.flight.protocol.FlightService";
const STATEMENT: &str = "type.googleapis.com/arrow.flight.protocol.sql.CommandStatementQuery";

/// The `FlightDescriptor` asking for the result of one statement.
fn descriptor(statement: &str) -> Vec<u8> {
    let mut command = Vec::new();
    bytes_field(&mut command, 1, statement.as_bytes());
    let mut any = Vec::new();
    bytes_field(&mut any, 1, STATEMENT.as_bytes());
    bytes_field(&mut any, 2, &command);
    let mut descriptor = Vec::new();
    // The descriptor holds a command.
    int_field(&mut descriptor, 1, 2);
    bytes_field(&mut descriptor, 2, &any);
    descriptor
}

/// Runs a statement and returns its columns. The server is asked for the tickets first and then for
/// the data of each, both at the address of the data source.
pub(super) async fn query(
    source: &DataSource,
    secrets: &Secrets,
    database: &str,
    statement: &str,
) -> Result<Vec<Field>, String> {
    let insecure = source.json_data["insecureGrpc"] == true;
    let mut base = source.url.trim_end_matches('/').to_owned();
    if let Some(rest) = base.strip_prefix("https://").filter(|_| insecure) {
        base = format!("http://{rest}");
    }
    let client = http::grpc_client(source, &base).await?;
    let ask = |method: &str| {
        let request = client
            .post(format!("{base}/{SERVICE}/{method}"))
            .header("database", database);
        match secrets.get("token") {
            Some(token) => request.header("authorization", format!("Bearer {token}")),
            None => request,
        }
    };
    let found = grpc::call(source, secrets, ask("GetFlightInfo"), &descriptor(statement)).await?;
    let info = found.first().ok_or("The data source sent no flight")?;
    let most = limits().rows;
    let mut reader = Reader::default();
    for endpoint in grpc::fields(info, 3) {
        // The ticket is a message of its own and is sent back as it came.
        let ticket = grpc::fields(endpoint, 1);
        let ticket = ticket.first().ok_or("The flight has no ticket")?;
        for data in grpc::call(source, secrets, ask("DoGet"), ticket).await? {
            let header = grpc::fields(&data, 2);
            let Some(header) = header.first() else {
                continue;
            };
            let body = grpc::fields(&data, 1000);
            reader.message(header, body.first().copied().unwrap_or_default(), most)?;
        }
    }
    Ok(reader.finish())
}
