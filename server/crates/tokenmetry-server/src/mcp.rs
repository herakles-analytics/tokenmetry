//! Newline-delimited MCP for the local CLI. The process's filesystem access
//! selects the ledger, and the SQLite connection is opened read-only.

use std::io::{self, BufRead, Read, Write};

use ledger_core::ids::TenantId;
use ledger_core::time::{Day, MILLIS_PER_DAY, TimeRange};
use ledger_store::{ReportStore, Store};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const PROTOCOL: &str = "2025-11-25";
const MAX_MESSAGE_BYTES: u64 = 16 * 1024;
const MAX_ROWS: usize = 500;

pub async fn serve(store: &impl Store) -> anyhow::Result<()> {
    let tenant = store.installation().await?.id;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut line = Vec::new();
    let mut initialized = false;
    loop {
        line.clear();
        let bytes = (&mut input).take(MAX_MESSAGE_BYTES + 1).read_until(b'\n', &mut line)?;
        if bytes == 0 {
            return Ok(());
        }
        anyhow::ensure!(bytes as u64 <= MAX_MESSAGE_BYTES, "MCP message exceeds 16 KiB");
        let reply = match serde_json::from_slice(&line) {
            Ok(request) => handle(store, &tenant, request, &mut initialized).await,
            Err(_) => Some(error(&Value::Null, -32700, "Parse error")),
        };
        if let Some(reply) = reply {
            serde_json::to_writer(&mut output, &reply)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

async fn handle(store: &impl ReportStore, tenant: &TenantId, request: Value, initialized: &mut bool) -> Option<Value> {
    let id = request.get("id");
    let valid_id = id.filter(|value| value.is_string() || value.is_number());
    let method = request["method"].as_str();
    if request["jsonrpc"] != "2.0" || method.is_none() || (id.is_some() && valid_id.is_none()) {
        return Some(error(valid_id.unwrap_or(&Value::Null), -32600, "Invalid request"));
    }
    let id = valid_id?; // Notifications have no response.
    let result = match method? {
        "initialize" => {
            let protocol = match request["params"]["protocolVersion"].as_str() {
                Some(version @ ("2025-03-26" | "2025-06-18" | PROTOCOL)) => version,
                Some(_) => PROTOCOL,
                None => return Some(error(id, -32602, "protocolVersion is required")),
            };
            *initialized = true;
            json!({
                "protocolVersion": protocol,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "tokenmetry", "version": env!("CARGO_PKG_VERSION") }
            })
        }
        "ping" => json!({}),
        _ if !*initialized => return Some(error(id, -32600, "Initialize the MCP connection first")),
        "tools/list" => {
            json!({ "tools": [tool("usage_summary", "project, client and model"), tool("usage_daily", "UTC day and project")] })
        }
        "tools/call" => {
            let params = &request["params"];
            let name = match params["name"].as_str() {
                Some(name @ ("usage_summary" | "usage_daily")) => name,
                _ => return Some(error(id, -32602, "Unknown tool")),
            };
            match read_report(store, tenant, name, params.get("arguments")).await {
                Ok(report) => json!({
                    "content": [{ "type": "text", "text": report.to_string() }],
                    "structuredContent": report
                }),
                Err(message) => json!({ "isError": true, "content": [{ "type": "text", "text": message }] }),
            }
        }
        _ => return Some(error(id, -32601, "Method not found")),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn tool(name: &str, grouping: &str) -> Value {
    json!({
        "name": name,
        "description": format!("Read usage totals by {grouping}. Provide UTC dates (YYYY-MM-DD), from inclusive and to exclusive, at most 366 days. USD costs are API-equivalent estimates in millionths."),
        "inputSchema": {
            "type": "object",
            "properties": {
                "from": { "type": "string", "pattern": "^\\d{4}-\\d{2}-\\d{2}$" },
                "to": { "type": "string", "pattern": "^\\d{4}-\\d{2}-\\d{2}$" }
            },
            "required": ["from", "to"],
            "additionalProperties": false
        },
        "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReportDates<'a> {
    from: &'a str,
    to: &'a str,
}

impl ReportDates<'_> {
    fn range(&self) -> Option<TimeRange> {
        if self.from.starts_with("0000-") {
            return None;
        }
        let from = Day::parse(self.from)?.start();
        let to = Day::parse(self.to)?.start();
        (to.millis() - from.millis() <= 366 * MILLIS_PER_DAY).then_some(())?;
        TimeRange::new(from, to)
    }
}

async fn read_report(
    store: &impl ReportStore,
    tenant: &TenantId,
    name: &str,
    arguments: Option<&Value>,
) -> Result<Value, &'static str> {
    let range = arguments
        .and_then(|args| ReportDates::deserialize(args).ok())
        .and_then(|dates| dates.range())
        .ok_or("Use a valid date range of 1 to 366 days")?;
    let rows = if name == "usage_summary" {
        report_rows(store.usage_report(tenant, range).await)?
    } else {
        report_rows(store.daily(tenant, range).await)?
    };
    Ok(json!({ "installationId": tenant, "from": range.from(), "to": range.to(), "rows": rows }))
}

fn report_rows<T: Serialize>(rows: ledger_store::StoreResult<Vec<T>>) -> Result<Value, &'static str> {
    let rows = rows.map_err(|_| "Usage report unavailable")?;
    if rows.len() > MAX_ROWS {
        return Err("Report exceeds 500 rows. A shorter date range may help.");
    }
    serde_json::to_value(rows).map_err(|_| "Usage report unavailable")
}
