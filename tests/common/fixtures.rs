#![allow(dead_code)]

pub const QUEUE_99_API_PATH: &str = "/queue/item/99/api/json";
pub const QUEUE_99_CANCEL_PATH: &str = "/queue/cancelItem?id=99";
pub const EXAMPLE_BUILDS_TREE_PATH: &str = "/job/example/api/json?tree=builds[number,queueId,building,result]{0,20}";
pub const BUILD_11_API_PATH: &str = "/job/example/11/api/json";
pub const BUILD_11_STOP_PATH: &str = "/job/example/11/stop";

pub const QUEUE_99_JSON: &str = r#"{"id":99}"#;
pub const QUEUE_99_BLOCKED_JSON: &str = r#"{"id":99,"blocked":true}"#;
pub const QUEUE_99_UNBLOCKED_JSON: &str = r#"{"id":99,"blocked":false}"#;
pub const QUEUE_99_BLOCKED_BY_10_JSON: &str = r#"{"id":99,"blocked":true,"why":"Build #10 is already in progress"}"#;
pub const QUEUE_99_CANCELLED_JSON: &str = r#"{"id":99,"cancelled":true}"#;
pub const QUEUE_99_EXECUTABLE_11_JSON: &str = r#"{"id":99,"executable":{"number":11}}"#;

pub const BUILD_11_RUNNING_JSON: &str = r#"{"building":true,"number":11}"#;
pub const BUILD_11_ABORTED_JSON: &str = r#"{"building":false,"number":11,"result":"ABORTED"}"#;
pub const BUILD_11_SUCCESS_JSON: &str = r#"{"building":false,"number":11,"result":"SUCCESS"}"#;

pub const BUILDS_EMPTY_JSON: &str = r#"{"builds":[]}"#;
pub const BUILDS_OTHER_QUEUE_88_JSON: &str = r#"{"builds":[{"number":10,"queueId":88,"building":true,"result":null}]}"#;
pub const BUILDS_WITH_MATCHING_QUEUE_99_JSON: &str = r#"{"builds":[{"number":12,"queueId":100,"building":true,"result":null},{"number":11,"queueId":99,"building":true,"result":null},{"number":10,"queueId":88,"building":true,"result":null}]}"#;
