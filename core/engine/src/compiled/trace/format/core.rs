use super::value::FastMap as HashMap;
use super::value::{json_len, Key, Obj, Val};
use super::{bad, R};
use rust_decimal::Decimal;
use std::rc::Rc;

pub type Seg = Key;

pub fn digits(i: usize) -> usize {
    i.checked_ilog10().map_or(1, |d| d as usize + 1)
}

pub fn js_number_index(k: &str) -> Option<usize> {
    let t = k.trim();
    if t.is_empty() {
        return Some(0);
    }
    if t.bytes().all(|c| c.is_ascii_digit()) {
        return t.parse().ok();
    }
    None
}

pub fn canonical_index(k: &str) -> Option<usize> {
    let b = k.as_bytes();
    if b.is_empty() || !b.iter().all(|c| c.is_ascii_digit()) || (b[0] == b'0' && b.len() > 1) {
        return None;
    }
    k.parse().ok()
}

pub fn key_seg(k: &str) -> Seg {
    Rc::from(k)
}

pub fn dotted(s: &str) -> Vec<Seg> {
    if s.is_empty() {
        return Vec::new();
    }
    s.split('.').map(key_seg).collect()
}

pub fn escape_seg(s: &str, out: &mut String) {
    out.push('/');
    if !s.contains(['~', '/']) {
        out.push_str(s);
        return;
    }
    for c in s.chars() {
        match c {
            '~' => out.push_str("~0"),
            '/' => out.push_str("~1"),
            c => out.push(c),
        }
    }
}

pub fn to_ptr(path: &[impl AsRef<str>]) -> String {
    let mut s = String::new();
    for p in path {
        escape_seg(p.as_ref(), &mut s);
    }
    s
}

pub fn dot_to_ptr(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for p in s.split('.') {
        escape_seg(p, &mut out);
    }
    out
}

pub fn same_prim(a: &Val, b: &Val) -> bool {
    match (a, b) {
        (Val::Arr(x), Val::Arr(y)) => Rc::ptr_eq(x, y),
        (Val::Obj(x), Val::Obj(y)) => Rc::ptr_eq(x, y),
        (Val::Null, Val::Null) => true,
        (Val::Bool(x), Val::Bool(y)) => x == y,
        (Val::Num(x), Val::Num(y)) => x == y,
        (Val::Str(x), Val::Str(y)) => x == y,
        _ => false,
    }
}

pub fn has_dollar(o: &Obj) -> bool {
    o.keys().any(|k| k.starts_with('$'))
}

pub fn is_literal(v: &Val) -> bool {
    matches!(v, Val::Obj(o) if o.len() == 1 && o.has("$literal"))
}

pub fn literal(v: Val) -> Val {
    let mut o = Obj::with_capacity(1);
    o.insert(Rc::from("$literal"), v);
    Val::obj(o)
}

pub fn escape(v: &Val) -> Val {
    match v {
        Val::Arr(a) => {
            let mut out: Option<Vec<Val>> = None;
            for (i, x) in a.iter().enumerate() {
                if let Some(e) = escape_changed(x) {
                    out.get_or_insert_with(|| (**a).clone())[i] = e;
                }
            }
            out.map(Val::arr).unwrap_or_else(|| v.clone())
        }
        Val::Obj(o) => {
            if has_dollar(o) {
                return literal(v.clone());
            }
            let mut out: Option<Obj> = None;
            for (k, x) in o.iter() {
                if let Some(e) = escape_changed(x) {
                    out.get_or_insert_with(|| (**o).clone()).set(k, e);
                }
            }
            out.map(Val::obj).unwrap_or_else(|| v.clone())
        }
        _ => v.clone(),
    }
}

fn escape_changed(v: &Val) -> Option<Val> {
    match v {
        Val::Arr(_) | Val::Obj(_) => {
            let e = escape(v);
            if e.ptr() == v.ptr() {
                None
            } else {
                Some(e)
            }
        }
        _ => None,
    }
}

pub(crate) const PACK_MIN: usize = 4;

fn pack_mark(o: &Obj) -> bool {
    o.has("$runs") || o.has("$pick")
}

#[derive(Clone, Debug)]
enum Step {
    Zero,
    Num(Decimal, f64),
    Tree(Vec<(Key, Step)>),
}

fn f64_of(d: &Decimal) -> f64 {
    const POW10: [f64; 23] = [
        1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
        1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
    ];
    let m = d.mantissa();
    let scale = d.scale() as usize;
    if m.unsigned_abs() < (1u128 << 53) && scale < POW10.len() {
        return (m as i64) as f64 / POW10[scale];
    }
    d.to_string().parse().unwrap_or(f64::NAN)
}

fn fixed(a: &Val, b: &Val) -> bool {
    match (a, b) {
        (Val::Num(_), Val::Num(_)) | (Val::Arr(_), Val::Arr(_)) | (Val::Obj(_), Val::Obj(_)) => {
            false
        }
        (Val::Arr(_) | Val::Obj(_), _) | (_, Val::Arr(_) | Val::Obj(_)) => true,
        _ => !same_prim(a, b),
    }
}

fn inc_of(a: &Val, b: &Val) -> Option<Step> {
    match (a, b) {
        (Val::Num(x), Val::Num(y)) => {
            if x == y {
                return Some(Step::Zero);
            }
            let fx = f64_of(x);
            let fy = f64_of(y);
            if fx == fy {
                return None;
            }
            let fd = fy - fx;
            if !fd.is_finite() || fx + fd != fy {
                return None;
            }
            let d = y.checked_sub(*x)?;
            if f64_of(&d) != fd {
                return None;
            }
            Some(Step::Num(d, fd))
        }
        (Val::Arr(x), Val::Arr(y)) => {
            if x.len() != y.len() || x.iter().zip(y.iter()).any(|(p, q)| fixed(p, q)) {
                return None;
            }
            let mut d = Vec::new();
            for i in 0..x.len() {
                match inc_of(&x[i], &y[i])? {
                    Step::Zero => {}
                    s => d.push((Rc::from(i.to_string().as_str()), s)),
                }
            }
            Some(if d.is_empty() {
                Step::Zero
            } else {
                Step::Tree(d)
            })
        }
        (Val::Obj(x), Val::Obj(y)) => {
            if x.len() != y.len()
                || !x.keys().zip(y.keys()).all(|(p, q)| p == q)
                || x.values().zip(y.values()).any(|(p, q)| fixed(p, q))
            {
                return None;
            }
            let mut d = Vec::new();
            for ((k, p), (_, q)) in x.iter().zip(y.iter()) {
                match inc_of(p, q)? {
                    Step::Zero => {}
                    s => d.push((k.clone(), s)),
                }
            }
            Some(if d.is_empty() {
                Step::Zero
            } else {
                Step::Tree(d)
            })
        }
        (Val::Arr(_) | Val::Obj(_), _) | (_, Val::Arr(_) | Val::Obj(_)) => None,
        _ => {
            if same_prim(a, b) {
                Some(Step::Zero)
            } else {
                None
            }
        }
    }
}

fn step_val(s: &Step) -> Val {
    match s {
        Step::Zero => Val::int(0),
        Step::Num(d, _) => Val::Num(*d),
        Step::Tree(kids) => {
            let mut o = Obj::with_capacity(kids.len());
            for (k, s) in kids {
                o.insert(k.clone(), step_val(s));
            }
            Val::obj(o)
        }
    }
}

fn json_same(a: &Val, b: &Val) -> bool {
    match (a, b) {
        (Val::Obj(x), Val::Obj(y)) => {
            Rc::ptr_eq(x, y)
                || x.len() == y.len()
                    && x.iter()
                        .zip(y.iter())
                        .all(|((k1, v1), (k2, v2))| k1 == k2 && json_same(v1, v2))
        }
        (Val::Arr(x), Val::Arr(y)) => {
            Rc::ptr_eq(x, y)
                || (x.len() == y.len() && x.iter().zip(y.iter()).all(|(p, q)| json_same(p, q)))
        }
        _ => same_prim(a, b),
    }
}

fn index_key(k: &str, i: usize) -> bool {
    k.parse::<usize>().is_ok_and(|n| n == i) && (k == "0" || !k.starts_with('0'))
}

fn gen_matches(v: &Val, d: &Step, t: usize, target: &Val) -> bool {
    match d {
        Step::Zero => json_same(v, target),
        Step::Num(dd, fd) => match (v, target) {
            (Val::Num(x), Val::Num(y)) => {
                let f = f64_of(x) + (t as f64) * fd;
                if f != f64_of(y) {
                    return false;
                }
                let Some(m) = dd.checked_mul(Decimal::from(t)) else {
                    return false;
                };
                x.checked_add(m).is_some_and(|s| s == *y)
            }
            _ => false,
        },
        Step::Tree(kids) => match (v, target) {
            // inc_of emits only nonzero children, in the order of
            // this exact base. Walk that subsequence once per candidate.
            (Val::Obj(x), Val::Obj(y)) => {
                let mut rest = kids.as_slice();
                x.len() == y.len()
                    && x.iter().zip(y.iter()).all(|((k, p), (tk, q))| {
                        k == tk
                            && match rest.split_first() {
                                Some(((key, step), tail)) if key == k => {
                                    rest = tail;
                                    gen_matches(p, step, t, q)
                                }
                                _ => json_same(p, q),
                            }
                    })
                    && rest.is_empty()
            }
            (Val::Arr(x), Val::Arr(y)) => {
                let mut rest = kids.as_slice();
                x.len() == y.len()
                    && x.iter().zip(y.iter()).enumerate().all(|(i, (p, q))| {
                        match rest.split_first() {
                            Some(((key, step), tail)) if index_key(key, i) => {
                                rest = tail;
                                gen_matches(p, step, t, q)
                            }
                            _ => json_same(p, q),
                        }
                    })
                    && rest.is_empty()
            }
            _ => false,
        },
    }
}

pub fn pack(v: &Val) -> Val {
    Packer::default().pack(v).0
}

pub(crate) fn hmix(a: u64, b: u64) -> u64 {
    (a ^ b
        .wrapping_add(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(a << 6)
        .wrapping_add(a >> 2))
    .wrapping_mul(0x0100_0000_01b3)
}

pub(crate) fn hstr(s: &str) -> u64 {
    let mut x: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        x = (x ^ b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    x
}

pub(crate) fn hnum(d: &Decimal) -> u64 {
    if d.is_zero() {
        return 0x5bd1_e995;
    }
    if d.scale() == 0 {
        let m = d.mantissa();
        return hmix(hmix(m as u64, (m >> 64) as u64), 1);
    }
    let n = d.normalize();
    let m = n.mantissa();
    hmix(hmix(m as u64, (m >> 64) as u64), n.scale() as u64 + 1)
}

pub(crate) fn hash_of(v: &Val) -> u64 {
    match v {
        Val::Null => 1,
        Val::Bool(true) => 2,
        Val::Bool(false) => 3,
        Val::Num(d) => hmix(4, hnum(d)),
        Val::Str(s) => hmix(5, hstr(s)),
        Val::Arr(a) => a.iter().fold(6, |h, x| hmix(h, hash_of(x))),
        Val::Obj(o) => o
            .iter()
            .fold(7, |h, (k, x)| hmix(hmix(h, hstr(k)), hash_of(x))),
    }
}

fn measured(v: Val) -> (Val, u64, usize) {
    let (h, n) = (hash_of(&v), json_len(&v));
    (v, h, n)
}

#[derive(Default)]
struct Packer {
    done: HashMap<usize, (Val, u64, usize)>,
}

impl Packer {
    fn pack(&mut self, v: &Val) -> (Val, u64, usize) {
        let shared = match v {
            Val::Obj(o) => Rc::strong_count(o) > 1,
            Val::Arr(a) => Rc::strong_count(a) > 1,
            _ => return (v.clone(), hash_of(v), json_len(v)),
        };
        if shared {
            if let Some(p) = self.done.get(&v.ptr()) {
                return p.clone();
            }
        }
        let out = match v {
            Val::Obj(_) if is_literal(v) => measured(v.clone()),
            Val::Obj(o) if pack_mark(o) => measured(literal(v.clone())),
            Val::Obj(o) => {
                let mut kids: Option<Vec<Val>> = None;
                let mut h: u64 = 7;
                let mut n = 2 + o.len().saturating_sub(1);
                for (i, (k, x)) in o.iter().enumerate() {
                    let (px, xh, xn) = self.pack(x);
                    h = hmix(hmix(h, hstr(k)), xh);
                    n += super::value::js_str_quoted_len(k) + 1 + xn;
                    if px.ptr() != x.ptr() {
                        kids.get_or_insert_with(|| o.values().cloned().collect())[i] = px;
                    }
                }
                let packed = match kids {
                    Some(kids) => {
                        let mut out = Obj::with_capacity(o.len());
                        for ((k, _), px) in o.iter().zip(kids) {
                            out.push_unique(k.clone(), px);
                        }
                        Val::obj(out)
                    }
                    None => v.clone(),
                };
                (packed, h, n)
            }
            Val::Arr(a) => {
                let mut items: Option<Vec<Val>> = None;
                let mut hashes: Vec<u64> = Vec::with_capacity(a.len());
                let mut lens: Vec<usize> = Vec::with_capacity(a.len());
                for (i, x) in a.iter().enumerate() {
                    let (px, xh, xn) = self.pack(x);
                    hashes.push(xh);
                    lens.push(xn);
                    if px.ptr() != x.ptr() {
                        items.get_or_insert_with(|| (**a).clone())[i] = px;
                    }
                }
                let list: &[Val] = items.as_deref().unwrap_or(a);
                match pack_array(list, &hashes, &lens) {
                    Some(p) => measured(p),
                    None => {
                        let h = hashes.iter().fold(6, |h, x| hmix(h, *x));
                        let n = 2 + a.len().saturating_sub(1) + lens.iter().sum::<usize>();
                        (items.map(Val::arr).unwrap_or_else(|| v.clone()), h, n)
                    }
                }
            }
            _ => unreachable!(),
        };
        if shared {
            self.done.insert(v.ptr(), out.clone());
        }
        out
    }
}

struct Run {
    key: usize,
    n: usize,
    d: Option<Step>,
}

pub(crate) enum Packing<T, D, Index = u32> {
    Runs(Vec<(T, usize, Option<D>)>),
    Pick(Vec<T>, Vec<Index>),
}

pub(crate) type PackedInts = Packing<i64, i64>;

#[cfg(test)]
struct Scalars<T, Value, Same, Stepper, Follows, Len, StepLen, KeyOf, Dense, Offset> {
    count: usize,
    value: Value,
    marker: std::marker::PhantomData<T>,
    same: Same,
    step: Stepper,
    follows: Follows,
    len: Len,
    step_len: StepLen,
    key: KeyOf,
    dense: Dense,
    offset: Offset,
}

#[cfg(test)]
impl<T, D, K, Value, Same, Stepper, Follows, Len, StepLen, KeyOf, Dense, Offset>
    Scalars<T, Value, Same, Stepper, Follows, Len, StepLen, KeyOf, Dense, Offset>
where
    Value: Fn(usize) -> T,
    D: Clone,
    K: std::hash::Hash + Eq,
    Same: Fn(usize, usize) -> bool,
    Stepper: Fn(usize) -> Option<D>,
    Follows: Fn(usize, &D, usize) -> bool,
    Len: Fn(usize) -> usize,
    StepLen: Fn(&D) -> usize,
    KeyOf: Fn(usize) -> K,
    Dense: Fn() -> Option<(i64, usize)>,
    Offset: Fn(usize, i64) -> usize,
{
    fn runs(&self, mut visit: impl FnMut(usize, usize, Option<D>)) {
        let len = self.count;
        let mut i = 0;
        while i < len {
            let mut j = i + 1;
            while j < len && (self.same)(j, i) {
                j += 1;
            }
            if j - i == 1 && i + 2 < len {
                if let Some(d) = (self.step)(i) {
                    let mut m = i + 1;
                    while m < len && (self.follows)(i, &d, m) {
                        m += 1;
                    }
                    if m - i >= 3 {
                        visit(i, m - i, Some(d));
                        i = m;
                        continue;
                    }
                }
            }
            visit(i, j - i, None);
            i = j;
        }
    }

    fn pack(&self) -> Option<Packing<T, D>> {
        let len = self.count;
        if len < PACK_MIN {
            return None;
        }
        let mut runs_size = 12usize;
        self.runs(|key, n, d| {
            runs_size +=
                (self.len)(key) + digits(n) + 4 + d.as_ref().map_or(0, |d| (self.step_len)(d) + 1);
        });
        let to_runs = || {
            let mut out = Vec::new();
            self.runs(|key, n, d| out.push(((self.value)(key), n, d)));
            Packing::Runs(out)
        };
        let plain: usize = (0..len).map(|i| (self.len)(i) + 1).sum::<usize>() + 1;
        let plain8 = plain as f64 * 0.8;
        let floor = 2 * len + 18;
        if (runs_size as f64) < plain8 && runs_size <= floor {
            return Some(to_runs());
        }
        if (floor as f64) >= plain8 && (runs_size as f64) >= plain8 {
            return None;
        }
        let mut at: Vec<u32> = Vec::with_capacity(len);
        let mut firsts: Vec<usize> = Vec::new();
        match (self.dense)() {
            Some((low, span)) => {
                let mut table = vec![u32::MAX; span];
                for i in 0..len {
                    let slot = &mut table[(self.offset)(i, low)];
                    if *slot == u32::MAX {
                        *slot = firsts.len() as u32;
                        firsts.push(i);
                    }
                    at.push(*slot);
                }
            }
            None => {
                let mut seen: HashMap<K, u32> = HashMap::default();
                for i in 0..len {
                    let next = firsts.len() as u32;
                    let k = *seen.entry((self.key)(i)).or_insert_with(|| {
                        firsts.push(i);
                        next
                    });
                    at.push(k);
                }
            }
        }
        let pick_size: usize = 16
            + firsts.iter().map(|&i| (self.len)(i) + 1).sum::<usize>()
            + at.iter().map(|&k| digits(k as usize) + 1).sum::<usize>();
        if (runs_size as f64) < plain8 && runs_size <= pick_size {
            return Some(to_runs());
        }
        if (pick_size as f64) < plain8 {
            let values = firsts.iter().map(|&i| (self.value)(i)).collect();
            return Some(Packing::Pick(values, at));
        }
        None
    }
}

fn int_len(v: i64) -> usize {
    match v {
        0 => 1,
        v => (v.unsigned_abs().ilog10() + 1) as usize + (v < 0) as usize,
    }
}

fn int_runs(ints: &[i64], mut visit: impl FnMut(usize, usize, Option<i64>)) {
    let len = ints.len();
    let mut i = 0;
    while i < len {
        let first = ints[i];
        let mut j = i + 1;
        while j < len && ints[j] == first {
            j += 1;
        }
        if j - i == 1 && i + 2 < len {
            let d = ints[i + 1] - first;
            if d != 0 {
                let mut m = i + 2;
                let mut expect = ints[i + 1] + d;
                while m < len && ints[m] == expect {
                    m += 1;
                    expect += d;
                }
                if m - i >= 3 {
                    visit(i, m - i, Some(d));
                    i = m;
                    continue;
                }
            }
        }
        visit(i, j - i, None);
        i = j;
    }
}

pub(crate) fn pack_ints(ints: &[i64]) -> Option<PackedInts> {
    let len = ints.len();
    if len < PACK_MIN {
        return None;
    }
    let (mut low, mut high, mut plain) = (i64::MAX, i64::MIN, 1usize);
    for &v in ints {
        if v.unsigned_abs() >= 1 << 40 {
            return None;
        }
        low = low.min(v);
        high = high.max(v);
        plain += int_len(v) + 1;
    }
    let mut runs_size = 12usize;
    int_runs(ints, |key, n, d| {
        runs_size += int_len(ints[key]) + digits(n) + 4 + d.map_or(0, |d| int_len(d) + 1);
    });
    let runs = || {
        let mut out = Vec::new();
        int_runs(ints, |key, n, d| out.push((ints[key], n, d)));
        Packing::Runs(out)
    };
    let plain8 = plain as f64 * 0.8;
    let floor = 2 * len + 18;
    if (runs_size as f64) < plain8 && runs_size <= floor {
        return Some(runs());
    }
    if (floor as f64) >= plain8 && (runs_size as f64) >= plain8 {
        return None;
    }
    let span = (high - low) as usize + 1;
    let mut at: Vec<u32> = Vec::with_capacity(len);
    let mut firsts: Vec<usize> = Vec::new();
    if span <= 4 * len.max(1024) {
        let mut table = vec![u32::MAX; span];
        for (i, &v) in ints.iter().enumerate() {
            let slot = &mut table[(v - low) as usize];
            if *slot == u32::MAX {
                *slot = firsts.len() as u32;
                firsts.push(i);
            }
            at.push(*slot);
        }
    } else {
        let mut seen: HashMap<i64, u32> = HashMap::default();
        for (i, &v) in ints.iter().enumerate() {
            let next = firsts.len() as u32;
            let k = *seen.entry(v).or_insert_with(|| {
                firsts.push(i);
                next
            });
            at.push(k);
        }
    }
    let pick_size: usize = 16
        + firsts.iter().map(|&i| int_len(ints[i]) + 1).sum::<usize>()
        + at.iter().map(|&k| digits(k as usize) + 1).sum::<usize>();
    if (runs_size as f64) < plain8 && runs_size <= pick_size {
        return Some(runs());
    }
    if (pick_size as f64) < plain8 {
        return Some(Packing::Pick(firsts.iter().map(|&i| ints[i]).collect(), at));
    }
    None
}

#[cfg(test)]
fn pack_ints_general(ints: &[i64]) -> Option<PackedInts> {
    if ints.iter().any(|v| v.unsigned_abs() >= 1 << 40) {
        return None;
    }
    Scalars {
        count: ints.len(),
        value: |i: usize| ints[i],
        marker: std::marker::PhantomData,
        same: |i: usize, j: usize| ints[i] == ints[j],
        step: |i: usize| match ints[i + 1] - ints[i] {
            0 => None,
            d => Some(d),
        },
        follows: |i: usize, d: &i64, m: usize| {
            ((m - i) as i64)
                .checked_mul(*d)
                .and_then(|x| x.checked_add(ints[i]))
                == Some(ints[m])
        },
        len: |i: usize| int_len(ints[i]),
        step_len: |d: &i64| int_len(*d),
        key: |i: usize| ints[i],
        dense: || {
            let low = *ints.iter().min()?;
            let high = *ints.iter().max()?;
            let span = (high - low) as usize + 1;
            (span <= 4 * ints.len().max(1024)).then_some((low, span))
        },
        offset: |i: usize, low: i64| (ints[i] - low) as usize,
    }
    .pack()
}

pub(crate) fn pack_array(items: &[Val], hashes: &[u64], lens: &[usize]) -> Option<Val> {
    match pack_projected(items, hashes, lens, json_len)? {
        Packing::Runs(runs) => {
            let list = runs
                .into_iter()
                .map(|(key, n, d)| {
                    let v = items[key].clone();
                    match (d, n) {
                        (Some(d), n) => Val::arr(vec![v, Val::int(n as i64), d]),
                        (None, 1) => Val::arr(vec![v]),
                        (None, n) => Val::arr(vec![v, Val::int(n as i64)]),
                    }
                })
                .collect();
            let mut o = Obj::with_capacity(1);
            o.insert(Rc::from("$runs"), Val::arr(list));
            Some(Val::obj(o))
        }
        Packing::Pick(values, at) => {
            let mut o = Obj::with_capacity(2);
            o.insert(
                Rc::from("$pick"),
                Val::arr(values.into_iter().map(|i| items[i].clone()).collect()),
            );
            o.insert(
                Rc::from("at"),
                Val::arr(at.into_iter().map(|i| Val::int(i as i64)).collect()),
            );
            Some(Val::obj(o))
        }
    }
}

// A fixed record layout can price and compare a tuple of leaves without
// building the containing objects for every item. Restore the actual keys
// on the selected representatives and sparse numeric steps only.
pub(crate) fn pack_projected(
    items: &[Val],
    hashes: &[u64],
    lens: &[usize],
    mut step_len: impl FnMut(&Val) -> usize,
) -> Option<Packing<usize, Val, usize>> {
    if items.len() < PACK_MIN {
        return None;
    }
    let same = |i: usize, j: usize| hashes[i] == hashes[j] && json_same(&items[i], &items[j]);
    let len = items.len();
    let ints: Option<Vec<i64>> = items
        .iter()
        .map(|x| match x {
            Val::Num(d) if d.scale() == 0 && d.mantissa().unsigned_abs() < (1 << 40) => {
                Some(d.mantissa() as i64)
            }
            _ => None,
        })
        .collect();
    let numbers: Option<Vec<(Decimal, f64)>> = items
        .iter()
        .map(|x| match x {
            Val::Num(d) => Some((*d, f64_of(d))),
            _ => None,
        })
        .collect();
    let step_at = |i: usize| -> Option<Step> {
        if let Some(v) = &ints {
            let d = v[i + 1] - v[i];
            return Some(match d {
                0 => Step::Zero,
                d => Step::Num(Decimal::from(d), d as f64),
            });
        }
        match &numbers {
            None => inc_of(&items[i], &items[i + 1]),
            Some(ns) => {
                let ((x, fx), (y, fy)) = (ns[i], ns[i + 1]);
                if x == y {
                    return Some(Step::Zero);
                }
                if fx == fy {
                    return None;
                }
                let fd = fy - fx;
                if !fd.is_finite() || fx + fd != fy {
                    return None;
                }
                let d = y.checked_sub(x)?;
                (f64_of(&d) == fd).then_some(Step::Num(d, fd))
            }
        }
    };
    let follows = |i: usize, d: &Step, m: usize| -> bool {
        if let (Some(v), Step::Num(_, fd)) = (&ints, d) {
            return ((m - i) as i64)
                .checked_mul(*fd as i64)
                .and_then(|x| x.checked_add(v[i]))
                == Some(v[m]);
        }
        match (&numbers, d) {
            (Some(ns), Step::Num(dd, fd)) => {
                let ((x, fx), (y, fy)) = (ns[i], ns[m]);
                let t = m - i;
                if fx + (t as f64) * fd != fy {
                    return false;
                }
                dd.checked_mul(Decimal::from(t))
                    .and_then(|step| x.checked_add(step))
                    .is_some_and(|v| v == y)
            }
            _ => gen_matches(&items[i], d, m - i, &items[m]),
        }
    };
    let mut runs: Vec<Run> = Vec::new();
    let mut i = 0;
    while i < len {
        let mut j = i + 1;
        while j < len && same(j, i) {
            j += 1;
        }
        if j - i == 1 && i + 2 < len {
            if let Some(d) = step_at(i) {
                if !matches!(d, Step::Zero) {
                    let mut m = i + 1;
                    while m < len && follows(i, &d, m) {
                        m += 1;
                    }
                    if m - i >= 3 {
                        runs.push(Run {
                            key: i,
                            n: m - i,
                            d: Some(d),
                        });
                        i = m;
                        continue;
                    }
                }
            }
        }
        runs.push(Run {
            key: i,
            n: j - i,
            d: None,
        });
        i = j;
    }
    let mut values: Vec<usize> = Vec::new();
    let mut seen: HashMap<u64, usize> = HashMap::default();
    let mut clash: Vec<(u64, usize)> = Vec::new();
    let mut at = Vec::with_capacity(len);
    for i in 0..len {
        let first = seen.get(&hashes[i]).copied();
        let k = match first {
            Some(k) if json_same(&items[values[k]], &items[i]) => k,
            Some(_) => match clash
                .iter()
                .find(|(h, k)| *h == hashes[i] && json_same(&items[values[*k]], &items[i]))
            {
                Some((_, k)) => *k,
                None => {
                    values.push(i);
                    clash.push((hashes[i], values.len() - 1));
                    values.len() - 1
                }
            },
            None => {
                values.push(i);
                seen.insert(hashes[i], values.len() - 1);
                values.len() - 1
            }
        };
        at.push(k);
    }
    let plain: usize = lens.iter().map(|l| l + 1).sum::<usize>() + 1;
    let runs_size: usize = runs
        .iter()
        .map(|r| {
            lens[r.key]
                + digits(r.n)
                + 4
                + r.d
                    .as_ref()
                    .map(|d| step_len(&step_val(d)) + 1)
                    .unwrap_or(0)
        })
        .sum::<usize>()
        + 12;
    let pick_size: usize = values.iter().map(|&i| lens[i] + 1).sum::<usize>()
        + at.iter().map(|&i| digits(i) + 1).sum::<usize>()
        + 16;
    let plain8 = plain as f64 * 0.8;
    if (runs_size as f64) < plain8 && runs_size <= pick_size {
        return Some(Packing::Runs(
            runs.into_iter()
                .map(|r| (r.key, r.n, r.d.as_ref().map(step_val)))
                .collect(),
        ));
    }
    if (pick_size as f64) < plain8 {
        return Some(Packing::Pick(values, at));
    }
    None
}

fn gen(v: &Val, d: &Val, t: usize) -> R<Val> {
    match d {
        Val::Num(dd) => match v {
            Val::Num(x) => {
                let m = dd
                    .checked_mul(Decimal::from(t))
                    .ok_or_else(|| bad("$runs step overflow"))?;
                Ok(Val::Num(
                    x.checked_add(m).ok_or_else(|| bad("$runs step overflow"))?,
                ))
            }
            _ => Err(bad("$runs step on a value that is not a number")),
        },
        Val::Obj(steps) => match v {
            Val::Arr(a) => {
                let mut c = (**a).clone();
                for (k, s) in steps.iter() {
                    let i = js_number_index(k).ok_or_else(|| bad("$runs step key"))?;
                    let cur = c.get(i).cloned().ok_or_else(|| bad("$runs step key"))?;
                    c[i] = gen(&cur, s, t)?;
                }
                Ok(Val::arr(c))
            }
            Val::Obj(o) => {
                let mut c = (**o).clone();
                for (k, s) in steps.iter() {
                    let cur = c.get(k).cloned().ok_or_else(|| bad("$runs step key"))?;
                    c.set(k, gen(&cur, s, t)?);
                }
                Ok(Val::obj(c))
            }
            _ => Err(bad("$runs step tree on a scalar")),
        },
        _ => Err(bad("$runs step must be a number or a tree")),
    }
}

pub fn unpack(v: &Val) -> R<Val> {
    match v {
        Val::Arr(a) => Ok(Val::arr(a.iter().map(unpack).collect::<R<Vec<_>>>()?)),
        Val::Obj(o) => {
            if is_literal(v) {
                return Ok(v.clone());
            }
            if let Some(runs) = o.get("$runs") {
                let runs = runs.as_arr().ok_or_else(|| bad("$runs must be a list"))?;
                let mut out = Vec::new();
                for r in runs.iter() {
                    let r = r
                        .as_arr()
                        .ok_or_else(|| bad("$runs entry must be a list"))?;
                    let x = r.first().ok_or_else(|| bad("empty $runs entry"))?;
                    let n = match r.get(1) {
                        Some(n) => n.as_usize().ok_or_else(|| bad("$runs count"))?,
                        None => 1,
                    };
                    if n > 10_000_000 || out.len() + n > 50_000_000 {
                        return Err(bad("$runs count too large"));
                    }
                    match r.get(2) {
                        Some(d) => {
                            for t in 0..n {
                                out.push(unpack(&gen(x, d, t)?)?);
                            }
                        }
                        None => {
                            let u = unpack(x)?;
                            for _ in 0..n {
                                out.push(u.clone());
                            }
                        }
                    }
                }
                return Ok(Val::arr(out));
            }
            if let Some(p) = o.get("$pick") {
                let vals = unpack(p)?;
                let vals = vals.as_arr().ok_or_else(|| bad("$pick must be a list"))?;
                let at = unpack(o.get("at").unwrap_or(&Val::Null))?;
                let at = at.as_arr().ok_or_else(|| bad("$pick needs at"))?;
                let mut out = Vec::with_capacity(at.len());
                for i in at.iter() {
                    let i = i.as_usize().ok_or_else(|| bad("$pick index"))?;
                    out.push(
                        vals.get(i)
                            .cloned()
                            .ok_or_else(|| bad("$pick index out of range"))?,
                    );
                }
                return Ok(Val::arr(out));
            }
            let mut out = Obj::with_capacity(o.len());
            for (k, x) in o.iter() {
                out.push_unique(k.clone(), unpack(x)?);
            }
            Ok(Val::obj(out))
        }
        _ => Ok(v.clone()),
    }
}

fn ns_text(n: u64, out: &mut [u8; 40]) -> usize {
    let (unit, suffix): (u64, &[u8]) = match n {
        0..1_000 => (1, b"ns"),
        1_000..1_000_000 => (1_000, "\u{b5}s".as_bytes()),
        1_000_000..1_000_000_000 => (1_000_000, b"ms"),
        _ => (1_000_000_000, b"s"),
    };
    let (mut q, mut t) = (n / unit, 0);
    if unit > 1 {
        let r = n % unit;
        t = r * 10 / unit;
        let rem = r * 10 - t * unit;
        if rem * 2 > unit || (rem * 2 == unit && t % 2 == 1) {
            t += 1;
        }
        if t == 10 {
            t = 0;
            q += 1;
        }
    }
    let mut digits = [0u8; 20];
    let mut d = 0;
    loop {
        digits[d] = b'0' + (q % 10) as u8;
        d += 1;
        q /= 10;
        if q == 0 {
            break;
        }
    }
    let mut at = 0;
    while d > 0 {
        d -= 1;
        out[at] = digits[d];
        at += 1;
    }
    out[at] = b'.';
    out[at + 1] = b'0' + t as u8;
    at += 2;
    out[at..at + suffix.len()].copy_from_slice(suffix);
    at + suffix.len()
}

pub fn duration_perf(d: std::time::Duration) -> Result<u64, String> {
    let secs = d.as_secs();
    let nanos = d.subsec_nanos() as u64;
    let (whole, frac, divisor, unit) = if secs > 0 {
        (secs, nanos, 100_000_000u64, 1_000_000_000u64)
    } else if nanos >= 1_000_000 {
        (nanos / 1_000_000, nanos % 1_000_000, 100_000, 1_000_000)
    } else if nanos >= 1_000 {
        (nanos / 1_000, nanos % 1_000, 100, 1_000)
    } else {
        return Ok(nanos);
    };
    let mut digit = frac / divisor;
    let rest = frac % divisor;
    let mut whole = whole;
    if rest * 2 > divisor || (rest * 2 == divisor && digit % 2 == 1) {
        digit += 1;
        if digit == 10 {
            digit = 0;
            whole += 1;
        }
    }
    if unit < 1_000_000_000 && whole >= 1_000 {
        return Err(format!("{d:.1?}"));
    }
    Ok(whole * unit + digit * (unit / 10))
}

pub fn perf_text<T>(n: u64, make: impl FnOnce(&str) -> T) -> T {
    let mut buf = [0u8; 40];
    let len = ns_text(n, &mut buf);
    make(std::str::from_utf8(&buf[..len]).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    #[test]
    fn durations_round_like_debug_formatting() {
        use super::{duration_perf, perf_text};
        let mut n: u64 = 0;
        while n < 50_000_000_000_000 {
            let d = std::time::Duration::from_nanos(n);
            let text = format!("{d:.1?}");
            match duration_perf(d) {
                Ok(v) => assert_eq!(perf_text(v, str::to_string), text, "{n}"),
                Err(t) => assert_eq!(t, text),
            }
            n = if n < 2_000_000 {
                n + 1
            } else {
                n * 21 / 20 + 13
            };
        }
        for n in [
            999_950u64,
            999_949,
            999_999_950,
            1_000_000_000,
            59_999_999_999,
            1_050,
            1_150,
            1_250,
        ] {
            let d = std::time::Duration::from_nanos(n);
            let text = format!("{d:.1?}");
            match duration_perf(d) {
                Ok(v) => assert_eq!(perf_text(v, str::to_string), text, "{n}"),
                Err(t) => assert_eq!(t, text),
            }
        }
    }

    #[test]
    fn timings_print_like_rust_duration() {
        let text = |n: u64| {
            let mut buf = [0u8; 40];
            let len = super::ns_text(n, &mut buf);
            String::from_utf8(buf[..len].to_vec()).unwrap()
        };
        let mut n: u64 = 0;
        while n < 5_000_000_000_000 {
            assert_eq!(
                text(n),
                format!("{:.1?}", std::time::Duration::from_nanos(n)),
                "{n}"
            );
            n = n * 3 / 2 + 7 + (n % 13);
        }
        for n in [
            1050,
            1150,
            1250,
            1450,
            999_950,
            999_999_999,
            1_000_000_000,
            1_250_000_000,
        ] {
            assert_eq!(
                text(n),
                format!("{:.1?}", std::time::Duration::from_nanos(n)),
                "{n}"
            );
        }
    }
}

#[cfg(test)]
mod int_packing_tests {
    use super::*;

    fn text(p: Option<PackedInts>) -> String {
        match p {
            None => "none".to_string(),
            Some(Packing::Runs(runs)) => format!("runs {runs:?}"),
            Some(Packing::Pick(values, at)) => format!("pick {values:?} {at:?}"),
        }
    }

    #[test]
    fn int_packing_matches_the_general_path() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for case in 0..2000 {
            let len = next(80) as usize;
            let base = next(4000) as i64 - 2000;
            let step = next(9) as i64 - 4;
            let spread = [3, 20, 1000, 1 << 41][case % 4];
            let ints: Vec<i64> = (0..len)
                .map(|i| match next(5) {
                    0 => base,
                    1 => base + step * i as i64,
                    2 => base + next(spread) as i64,
                    3 => base + step * (i as i64 % 5),
                    _ => (next(spread) as i64) * if next(2) == 0 { -1 } else { 1 },
                })
                .collect();
            assert_eq!(
                text(pack_ints(&ints)),
                text(pack_ints_general(&ints)),
                "{ints:?}"
            );
        }
    }
}
