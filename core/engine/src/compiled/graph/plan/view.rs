use super::refusal::{Overlap, Refusal};
use std::sync::Arc;

pub(crate) type SlotId = u32;
pub(crate) type MaskId = u32;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub(crate) enum M {
    None,
    All,
    Id(MaskId),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Expr {
    Validity(SlotId),
    Valued(SlotId),
    And(M, M),
    Or(M, M),
    Not(M),
    Produced(u32),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Shape {
    Num,
    Bool,
    Text,
    Null,
    Dyn,
    List,
    Unknown,
}

impl From<crate::compiled::table::Scalar> for Shape {
    fn from(scalar: crate::compiled::table::Scalar) -> Self {
        match scalar {
            crate::compiled::table::Scalar::Num => Shape::Num,
            crate::compiled::table::Scalar::Bool => Shape::Bool,
            crate::compiled::table::Scalar::Text => Shape::Text,
        }
    }
}

impl Shape {
    pub fn scalar(self) -> bool {
        matches!(self, Shape::Num | Shape::Bool | Shape::Text | Shape::Null)
    }

    pub fn numeric(self) -> bool {
        matches!(self, Shape::Num | Shape::Dyn | Shape::Unknown)
    }
}

pub(crate) use crate::compiled::merge::ValueMerge as Level;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct Ref {
    pub slot: SlotId,
    pub present: M,
}

#[derive(Clone)]
pub(crate) struct Identity {
    origin: usize,
    // Shared plan views only. No row data is retained here.
    parent: Option<Arc<Node>>,
    depth: usize,
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Identity").field(&self.origin).finish()
    }
}

impl PartialEq for Identity {
    fn eq(&self, other: &Self) -> bool {
        self.origin == other.origin
    }
}

impl Eq for Identity {}

impl std::hash::Hash for Identity {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.origin, state);
    }
}

impl Default for Identity {
    fn default() -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        Self {
            origin: NEXT.fetch_add(1, Ordering::Relaxed),
            parent: None,
            depth: 0,
        }
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Node {
    // Two distinct projections can use the same leaf slots. Only an alias
    // of the original object may elide the nested null-delete operation.
    pub identity: Identity,
    pub leaf: Option<Ref>,
    pub obj: Option<M>,
    pub fields: Vec<(Arc<str>, Node)>,
    // Usually field order is static. Sparse writes can insert the same key
    // at different positions on different rows. The index addresses fields.
    pub order: Option<Arc<[(usize, M)]>>,
}

pub(crate) enum Resolved {
    Leaf(Ref),
    Absent,
    Object(Node),
    Extract(Ref, Vec<Arc<str>>),
}

#[derive(Default, Clone)]
pub(crate) struct Masks {
    pub exprs: Vec<Expr>,
    index: Option<Box<ahash::HashMap<Expr, MaskId>>>,
    produced: u32,
    pub input_order: Vec<M>,
}

impl Masks {
    pub fn produced(&mut self) -> M {
        // Produced masks are unique by construction.
        let id = self.exprs.len() as MaskId;
        self.exprs.push(Expr::Produced(self.produced));
        self.produced += 1;
        M::Id(id)
    }

    fn intern(&mut self, expr: Expr) -> M {
        // Small plans avoid an allocation. Wide joins can produce many
        // masks and should not scan the full list for each insertion.
        let id = self.exprs.len() as MaskId;
        if self.exprs.len() < 128 {
            if let Some(at) = self.exprs.iter().position(|e| *e == expr) {
                return M::Id(at as MaskId);
            }
        } else {
            let index = self.index.get_or_insert_with(|| {
                Box::new(
                    self.exprs
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| !matches!(e, Expr::Produced(_)))
                        .map(|(i, &e)| (e, i as MaskId))
                        .collect(),
                )
            });
            let at = *index.entry(expr).or_insert(id);
            if at != id {
                return M::Id(at);
            }
        }
        self.exprs.push(expr);
        M::Id(id)
    }

    pub fn finish(mut self) -> Self {
        // The execution plan and its descendants only retain mask IDs.
        self.index = None;
        self
    }

    pub fn validity(&mut self, slot: SlotId) -> M {
        self.intern(Expr::Validity(slot))
    }

    pub fn valued(&mut self, slot: SlotId) -> M {
        self.intern(Expr::Valued(slot))
    }

    fn negates(&self, a: M, b: M) -> bool {
        match (a, b) {
            (M::Id(x), y) if self.exprs[x as usize] == Expr::Not(y) => true,
            (x, M::Id(y)) if self.exprs[y as usize] == Expr::Not(x) => true,
            _ => false,
        }
    }

    fn within(&self, inner: M, outer: M, budget: &mut u32) -> bool {
        if inner == outer || outer == M::All || inner == M::None {
            return true;
        }
        if let (M::Id(i), M::Id(o)) = (inner, outer) {
            if let (Expr::Valued(a), Expr::Validity(b)) =
                (self.exprs[i as usize], self.exprs[o as usize])
            {
                if a == b {
                    return true;
                }
            }
        }
        if *budget == 0 {
            return false;
        }
        *budget -= 1;
        if let M::Id(id) = inner {
            if let Expr::And(p, q) = self.exprs[id as usize] {
                if self.within(p, outer, budget) || self.within(q, outer, budget) {
                    return true;
                }
            }
        }
        match outer {
            M::Id(id) => match self.exprs[id as usize] {
                Expr::Or(p, q) => self.within(inner, p, budget) || self.within(inner, q, budget),
                _ => false,
            },
            _ => false,
        }
    }

    fn subset(&self, inner: M, outer: M) -> bool {
        self.within(inner, outer, &mut 64)
    }

    pub fn and(&mut self, a: M, b: M) -> M {
        match (a, b) {
            (M::None, _) | (_, M::None) => M::None,
            (M::All, x) | (x, M::All) => x,
            (x, y) if x == y => x,
            (x, y) if self.negates(x, y) => M::None,
            (x, y) if self.subset(x, y) => x,
            (x, y) if self.subset(y, x) => y,
            (x, y) => self.intern(Expr::And(x.min(y), x.max(y))),
        }
    }

    pub fn or(&mut self, a: M, b: M) -> M {
        match (a, b) {
            (M::All, _) | (_, M::All) => M::All,
            (M::None, x) | (x, M::None) => x,
            (x, y) if x == y => x,
            (x, y) if self.negates(x, y) => M::All,
            (x, y) if self.subset(x, y) => y,
            (x, y) if self.subset(y, x) => x,
            (x, y) => self.intern(Expr::Or(x.min(y), x.max(y))),
        }
    }

    pub fn implied(&self, leaf: Ref) -> bool {
        match leaf.present {
            M::All => true,
            M::None => false,
            M::Id(id) => {
                matches!(self.exprs[id as usize], Expr::Validity(s) | Expr::Valued(s) if s == leaf.slot)
            }
        }
    }

    pub fn not(&mut self, a: M) -> M {
        match a {
            M::None => M::All,
            M::All => M::None,
            M::Id(id) => match self.exprs[id as usize] {
                Expr::Not(inner) => inner,
                _ => self.intern(Expr::Not(a)),
            },
        }
    }

    pub fn and_not(&mut self, a: M, b: M) -> M {
        let b = self.not(b);
        self.and(a, b)
    }

    pub fn any(&mut self, items: impl IntoIterator<Item = M>) -> M {
        items.into_iter().fold(M::None, |acc, m| self.or(acc, m))
    }
}

pub(crate) trait Slots {
    fn shape(&self, slot: SlotId) -> Shape;
    fn clears(&self, slot: SlotId, key: &str) -> bool;
    fn compact_order(&mut self, width: usize, entries: Vec<(usize, M)>, ranks: Arc<[(usize, M)]>);
    fn select(&mut self, a: Ref, b: Ref, take: M, present: M) -> SlotId;
    fn settle(&mut self, a: Ref, b: Ref, take: M, rows: M) -> SlotId;
    fn equal(&mut self, a: Node, b: Node, rows: M, nulls: Vec<[Ref; 2]>, out: M);
    fn merge_rows(&mut self, a: Node, b: Node, parts: [M; 3], present: M, level: Level) -> SlotId;
}

impl Node {
    pub fn root(obj: M) -> Node {
        Node {
            identity: Default::default(),
            leaf: None,
            obj: Some(obj),
            fields: Vec::new(),
            order: None,
        }
    }

    pub fn leaf(leaf: Ref) -> Node {
        Node {
            identity: Default::default(),
            leaf: Some(leaf),
            obj: None,
            fields: Vec::new(),
            order: None,
        }
    }

    pub fn empty(&self) -> bool {
        self.leaf.is_none() && self.obj.is_none_or(|o| o == M::None) && self.fields.is_empty()
    }

    fn obj(&self) -> M {
        self.obj.unwrap_or(M::None)
    }

    // A path can be a leaf on some rows and a structural object on others.
    // Neither a null leaf nor an object without children is a missing path.
    pub fn presence(&self, masks: &mut Masks) -> M {
        masks.or(self.leaf.map_or(M::None, |leaf| leaf.present), self.obj())
    }

    // Rows that would disappear if we exported only the existing leaf columns.
    pub fn empty_objects(&self, masks: &mut Masks) -> M {
        if self.obj() == M::None {
            return M::None;
        }
        let mut covered = self.leaf.map_or(M::None, |leaf| leaf.present);
        for (_, child) in &self.fields {
            let present = child.presence(masks);
            covered = masks.or(covered, present);
        }
        masks.and_not(self.obj(), covered)
    }

    pub fn insert(&mut self, path: &str, leaf: Ref, obj: M) -> Result<(), Refusal> {
        let mut node = self;
        let mut segments = path.split('.').peekable();
        while let Some(segment) = segments.next() {
            let at = match node.fields.iter().position(|(k, _)| k.as_ref() == segment) {
                Some(at) => at,
                None => {
                    node.fields.push((Arc::from(segment), Node::default()));
                    node.fields.len() - 1
                }
            };
            node = &mut node.fields[at].1;
            match segments.peek() {
                Some(_) => {
                    if node.leaf.is_some() {
                        return Err(Refusal::Overlaps {
                            path: Arc::from(path),
                            with: Overlap::Leaf,
                        });
                    }
                    node.obj = Some(obj);
                }
                None => {
                    if !node.fields.is_empty() {
                        return Err(Refusal::Overlaps {
                            path: Arc::from(path),
                            with: Overlap::Object,
                        });
                    }
                    node.leaf = Some(leaf);
                }
            }
        }
        Ok(())
    }

    pub fn mark(&mut self, path: &str, present: M, masks: &mut Masks) -> Result<(), Refusal> {
        let mut node = self;
        for segment in path.split('.') {
            if node.leaf.is_some() {
                return Err(Refusal::Overlaps {
                    path: Arc::from(path),
                    with: Overlap::Leaf,
                });
            }
            let at = match node.fields.iter().position(|(k, _)| k.as_ref() == segment) {
                Some(at) => at,
                None => {
                    node.fields.push((Arc::from(segment), Node::default()));
                    node.fields.len() - 1
                }
            };
            node = &mut node.fields[at].1;
            node.obj = Some(masks.or(node.obj(), present));
        }
        match node.leaf {
            Some(_) => Err(Refusal::Overlaps {
                path: Arc::from(path),
                with: Overlap::Leaf,
            }),
            None => Ok(()),
        }
    }

    pub fn field_mut(&mut self, path: &str) -> Option<&mut Node> {
        path.split('.').try_fold(self, |node, segment| {
            node.fields
                .iter_mut()
                .find(|(key, _)| key.as_ref() == segment)
                .map(|(_, child)| child)
        })
    }

    pub fn put(&mut self, path: &str, value: Node, obj: M) {
        let (head, rest) = match path.split_once('.') {
            Some((head, rest)) => (head, Some(rest)),
            None => (path, None),
        };
        let at = match self.fields.iter().position(|(k, _)| k.as_ref() == head) {
            Some(at) => at,
            None => {
                self.fields.push((Arc::from(head), Node::default()));
                self.fields.len() - 1
            }
        };
        let child = &mut self.fields[at].1;
        match rest {
            Some(rest) => {
                child.obj = Some(obj);
                child.put(rest, value, obj);
            }
            None => *child = value,
        }
    }

    pub fn objects_from_leaves(&mut self, masks: &mut Masks) -> M {
        let mut present = Vec::new();
        for (_, child) in self.fields.iter_mut() {
            present.push(child.objects_from_leaves(masks));
        }
        if let Some(leaf) = self.leaf {
            present.push(leaf.present);
        }
        let any = masks.any(present);
        if !self.fields.is_empty() {
            self.obj = Some(any);
        }
        any
    }

    pub fn resolve(&self, path: &str, slots: &impl Slots) -> Result<Resolved, Refusal> {
        let mut node = self;
        let segments: Vec<&str> = path.split('.').collect();
        for (at, segment) in segments.iter().enumerate() {
            if let Some(leaf) = node.leaf {
                if !slots.shape(leaf.slot).scalar() {
                    return match node.fields.is_empty() {
                        true => Ok(Resolved::Extract(
                            leaf,
                            segments[at..].iter().map(|s| Arc::from(*s)).collect(),
                        )),
                        false => Err(Refusal::ThroughDynamic(Arc::from(path))),
                    };
                }
            }
            match node.fields.iter().find(|(k, _)| k.as_ref() == *segment) {
                Some((_, child)) => node = child,
                None => return Ok(Resolved::Absent),
            }
        }
        match (node.leaf, node.fields.is_empty()) {
            (Some(leaf), true) if node.obj() == M::None => Ok(Resolved::Leaf(leaf)),
            (None, true) if node.obj() == M::None => Ok(Resolved::Absent),
            (_, true) | (None, false) => Ok(Resolved::Object(node.clone())),
            (Some(_), false) => Err(Refusal::ValueOrObject(Arc::from(path))),
        }
    }

    pub fn viewable(&self, path: &str, slots: &impl Slots) -> bool {
        match self.resolve(path, slots) {
            Ok(Resolved::Object(_) | Resolved::Absent) => true,
            Ok(Resolved::Leaf(_) | Resolved::Extract(..)) => false,
            // A scalar alternative must still be read as the scope value.
            // Resolving a child as absent skips the non-object scope error.
            Err(_) => false,
        }
    }

    pub fn wrap(node: Node, path: &str) -> Node {
        let mut segments: Vec<&str> = path.split('.').collect();
        let mut current = node;
        while let Some(last) = segments.pop() {
            current = Node {
                identity: Default::default(),
                leaf: None,
                obj: Some(M::All),
                fields: vec![(Arc::from(last), current)],
                order: None,
            };
        }
        current
    }

    pub fn fork(&mut self) {
        self.identity.depth = self.identity.depth.max(1);
    }

    pub fn head(self: &Arc<Self>) -> Node {
        let mut head = (**self).clone();
        if self.identity.depth > 0 {
            head.identity.parent = Some(self.clone());
            head.identity.depth += 1;
        }
        head.obj = Some(M::All);
        head
    }

    pub fn merge(
        a: &Node,
        b: &Node,
        level: Level,
        masks: &mut Masks,
        slots: &mut dyn Slots,
    ) -> Node {
        if a.leaf.is_some() || b.leaf.is_some() {
            return Self::child(
                a,
                b,
                [M::All, M::None, M::None],
                M::None,
                level,
                masks,
                slots,
            );
        }
        if Self::same_slots(a, b) {
            return Self::shared(a, b, [M::All, M::All], M::All, level, masks, slots);
        }
        let (oa, ob) = (a.obj(), b.obj());
        let rr = masks.and(oa, ob);
        let rb = masks.and_not(ob, oa);
        let ra = masks.not(ob);
        let mut node = Node::root(M::None);
        let left = masks.and(ra, oa);
        let both = masks.or(ob, left);
        node.obj = Some(both);
        node.identity = a.identity.clone();
        let same = match level {
            Level::Patch => M::None,
            _ => Self::equal(a, b, rr, level, masks, slots),
        };
        node.fields = Self::fields(a, b, [rr, rb, ra], same, level, masks, slots);
        node.order = Self::merge_order(a, b, &node.fields, masks, slots);
        node
    }

    fn equal(
        a: &Node,
        b: &Node,
        rows: M,
        level: Level,
        masks: &mut Masks,
        slots: &mut dyn Slots,
    ) -> M {
        // Only descendants of the same object can still alias after
        // a pass-through. Equal independent projections are merge patches.
        if a.identity != b.identity {
            return M::None;
        }
        if rows == M::None {
            return rows;
        }
        // A pass-through keeps its receiver only until the first effective
        // write. Walk back to the common view, checking only rows with shared
        // null keys. Comparing the endpoints would also accept a write that
        // was later undone, or two independent writes of the same value.
        let (mut a, mut b, mut rows) = (a, b, rows);
        if level == Level::Join {
            while !std::ptr::eq(a, b) {
                if a.identity.depth < b.identity.depth {
                    std::mem::swap(&mut a, &mut b);
                }
                let Some(parent) = a.identity.parent.as_deref() else {
                    break;
                };
                rows = Self::equal(a, parent, rows, Level::Nested, masks, slots);
                if rows == M::None {
                    return rows;
                }
                a = parent;
            }
        }
        if a == b {
            return rows;
        }
        let mut pairs = Vec::new();
        for (key, child) in &b.fields {
            let Some(theirs) = child.leaf else {
                continue;
            };
            let Some(ours) = a
                .fields
                .iter()
                .find(|(other, _)| other == key)
                .and_then(|(_, child)| child.leaf)
            else {
                continue;
            };
            if ours.present != M::None && theirs.present != M::None {
                // Distinct explicit writes are not a shared subtree. A
                // repeated null clears the key created by the first write.
                if level == Level::Patch
                    && ours.slot != theirs.slot
                    && slots.shape(ours.slot) == Shape::Null
                    && slots.shape(theirs.slot) == Shape::Null
                {
                    continue;
                }
                pairs.push([ours, theirs]);
            }
        }
        if pairs.is_empty() {
            return M::None;
        }
        let out = masks.produced();
        slots.equal(a.clone(), b.clone(), rows, pairs, out);
        out
    }

    pub fn deletions<'a>(&'a self, slots: &'a dyn Slots) -> impl Iterator<Item = &'a Arc<str>> {
        self.fields.iter().filter_map(move |(key, child)| {
            child
                .leaf
                .filter(|r| slots.shape(r.slot) == Shape::Null)
                .map(|_| key)
        })
    }

    // Exclusive parents never patch each other. Use only the two
    // single-parent regions of a merge, including for explicit nulls.
    pub fn exclusive(
        a: &Node,
        b: &Node,
        [left, right]: [M; 2],
        masks: &mut Masks,
        slots: &mut dyn Slots,
    ) -> Node {
        let mut out = Node::root(M::All);
        out.fields = Self::fields(
            a,
            b,
            [M::None, right, left],
            M::None,
            Level::Join,
            masks,
            slots,
        );
        out
    }

    // Dotted outputs can be thousands of objects deep. Check stack
    // space at object boundaries, outside the per-row execution path.
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn fields(
        a: &Node,
        b: &Node,
        parts: [M; 3],
        same: M,
        level: Level,
        masks: &mut Masks,
        slots: &mut dyn Slots,
    ) -> Vec<(Arc<str>, Node)> {
        let empty = Node::default();
        let mut keys: Vec<&Arc<str>> = a.fields.iter().map(|(k, _)| k).collect();
        for (k, _) in &b.fields {
            if !keys.contains(&k) {
                keys.push(k);
            }
        }
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            let ca = a
                .fields
                .iter()
                .find(|(k, _)| k == key)
                .map_or(&empty, |(_, n)| n);
            let cb = b
                .fields
                .iter()
                .find(|(k, _)| k == key)
                .map_or(&empty, |(_, n)| n);
            // A pass-through diamond often shares almost its entire input.
            if parts[0] == M::None && masks.negates(parts[1], parts[2]) && ca == cb {
                out.push((key.clone(), ca.clone()));
                continue;
            }
            // Preserve patch intent only along structural paths. Values
            // copied from the input keep the ordinary nested merge rules.
            let nested = if level == Level::Patch
                && cb.leaf.is_none()
                && ca
                    .leaf
                    .is_none_or(|r| cb.deletions(slots).any(|key| slots.clears(r.slot, key)))
            {
                Level::Patch
            } else {
                Level::Nested
            };
            // A pair of equal parents can contain independently constructed
            // children. Do not propagate a parent alias to those children.
            let inherited = if ca.leaf.is_none() && cb.leaf.is_none() && ca.identity != cb.identity
            {
                M::None
            } else {
                same
            };
            let merged = Self::child(ca, cb, parts, inherited, nested, masks, slots);
            if !merged.empty() {
                out.push((key.clone(), merged));
            }
        }
        out
    }

    fn child(
        a: &Node,
        b: &Node,
        [rr, rb, ra]: [M; 3],
        same: M,
        level: Level,
        masks: &mut Masks,
        slots: &mut dyn Slots,
    ) -> Node {
        if Self::same_slots(a, b) {
            let keep_a = masks.or(ra, rr);
            let keep_b = masks.or(rb, rr);
            let deletes = masks.and_not(rr, same);
            return Self::shared(a, b, [keep_a, keep_b], deletes, Level::Nested, masks, slots);
        }
        if a.leaf.is_none() && !a.fields.is_empty() && a.fields == b.fields && a.obj == b.obj {
            match b.leaf {
                Some(leaf)
                    if a.identity == b.identity
                        && leaf.present == masks.not(b.obj())
                        && matches!(
                            slots.shape(leaf.slot),
                            Shape::Num | Shape::Bool | Shape::Text
                        ) =>
                {
                    let mut alias = a.clone();
                    let present = masks.or(rr, rb);
                    alias.leaf = Some(Ref {
                        slot: leaf.slot,
                        present: masks.and(leaf.present, present),
                    });
                    return alias;
                }
                Some(leaf) if slots.shape(leaf.slot) == Shape::Null => {
                    let mut same = a.clone();
                    let replaced = masks.and(rb, leaf.present);
                    if replaced != M::None {
                        same.leaf = Some(Ref {
                            slot: leaf.slot,
                            present: replaced,
                        });
                    }
                    return same;
                }
                _ => {}
            }
        }
        let pb = b.leaf.map_or(M::None, |l| l.present);
        let pa = a.leaf.map_or(M::None, |l| l.present);
        let (oa, ob) = (a.obj(), b.obj());
        let dynamic = |leaf: Option<Ref>| {
            leaf.is_some_and(|l| {
                !slots.shape(l.slot).scalar() && slots.shape(l.slot) != Shape::List
            })
        };
        let (a_dyn, b_dyn) = (dynamic(a.leaf), dynamic(b.leaf));
        let a_object = a_dyn || oa != M::None;
        let b_object = b_dyn || ob != M::None;
        if rr != M::None && a_object && b_object && (a_dyn || b_dyn) {
            {
                let present = masks.produced();
                let parts = [masks.and_not(rr, same), rb, masks.or(ra, same)];
                let slot = slots.merge_rows(a.clone(), b.clone(), parts, present, level);
                return Node {
                    identity: Default::default(),
                    leaf: Some(Ref { slot, present }),
                    obj: None,
                    fields: Vec::new(),
                    order: None,
                };
            }
        }
        let vb = match b.leaf {
            Some(leaf) if slots.shape(leaf.slot) == Shape::Null => M::None,
            Some(leaf) => masks.valued(leaf.slot),
            None => M::None,
        };
        let vb = masks.or(vb, same);
        let keep_b = masks.and(rb, pb);
        let set_b = {
            let x = masks.and(rr, pb);
            masks.and(x, vb)
        };
        let lb = masks.or(keep_b, set_b);
        let untouched = {
            let x = masks.and_not(rr, pb);
            masks.and_not(x, ob)
        };
        let keep = masks.or(ra, untouched);
        let la = masks.and(pa, keep);
        let settle = match (a.leaf, b.leaf) {
            (Some(x), Some(y))
                if x.slot != y.slot
                    && (slots.shape(x.slot).numeric() || slots.shape(x.slot) == Shape::List)
                    && (slots.shape(y.slot).numeric() || slots.shape(y.slot) == Shape::List) =>
            {
                masks.and(set_b, pa)
            }
            _ => M::None,
        };
        let leaf = match (b.leaf, a.leaf, lb, la) {
            (_, _, M::None, M::None) => None,
            (Some(b), Some(a), lb, la) if settle != M::None => {
                let present = masks.or(lb, la);
                let take = match la {
                    M::None => M::All,
                    _ => lb,
                };
                Some(Ref {
                    slot: slots.settle(a, b, take, settle),
                    present,
                })
            }
            (Some(b), _, lb, M::None) => Some(Ref {
                slot: b.slot,
                present: lb,
            }),
            (_, Some(a), M::None, la) => Some(Ref {
                slot: a.slot,
                present: la,
            }),
            (Some(b), Some(a), lb, la) => {
                let present = masks.or(lb, la);
                Some(Ref {
                    slot: slots.select(a, b, lb, present),
                    present,
                })
            }
            _ => None,
        };
        let obj = {
            let b_side = {
                let r = masks.or(rb, rr);
                masks.and(ob, r)
            };
            let a_side = {
                let kept = masks.and_not(rr, pb);
                let r = masks.or(ra, kept);
                masks.and(oa, r)
            };
            masks.or(b_side, a_side)
        };
        let rr2 = {
            let x = masks.and(rr, ob);
            masks.and(x, oa)
        };
        let rb2 = {
            let r = masks.and_not(rr, oa);
            let r = masks.or(rb, r);
            masks.and(ob, r)
        };
        let ra2 = masks.and(oa, keep);
        let fields = match a.fields.is_empty() && b.fields.is_empty() {
            true => Vec::new(),
            false => {
                let known = masks.and(same, rr2);
                let rest = masks.and_not(rr2, same);
                let found = Self::equal(a, b, rest, level, masks, slots);
                let same = masks.or(known, found);
                Self::fields(a, b, [rr2, rb2, ra2], same, level, masks, slots)
            }
        };
        Node {
            identity: if a.empty() {
                b.identity.clone()
            } else if b.empty() || a.identity == b.identity {
                a.identity.clone()
            } else {
                Default::default()
            },
            leaf,
            obj: (obj != M::None).then_some(obj),
            order: Self::merge_order(a, b, &fields, masks, slots),
            fields,
        }
    }

    fn same_slots(a: &Node, b: &Node) -> bool {
        a.leaf.is_none() && b.leaf.is_none() && !a.fields.is_empty() && Self::same_tree(a, b)
    }

    fn same_tree(a: &Node, b: &Node) -> bool {
        let leaves = match (a.leaf, b.leaf) {
            (Some(x), Some(y)) => x.slot == y.slot,
            (None, None) => true,
            _ => false,
        };
        leaves
            && a.fields.len() == b.fields.len()
            && a.fields.iter().all(|(key, x)| {
                b.fields
                    .iter()
                    .any(|(other, y)| other == key && Self::same_tree(x, y))
            })
    }

    fn shared(
        a: &Node,
        b: &Node,
        keep: [M; 2],
        deletes: M,
        level: Level,
        masks: &mut Masks,
        slots: &mut dyn Slots,
    ) -> Node {
        let [keep_a, keep_b] = keep;
        let leaf = match (a.leaf, b.leaf) {
            (Some(x), Some(y)) => {
                let null = match slots.shape(y.slot) {
                    Shape::Null => y.present,
                    _ => {
                        let valued = masks.valued(y.slot);
                        masks.and_not(y.present, valued)
                    }
                };
                let deleted = masks.and(deletes, null);
                let from_a = masks.and(x.present, keep_a);
                let from_a = masks.and_not(from_a, deleted);
                let from_b = masks.and(y.present, keep_b);
                let from_b = masks.and_not(from_b, deleted);
                Some(Ref {
                    slot: x.slot,
                    present: masks.or(from_a, from_b),
                })
            }
            _ => None,
        };
        let obj = match (a.obj, b.obj) {
            (None, None) => None,
            (x, y) => {
                let from_a = masks.and(x.unwrap_or(M::None), keep_a);
                let from_b = masks.and(y.unwrap_or(M::None), keep_b);
                Some(masks.or(from_a, from_b))
            }
        };
        let both = masks.and(a.obj(), b.obj());
        let inner = masks.and(deletes, both);
        let same = match level {
            Level::Patch => M::None,
            _ => Self::equal(a, b, inner, level, masks, slots),
        };
        let inner = masks.and_not(inner, same);
        let fields: Vec<_> = a
            .fields
            .iter()
            .filter_map(|(key, x)| {
                let (_, y) = b.fields.iter().find(|(other, _)| other == key)?;
                Some((
                    key.clone(),
                    Self::shared(x, y, keep, inner, Level::Nested, masks, slots),
                ))
            })
            .collect();
        Node {
            identity: if a.identity == b.identity {
                a.identity.clone()
            } else {
                Default::default()
            },
            leaf,
            obj,
            order: Self::merge_order(a, b, &fields, masks, slots),
            fields,
        }
    }

    // A dotted column inserts each ancestor when its first *present* leaf
    // is read. For [a.x, b, a.y] a row missing a.x can start with b.
    pub fn input_order(&mut self, masks: &mut Masks) -> Vec<Ref> {
        if let Some(leaf) = self.leaf {
            return vec![leaf];
        }
        let mut leaves = Vec::new();
        for (at, (_, child)) in self.fields.iter_mut().enumerate() {
            leaves.extend(child.input_order(masks).into_iter().map(|r| (at, r)));
        }
        if !leaves.windows(2).all(|w| w[0].1.slot < w[1].1.slot) {
            leaves.sort_unstable_by_key(|(_, r)| r.slot);
            let mut seen = vec![M::None; self.fields.len()];
            self.order = Some(
                leaves
                    .iter()
                    .map(|&(at, r)| {
                        let first = masks.and_not(r.present, seen[at]);
                        seen[at] = masks.or(seen[at], r.present);
                        (at, first)
                    })
                    .collect(),
            );
        }
        leaves.into_iter().map(|(_, leaf)| leaf).collect()
    }

    // Updating a present key keeps its position. Inserting an absent key
    // appends it in the right operand's order. Keep column lookup independent
    // of this ordering, which only matters when a program observes the object.
    fn merge_order(
        a: &Node,
        b: &Node,
        fields: &[(Arc<str>, Node)],
        masks: &mut Masks,
        slots: &mut dyn Slots,
    ) -> Option<Arc<[(usize, M)]>> {
        if fields.len() < 2 {
            return None;
        }
        if a.order.is_none()
            && b.order.is_none()
            && !a.fields.iter().any(|(k, x)| {
                b.fields.iter().any(|(other, y)| {
                    k == other
                        && x.presence(masks) != M::All
                        && x.presence(masks) != y.presence(masks)
                })
            })
        {
            return None;
        }
        let mut order = Vec::new();
        for (side, right) in [(a, false), (b, true)] {
            let mut add = |index: usize, when: M| {
                let (key, child) = &side.fields[index];
                let at = if fields.get(index).is_some_and(|(k, _)| k == key) {
                    index
                } else if let Some(at) = fields.iter().position(|(k, _)| k == key) {
                    at
                } else {
                    return;
                };
                let present = child.presence(masks);
                // Both arms of a collect switch can inherit the same
                // sparse key. Exclude rows already held on the left before
                // applying the insertion mask. Otherwise each join can
                // duplicate the entire insertion history of both arms.
                let inserted = if right {
                    match a.fields.iter().find(|(k, _)| k == key) {
                        Some((_, prior)) => {
                            let held = prior.presence(masks);
                            if masks.subset(present, held) {
                                return;
                            }
                            masks.and_not(present, held)
                        }
                        None => present,
                    }
                } else {
                    present
                };
                let rows = masks.and(when, inserted);
                if rows != M::None {
                    order.push((at, rows));
                }
            };
            match &side.order {
                Some(entries) => entries.iter().for_each(|&(at, m)| add(at, m)),
                None => (0..side.fields.len()).for_each(|at| add(at, M::All)),
            }
        }
        if order.windows(2).all(|w| w[0].0 <= w[1].0) {
            return None;
        }
        // A fan-in can repeat the same insertion history at every join.
        // Once rank masks take less than half the space, bound the next
        // merge by the field count instead of the number of graph paths.
        let width = fields.len();
        let cells = width.saturating_mul(width);
        if order.len() / 2 > cells {
            let ranks: Arc<[_]> = (0..cells).map(|i| (i % width, masks.produced())).collect();
            slots.compact_order(width, order, ranks.clone());
            return Some(ranks);
        }
        Some(order.into())
    }

    pub fn leaves(&self, out: &mut Vec<(Arc<str>, Ref)>) {
        self.gather(None, out);
    }

    fn gather(&self, prefix: Option<&str>, out: &mut Vec<(Arc<str>, Ref)>) {
        if let Some(leaf) = self.leaf {
            out.push((Arc::from(prefix.unwrap_or_default()), leaf));
        }
        for (key, child) in &self.fields {
            let path = match prefix {
                None => key.to_string(),
                Some(prefix) => format!("{prefix}.{key}"),
            };
            child.gather(Some(&path), out);
        }
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::super::Catalog;
    use super::*;

    #[test]
    fn branches_preserve_mask_ids_after_indexing() {
        let mut masks = Masks::default();
        let ids: Vec<_> = (0..256).map(|slot| masks.validity(slot)).collect();
        let produced = masks.produced();
        let mut branch = masks.finish();
        for (slot, expected) in ids.into_iter().enumerate() {
            assert_eq!(branch.validity(slot as SlotId), expected);
        }
        assert_ne!(branch.produced(), produced);
        assert_eq!(branch.exprs.len(), 258);
    }

    #[test]
    fn deeply_nested_output_survives_a_join() {
        let mut slots = Catalog::default();
        let field = Ref {
            slot: slots.slot(Shape::Num),
            present: M::All,
        };
        let path = "parent.".repeat(2048) + "value";
        let mut right = Node::root(M::All);
        right.insert(&path, field, M::All).unwrap();
        let output = Node::merge(
            &Node::root(M::All),
            &right,
            Level::Join,
            &mut Masks::default(),
            &mut slots,
        );
        assert!(matches!(
            output.resolve(&path, &slots),
            Ok(Resolved::Leaf(value)) if value == field
        ));
    }
}
