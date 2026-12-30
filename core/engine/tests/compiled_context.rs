// Separate process because the setting is global.
use serde_json::json;
use std::sync::atomic::Ordering;
use zen_engine::{model::GraphContent, Decision, ZEN_CONFIG};
#[tokio::test]
async fn disabled_history_leaves_ordinary_input_fields_visible() {
    let model=serde_json::from_value::<GraphContent>(json!({"nodes":[
        {"id":"i","name":"input","type":"inputNode"},
        {"id":"e","name":"eval","type":"expressionNode","content":{"expressions":[
            {"id":"a","key":"first","value":"$nodes.input.x"},
            {"id":"b","key":"last","value":"[ $.first, $root.$nodes.input.x ]"}
        ]}},{"id":"o","name":"output","type":"outputNode"}],
        "edges":[{"id":"1","sourceId":"i","targetId":"e"},{"id":"2","sourceId":"e","targetId":"o"}]})).unwrap();
    let decision = Decision::from(model);
    let input = json!({"x":1,"$nodes":{"input":{"x":77}}});
    ZEN_CONFIG.nodes_in_context.store(false, Ordering::Relaxed);
    let plan = decision.prepare().await.unwrap();
    let old = decision.evaluate((&input).into()).await.unwrap();
    ZEN_CONFIG.nodes_in_context.store(true, Ordering::Relaxed);
    let value = plan
        .evaluate((&input).into(), Default::default())
        .await
        .unwrap();
    assert_eq!(json!(value.result), json!(old.result));
    assert_eq!(json!(value.result), json!({"first":77,"last":[77,77]}));
}
