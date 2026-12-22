use serde_json::json;
use std::sync::atomic::Ordering;
use zen_engine::{model::GraphContent, Decision, ZEN_CONFIG};
#[tokio::test]
async fn interrupted_js_does_not_poison_the_next_request() {
    let graph:GraphContent=serde_json::from_value(json!({"nodes":[{"id":"i","name":"i","type":"inputNode"},{"id":"js","name":"js","type":"functionNode","content":{"source":"export const handler = (input) => {if(input.fail)while(true){};return {ok:true}}"}},{"id":"o","name":"o","type":"outputNode"}],"edges":[{"id":"a","sourceId":"i","targetId":"js"},{"id":"b","sourceId":"js","targetId":"o"}]})).unwrap();
    let plan = Decision::from(graph).prepare().await.unwrap();
    let input = vec![json!({"fail":true}), json!({"fail":false})];
    let mut run = plan.session();
    let old = ZEN_CONFIG
        .function_timeout_millis
        .swap(25, Ordering::Relaxed);
    run.run(&input, Default::default()).await;
    ZEN_CONFIG
        .function_timeout_millis
        .store(old, Ordering::Relaxed);
    assert!(run.result(0).unwrap_err().to_string().contains("interrupt"));
    assert_eq!(json!(run.result(1).unwrap()), json!({"ok":true}));
}
