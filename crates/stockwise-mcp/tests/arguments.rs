//! A tool call with an argument the server cannot use is refused, never half understood.

mod common;

use common::{TempDir, call, offline, online, priced};
use serde_json::{Value, json};
use stockwise_mcp::{StockWiseMcpServer, all_tools};

#[tokio::test]
async fn an_order_with_an_unusable_limit_is_refused_and_not_sent_without_it() {
    let dir = TempDir::new();
    let server = StockWiseMcpServer::new(online(&dir, |_| Some(priced(100))).await);
    for (extra, names) in [
        (json!({ "limit": 50 }), "`limit` must be a string"),
        (json!({ "limit": 50.25 }), "`limit` must be a string"),
        (json!({ "limit": null }), "`limit` must be a string"),
        (json!({ "limit": " " }), "`limit` is empty"),
        (
            json!({ "limit_price": "50" }),
            "unknown argument `limit_price`",
        ),
        (json!({ "Limit": "50" }), "unknown argument `Limit`"),
        (json!({ "qty": 1 }), "`qty` must be a string"),
        (
            json!({ "client_order_id": 7 }),
            "`client_order_id` must be a string",
        ),
    ] {
        for tool in ["preview_order", "place_paper_order"] {
            let mut order = json!({ "side": "buy", "symbol": "AAPL", "qty": "10" });
            order
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().cloned().unwrap());
            let names = match (tool, names) {
                // A preview has no order id, so there it is not even known.
                ("preview_order", n) if n.contains("client_order_id") => "unknown argument",
                _ => names,
            };
            let err = call(&server, tool, order).await.unwrap_err();
            assert!(err.contains(names), "{tool} {extra}: {err}");
            assert!(
                err.contains("side, symbol, qty, limit"),
                "{tool} {extra}: {err}"
            );
        }
    }
    let fills = call(&server, "get_paper_fills", json!({})).await.unwrap();
    assert_eq!(fills["count"], 0);

    let order = json!({ "side": "buy", "symbol": "AAPL", "qty": "10", "limit": "50" });
    let placed = call(&server, "place_paper_order", order).await.unwrap();
    assert!(placed["event"]["Accepted"].is_object(), "{placed}");
}

#[tokio::test]
async fn every_tool_refuses_unknown_arguments_and_wrong_types_as_its_schema_says() {
    let dir = TempDir::new();
    let server = StockWiseMcpServer::new(offline(&dir));
    for tool in all_tools() {
        assert_eq!(tool.input_schema["additionalProperties"], json!(false));
        let err = call(&server, &tool.name, json!({ "nonsense": 1 })).await;
        let err = err.expect_err(&tool.name);
        assert!(
            err.contains("unknown argument `nonsense`"),
            "{}: {err}",
            tool.name
        );

        for (key, property) in tool.input_schema["properties"].as_object().unwrap() {
            let wrong = match property["type"].as_str().unwrap() {
                "string" => vec![json!(1), json!(true), json!(["x"]), Value::Null, json!("")],
                "integer" => vec![json!("1"), json!(1.5), json!(true), Value::Null],
                "boolean" => vec![json!("true"), json!(1), Value::Null],
                "array" => vec![json!("x"), json!(1), json!(true), Value::Null, json!({})],
                other => panic!("{}: untested type {other}", tool.name),
            };
            for value in wrong {
                let err = call(&server, &tool.name, json!({ key: value })).await;
                let err = err.expect_err(&tool.name);
                assert!(
                    err.contains(&format!("`{key}`")),
                    "{} {value}: {err}",
                    tool.name
                );
            }
        }
    }
}
