//! Rebuilds an execution from the text of its trace and the request. The rules
//! are described in `docs/trace-format.md`.
use serde_json::{json, Map, Value};

type Fields = Map<String, Value>;

/// One node of a graph. A node that failed has no output.
#[derive(Debug, Clone)]
pub struct Node {
    pub id: String,
    pub input: Value,
    pub output: Option<Value>,
    pub calls: Vec<Call>,
}
/// One run of a sub-decision.
#[derive(Debug, Clone)]
pub struct Call {
    pub input: Value,
    pub nodes: Vec<Node>,
}
/// One policy block on the document, or on one member of a list.
#[derive(Debug, Clone)]
pub struct Execution {
    pub block: String,
    pub member: Option<String>,
    pub writes: Vec<(String, Value)>,
    pub reads: Vec<String>,
    pub operands: Vec<String>,
}

fn keys(path: &str) -> impl Iterator<Item = String> + '_ {
    let keys = path.split('/').skip(1);
    keys.map(|key| key.replace("~1", "/").replace("~0", "~"))
}
/// Undoes `$literal`.
pub fn plain(v: &Value) -> Value {
    match v {
        Value::Object(o) => {
            let o = o.get("$literal").and_then(Value::as_object).unwrap_or(o);
            o.iter().map(|(k, v)| (k.clone(), plain(v))).collect()
        }
        Value::Array(list) => list.iter().map(plain).collect(),
        v => v.clone(),
    }
}
/// A list replaces what it is merged over. A scalar changes nothing, and
/// neither does a record which both sides hold as it was in their origin.
pub fn merge(base: Value, next: Value, origins: &[Value]) -> Value {
    fn fields(mut base: Fields, next: Fields, origins: &[Value]) -> Value {
        if base == next && origins.first().and_then(Value::as_object) == Some(&next) {
            return base.into();
        }
        for (key, v) in next {
            let v = match (base.remove(&key), v) {
                (_, Value::Null) => continue,
                (Some(Value::Object(a)), Value::Object(b)) => {
                    let origin = origins.iter().map(|v| &v[&key]).find(|v| v.is_object());
                    fields(a, b, origin.map_or(&[], std::slice::from_ref))
                }
                (_, v) => v,
            };
            base.insert(key, v);
        }
        base.into()
    }
    match (base, next) {
        (Value::Object(base), Value::Object(next)) => fields(base, next, origins),
        (_, next @ (Value::Array(_) | Value::Object(_))) => next,
        (base, _) => base,
    }
}
fn at(v: &Value, path: &str) -> Value {
    let find = |v: &Value, key: String| v.as_object().and_then(|o| o.get(&key)).cloned();
    let found = keys(path).try_fold(v.clone(), |v, key| find(&v, key));
    found.unwrap_or_default()
}
/// Writes below a path, creating the records on the way.
pub fn set(target: &mut Value, path: &str, v: Value) {
    let slot = keys(path).fold(target, |at, key| match at {
        Value::Array(list) => &mut list[key.parse::<usize>().unwrap()],
        at => {
            if !at.is_object() {
                *at = json!({})
            }
            at.as_object_mut()
                .unwrap()
                .entry(key)
                .or_insert(Value::Null)
        }
    });
    *slot = v
}
fn delete(target: &mut Value, path: &str) {
    let (parent, _) = path.rsplit_once('/').unwrap();
    let parent = keys(parent).fold(target, |at, key| match at {
        Value::Array(list) => &mut list[key.parse::<usize>().unwrap()],
        at => &mut at[key],
    });
    let parent = parent.as_object_mut().unwrap();
    parent.remove(&keys(path).last().unwrap());
}

struct Text<'t>(&'t Value);
impl<'t> Text<'t> {
    fn list(&self, key: &str) -> &'t [Value] {
        self.0[key].as_array().map_or(&[], Vec::as_slice)
    }
    fn strings(&self, key: &str) -> Vec<String> {
        let list = self.list(key).iter();
        list.map(|v| v.as_str().unwrap().to_string()).collect()
    }
    /// What the expressions wrote, in order. A path through anything but
    /// a record is ignored.
    fn written(results: &Value) -> Value {
        let mut all = json!({});
        let mut write = |key: &str, v: &Value| {
            let keys: Vec<_> = key.split('.').collect();
            let (last, head) = keys.split_last().unwrap();
            let record = head.iter().try_fold(&mut all, |at, key| {
                let fields = at.as_object_mut()?;
                Some(fields.entry(*key).or_insert_with(|| json!({})))
            });
            if let Some(Value::Object(fields)) = record {
                fields.insert(last.to_string(), plain(v));
            }
        };
        match results {
            Value::Array(list) => {
                for entry in list {
                    write(entry["key"].as_str().unwrap(), &entry["value"])
                }
            }
            results => {
                for (key, v) in results.as_object().unwrap() {
                    write(key, v)
                }
            }
        }
        all
    }
    /// The part of its input a node worked on.
    fn part(&self, key: &str, input: &Value) -> Option<Value> {
        let part = self.0.get(key)?;
        Some(match part["$at"].as_str() {
            Some(path) => at(input, path),
            None => plain(part),
        })
    }
    /// The results of every item of a loop.
    fn rows(&self) -> Vec<Value> {
        let Some(columns) = self.0["resultColumns"].as_object() else {
            return self.list("results").to_vec();
        };
        let len = columns.values().next().unwrap().as_array().unwrap().len();
        let row = |i: usize| columns.iter().map(move |(k, v)| (k.clone(), v[i].clone()));
        (0..len).map(|i| row(i).collect()).collect()
    }
    fn placed(&self, results: Value) -> Value {
        let Some(path) = self.0["resultsAt"].as_str() else {
            return results;
        };
        let mut all = json!({});
        set(&mut all, path, results);
        all
    }
    fn output(&self, input: &Value, items: Option<&Value>) -> Value {
        let results = |over: bool| {
            let Some(items) = items else {
                return self.placed(Self::written(&self.0["results"]));
            };
            let rows = self.rows();
            let items = items.as_array().unwrap();
            assert_eq!(items.len(), rows.len());
            let one = |(item, row): (&Value, &Value)| match over {
                true => merge(item.clone(), Self::written(row), &[]),
                false => Self::written(row),
            };
            self.placed(items.iter().zip(&rows).map(one).collect())
        };
        let Some(output) = self.0.get("output") else {
            return match self.0["type"] == "expression" {
                true => results(false),
                false => input.clone(),
            };
        };
        match output["$from"].as_str() {
            Some("input+results") => return merge(input.clone(), results(false), &[]),
            Some("input+items+results") => return merge(input.clone(), results(true), &[]),
            Some(other) => panic!("{other}"),
            None => {}
        }
        if output.get("$set").is_none() && output.get("$delete").is_none() {
            return plain(output);
        }
        let mut changed = input.clone();
        for path in Text(output).strings("$delete") {
            delete(&mut changed, &path)
        }
        for (path, v) in output["$set"].as_object().into_iter().flatten() {
            set(&mut changed, path, plain(v))
        }
        changed
    }
    fn calls(&self, scope: Value, items: Option<Value>) -> Vec<Call> {
        let call = |(input, body): (Value, &Value)| {
            let nodes = Node::list(&body["nodes"], &input);
            Call { input, nodes }
        };
        if let Some(sub) = self.0.get("sub") {
            return vec![call((scope, sub))];
        }
        let items = items.and_then(|v| v.as_array().cloned());
        let items = items.unwrap_or_default().into_iter();
        let calls = &self.0["loop"];
        if let Value::Array(bodies) = calls {
            return items.zip(bodies).map(call).collect();
        }
        let indices = Text(calls).list("iterationPaths").iter();
        let bodies = indices.map(|i| &calls["paths"][i.as_u64().unwrap() as usize]);
        items.zip(bodies).map(call).collect()
    }
}

impl Node {
    fn list(nodes: &Value, request: &Value) -> Vec<Self> {
        let mut done: Vec<Self> = vec![];
        for node in nodes.as_array().unwrap() {
            let text = Text(node);
            let sent = |node: &Self| node.output.clone().unwrap();
            let first = |v: Value| match v {
                Value::Object(_) | Value::Array(_) => v,
                _ => json!({}),
            };
            let input = match node.get("input") {
                None => done.last().map_or(request.clone(), |n| first(sent(n))),
                Some(v) => match v.get("$merge") {
                    None => plain(v),
                    Some(_) => {
                        let of = |id: &Value| done.iter().find(|n| *id == n.id).map(sent);
                        let mut from = Text(v).list("$merge").iter().map(|id| of(id).unwrap());
                        let head = first(from.next().unwrap());
                        let origins = Text(v).list("$origins").iter();
                        let origins = origins.map(|ids| ids.as_array().unwrap());
                        let origins =
                            origins.map(|ids| ids.iter().map(|id| of(id).unwrap()).collect());
                        let origins = origins.chain(std::iter::repeat_with(Vec::new));
                        from.zip(origins)
                            .fold(head, |all, (next, origins)| merge(all, next, &origins))
                    }
                },
            };
            let failed = node["failed"] == true;
            let items = text.part("items", &input);
            let scope = text.part("scope", &input).unwrap_or(input.clone());
            let output = (!failed).then(|| text.output(&input, items.as_ref()));
            done.push(Self {
                id: node["id"].as_str().unwrap().to_string(),
                calls: text.calls(scope, items),
                input,
                output,
            })
        }
        done
    }
    pub fn read(trace: &Value, request: &Value) -> Vec<Self> {
        Self::list(&trace["nodes"], request)
    }
}

impl Execution {
    pub fn read(trace: &Value) -> Vec<Self> {
        let list = Text(trace).list("executions").iter();
        let absent = Text(trace).strings("absent");
        list.flat_map(|text| Self::items(text, &absent)).collect()
    }
    fn items(text: &Value, absent: &[String]) -> Vec<Self> {
        let none =
            |key: &str| absent.iter().any(|k| k == key) || text[format!("{key}Absent")] == true;
        let (one, all) = (text["member"].as_str(), text["members"].as_str());
        let writes: Vec<(&str, &Value)> = match &text["writes"] {
            Value::Object(all) => all.iter().map(|(k, v)| (k.as_str(), v)).collect(),
            Value::Array(list) => {
                let value = if all.is_some() { "values" } else { "value" };
                let list = list.iter();
                list.map(|w| (w["path"].as_str().unwrap(), &w[value]))
                    .collect()
            }
            _ => vec![],
        };
        let reads = Text(text).strings("reads");
        assert_eq!(reads.is_empty(), none("reads"), "{text}");
        let change = Text(&text["operandKeys"]);
        let gone = change.strings("remove");
        let kept = reads.iter().filter(|path| !gone.contains(path)).cloned();
        let mut operands: Vec<_> = kept.chain(change.strings("add")).collect();
        operands.sort();
        if none("operands") {
            operands.clear()
        }
        let run = |member: Option<String>, writes: Vec<(String, Value)>| Self {
            block: text["block"].as_str().unwrap().to_string(),
            member,
            writes,
            reads: reads.clone(),
            operands: operands.clone(),
        };
        let below = |member: &str, path: &str| {
            let (_, field) = path[1..].split_once('/').unwrap();
            format!("{member}/{field}")
        };
        let Some(list) = all else {
            let place = |path: &str| one.map_or(path.to_string(), |at| below(at, path));
            let writes = writes.iter().map(|(path, v)| (place(path), plain(v)));
            return vec![run(one.map(str::to_string), writes.collect())];
        };
        let indices: Vec<usize> = match text["items"].as_array() {
            Some(items) => items.iter().map(|i| i.as_u64().unwrap() as usize).collect(),
            None => (0..writes[0].1.as_array().unwrap().len()).collect(),
        };
        let item = |(k, i): (usize, usize)| {
            let member = format!("{list}/{i}");
            let writes = writes.iter();
            let writes = writes.map(|(path, v)| (below(&member, path), plain(&v[k])));
            run(Some(member.clone()), writes.collect())
        };
        indices.into_iter().enumerate().map(item).collect()
    }
}
