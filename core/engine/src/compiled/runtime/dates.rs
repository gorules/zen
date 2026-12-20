//! A date's original spelling belongs to the declaring schema.
//! An immutable Lane computation can forward a declared date, but cannot
//! introduce one. A validation or an opaque producer invalidates the proof.
//! Track versions before fusion, alongside the other call effects.
use super::*;
use ahash::HashMap;

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum State {
    #[default]
    Inspect,
    // The public graph boundary and child entries normalize their inputs.
    // A raw program entry or a demanded writer makes no such promise.
    Input,
    Ready,
}

impl State {
    fn ready(self, input: bool) -> bool {
        self == Self::Ready || input && self == Self::Input
    }
}

#[derive(Clone, Default)]
pub(super) struct Version {
    whole: State,
    rest: State,
    // A known write can invalidate one root without affecting the others.
    // Reads of the enclosing record still use the weakest guarantee.
    fields: Option<Arc<HashMap<Key, State>>>,
}

impl Version {
    fn uniform(whole: State) -> Self {
        Self {
            whole,
            rest: whole,
            fields: None,
        }
    }

    fn field(&self, key: &str) -> State {
        if key.is_empty() || key.contains('\\') {
            return self.whole;
        }
        self.fields
            .as_ref()
            .and_then(|fields| fields.get(data::head(key)).copied())
            .unwrap_or(self.rest)
    }

    fn entered(mut self) -> Self {
        if self.whole != State::Inspect {
            return Self::uniform(State::Ready);
        }
        let promote = |state: &mut State| {
            if *state == State::Input {
                *state = State::Ready;
            }
        };
        promote(&mut self.rest);
        if let Some(fields) = &mut self.fields {
            if fields.values().any(|&s| s == State::Input) {
                Arc::make_mut(fields).values_mut().for_each(promote);
            }
        }
        self
    }

    fn patch(mut self, action: &Action, patch: Self) -> Self {
        // Patch equality can keep the old handle even for known writes.
        // The guarantee is the intersection of both source versions.
        if patch.whole == State::Ready || self.fields.is_none() && self.whole <= patch.whole {
            return self;
        }
        let write = |base: &mut Self, path: &str, state: State| {
            let key = data::head(path);
            if key.is_empty() || path.contains('\\') {
                *base = Self::uniform(base.whole.min(state));
            } else if state < base.field(key) {
                base.whole = base.whole.min(state);
                let fields = base.fields.get_or_insert_with(Default::default);
                Arc::make_mut(fields).insert(Key::from(key), state);
            }
        };
        match (&action.publish.path, &action.op) {
            (Some(path), _) if !path.is_empty() => write(&mut self, path, patch.whole),
            (_, Op::Compute(c)) if action.map.is_none() && !c.outputs.is_empty() => {
                for key in &c.outputs {
                    write(&mut self, key, patch.field(key));
                }
            }
            _ => return Self::uniform(self.whole.min(patch.whole)),
        }
        self
    }

    fn select(&self, action: &Action) -> Self {
        if action.map.as_ref().is_some_and(|map| map.name.is_some()) {
            return Self::default();
        }
        let path = match &action.select {
            Some(Selector::Expr(_)) => return Self::default(),
            Some(Selector::List { path, .. }) => path.as_ref(),
            Some(Selector::Path(program)) => program.path().expect("linked path"),
            None => match &action.map {
                Some(map) => map.path.as_ref(),
                None => return self.clone(),
            },
        };
        Self::uniform(self.field(path))
    }

    fn compute(&self, compute: &Compute) -> Self {
        let p = &compute.program;
        if p.columns().is_none() || !p.projectable() {
            return Self::default();
        }
        let inputs = p
            .reads()
            .map(|key| self.field(key))
            .min()
            .unwrap_or(State::Ready);
        if inputs == State::Ready {
            return Self::uniform(inputs);
        }
        let keys = &compute.outputs;
        if keys.len() < 2
            || keys.len() != p.lane().program().output_count()
            || keys.iter().any(|key| !zen_types::path::DotPath::plain(key))
        {
            return Self::uniform(inputs);
        }
        let mut fields = HashMap::default();
        for (i, key) in keys.iter().enumerate() {
            // Type hints can still accept boxed values. Use the original
            // dependencies, including reads hidden behind guarded paths.
            let state = if p
                .lane()
                .effects(i)
                .is_some_and(|e| !e.reads_environment() && !e.reads_dollar() && !e.reads_root())
            {
                State::Ready
            } else {
                p.lane()
                    .output_read(i)
                    .map_or(inputs, |(key, _)| self.field(&key))
            };
            if fields.insert(key.clone(), state).is_some() {
                return Self::uniform(inputs);
            }
        }
        let whole = fields.values().copied().min().unwrap_or(inputs);
        fields.retain(|_, state| *state > whole);
        Self {
            whole,
            rest: whole,
            fields: (!fields.is_empty()).then(|| Arc::new(fields)),
        }
    }
}

pub(super) fn link(
    steps: &mut [LinkedStep],
    result: Slot,
    known: &[Option<effects::Effects>],
) -> Version {
    let mut versions = HashMap::default();
    versions.insert(Slot::INPUT, Version::uniform(State::Input));
    for step in steps {
        let a = &step.action;
        if a.gate.is_some() || a.history.needed() || !a.needs.is_empty() {
            versions.insert(a.dst, Version::default());
            continue;
        }
        let parent = match step.plan.input {
            plan::Input::Slot(id, _)
            | plan::Input::Join(id, _)
            | plan::Input::Arm(id, _, _)
            | plan::Input::Sink(id, ..) => versions.get(&id).cloned().unwrap_or_default(),
            _ => {
                let mut state = State::Ready;
                a.src.reads(|id| {
                    state = state.min(versions.get(&id).map_or(State::Inspect, |v| v.whole))
                });
                Version::uniform(state)
            }
        };
        let argument = parent.select(a);
        let mut output = match &a.op {
            Op::Call(target) => {
                step.dates = Argument::link(argument);
                // The call normalizes its own input even on a raw parent.
                known[target.0]
                    .as_ref()
                    .expect("linked child")
                    .normalized_return
                    .clone()
            }
            Op::Compute(compute) => argument.compute(compute),
            _ if matches!(step.plan.view, plan::ResultView::Parent) => parent.clone(),
            _ => Version::default(),
        };
        if a.publish.mode != Write::Replace {
            output = parent.patch(a, output);
        } else if a.publish.path.is_some() || a.map.is_some() {
            output = Version::uniform(output.whole);
        }
        versions.insert(a.dst, output);
    }
    versions.remove(&result).unwrap_or_default().entered()
}

// A mixed argument uses fixed offsets in an embedded register interval
// and layout-bound offsets in a Data argument. Neither stores a value,
// a selection, nor the entry convention of a previous activation.
#[derive(Default)]
pub(super) struct Argument {
    whole: State,
    mixed: Option<Box<Mixed>>,
}

struct Mixed {
    version: Version,
    registers: Option<Checks>,
    fields: layout::Site<Checks>,
}

struct Checks {
    raw: layout::Slots,
    entered: layout::Slots,
}

impl Argument {
    fn link(version: Version) -> Self {
        Self {
            whole: version.whole,
            mixed: version.fields.is_some().then(|| {
                Box::new(Mixed {
                    version,
                    registers: None,
                    fields: Default::default(),
                })
            }),
        }
    }

    pub fn registers(&mut self, first: &LinkedStep) {
        if let Some(plan) = &mut self.mixed {
            let Op::Compute(c) = &first.action.op else {
                unreachable!("replacing child")
            };
            plan.registers = Some(plan.resolve(c.program.reads()));
        }
    }

    pub fn bind(&self, input: bool) -> Bound<'_> {
        Bound { plan: self, input }
    }
}

impl Mixed {
    fn resolve<'k>(&self, keys: impl Iterator<Item = &'k str>) -> Checks {
        let mut checks = Checks {
            raw: Default::default(),
            entered: Default::default(),
        };
        for (i, key) in keys.enumerate() {
            let state = self.version.field(key);
            if !state.ready(false) {
                checks.raw.push(i);
                if !state.ready(true) {
                    checks.entered.push(i);
                }
            }
        }
        checks
    }
}

#[derive(Clone, Copy)]
pub(super) struct Bound<'p> {
    plan: &'p Argument,
    input: bool,
}

impl Bound<'_> {
    pub fn ready(self) -> bool {
        self.plan.whole.ready(self.input)
    }

    pub fn prepare(self, data: &mut Data<'_>) {
        use crate::compiled::shred::Normalizer;
        let mut count = 0;
        if !self.ready() {
            let mut apply = |field: &mut crate::compiled::leaf::Leaf<'_>| {
                if Normalizer::may_convert(field) {
                    count += 1;
                    Census::domain("child argument rows normalized", field.len(), 0);
                    Normalizer::normalize(field);
                }
            };
            if let Some(plan) = &self.plan.mixed {
                let positions = plan.fields.bind(&data.fields, || {
                    layout::count("date argument positions bound", data.fields.len());
                    plan.resolve(data.fields.iter().map(|(k, _)| k.as_ref()))
                });
                for &i in positions.select(self.input) {
                    apply(data.fields.leaf_mut(i));
                }
            } else {
                for (_, value) in data.fields.values_mut() {
                    apply(value);
                }
            }
        }
        Self::report(data.fields.len(), count);
    }

    pub fn candidates(self, count: usize, mut visit: impl FnMut(usize)) {
        if self.ready() {
            return;
        }
        if let Some(plan) = &self.plan.mixed {
            let indices = plan.registers.as_ref().expect("linked register argument");
            for &i in indices.select(self.input) {
                visit(i);
            }
        } else {
            (0..count).for_each(visit);
        }
    }

    pub fn visit(self, count: usize, mut check: impl FnMut(usize) -> bool) {
        let mut checked = 0;
        self.candidates(count, |i| checked += usize::from(check(i)));
        Self::report(count, checked);
    }

    fn report(fields: usize, checked: usize) {
        if checked != 0 {
            Census::domain("call normalize fields", checked, 0);
        }
        if checked < fields || fields == 0 {
            Census::domain("call normalized view", fields - checked, 0);
        }
    }
}

impl Checks {
    fn select(&self, input: bool) -> &[usize] {
        if input {
            &self.entered
        } else {
            &self.raw
        }
    }
}
