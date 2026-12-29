//! A sync can poll even an immediate answer between saving its receipt and
//! applying the result. Keep the two replies identical in the test servers.
use std::collections::BTreeMap;

use axum::Json;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Default)]
pub struct Receipts(BTreeMap<Uuid, Value>);

#[derive(Deserialize)]
pub struct Exchange {
    receipts: Vec<Uuid>,
}

impl Receipts {
    pub fn save(&mut self, mut result: Value) -> Json<Value> {
        let id = Uuid::new_v4();
        result["request_id"] = json!(id);
        self.0.insert(id, result.clone());
        Json(result)
    }

    pub fn answer(&self, batch: Exchange) -> Json<Value> {
        let receipts: Vec<_> = batch
            .receipts
            .iter()
            .map(|id| match self.0.get(id) {
                Some(result) => json!({"status":200,"result":result}),
                None => json!({"status":404,"code":"request_not_found"}),
            })
            .collect();
        Json(json!({"lookups":[],"receipts":receipts}))
    }
}

#[test]
fn the_batch_keeps_missing_receipts_in_order() {
    let mut index = Receipts::default();
    let Json(result) = index.save(json!({"state":"no_match"}));
    let id = serde_json::from_value(result["request_id"].clone()).unwrap();
    let Json(answer) = index.answer(Exchange {
        receipts: vec![Uuid::new_v4(), id],
    });
    assert_eq!(
        answer["receipts"],
        json!([{"status":404,"code":"request_not_found"},{"status":200,"result":result}])
    );
}
