//! Read-only monitoring uses the same local facts as the signed-in console.
//! Project the needed fields explicitly so profile settings, errors and member identities stay private.
use serde_json::{Value, json};

pub(super) async fn views(network: Result<Value, String>) -> (Value, Value, Value) {
    tokio::task::spawn_blocking(move || {
        let inventory = crate::sources::view();
        let protection = crate::jobs::view(&inventory);
        (inventory, protection, crate::destinations::view(network))
    })
    .await
    .unwrap_or_else(|_| {
        (
            json!({"error":"Cannot load sources","sources":[],"choices":[]}),
            json!({"error":"Cannot load jobs","jobs":[]}),
            json!({"error":"Cannot load storage destinations","profiles":[]}),
        )
    })
}

fn statuses(values: &Value) -> impl Iterator<Item = &Value> {
    values.as_array().into_iter().flatten()
}

pub(super) fn summary(jobs: &Value, storage: &Value) -> Value {
    let rows: Vec<_> = statuses(&jobs["jobs"])
        .map(|row| {
            let last = &row["last"];
            let count = |state: &str| {
                statuses(&last["results"])
                    .filter(|e| e["state"] == state)
                    .count()
            };
            json!({
                "id":row["id"].as_str(),"kind":row["kind"].as_str(),
                "running":row["running"].as_bool(),"enabled":row["timer"]["enabled"].as_bool(),
                "members":crate::jobs::workload_members(row).map(<[_]>::len),
                "last":last["time"].as_u64().map(|time| json!({
                    "time":time, "ok":last["ok"].as_bool(), "completed":last["completed"].as_u64(),
                    "missing":last["missing"].as_array().map(Vec::len),
                    "failed":last["results"].is_array().then(||count("failed")),
                    "queued":last["results"].is_array().then(||count("queued")),
                    "unconfirmed":last["results"].is_array().then(||count("unconfirmed")),
                    "running":last["results"].is_array().then(||count("running")),
                    "window_end":last["until"].as_u64(),
                })),
            })
        })
        .collect();
    let network = &storage["network"];
    let current = network["current"].as_str();
    let working = current.and_then(|id| statuses(&network["targets"]).find(|t| t["id"] == id));
    let cloud = storage["primary"].as_str();
    let archives:Vec<_>=statuses(&storage["profiles"]).map(|p|{
        let last=&p["last_copy"];
        json!({
            "id":p["id"].as_str(), "provider":p["provider"].as_str(),
            "primary":cloud.is_some_and(|id|p["id"]==id),
            "enabled":p["timer"]["enabled"].as_bool(),
            "last_copy":last["time"].as_u64().map(|time|json!({"time":time,"ok":last["ok"].as_bool()})),
        })
    }).collect();
    let receipt = &storage["primary_receipt"];
    json!({
        "jobs_available":jobs["error"].is_null() && jobs["jobs"].is_array(),
        "jobs":rows,
        "storage_available":storage["error"].is_null() && network["error"].is_null() && working.is_some_and(|t|t["available"]==true),
        "primary":{
            "id":cloud.or(current),
            "provider":if cloud.is_some(){Some("b2")} else {working.and_then(|t|t["kind"].as_str())},
            "working":current,
            "last_commit":cloud.and_then(|_|receipt["time"].as_u64()).map(|time|json!({
                "time":time,"committed":receipt["committed"].as_bool(),"ok":receipt["ok"].as_bool()
            })),
        },
        "archives":archives,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn status_separates_commit_from_full_success_and_omits_settings_and_member_data() {
        let mut storage = json!({
            "primary":"b2-target",
            "primary_receipt":{"time":52,"ok":false,"committed":true,"job_request":"PRIVATE"},
            "network":{"current":"share","targets":[{"id":"share","kind":"nfs","available":true,"path":"PRIVATE"}]},
            "profiles":[{"provider":"b2","id":"b2-target","account":"PRIVATE","prefix":"PRIVATE","last_copy":{"time":42,"ok":false,"message":"PRIVATE"},"last":{"ok":true,"time":50}}]
        });
        let jobs = json!({"jobs":[
            {"id":"backup","kind":"managed","running":true,"members":["PRIVATE"],"last":{"time":39,"missing":["PRIVATE"],"message":"PRIVATE","results":[{"state":"failed"},{"state":"queued"},{"state":"unconfirmed"},{"state":"running"}]}},
            {"id":"ha-config-sync","kind":"service","effective_members":["PRIVATE"]}
        ]});
        let doc = summary(&jobs, &storage);
        assert!(!doc.to_string().contains("PRIVATE"));
        assert_eq!(doc["jobs"][0]["last"]["missing"], 1);
        assert_eq!(doc["jobs"][0]["last"]["queued"], 1);
        assert_eq!(doc["jobs"][0]["last"]["failed"], 1);
        assert_eq!(doc["jobs"][0]["last"]["unconfirmed"], 1);
        assert_eq!(doc["jobs"][0]["last"]["running"], 1);
        assert_eq!(doc["jobs"][0]["members"], 1);
        assert_eq!(doc["jobs"][1]["members"], 0);
        assert_eq!(
            doc["primary"]["last_commit"],
            json!({"time":52,"ok":false,"committed":true})
        );
        assert_eq!(doc["archives"][0]["last_copy"]["time"], 42);
        storage["primary"] = Value::Null;
        let doc = summary(&jobs, &storage);
        assert_eq!(doc["primary"]["provider"], "nfs");
        assert!(doc["primary"]["last_commit"].is_null());
        assert_eq!(doc["storage_available"], true);
        assert_eq!(summary(&Value::Null, &Value::Null)["jobs_available"], false);
        assert_eq!(
            summary(&Value::Null, &Value::Null)["storage_available"],
            false
        );
    }
}
