use crate::support::graph::Graph;
use crate::support::literal::{Kind, Lit, Parser};
use crate::support::policy::Policy;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use zen_engine::model::DecisionContent;
use zen_expression::Variable;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Graph,
    Policy,
}

impl Dialect {
    pub fn name(self) -> &'static str {
        match self {
            Dialect::Graph => "graph",
            Dialect::Policy => "policy",
        }
    }
}

#[derive(Debug, Clone)]
pub enum Expected {
    Value(Variable),
    Error(Option<String>),
}

#[derive(Debug, Clone)]
pub struct Engines {
    pub modes: Vec<String>,
    pub intended: bool,
    pub why: String,
}

impl Engines {
    fn parse(lit: &Lit) -> Engines {
        Engines {
            modes: lit
                .get("modes")
                .and_then(Lit::list)
                .unwrap_or_default()
                .iter()
                .filter_map(|m| m.text().map(str::to_string))
                .collect(),
            intended: lit.flag("intended"),
            why: lit
                .get("why")
                .and_then(Lit::text)
                .unwrap_or_default()
                .to_string(),
        }
    }

    pub fn covers(&self, family: &str) -> bool {
        let spec: &[&str] = match family {
            "single" | "cold" | "compiled" => &["single"],
            "engine" => &["engine"],
            "batch" => &["batch"],
            "batch.traced" => &["batch", "traced"],
            "traced" | "traced.legacy" | "enhanced" => &["traced"],
            "columns.traced" => &["columnar", "traced"],
            _ if family.starts_with("columns") => &["columnar"],
            _ => &[],
        };
        spec.iter().any(|mode| self.modes.iter().any(|m| m == mode))
    }
}

#[derive(Debug, Clone, Default)]
pub struct Origin {
    pub line: Option<usize>,
    pub expected: Option<Expected>,
    pub note: Option<String>,
    pub engines: Option<Engines>,
}

#[derive(Debug, Clone)]
pub struct Row {
    pub input: Variable,
    pub goals: Vec<Arc<str>>,
    pub origin: Origin,
}

impl Row {
    pub fn plain(input: Variable) -> Row {
        Row {
            input,
            goals: Vec::new(),
            origin: Origin::default(),
        }
    }

    pub fn fresh(&self) -> Variable {
        self.input.depth_clone(usize::MAX)
    }
}

#[derive(Debug, Clone)]
pub struct Case {
    pub name: String,
    pub source: String,
    pub dialect: Dialect,
    pub content: Value,
    pub documents: Vec<(String, Value)>,
    pub root: Option<PathBuf>,
    pub file: Option<String>,
    pub ungated: bool,
    pub rows: Vec<Row>,
}

pub struct Request<'a> {
    pub path: &'a Path,
    pub rows: Option<&'a Path>,
    pub suite: Option<&'a str>,
    pub goals: Option<&'a [String]>,
    pub root: Option<&'a Path>,
}

impl Case {
    pub fn load(request: &Request) -> Result<Vec<Case>> {
        let text = std::fs::read_to_string(request.path)
            .with_context(|| format!("reading {}", request.path.display()))?;
        let base = request
            .path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let source = request.path.display().to_string();
        let mut cases = match Self::raw(&text) {
            Some(content) => vec![Self::from_raw(request, &source, &base, content)?],
            None => Self::suites(&text, &source, &base)?,
        };
        if let Some(only) = request.suite {
            cases.retain(|case| case.name.contains(only));
        }
        if let Some(rows) = request.rows {
            let rows = Rows::file(rows)?;
            for case in &mut cases {
                case.rows = rows.iter().cloned().map(Row::plain).collect();
            }
        }
        if let Some(goals) = request.goals {
            let goals: Vec<Arc<str>> = goals.iter().map(|g| Arc::from(g.as_str())).collect();
            for row in cases.iter_mut().flat_map(|case| case.rows.iter_mut()) {
                row.goals.clone_from(&goals);
            }
        }
        if cases.is_empty() {
            bail!("{source}: no case matched");
        }
        if let Some(empty) = cases.iter().find(|case| case.rows.is_empty()) {
            bail!("{}: no input rows; add `rows` or pass --rows", empty.source);
        }
        Ok(cases)
    }

    pub fn nondeterministic(&self) -> Vec<&'static str> {
        let text = std::iter::once(&self.content)
            .chain(self.documents.iter().map(|(_, document)| document))
            .map(Value::to_string)
            .collect::<String>();
        ["rand(", "Math.random", "Date.now", "new Date()"]
            .into_iter()
            .filter(|needle| text.contains(needle))
            .collect()
    }

    fn raw(text: &str) -> Option<DecisionContent> {
        let value: Value = serde_json::from_str(text).ok()?;
        let object = value.as_object()?;
        if ["graph", "policy", "rows", "cases"]
            .iter()
            .any(|key| object.contains_key(*key))
        {
            return None;
        }
        serde_json::from_value(value).ok()
    }

    fn from_raw(
        request: &Request,
        source: &str,
        base: &Path,
        content: DecisionContent,
    ) -> Result<Case> {
        let dialect = match &content {
            DecisionContent::Graph(_) => Dialect::Graph,
            DecisionContent::Policy(_) => Dialect::Policy,
        };
        let root = request
            .root
            .map(Path::to_path_buf)
            .unwrap_or_else(|| base.to_path_buf());
        let file = request
            .path
            .strip_prefix(&root)
            .ok()
            .map(|p| p.to_string_lossy().to_string());
        Ok(Case {
            name: request
                .path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default(),
            source: source.to_string(),
            dialect,
            content: serde_json::to_value(&content)?,
            documents: Vec::new(),
            root: Some(root),
            file,
            ungated: false,
            rows: Vec::new(),
        })
    }

    fn suites(text: &str, source: &str, base: &Path) -> Result<Vec<Case>> {
        let document = Parser::document(text).map_err(|e| anyhow!("{source}: {e}"))?;
        let suites: Vec<&Lit> = match document.as_slice() {
            [single] if single.list().is_some() => {
                single.list().unwrap_or_default().iter().collect()
            }
            many => many.iter().collect(),
        };
        suites
            .into_iter()
            .filter(|lit| lit.get("graph").is_some() || lit.get("policy").is_some())
            .map(|lit| Self::suite(lit, source, base))
            .collect()
    }

    fn suite(lit: &Lit, source: &str, base: &Path) -> Result<Case> {
        let name = lit
            .get("name")
            .and_then(Lit::text)
            .map(str::to_string)
            .unwrap_or_else(|| format!("line {}", lit.line));
        let fail = |e: String| anyhow!("{source} [{name}]: {e}");
        let (dialect, content, extra) = match (lit.get("graph"), lit.get("policy")) {
            (Some(graph), _) => (
                Dialect::Graph,
                Graph::expand(graph).map_err(fail)?,
                "decisions",
            ),
            (None, Some(policy)) => (
                Dialect::Policy,
                Policy::expand(policy).map_err(fail)?,
                "policies",
            ),
            (None, None) => return Err(fail("needs `graph` or `policy`".into())),
        };
        let documents = lit
            .get(extra)
            .and_then(Lit::map)
            .unwrap_or_default()
            .iter()
            .map(|(key, doc)| {
                let expanded = match (dialect, doc.get("policy"), doc.get("graph")) {
                    (_, Some(policy), _) => Policy::expand(policy),
                    (_, None, Some(graph)) => Graph::expand(graph),
                    (Dialect::Graph, None, None) => Graph::expand(doc),
                    (Dialect::Policy, None, None) => Policy::expand(doc),
                };
                expanded
                    .map(|value| (key.clone(), value))
                    .map_err(|e| fail(format!("{extra}.{key}: {e}")))
            })
            .collect::<Result<Vec<_>>>()?;
        let goals: Vec<Arc<str>> = Self::texts(lit.get("goals"));
        let mut rows: Vec<Row> = match lit.get("rows") {
            None => Vec::new(),
            Some(Lit {
                kind: Kind::Text(file),
                ..
            }) => Rows::file(&base.join(file))?
                .into_iter()
                .map(Row::plain)
                .collect(),
            Some(Lit {
                kind: Kind::List(items),
                ..
            }) => items
                .iter()
                .map(|item| Row::plain(item.variable()))
                .collect(),
            Some(other) => {
                return Err(fail(format!(
                    "line {}: `rows` must be a list or a file name",
                    other.line
                )))
            }
        };
        for row in &mut rows {
            row.goals.clone_from(&goals);
        }
        for case in lit.get("cases").and_then(Lit::list).unwrap_or_default() {
            rows.push(Self::case(case, &goals).map_err(fail)?);
        }
        Ok(Case {
            name,
            source: source.to_string(),
            dialect,
            content,
            documents,
            root: None,
            file: None,
            ungated: lit.get("diagnostics").is_some(),
            rows,
        })
    }

    fn texts(lit: Option<&Lit>) -> Vec<Arc<str>> {
        lit.and_then(Lit::list)
            .unwrap_or_default()
            .iter()
            .filter_map(|g| g.text().map(Arc::from))
            .collect()
    }

    fn case(lit: &Lit, goals: &[Arc<str>]) -> Result<Row, String> {
        let (input, output, note, own) = match &lit.kind {
            Kind::List(parts) => match parts.as_slice() {
                [input] => (input, None, None, None),
                [input, output] => (input, Some(output), None, None),
                [input, output, note] => (input, Some(output), Some(note), None),
                _ => {
                    return Err(format!(
                        "line {}: case must be [input, output?, note?]",
                        lit.line
                    ))
                }
            },
            Kind::Map(_) => (
                lit.get("input")
                    .ok_or_else(|| format!("line {}: case needs `input`", lit.line))?,
                lit.get("output"),
                lit.get("note"),
                lit.get("goals"),
            ),
            _ => return Err(format!("line {}: case must be a list or object", lit.line)),
        };
        let expected = output.map(|output| match output.text() {
            Some(text) if text.starts_with("!error") => {
                let detail = text
                    .trim_start_matches("!error")
                    .trim_start_matches(':')
                    .trim();
                Expected::Error((!detail.is_empty()).then(|| detail.to_string()))
            }
            _ => Expected::Value(output.variable()),
        });
        let goals = match own {
            Some(own) => Self::texts(Some(own)),
            None => goals.to_vec(),
        };
        Ok(Row {
            input: input.variable(),
            goals,
            origin: Origin {
                line: Some(lit.line),
                expected,
                note: note.and_then(Lit::text).map(str::to_string),
                engines: lit.get("engines").map(Engines::parse),
            },
        })
    }
}

pub struct Rows;

impl Rows {
    pub fn file(path: &Path) -> Result<Vec<Variable>> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let extension = path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        match extension.as_str() {
            "jsonl" | "ndjson" => Self::lines(&text, path),
            "csv" => Self::csv(&text, path),
            "json" => match serde_json::from_str::<Value>(&text)
                .with_context(|| format!("parsing {}", path.display()))?
            {
                Value::Array(items) => Ok(items.into_iter().map(Variable::from).collect()),
                other => Ok(vec![Variable::from(other)]),
            },
            _ => {
                let document =
                    Parser::document(&text).map_err(|e| anyhow!("{}: {e}", path.display()))?;
                Ok(match document.as_slice() {
                    [single] if single.list().is_some() => single
                        .list()
                        .unwrap_or_default()
                        .iter()
                        .map(Lit::variable)
                        .collect(),
                    many => many.iter().map(Lit::variable).collect(),
                })
            }
        }
    }

    fn lines(text: &str, path: &Path) -> Result<Vec<Variable>> {
        text.lines()
            .enumerate()
            .filter(|(_, line)| !line.trim().is_empty())
            .map(|(at, line)| {
                serde_json::from_str::<Value>(line)
                    .map(Variable::from)
                    .with_context(|| format!("{}:{}", path.display(), at + 1))
            })
            .collect()
    }

    fn csv(text: &str, path: &Path) -> Result<Vec<Variable>> {
        let mut reader = csv::ReaderBuilder::new()
            .flexible(true)
            .from_reader(text.as_bytes());
        let headers: Vec<String> = reader
            .headers()
            .with_context(|| format!("{}: header", path.display()))?
            .iter()
            .map(str::to_string)
            .collect();
        reader
            .records()
            .enumerate()
            .map(|(at, record)| {
                let record = record.with_context(|| format!("{}:{}", path.display(), at + 2))?;
                let mut row = Value::Object(Map::new());
                for (header, cell) in headers.iter().zip(record.iter()) {
                    if cell.is_empty() {
                        continue;
                    }
                    let value = serde_json::from_str::<Value>(cell)
                        .unwrap_or_else(|_| Value::String(cell.to_string()));
                    Self::insert(&mut row, header, value);
                }
                Ok(Variable::from(row))
            })
            .collect()
    }

    fn insert(row: &mut Value, path: &str, value: Value) {
        let mut parts = path.split('.').peekable();
        let mut at = row;
        while let Some(part) = parts.next() {
            let Value::Object(map) = at else {
                return;
            };
            if parts.peek().is_none() {
                map.insert(part.to_string(), value);
                return;
            }
            at = map
                .entry(part.to_string())
                .or_insert_with(|| Value::Object(Map::new()));
        }
    }
}
