use std::fmt;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Hosted {
    Function,
    Decision,
    Custom,
    OutputSchema,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Overlap {
    Leaf,
    Object,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Refusal {
    Host(Hosted),
    Layout,
    Overlaps { path: Arc<str>, with: Overlap },
    ThroughDynamic(Arc<str>),
    ValueOrObject(Arc<str>),
    MissingStep,
    MissingSwitch,
    NotSwitch,
    IncompleteHistory,
    Mixed(Vec<Refusal>),
    Child(ChildRefusal),
    ChildPlan(Box<Refusal>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ChildRefusal {
    Unresolved,
    Cycle,
    Loop,
    InputField,
    Whole,
    Branches,
    Schemas,
}

impl fmt::Display for ChildRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ChildRefusal::Unresolved => "unresolved",
            ChildRefusal::Cycle => "cycle",
            ChildRefusal::Loop => "loop",
            ChildRefusal::InputField => "input field",
            ChildRefusal::Whole => "whole input",
            ChildRefusal::Branches => "branches",
            ChildRefusal::Schemas => "schemas",
        })
    }
}

impl fmt::Display for Hosted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Hosted::Function => "function",
            Hosted::Decision => "decision",
            Hosted::Custom => "custom",
            Hosted::OutputSchema => "output schema",
        })
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::Host(hosted) => write!(f, "{hosted}"),
            Refusal::Layout => f.write_str("layout"),
            Refusal::Overlaps { path, with } => match with {
                Overlap::Leaf => write!(f, "path {path} overlaps a leaf"),
                Overlap::Object => write!(f, "path {path} overlaps an object"),
            },
            Refusal::ThroughDynamic(path) => write!(f, "read {path} goes through a dynamic value"),
            Refusal::ValueOrObject(path) => write!(f, "read {path} is a value or an object"),
            Refusal::MissingStep => f.write_str("missing step"),
            Refusal::MissingSwitch => f.write_str("missing switch"),
            Refusal::IncompleteHistory => f.write_str("branch history exceeds the plan cache"),
            Refusal::NotSwitch => f.write_str("not a switch"),
            Refusal::Child(why) => write!(f, "child: {why}"),
            Refusal::ChildPlan(inner) => write!(f, "child plan: {inner}"),
            Refusal::Mixed(all) => {
                f.write_str("mixed: ")?;
                for (at, refusal) in all.iter().enumerate() {
                    if at > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{refusal}")?;
                }
                Ok(())
            }
        }
    }
}
