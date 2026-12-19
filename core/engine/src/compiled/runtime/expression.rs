//! Lane owns expression semantics. Freeze the answers once, while we still
//! have the unspecialized program. Neither specialization nor an input mask
//! may erase a possible write or draw. The frontend can provide Lane code,
//! never the answers. Cloning a graph or importing a table keeps the proof.
use super::*;
use ahash::HashMap;
use zen_expression::functions::{FunctionKind, InternalFunction};
use zen_expression::lane::{Binding, Op as Lane, Program as Code};
use zen_expression::ExpressionKind;

mod shape;
pub(super) use shape::Signature;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Time {
    Timeless,
    Clock,
    Draw,
}

// Row materialization and the ability to project a caller are different.
// For example, a local assignment requires ordered row execution, but may
// read exclusively from a finite set of named inputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    Columns,
    Ordered,
    Dynamic,
    Local,
    Shared,
    SharedLocal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Items {
    Plain,
    Escaping,
    Consumed,
    Projected,
}

#[derive(Debug)]
struct Input {
    key: Key,
    items: Items,
    length_only: bool,
}

// A single column can have several Lane sites, and a single site can
// contribute several type hints (list, element, element fields). Number
// each independently. These arrays survive linking, cloning and fusion.
#[derive(Debug)]
struct Operands {
    positions: layout::Site<layout::Reads>,
    columns: Box<[Input]>,
    sites: Box<[Binding]>,
    hints: shape::Plan,
}

#[derive(Clone, Debug)]
pub(crate) struct Expression {
    lane: LaneProgram,
    operands: Arc<Operands>,
    time: Time,
    scope: Scope,
    check_receiver: bool,
    root: bool,
    unnamed: bool,
    empty_path: bool,
    scalar: bool,
    indexed: bool,
    projected: bool,
    reference: bool,
}

impl From<LaneProgram> for Expression {
    fn from(lane: LaneProgram) -> Self {
        let p = lane.program();
        let time = if p.draws {
            Time::Draw
        } else if p.timeless() {
            Time::Timeless
        } else {
            Time::Clock
        };
        let scope = match (p.shared_writes, p.writes_env) {
            (true, true) => Scope::SharedLocal,
            (true, false) => Scope::Shared,
            (false, true) => Scope::Local,
            // Lane seals a program against its named sites in finish().
            // This is needs_rows for exactly the bindings we construct.
            _ if p.opaque() => Scope::Dynamic,
            _ if p.needs_scope() => Scope::Ordered,
            _ => Scope::Columns,
        };
        let root = (0..).map_while(|i| lane.effects(i)).any(|e| e.reads_root());
        let mut unnamed = false;
        let mut reference = false;
        let mut empty_path = false;
        let mut indices = HashMap::default();
        let mut columns = Vec::new();
        let mut sites = Vec::with_capacity(p.site_keys.len());
        let usage = Usage::inspect(p);
        for (at, key) in p.read_sites().enumerate() {
            let Some(key) = key else {
                unnamed = true;
                sites.push(Binding::Row);
                continue;
            };
            let index = *indices.entry(key).or_insert_with(|| {
                empty_path |= key.is_empty();
                reference |= key == "$" || key.starts_with("$.");
                // Only a closure or segmented fold can read item fields.
                // Avoid Lane's per-source escape walk on wide scalar programs.
                let items = if usage.items {
                    match p.source_items(key) {
                        Some(items)
                            if !items.escapes && !items.loaded && !items.fields.is_empty() =>
                        {
                            Items::Projected
                        }
                        Some(items) if !items.escapes => Items::Consumed,
                        _ => Items::Escaping,
                    }
                } else {
                    Items::Plain
                };
                columns.push(Input {
                    key: key.into(),
                    items,
                    length_only: true,
                });
                columns.len() - 1
            });
            columns[index].length_only &= usage.lengths.get(at) == Some(&true);
            sites.push(Binding::Column(index));
        }
        let indexed = scope == Scope::Columns && !root && columns.len() == 1 && usage.indexed;
        let projected = indexed
            || (scope == Scope::Columns
                && !root
                && !columns.is_empty()
                && columns.iter().all(|c| c.items == Items::Projected));
        let operands = Arc::new(Operands {
            positions: Default::default(),
            columns: columns.into_boxed_slice(),
            sites: sites.into_boxed_slice(),
            hints: shape::Plan::link(&p.keys, &indices),
        });
        Self {
            time,
            scope,
            check_receiver: p.sites != 0 && !p.shared_writes && !p.writes_env,
            root,
            unnamed,
            empty_path,
            scalar: p.scalar_outputs(),
            indexed,
            projected,
            reference: reference && matches!(lane.kind(), ExpressionKind::Standard),
            operands,
            lane,
        }
    }
}

// Only a column-bound expression can be assigned physical register inputs.
// Scope-free does not imply repeatable: a draw can bind columns in a table.
#[derive(Clone, Copy)]
pub(super) struct ColumnExpression<'a>(&'a Expression);

impl<'a> ColumnExpression<'a> {
    pub fn lane(self) -> &'a LaneProgram {
        &self.0.lane
    }

    pub fn reads(self) -> impl Iterator<Item = &'a str> {
        self.0.reads()
    }
}

impl Expression {
    pub(crate) fn lane(&self) -> &LaneProgram {
        &self.lane
    }

    pub(crate) fn reads(&self) -> impl Iterator<Item = &str> {
        self.operands.columns.iter().map(|input| input.key.as_ref())
    }

    pub(super) fn positions(&self, input: &Data<'_>) -> layout::Bound<layout::Reads> {
        self.operands.positions.bind(&input.fields, || {
            layout::count("Lane positions bound", self.operands.columns.len());
            self.reads().map(|key| input.resolve(key)).collect()
        })
    }

    pub(super) fn sites(&self) -> &[Binding] {
        &self.operands.sites
    }

    pub(super) fn signature<'d>(
        &self,
        columns: &zen_expression::lane::Columns<'_>,
        kinds: &mut Signature,
        descriptor: impl Fn(usize) -> Option<&'d Descriptor>,
    ) {
        self.operands.hints.signature(columns, kinds, descriptor);
    }

    pub(crate) fn unnamed(&self) -> bool {
        self.unnamed
    }

    pub(crate) fn escaping_inputs(&self) -> impl Iterator<Item = &str> {
        self.operands
            .columns
            .iter()
            .filter(move |c| match c.items {
                // Only the policy member-order linker needs this stronger
                // distinction for an ordinary read (e.g. a null test).
                Items::Plain => self
                    .lane
                    .program()
                    .source_items(&c.key)
                    .is_none_or(|s| s.escapes),
                Items::Escaping => true,
                _ => false,
            })
            .map(|c| c.key.as_ref())
    }

    pub(super) fn origins(&self) -> impl Iterator<Item = &Key> {
        self.operands
            .columns
            .iter()
            .filter(move |c| self.projected || c.items != Items::Projected)
            .map(|c| &c.key)
    }

    pub(crate) fn path(&self) -> Option<&str> {
        self.lane.path()
    }

    pub(crate) fn root(&self) -> bool {
        self.root
    }

    pub(crate) fn shared(&self) -> bool {
        matches!(self.scope, Scope::Shared | Scope::SharedLocal)
    }

    pub(super) fn check_receiver(&self) -> bool {
        self.check_receiver
    }

    pub(super) fn mutable(&self) -> bool {
        matches!(
            self.scope,
            Scope::Local | Scope::Shared | Scope::SharedLocal
        )
    }

    pub(super) fn materialize(&self) -> bool {
        !matches!(self.scope, Scope::Columns | Scope::Ordered)
    }

    pub(super) fn draws(&self) -> bool {
        self.time == Time::Draw
    }

    // The clock is fixed within an activation. Diagnostics may inspect
    // skipped clock predicates but must never advance a stream or assign.
    pub(super) fn diagnostic(&self) -> bool {
        !self.mutable() && !self.draws()
    }

    pub(super) fn repeatable(&self) -> bool {
        self.time == Time::Timeless && !self.mutable()
    }

    pub(super) fn indexable(&self) -> bool {
        self.scope == Scope::Columns && !self.draws() && !self.reference
    }

    pub(super) fn columns(&self) -> Option<ColumnExpression<'_>> {
        // Unnamed sites can be local operations (e.g. Field after Fetch).
        // Lane's scope proof accounts for those internal reads.
        (self.scope == Scope::Columns && !self.empty_path).then_some(ColumnExpression(self))
    }

    pub(super) fn projectable(&self) -> bool {
        !self.opaque_inputs()
            && !self.empty_path
            && matches!(
                self.scope,
                Scope::Columns | Scope::Local | Scope::SharedLocal
            )
    }

    pub(super) fn length_only(&self, column: usize) -> bool {
        self.operands.columns[column].length_only
    }

    pub(super) fn scalar(&self) -> bool {
        self.scalar
    }

    pub(super) fn opaque_inputs(&self) -> bool {
        self.root || self.unnamed
    }

    pub(super) fn projected_items(&self) -> bool {
        self.projected
    }

    // Policy knows which destinations may later receive descendant writes.
    // An indexed field can expose its result, never its containing item.
    pub(crate) fn exposures(
        &self,
        destination_aliases: bool,
    ) -> impl Iterator<Item = (&str, bool)> {
        let expose = self.shared() || !self.scalar && (destination_aliases || !self.indexed);
        self.operands.columns.iter().map(move |input| {
            (
                input.key.as_ref(),
                expose && input.items != Items::Projected,
            )
        })
    }
}

#[derive(Default)]
struct Usage {
    lengths: Vec<bool>,
    indexed: bool,
    items: bool,
}

impl Usage {
    fn inspect(p: &Code) -> Self {
        let mut usage = Self::default();
        let mut indexed = false;
        let mut eligible = true;
        let mut reads = 0;
        // Closure bodies share their parent's site numbers. Every named
        // site, including reads inside a closure, contributes to the proof
        // for its column. Only direct (possibly guarded) Len can skip items.
        let mut pending: smallvec::SmallVec<[(&Code, bool); 4]> = smallvec::smallvec![(p, true)];
        while let Some((body, outer)) = pending.pop() {
            for (i, step) in body.steps.iter().enumerate() {
                match &step.op {
                    Lane::Closure(c) => {
                        usage.items = true;
                        pending.push((&c.body, false));
                    }
                    Lane::Fold(_) => usage.items = true,
                    Lane::LoadCall(call)
                        if matches!(call.kind, FunctionKind::Internal(InternalFunction::Len)) =>
                    {
                        if usage.lengths.is_empty() {
                            usage.lengths.resize(p.site_keys.len(), false);
                        }
                        usage.lengths[call.site as usize] = true;
                        reads += usize::from(outer);
                    }
                    // A single Fetch followed by a field load can expose
                    // the result, never its containing item.
                    Lane::Fetch {
                        dst,
                        source: Some(site),
                        ..
                    } if outer => {
                        eligible &= !indexed
                            && p.site_keys.get(*site as usize).is_some_and(Option::is_some)
                            && matches!(p.steps.get(i + 1).map(|s| &s.op),
                                Some(Lane::Field { src, .. }) if src == dst);
                        indexed = true;
                        reads += 2;
                    }
                    _ => {}
                }
            }
        }
        usage.indexed = eligible && indexed && reads == p.site_keys.len();
        usage
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zen_expression::lane::Binding::{Column, Row};

    #[test]
    fn sites_keep_instruction_order_but_registers_resolve_each_key_once() {
        let expression =
            Expression::from(LaneProgram::standard("len(xs) + n + len(xs ?? [])").unwrap());
        assert_eq!(expression.sites(), &[Column(0), Column(1), Column(0)]);
        assert!(expression.length_only(0));
        assert!(!expression.length_only(1));
        let mut keys = Vec::new();
        let args = registers::Arguments::link(expression.columns().unwrap(), |key| {
            keys.push(key.to_owned());
            registers::Reg(keys.len())
        });
        assert_eq!(keys, ["xs", "n"]);
        assert_eq!(args.columns(), &[registers::Reg(1), registers::Reg(2)]);
        let cloned = expression.clone();
        assert!(Arc::ptr_eq(&expression.operands, &cloned.operands));

        let mixed = Expression::from(
            LaneProgram::compile_many(&[("n", "len(xs)"), ("list", "xs")], false).unwrap(),
        );
        assert_eq!(mixed.reads().collect::<Vec<_>>(), ["xs"]);
        assert!(!mixed.length_only(0));
        let nested = Expression::from(LaneProgram::standard("map(items, #.v + len(xs))").unwrap());
        assert!(nested.sites().contains(&Row));
        assert_eq!(nested.reads().collect::<Vec<_>>(), ["items", "xs"]);
        assert!(nested.length_only(1));
        let both =
            Expression::from(LaneProgram::standard("map(items, #.v + len(xs) + xs[0])").unwrap());
        assert_eq!(both.reads().collect::<Vec<_>>(), ["items", "xs"]);
        assert!(!both.length_only(1));
    }
}
