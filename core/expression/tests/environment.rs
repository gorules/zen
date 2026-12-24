mod support;

use serde_json::{json, Value};
use std::fmt::{Display, Formatter};
use support::Place;
use zen_expression::lane::rows::ByRow;
use zen_expression::lane::{Column, Columns, Output, Program, Runner, Slot, Slots, Storage, View};
use zen_expression::{evaluate_expression, ExpressionKind, Variable};

struct Random(u64);
impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }
    fn pick<T: Copy>(&mut self, all: &[T]) -> T {
        all[self.below(all.len())]
    }
    fn target(&mut self) -> Vec<&'static str> {
        let mut path = vec![self.pick(&["a", "b", "c", "a", "b"])];
        for _ in 0..self.pick(&[0, 0, 1, 1, 1, 2]) {
            path.push(self.pick(&["x", "y", "z"]))
        }
        path
    }
    fn read(&mut self) -> Expr {
        let mut steps: Vec<_> = self.target().into_iter().map(Step::Field).collect();
        if self.below(4) == 0 {
            steps.push(Step::Index(self.below(2)))
        }
        if self.below(8) == 0 {
            steps.push(Step::Field(self.pick(&["x", "y"])))
        }
        Expr::Read(self.below(8) == 0, steps)
    }
    fn expr(&mut self, depth: usize) -> Expr {
        let next = depth.saturating_sub(1);
        let kind = if depth == 0 {
            self.below(9)
        } else {
            self.below(22)
        };
        let inner = |random: &mut Self| Box::new(random.expr(next));
        match kind {
            0 => Expr::Literal(self.pick(&["null", "true", "\"text\"", "{}", "[]"])),
            1 | 2 => Expr::Literal(self.pick(&["1", "2", "3"])),
            3 => Expr::Root,
            4..=8 => self.read(),
            9 | 10 => Expr::Array(vec![*inner(self), *inner(self)]),
            11 | 12 => {
                let (x, y) = (*inner(self), *inner(self));
                Expr::Record(vec![(self.pick(&["x", "y"]), x), ("z", y)])
            }
            13 => Expr::Keys(self.record(next)),
            14 => Expr::Values(self.record(next)),
            15 => {
                let key = self.pick(&["0", "1", "\"x\"", "\"a\""]);
                Expr::Fetch(inner(self), key)
            }
            16 => Expr::Or(inner(self), inner(self)),
            17 => Expr::If(inner(self), inner(self), inner(self)),
            18 => Expr::Add(inner(self)),
            19 => Expr::Nested(Box::new(self.script(2, next, true))),
            20 => {
                let list = Expr::Values(self.record(next));
                Expr::Some(Box::new(list), Box::new(self.script(2, next, true)))
            }
            _ => {
                let (list, body) = (inner(self), inner(self));
                let list = match self.below(2) {
                    0 => Expr::Array(vec![*list]),
                    _ => Expr::Values(self.record(next)),
                };
                Expr::Map(Box::new(list), body)
            }
        }
    }
    fn record(&mut self, depth: usize) -> Box<Expr> {
        Box::new(match self.below(4) {
            0 => self.expr(depth),
            1 => Expr::Read(false, vec![Step::Field("a")]),
            _ => Expr::Root,
        })
    }
    fn script(&mut self, writes: usize, depth: usize, ends: bool) -> Script {
        let writes = 1 + self.below(writes);
        Script {
            writes: (0..writes)
                .map(|_| (self.target(), self.expr(depth)))
                .collect(),
            result: ends.then(|| self.expr(depth + 1)),
        }
    }
}

#[derive(Clone, Copy)]
enum Step {
    Field(&'static str),
    Index(usize),
}
enum Expr {
    Literal(&'static str),
    Root,
    Read(bool, Vec<Step>),
    Fetch(Box<Expr>, &'static str),
    Array(Vec<Expr>),
    Record(Vec<(&'static str, Expr)>),
    Keys(Box<Expr>),
    Values(Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    If(Box<Expr>, Box<Expr>, Box<Expr>),
    Add(Box<Expr>),
    Map(Box<Expr>, Box<Expr>),
    Some(Box<Expr>, Box<Script>),
    Nested(Box<Script>),
}
struct Script {
    writes: Vec<(Vec<&'static str>, Expr)>,
    result: Option<Expr>,
}

impl Display for Expr {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Literal(v) => f.write_str(v),
            Self::Root => f.write_str("$root"),
            Self::Read(input, steps) => {
                f.write_str(if *input { "$root" } else { "" })?;
                for (i, step) in steps.iter().enumerate() {
                    match step {
                        Step::Field(k) if i == 0 && !input => f.write_str(k)?,
                        Step::Field(k) => write!(f, ".{k}")?,
                        Step::Index(n) => write!(f, "[{n}]")?,
                    }
                }
                Ok(())
            }
            Self::Fetch(v, key) => write!(f, "({v})[[{key}][0]]"),
            Self::Array(items) => {
                let items: Vec<_> = items.iter().map(Self::to_string).collect();
                write!(f, "[{}]", items.join(", "))
            }
            Self::Record(fields) => {
                let fields: Vec<_> = fields.iter().map(|(k, v)| format!("{k}: {v}")).collect();
                write!(f, "{{{}}}", fields.join(", "))
            }
            Self::Keys(v) => write!(f, "keys({v})"),
            Self::Values(v) => write!(f, "values({v})"),
            Self::Or(a, b) => write!(f, "(({a}) ?? ({b}))"),
            Self::If(test, a, b) => write!(f, "(({test}) == null ? ({a}) : ({b}))"),
            Self::Add(v) => write!(f, "(({v}) + 1)"),
            Self::Map(list, body) => write!(f, "map({list}, [#, {body}])"),
            Self::Some(list, script) => write!(f, "some({list}, ({script}) == null)"),
            Self::Nested(script) => write!(f, "({script})"),
        }
    }
}
impl Display for Script {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        for (i, (path, value)) in self.writes.iter().enumerate() {
            let gap = if i > 0 { "; " } else { "" };
            write!(f, "{gap}{} = {value}", path.join("."))?
        }
        match &self.result {
            Some(v) => write!(f, "; {v}"),
            None => Ok(()),
        }
    }
}

/// Every value is copied when it is read, so nothing is ever shared.
struct Model {
    input: Variable,
    now: Variable,
    result: Variable,
    copies: bool,
}
impl Model {
    fn step(v: &Variable, step: Step) -> Variable {
        let found = match (v, step) {
            (Variable::Object(o), Step::Field(k)) => o.borrow().get_str(k).cloned(),
            (Variable::Array(a), Step::Index(i)) => a.borrow().get(i).cloned(),
            (Variable::String(s), Step::Index(i)) => {
                s.get(i..i + 1).map(|s| Variable::String(s.into()))
            }
            _ => None,
        };
        found.unwrap_or(Variable::Null)
    }
    fn write(target: &Variable, path: &[&'static str], value: Variable, fixed: bool) {
        let (last, parents) = path.split_last().unwrap();
        let mut head = target.clone();
        for &k in parents {
            let map = head.as_object().unwrap();
            let known = map.borrow().get_str(k).cloned();
            head = match known {
                Some(v) if v.is_object() => v,
                Some(_) if fixed => return,
                _ => Variable::empty_object(),
            };
            map.borrow_mut().insert(k.into(), head.clone());
        }
        let map = head.as_object().unwrap();
        map.borrow_mut().insert((*last).into(), value);
    }
    fn eval(&mut self, e: &Expr) -> Option<Variable> {
        Some(match e {
            Expr::Literal(v) => Variable::from(serde_json::from_str::<Value>(v).unwrap()),
            Expr::Root => self.now.deep_clone(),
            Expr::Read(input, steps) => {
                let from = if *input { &self.input } else { &self.now };
                let read = |v, step: &Step| Self::step(&v, *step);
                steps.iter().fold(from.clone(), read).deep_clone()
            }
            Expr::Fetch(v, key) => {
                let step = match *key {
                    "0" => Step::Index(0),
                    "1" => Step::Index(1),
                    key => Step::Field(key.trim_matches('"')),
                };
                Self::step(&self.eval(v)?, step)
            }
            Expr::Array(items) => {
                let items: Option<_> = items.iter().map(|v| self.eval(v)).collect();
                Variable::from_array(items?)
            }
            Expr::Record(fields) => {
                let record = Variable::empty_object();
                let values: Option<Vec<_>> = fields.iter().map(|(_, v)| self.eval(v)).collect();
                for ((k, _), v) in fields.iter().zip(values?).rev() {
                    record.as_object()?.borrow_mut().insert((*k).into(), v);
                }
                record
            }
            Expr::Keys(v) => match self.eval(v)? {
                Variable::Array(a) => {
                    let indices = 0..a.borrow().len();
                    Variable::from_array(indices.map(|i| Variable::Number(i.into())).collect())
                }
                Variable::Object(o) => {
                    let keys = o.borrow();
                    let keys = keys.keys().map(|k| Variable::String(k.clone()));
                    Variable::from_array(keys.collect())
                }
                _ => return None,
            },
            Expr::Values(v) => {
                let record = self.eval(v)?.as_object()?;
                let values = record.borrow().values().cloned().collect();
                Variable::from_array(values)
            }
            Expr::Or(a, b) => match self.eval(a)? {
                Variable::Null => self.eval(b)?,
                v => v,
            },
            Expr::If(test, a, b) => match self.eval(test)? {
                Variable::Null => self.eval(a)?,
                _ => self.eval(b)?,
            },
            Expr::Add(v) => {
                Variable::Number(self.eval(v)?.as_number()? + rust_decimal::Decimal::ONE)
            }
            Expr::Nested(script) => self.run(script)?,
            Expr::Some(list, script) => {
                let list = self.eval(list)?.as_array()?;
                let mut found = false;
                for _ in 0..list.borrow().len() {
                    found = matches!(self.run(script)?, Variable::Null);
                    if found {
                        break;
                    }
                }
                Variable::Bool(found)
            }
            Expr::Map(list, body) => {
                let list = self.eval(list)?.as_array()?;
                let items = list.borrow();
                let pair =
                    |v: &Variable| Some(Variable::from_array(vec![v.clone(), self.eval(body)?]));
                let items: Option<_> = items.iter().map(pair).collect();
                Variable::from_array(items?)
            }
        })
    }
    fn run(&mut self, script: &Script) -> Option<Variable> {
        let outer = std::mem::replace(&mut self.result, Variable::empty_object());
        for (path, e) in &script.writes {
            let value = self.eval(e)?;
            self.copies |= (value.is_object() || value.is_array()) && e.names();
            Self::write(&self.now, path, value.deep_clone(), false);
            Self::write(&self.result, path, value, true);
        }
        let result = std::mem::replace(&mut self.result, outer);
        match &script.result {
            Some(e) => self.eval(e),
            None => Some(result),
        }
    }
}
impl From<&Value> for Model {
    fn from(row: &Value) -> Self {
        Self {
            input: row.into(),
            now: row.into(),
            result: Variable::empty_object(),
            copies: false,
        }
    }
}
impl Expr {
    /// Can the value hold an object or an array that already has a name?
    fn names(&self) -> bool {
        match self {
            Self::Root | Self::Read(..) | Self::Nested(_) => true,
            Self::Literal(_) | Self::Keys(_) | Self::Add(_) | Self::Some(..) => false,
            Self::Fetch(v, _) | Self::Values(v) => v.names(),
            Self::Array(items) => items.iter().any(Self::names),
            Self::Record(fields) => fields.iter().any(|(_, v)| v.names()),
            Self::Or(a, b) | Self::If(_, a, b) | Self::Map(a, b) => a.names() || b.names(),
        }
    }
}

fn rows() -> [Value; 5] {
    [
        json!({"a": [42, {"x": 1}], "b": 7}),
        json!({"a": {"x": 5, "y": [1, 2]}, "c": {"x": {"y": 3}}}),
        json!({"a": "text", "b": {"y": {"x": 1}, "z": null}}),
        json!({"a": null, "b": [[1], "b"], "c": {}}),
        json!({}),
    ]
}

#[test]
fn random_programs_have_plain_value_semantics() {
    let rows = rows();
    let variables = rows.each_ref().map(Variable::from);
    let absent = Value::Null;
    let cells = ["a", "b", "c"].map(|k| rows.each_ref().map(|r| r.get(k).unwrap_or(&absent)));
    let cells = cells.map(|column| column.map(|v| v.into()));
    let present = ["a", "b", "c"].map(|k| rows.each_ref().map(|r| r.get(k).is_some()));
    let bases = cells.each_ref().map(|c| Column::Refs(c));
    let mut columns = Columns::new(rows.len());
    for ((k, base), present) in ["a", "b", "c"].iter().zip(&bases).zip(&present) {
        columns = columns.with(k, Column::Present(base, present))
    }
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    let (mut answers, mut compared) = (0, 0);
    let programs = 30_000;
    for _ in 0..programs {
        let ends = random.below(6) > 0;
        let script = random.script(5, 2, ends);
        let source = script.to_string();
        let expected = rows.each_ref().map(|row| {
            let mut model = Model::from(row);
            let value = model.run(&script).map(|v| v.to_string());
            if !model.copies {
                let v1 = evaluate_expression(&source, row.into());
                assert_eq!(v1.ok().map(|v| v.to_string()), value, "V1: {source} {row}");
                compared += 1
            }
            answers += usize::from(value.is_some());
            value
        });
        let plain = Program::standard(&source).unwrap();
        let stepped = Program::standard_with_steps(&source).unwrap();
        for (row, (variable, expected)) in rows.iter().zip(variables.iter().zip(&expected)) {
            for view in [View::from(row), View::from(variable)] {
                let value = plain.evaluate(view).ok().map(|v| v.to_string());
                assert_eq!(&value, expected, "{source} {row}")
            }
        }
        let views = [&variables[..].into(), &rows[..].into(), &(&columns).into()] as [&View; 3];
        for view in views {
            for (program, steps) in [(&plain, false), (&stepped, true)] {
                let mut slots = Slots::new();
                let mut place = Place(&mut slots, Slot::ROOT);
                let linked = place.compile(&source, ExpressionKind::Standard, steps);
                let mut storage = Storage::new(&slots, rows.len());
                storage.bind_view(Slot::ROOT, *view);
                for bound in [program.bind(*view), linked.link(&storage)] {
                    let (mut runner, mut out) = (Runner::new(), Output::new());
                    match steps {
                        true => runner.run_with_steps(&bound, &mut out),
                        false => runner.run(&bound, &mut out),
                    }
                    for (i, expected) in expected.iter().enumerate() {
                        let value = out.at(i).materialize().to_string();
                        let value = runner.error(i).is_none().then_some(value);
                        assert_eq!(&value, expected, "{source} {} in a batch", rows[i])
                    }
                }
            }
        }
    }
    for (row, variable) in rows.iter().zip(&variables) {
        assert_eq!(&json!(variable), row)
    }
    assert!(answers > programs * 2, "{answers}");
    assert!(compared > programs, "{compared}");
}

#[test]
fn a_null_has_no_fields_to_write() {
    let row = Value::Null;
    for (source, valid) in [("x = 1; x", false), ("x.y = 1", false), ("x", true)] {
        let program = Program::standard(source).unwrap();
        let mut slots = Slots::new();
        let linked = Place(&mut slots, Slot::ROOT).standard(source);
        let mut storage = Storage::new(&slots, 1);
        storage.bind_view(Slot::ROOT, (&row).into());
        let linked = Runner::new().one(&linked.link(&storage)).is_ok();
        assert_eq!(linked, valid, "{source}");
        assert_eq!(program.evaluate(&row).is_ok(), valid, "{source}");
        assert_eq!(evaluate_expression(source, Variable::Null).is_ok(), valid);
    }
}
