//! End-to-end integration tests for Inbrowse's native REST HTTP API
//! (`/health`, `/v1/tools`, `/v1/tools/{name}`, `/v1/call`, and `/v1/...`
//! shorthands) running alongside MCP Streamable HTTP (`/mcp`).

#[path = "../../test-support/fresh_process.rs"]
mod fresh_process;

use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::LocalSet;
use tokio::time::{sleep, timeout};

async fn raw_http(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> (u16, String, Value) {
    timeout(Duration::from_secs(5), async {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut req =
            format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        if let Some(b) = body {
            if !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            {
                req.push_str("Content-Type: application/json\r\n");
            }
            if !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            {
                req.push_str(&format!("Content-Length: {}\r\n", b.len()));
            }
            req.push_str("\r\n");
            req.push_str(b);
        } else {
            req.push_str("\r\n");
        }
        stream.write_all(req.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();

        let mut resp = String::new();
        stream.read_to_string(&mut resp).await.unwrap();
        let (head, resp_body) = resp
            .split_once("\r\n\r\n")
            .unwrap_or_else(|| panic!("malformed HTTP response: {resp}"));
        let status: u16 = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse().ok())
            .unwrap_or_else(|| panic!("missing HTTP status in: {head}"));
        let json_body: Value = serde_json::from_str(resp_body).unwrap_or(Value::Null);
        (status, head.to_string(), json_body)
    })
    .await
    .expect("HTTP request timed out")
}

#[tokio::test(flavor = "current_thread")]
async fn rest_api_end_to_end_and_coexists_with_mcp() {
    if fresh_process::run_alone("rest_api_end_to_end_and_coexists_with_mcp") {
        return;
    }
    std::env::remove_var("INBROWSE_API_TOKEN");
    std::env::remove_var("INBROWSE_MCP_TOKEN");
    std::env::remove_var("INBROWSE_API_ALLOWED_ORIGINS");
    std::env::remove_var("INBROWSE_MCP_ALLOWED_ORIGINS");
    std::env::remove_var("INBROWSE_STORAGE_DIR");

    let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = reservation.local_addr().unwrap().port();
    drop(reservation);

    let local = LocalSet::new();
    let server = local.spawn_local(inbrowse_mcp::http::run(
        "127.0.0.1".into(),
        port,
        None,
        None,
        false,
        None,
        false,
    ));

    local
        .run_until(async {
            for _ in 0..100 {
                if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }

            // 1. GET /health
            let (status, _, health) = raw_http(port, "GET", "/health", &[], None).await;
            assert_eq!(status, 200, "health: {health}");
            assert_eq!(health["ok"], json!(true));
            assert_eq!(health["service"], json!("inbrowse"));
            assert_eq!(health["tabs"], json!(0));
            assert!(health["features"].is_array());

            // 2. GET /v1/tools
            let (status, _, catalog) = raw_http(port, "GET", "/v1/tools", &[], None).await;
            assert_eq!(status, 200, "tools: {catalog}");
            assert_eq!(catalog["ok"], json!(true));
            let tools = catalog["tools"].as_array().expect("tools array");
            assert!(tools.len() >= 25, "expected 25+ tools, got {}", tools.len());
            assert!(tools.iter().any(|t| t["name"] == "browser_navigate"));
            assert!(tools.iter().any(|t| t["name"] == "browser_markdown"));

            // 3. POST /v1/navigate with a data: HTML page
            let page_html = "data:text/html,<html><head><title>Inbrowse REST</title></head><body><h1>Hello API</h1><a href='https://incord.ai'>Incord</a></body></html>";
            let nav_body = json!({ "url": page_html }).to_string();
            let (status, _, nav) =
                raw_http(port, "POST", "/v1/navigate", &[], Some(&nav_body)).await;
            assert_eq!(status, 200, "navigate: {nav}");
            assert_eq!(nav["ok"], json!(true));
            assert_eq!(nav["tool"], json!("browser_navigate"));

            // Health now reflects 1 open tab
            let (status, _, health_after) = raw_http(port, "GET", "/health", &[], None).await;
            assert_eq!(status, 200);
            assert_eq!(health_after["tabs"], json!(1));

            // 4. GET /v1/markdown (no body required, supports query params)
            let (status, _, md) =
                raw_http(port, "GET", "/v1/markdown?max_chars=2000", &[], None).await;
            assert_eq!(status, 200, "markdown: {md}");
            assert_eq!(md["ok"], json!(true));
            assert!(
                md["text"].as_str().unwrap_or("").contains("Hello API"),
                "expected page heading in markdown: {md}"
            );

            // 5. POST /v1/evaluate runs JS on the active tab
            let eval_body = json!({ "expression": "document.title" }).to_string();
            let (status, _, eval) =
                raw_http(port, "POST", "/v1/evaluate", &[], Some(&eval_body)).await;
            assert_eq!(status, 200, "evaluate: {eval}");
            assert_eq!(eval["ok"], json!(true));
            assert!(
                eval["text"].as_str().unwrap_or("").contains("Inbrowse REST"),
                "expected title in eval: {eval}"
            );

            // 6. POST /v1/tools/{name} works for any tool (with empty body)
            let (status, _, snap) =
                raw_http(port, "POST", "/v1/tools/browser_snapshot", &[], None).await;
            assert_eq!(status, 200, "snapshot: {snap}");
            assert_eq!(snap["ok"], json!(true));
            assert_eq!(snap["tool"], json!("browser_snapshot"));

            // 7. POST /v1/call generic dispatcher
            let call_body = json!({ "tool": "browser_tab_list", "arguments": {} }).to_string();
            let (status, _, tabs) =
                raw_http(port, "POST", "/v1/call", &[], Some(&call_body)).await;
            assert_eq!(status, 200, "call tab_list: {tabs}");
            assert_eq!(tabs["ok"], json!(true));
            assert!(tabs["text"].as_str().unwrap_or("").contains("tab-1"));

            // 8. Existing MCP endpoint POST /mcp still works on the same server
            let mcp_body =
                json!({ "jsonrpc": "2.0", "id": 7, "method": "ping", "params": {} }).to_string();
            let (status, _, pong) = raw_http(port, "POST", "/mcp", &[], Some(&mcp_body)).await;
            assert_eq!(status, 200, "mcp ping: {pong}");
            assert_eq!(pong["id"], json!(7));
            assert!(pong.get("error").is_none());

            // 9. POST /v1/close clears open tabs
            let (status, _, closed) = raw_http(port, "POST", "/v1/close", &[], None).await;
            assert_eq!(status, 200, "close: {closed}");
            let (_, _, health_closed) = raw_http(port, "GET", "/health", &[], None).await;
            assert_eq!(health_closed["tabs"], json!(0));

            // 10. Error status codes & security gates
            let (status, _, err) =
                raw_http(port, "POST", "/v1/tools/no_such_tool", &[], Some("{}")).await;
            assert_eq!(status, 404, "unknown tool: {err}");
            assert_eq!(err["ok"], json!(false));

            let (status, _, err) = raw_http(port, "POST", "/v1/call", &[], Some("{}")).await;
            assert_eq!(status, 400, "missing tool field: {err}");
            assert_eq!(err["ok"], json!(false));

            let (status, _, _) = raw_http(port, "DELETE", "/health", &[], None).await;
            assert_eq!(status, 405, "DELETE /health should be 405");

            let (status, _, _) = raw_http(port, "GET", "/v1/does-not-exist", &[], None).await;
            assert_eq!(status, 404, "unknown path should be 404");

            let (status, _, _) = raw_http(
                port,
                "GET",
                "/v1/tools",
                &[("Origin", "https://evil.example")],
                None,
            )
            .await;
            assert_eq!(status, 403, "unlisted Origin must be blocked");

            let (status, _, _) = raw_http(
                port,
                "POST",
                "/v1/navigate",
                &[
                    ("Content-Type", "application/json"),
                    ("Content-Length", "8589934592"),
                ],
                None,
            )
            .await;
            assert_eq!(status, 413, "oversized Content-Length must be rejected");

            // 11. Security & framing regressions:
            // - GET/DELETE on /v1/tools/{name} must be 405 (prevents no-cors GET CSRF)
            let (status, _, _) = raw_http(
                port,
                "GET",
                "/v1/tools/browser_evaluate?expression=1%2B1",
                &[],
                None,
            )
            .await;
            assert_eq!(status, 405, "GET /v1/tools/{{name}} must be 405");

            let (status, _, _) =
                raw_http(port, "DELETE", "/v1/tools/browser_close", &[], None).await;
            assert_eq!(status, 405, "DELETE /v1/tools/{{name}} must be 405");

            // - u64-overflowing Content-Length must be 413, invalid must be 400
            let (status, _, _) = raw_http(
                port,
                "POST",
                "/v1/close",
                &[("Content-Length", "18446744073709551616")],
                None,
            )
            .await;
            assert_eq!(status, 413, "overflowing Content-Length must be 413");

            let (status, _, _) = raw_http(
                port,
                "POST",
                "/v1/close",
                &[("Content-Length", "not-a-number")],
                None,
            )
            .await;
            assert_eq!(status, 400, "malformed Content-Length must be 400");

            // - Transfer-Encoding: chunked must be rejected with 501 (no silent empty body)
            let (status, _, _) = raw_http(
                port,
                "POST",
                "/v1/close",
                &[("Transfer-Encoding", "chunked")],
                None,
            )
            .await;
            assert_eq!(status, 501, "Transfer-Encoding: chunked must be 501");

            // - Responses closing the socket must advertise Connection: close
            let (status, headers, _) = raw_http(port, "GET", "/health", &[], None).await;
            assert_eq!(status, 200);
            assert!(
                headers.to_ascii_lowercase().contains("connection: close"),
                "non-keepalive response must advertise Connection: close, got:\n{headers}"
            );

            server.abort();
        })
        .await;
}
