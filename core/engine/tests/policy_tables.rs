use serde_json::{json, Value};
use std::sync::Arc;
use zen_engine::{
    compiled::{Column, Columns, Program, Version, View},
    loader::MemoryLoader,
    model::DecisionContent,
    DecisionEngine, EvaluationOptions, Variable,
};

#[path = "../../types/tests/support/shown.rs"]
mod shown;
use shown::shown;

struct Policy {
    engine: DecisionEngine,
    program: Program,
}

impl Policy {
    async fn new(rules: &[(&str, &str)]) -> Self {
        let model = |name: &str, properties: Value| {
            let properties: Vec<_> = properties
                .as_object()
                .unwrap()
                .iter()
                .map(|(key, kind)| {
                    let mut property = kind.clone();
                    property["id"] = json!(format!("{name}-{key}"));
                    property["name"] = json!(key);
                    property
                })
                .collect();
            json!({"id":name,"type":"dataModel","props":{"data":{"name":name,"scope":"entity","properties":properties}}})
        };
        let mut blocks = vec![
            model(
                "customer",
                json!({
                    "base": {"type":"number"},
                    "companies": {"type":"relationship","target":"company","array":true,"optional":true},
                    "main": {"type":"reference","target":"product","optional":true},
                    "spare": {"type":"reference","target":"product","optional":true},
                    "picks": {"type":"reference","target":"product","array":true,"optional":true}
                }),
            ),
            model(
                "company",
                json!({"revenue": {"type":"number","optional":true}}),
            ),
            model(
                "product",
                json!({"id": {"type":"string"}, "price": {"type":"number"}}),
            ),
        ];
        blocks.extend(rules.iter().enumerate().map(|(i, (key, value))| {
            json!({"id":format!("r{i}"),"type":"expression","props":{"data":{"key":key,"value":value}}})
        }));
        let content: DecisionContent = serde_json::from_value(json!({"blocks":blocks})).unwrap();
        let loader = Arc::new(MemoryLoader::default());
        loader.add("main", content);
        let engine = DecisionEngine::default().with_loader(loader);
        let program = engine.prepare("main", &[]).await.unwrap();
        Self { engine, program }
    }

    async fn run(&self, rows: &[Value]) -> Vec<Result<Value, String>> {
        let engine = self.engine.clone().with_version(Version::V1);
        let mut expected = vec![];
        for row in rows {
            let response = engine.evaluate("main", Variable::from(row)).await;
            expected.push(
                response
                    .map(|r| shown(&r.result))
                    .map_err(|e| e.to_string()),
            )
        }
        for results in self.results(rows).await {
            for (i, (result, expected)) in results.iter().zip(&expected).enumerate() {
                assert_eq!(result.as_ref().ok(), expected.as_ref().ok(), "row {i}")
            }
        }
        expected
    }

    async fn results(&self, rows: &[Value]) -> Vec<Vec<Result<Value, String>>> {
        let mut results = vec![];
        let customers: Vec<_> = rows
            .iter()
            .map(|r| Variable::from(&r["customer"]))
            .collect();
        let products: Vec<_> = rows.iter().map(|r| Variable::from(&r["product"])).collect();
        let columns = Columns::new(rows.len())
            .with("customer", Column::Any(&customers))
            .with("product", Column::Any(&products));
        let variables: Vec<_> = rows.iter().map(Variable::from).collect();
        for view in [
            View::from(rows),
            View::from(&variables[..]),
            View::from(&columns),
        ] {
            for trace in [false, true] {
                let options = EvaluationOptions {
                    trace,
                    ..Default::default()
                };
                let mut session = self.program.session();
                session.run(view.clone(), options).await;
                let result = |i| {
                    session
                        .result(i)
                        .map(|v| shown(&v))
                        .map_err(|e| e.to_string())
                };
                results.push((0..rows.len()).map(result).collect());
            }
        }
        assert_eq!(json!(variables), json!(rows));
        assert_eq!(
            json!(customers),
            json!(rows.iter().map(|r| &r["customer"]).collect::<Vec<_>>())
        );
        assert_eq!(
            json!(products),
            json!(rows.iter().map(|r| &r["product"]).collect::<Vec<_>>())
        );
        results
    }
}

#[tokio::test]
async fn null_items_keep_their_place() {
    let policy = Policy::new(&[
        ("company.total", "(company.revenue ?? 0) + customer.base"),
        (
            "customer.sum",
            "sum(map(customer.companies ?? [], #.total ?? 0))",
        ),
    ])
    .await;
    let results = policy
        .run(&[
            json!({"customer":{"base":1,"companies":[{"revenue":2},null,{}]},"product":[]}),
            json!({"customer":{"base":1,"companies":[null]},"product":[]}),
            json!({"customer":{"base":1,"companies":null},"product":[]}),
            json!({"customer":{"base":1,"companies":[]},"product":[]}),
            json!({"customer":{"base":"x","companies":[{"revenue":2}]},"product":[]}),
            json!({"customer":{"base":4,"companies":[{"revenue":3}]},"product":[]}),
        ])
        .await;
    let customer = &results[0].as_ref().unwrap()["customer"];
    assert_eq!(
        customer["companies"],
        json!([{"revenue":2,"total":3},null,{"total":1}])
    );
    assert_eq!(customer["sum"], 4);
    assert!(results[4].is_err());
    assert_eq!(results[5].as_ref().unwrap()["customer"]["sum"], 7);
}

#[tokio::test]
async fn stored_lists_and_items_see_later_writes() {
    let policy = Policy::new(&[
        ("customer.copy", "customer.companies"),
        ("customer.first", "customer.companies[0]"),
        (
            "customer.some",
            "filter(customer.companies ?? [], (#.revenue ?? 0) > 1)",
        ),
        ("company.late", "(company.revenue ?? 0) * 10"),
        ("company.later", "company.late == 20"),
    ])
    .await;
    let results = policy
        .run(&[
            json!({"customer":{"base":1,"companies":[{"revenue":2},null,{"revenue":1}]},"product":[]}),
            json!({"customer":{"base":1,"companies":[{"revenue":5}]},"product":[]}),
        ])
        .await;
    let customer = &results[0].as_ref().unwrap()["customer"];
    let item = json!({"revenue":2,"late":20,"later":true});
    assert_eq!(customer["first"], item);
    assert_eq!(customer["some"], json!([item]));
    assert_eq!(customer["copy"], customer["companies"]);
    assert_eq!(customer["copy"][2]["later"], false);
}

#[tokio::test]
async fn one_item_is_read_by_position() {
    let policy = Policy::new(&[
        ("company.total", "(company.revenue ?? 0) + 1"),
        (
            "customer.last",
            "customer.companies[len(customer.companies ?? []) - 1].total ?? -1",
        ),
        ("customer.second", "customer.companies[1].total ?? -1"),
        ("company.lead", "customer.companies[0].revenue ?? -1"),
    ])
    .await;
    let results = policy
        .run(&[
            json!({"customer":{"base":1,"companies":[{"revenue":2},{"revenue":7}]},"product":[]}),
            json!({"customer":{"base":1,"companies":[{"revenue":3}]},"product":[]}),
            json!({"customer":{"base":1,"companies":[null,{"revenue":4}]},"product":[]}),
        ])
        .await;
    let customers: Vec<_> = (results.iter())
        .map(|r| &r.as_ref().unwrap()["customer"])
        .collect();
    assert_eq!([&customers[0]["last"], &customers[0]["second"]], [8, 8]);
    assert_eq!([&customers[1]["last"], &customers[1]["second"]], [4, -1]);
    assert_eq!(customers[0]["companies"][1]["lead"], 2);
    assert_eq!(customers[2]["companies"][1]["lead"], -1);
}

#[tokio::test]
async fn references_reach_the_same_object_through_every_field() {
    let policy = Policy::new(&[
        ("customer.kept", "customer.main"),
        ("product.taxed", "(product.price ?? 0) * 2"),
        (
            "customer.total",
            "sum(map(customer.picks ?? [], #.price ?? 0))",
        ),
        ("customer.fee", "customer.spare.price ?? -1"),
    ])
    .await;
    let pool = json!([{"id":"a","price":1},{"id":"b","price":2},{"id":"a","price":3}]);
    let results = policy
        .run(&[
            json!({"customer":{"base":1,"main":"a","spare":"a","picks":["a","b","a"]},"product":pool}),
            json!({"customer":{"base":1,"main":null,"picks":["b",null]},"product":pool}),
            json!({"customer":{"base":1,"main":"unknown"},"product":pool}),
            json!({"customer":{"base":1,"picks":["b","unknown"]},"product":pool}),
            json!({"customer":{"base":1,"spare":"b"},"product":[null,{"id":"b","price":2}]}),
        ])
        .await;
    let customer = &results[0].as_ref().unwrap()["customer"];
    let product = json!({"id":"a","price":3,"taxed":6});
    for value in [
        &customer["kept"],
        &customer["main"],
        &customer["spare"],
        &customer["picks"][0],
        &customer["picks"][2],
    ] {
        assert_eq!(*value, product)
    }
    assert_eq!(customer["total"], 8);
    let empty = &results[1].as_ref().unwrap()["customer"];
    assert_eq!([&empty["total"], &empty["fee"]], [2, -1]);
    assert!(results[2].is_err() && results[3].is_err());
    assert_eq!(results[4].as_ref().unwrap()["customer"]["fee"], 2);
}

#[tokio::test]
async fn writes_through_local_names_reach_the_records() {
    let policy = Policy::new(&[
        (
            "customer.kept",
            "{list: customer.companies, product: customer.main}",
        ),
        (
            "customer.seen",
            "local = customer; local.base = 8; local.base",
        ),
        (
            "customer.first",
            "local = customer.companies[0]; local.revenue = 7; local.revenue",
        ),
        (
            "customer.raise",
            "local = customer.main; local.price = 9; local.price",
        ),
        (
            "company.mark",
            "local = company; local.revenue = 5; local.revenue",
        ),
        (
            "company.owner",
            "local = customer; local.base = 6; local.base",
        ),
    ])
    .await;
    let row = json!({"customer":{"base":2,"main":"a","companies":[{"revenue":2},{"revenue":3}]},"product":[{"id":"a","price":1}]});
    for result in policy.run(&[row.clone(), row]).await {
        let result = result.unwrap();
        assert_eq!(result["customer"]["base"], 8);
        assert_eq!(result["product"], json!([{"id":"a","price":9}]));
        assert_eq!(result["customer"]["companies"][0]["revenue"], 7);
        assert_eq!(result["customer"]["companies"][1]["revenue"], 5);
    }
}

#[tokio::test]
async fn a_reference_shows_what_is_written_to_its_record() {
    let policy = Policy::new(&[("product.tier", "product.price + 1")]).await;
    let product = json!([{"id": "a", "price": 1}, {"id": "b", "price": 2}]);
    let rows = [
        json!({"customer": {"base": 1, "main": "a", "picks": ["b", "a", "b"]}, "product": product}),
        json!({"customer": {"base": 1, "spare": "b", "picks": []}, "product": product}),
    ];
    let results = policy.run(&rows).await;
    let customer = &results[0].as_ref().unwrap()["customer"];
    assert_eq!(customer["main"], json!({"id": "a", "price": 1, "tier": 2}));
    assert_eq!(customer["picks"][2]["tier"], 3);
}
