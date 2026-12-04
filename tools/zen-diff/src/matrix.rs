use clap::ValueEnum;
use std::fmt;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Depth {
    Quick,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    Flat,
    Lists,
    Nested,
    Structs,
}

impl Layout {
    pub const ALL: [Layout; 4] = [Layout::Flat, Layout::Lists, Layout::Nested, Layout::Structs];

    pub fn name(self) -> &'static str {
        match self {
            Layout::Flat => "flat",
            Layout::Lists => "lists",
            Layout::Nested => "nested",
            Layout::Structs => "structs",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Plain,
    Arrow,
    Native,
}

impl Encoding {
    pub fn name(self) -> &'static str {
        match self {
            Encoding::Plain => "plain",
            Encoding::Arrow => "arrow",
            Encoding::Native => "native",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mode {
    pub family: &'static str,
    pub layout: Option<Layout>,
    pub encoding: Option<Encoding>,
    pub size: Option<usize>,
}

impl Mode {
    pub fn plain(family: &'static str) -> Mode {
        Mode {
            family,
            layout: None,
            encoding: None,
            size: None,
        }
    }

    pub fn sized(family: &'static str, size: usize) -> Mode {
        Mode {
            size: Some(size),
            ..Self::plain(family)
        }
    }

    pub fn columns(family: &'static str, layout: Layout, encoding: Encoding, size: usize) -> Mode {
        Mode {
            family,
            layout: Some(layout),
            encoding: Some(encoding),
            size: Some(size),
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.family)?;
        if let (Some(layout), Some(encoding)) = (self.layout, self.encoding) {
            write!(f, ":{}:{}", layout.name(), encoding.name())?;
        }
        if let Some(size) = self.size {
            write!(f, "@{size}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub sizes: Vec<usize>,
    pub encodings: Vec<Encoding>,
    pub filter: Vec<String>,
    pub cold: usize,
    pub budget: Option<Duration>,
}

impl Plan {
    pub fn new(
        depth: Depth,
        sizes: Option<Vec<usize>>,
        filter: Vec<String>,
        budget: Option<Duration>,
    ) -> Plan {
        let (default, encodings) = match depth {
            Depth::Quick => (vec![17, 65], vec![Encoding::Plain]),
            Depth::Full => (
                vec![17, 65, 1025, 4097],
                vec![Encoding::Plain, Encoding::Arrow, Encoding::Native],
            ),
        };
        Plan {
            sizes: sizes.unwrap_or(default),
            encodings,
            filter,
            cold: 32,
            budget,
        }
    }

    pub fn wants(&self, mode: &Mode) -> bool {
        let name = mode.to_string();
        self.filter.is_empty() || self.filter.iter().any(|f| name.starts_with(f.as_str()))
    }

    pub fn wants_family(&self, family: &str) -> bool {
        self.filter.is_empty()
            || self
                .filter
                .iter()
                .any(|f| f.starts_with(family) || family.starts_with(f.as_str()))
    }

    pub fn sizes(&self, base: usize) -> Vec<usize> {
        let mut sizes = vec![base];
        sizes.extend(self.sizes.iter().copied().filter(|size| *size != base));
        sizes
    }
}

pub struct Families;

impl Families {
    pub const GRAPH: [(&'static str, &'static str); 11] = [
        (
            "single",
            "V2 decision without compile(), rows evaluated one after another",
        ),
        (
            "cold",
            "a fresh V2 decision per row, so each row takes the first-call path",
        ),
        (
            "compiled",
            "V2 decision after compile(), rows one after another",
        ),
        (
            "engine",
            "V2 DecisionEngine with a loader, evaluated by key",
        ),
        (
            "traced",
            "compiled V2 decision with the V1 trace format on; result compared",
        ),
        (
            "traced.legacy",
            "compiled V2 decision with the legacy trace format on",
        ),
        (
            "batch",
            "evaluate_batch on a fresh V2 decision, rows cycled to each size",
        ),
        ("batch.traced", "evaluate_batch with tracing on"),
        (
            "columns.typed",
            "evaluate_columns with the typed tier enabled",
        ),
        (
            "columns.lane",
            "evaluate_columns with the typed tier disabled (lane and hosted only)",
        ),
        (
            "columns.traced",
            "evaluate_columns with the typed tier and tracing on",
        ),
    ];

    pub const POLICY: [(&'static str, &'static str); 7] = [
        ("single", "V2 workspace evaluate"),
        (
            "traced",
            "V2 workspace evaluate with tracing on; output compared",
        ),
        (
            "enhanced",
            "enhance_trace on V2 against enhance_trace on the driver; output compared",
        ),
        (
            "engine",
            "V2 DecisionEngine with the policy in its loader (rows without goals)",
        ),
        (
            "batch",
            "V2 workspace evaluate_batch, rows cycled to each size",
        ),
        (
            "columns.typed",
            "V2 workspace evaluate_columns with the typed tier enabled",
        ),
        (
            "columns.lane",
            "V2 workspace evaluate_columns with the typed tier disabled",
        ),
    ];
}
