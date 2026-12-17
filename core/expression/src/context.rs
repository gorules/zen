use chrono::{DateTime, Timelike, Utc};
use chrono_tz::Tz;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::rc::Rc;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

pub use chrono_tz::Tz as Timezone;

pub type Instant = DateTime<Utc>;

const GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;
const DRAWN_BITS: u64 = (1 << 53) - 1;

fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

pub fn row_seed(base: u64, row: usize) -> u64 {
    mix(base ^ mix((row as u64).wrapping_add(1).wrapping_mul(GAMMA))) & DRAWN_BITS
}

const FNV_OFFSET: u64 = 0xCBF2_9CE4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01B3;
const SCOPE_KEY: u64 = 0xA076_1D64_78BD_642F;
const SITE_KEY: u64 = 0xE703_7ED1_A0B4_28DB;

pub fn location(parts: &[&str]) -> u64 {
    let mut hash = FNV_OFFSET;
    for part in parts {
        for byte in part.bytes().chain(std::iter::once(0xFF)) {
            hash = (hash ^ byte as u64).wrapping_mul(FNV_PRIME);
        }
    }
    match mix(hash) {
        0 => 1,
        located => located,
    }
}

fn entropy() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    static DRAWN: AtomicU64 = AtomicU64::new(0);
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(DRAWN.fetch_add(1, Ordering::Relaxed));
    hasher.write_usize(&hasher as *const _ as usize);
    mix(hasher.finish())
}

fn nest(scope: u64, part: u64) -> u64 {
    mix(scope.wrapping_mul(GAMMA) ^ part ^ SCOPE_KEY)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Site {
    label: u64,
    index: u32,
}

impl Site {
    pub const SCRIPT: Site = Site {
        label: 0,
        index: u32::MAX,
    };

    pub const fn new(label: u64, index: u32) -> Self {
        Self { label, index }
    }

    pub const fn label(&self) -> u64 {
        self.label
    }

    pub const fn index(&self) -> u32 {
        self.index
    }

    pub const fn labelled(self, label: u64) -> Self {
        Self {
            label,
            index: self.index,
        }
    }

    fn key(&self, scope: u64, field: u64) -> u64 {
        let field = match self.label {
            0 => field,
            label => label,
        };
        let located = mix(mix(scope ^ SITE_KEY) ^ field);
        mix(located ^ (self.index as u64).wrapping_add(1).wrapping_mul(GAMMA))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Draw {
    base: u64,
    address: u64,
}

impl Draw {
    fn new(base: u64, key: u64, n: u64) -> Self {
        Self {
            base,
            address: mix(mix(key).wrapping_add(n.wrapping_add(1).wrapping_mul(GAMMA))),
        }
    }

    pub fn word(&self, i: u64) -> u64 {
        mix(mix(self.base ^ self.address).wrapping_add(i.wrapping_add(1).wrapping_mul(GAMMA)))
    }

    pub fn unit(&self) -> f64 {
        (self.word(0) >> 11) as f64 / (1u64 << 53) as f64
    }

    pub fn int(&self, upper: i64) -> Option<i64> {
        let range = u64::try_from(upper).ok()?.wrapping_add(1);
        let mut i = 0;
        loop {
            let product = self.word(i) as u128 * range as u128;
            let low = product as u64;
            if low >= range || low >= range.wrapping_neg() % range {
                return Some((product >> 64) as i64);
            }
            i += 1;
        }
    }

    pub fn fresh() -> Self {
        Self {
            base: entropy(),
            address: entropy(),
        }
    }
}

thread_local! {
    static CLOCK_READS: Cell<u64> = const { Cell::new(0) };
}

static UNROWED: AtomicU64 = AtomicU64::new(0);

pub fn system_now() -> Instant {
    Utc::now()
}

pub fn system_timezone() -> Tz {
    static CACHED: OnceLock<Tz> = OnceLock::new();
    *CACHED.get_or_init(|| {
        iana_time_zone::get_timezone()
            .ok()
            .and_then(|tz| Tz::from_str(&tz).ok())
            .unwrap_or(Tz::UTC)
    })
}

pub fn parse_timezone(name: &str) -> Option<Tz> {
    Tz::from_str(name).ok()
}

pub fn parse_instant(text: &str) -> Option<Instant> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

pub fn instant_from_millis(ms: i64) -> Option<Instant> {
    DateTime::from_timestamp_millis(ms)
}

pub fn format_instant(at: &Instant) -> String {
    instant_text(at, str::to_string)
}

fn instant_text<R>(at: &Instant, take: impl FnOnce(&str) -> R) -> R {
    use chrono::Datelike;
    let at = at.naive_utc();
    let year = at.year();
    if !(0..=9999).contains(&year) {
        let nanos = at.nanosecond() % 1_000_000_000;
        let format = match (nanos % 1_000_000, nanos % 1_000) {
            (0, _) => "%Y-%m-%dT%H:%M:%S%.3fZ",
            (_, 0) => "%Y-%m-%dT%H:%M:%S%.6fZ",
            _ => "%Y-%m-%dT%H:%M:%S%.9fZ",
        };
        return take(&at.format(format).to_string());
    }
    let mut text = *b"0000-00-00T00:00:00.000000000Z";
    fn put(text: &mut [u8], n: u32) {
        let mut n = n;
        for d in text.iter_mut().rev() {
            *d = b'0' + (n % 10) as u8;
            n /= 10;
        }
    }
    let nanos = at.nanosecond();
    put(&mut text[0..4], year as u32);
    put(&mut text[5..7], at.month());
    put(&mut text[8..10], at.day());
    put(&mut text[11..13], at.hour());
    put(&mut text[14..16], at.minute());
    put(&mut text[17..19], at.second() + nanos / 1_000_000_000);
    let nanos = nanos % 1_000_000_000;
    put(&mut text[20..29], nanos);
    let end = match (nanos % 1_000_000, nanos % 1_000) {
        (0, _) => 23,
        (_, 0) => 26,
        _ => 29,
    };
    text[end] = b'Z';
    take(&String::from_utf8_lossy(&text[..=end]))
}

pub fn clock_reads() -> u64 {
    CLOCK_READS.get()
}

pub fn unrowed_draws() -> u64 {
    UNROWED.load(Ordering::Relaxed)
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Pinned {
    pub now: Option<Instant>,
    pub timezone: Option<Tz>,
    pub seed: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Stream {
    Root,
    Row(u32),
    Item(u32),
}

#[derive(Debug, Clone, Default)]
struct Node {
    seed: Option<u64>,
    draws: u64,
    touched: bool,
    counts: Vec<(u64, u64)>,
}

impl Node {
    fn drew(&self) -> bool {
        self.draws > 0 || self.touched
    }

    fn rewound(&self) -> Self {
        Self {
            seed: self.seed,
            ..Self::default()
        }
    }

    fn count(&mut self, key: u64) -> u64 {
        self.draws += 1;
        match self.counts.binary_search_by_key(&key, |&(k, _)| k) {
            Ok(at) => {
                let n = self.counts[at].1;
                self.counts[at].1 += 1;
                n
            }
            Err(at) => {
                self.counts.insert(at, (key, 1));
                0
            }
        }
    }
}

#[derive(Debug, Clone)]
struct Item {
    parent: Stream,
    index: usize,
    node: Node,
}

#[derive(Debug, Default, Clone)]
struct Streams {
    root: Node,
    rows: Vec<Node>,
    items: Vec<Item>,
    children: BTreeMap<(Stream, usize), u32>,
}

impl Streams {
    fn row(&mut self, row: u32) -> &mut Node {
        let at = row as usize;
        if self.rows.len() <= at {
            self.rows.resize(at + 1, Node::default());
        }
        &mut self.rows[at]
    }

    fn node(&mut self, stream: Stream) -> Option<&mut Node> {
        match stream {
            Stream::Root => Some(&mut self.root),
            Stream::Row(row) => Some(self.row(row)),
            Stream::Item(item) => self.items.get_mut(item as usize).map(|item| &mut item.node),
        }
    }

    fn peek(&self, stream: Stream) -> Option<&Node> {
        match stream {
            Stream::Root => Some(&self.root),
            Stream::Row(row) => self.rows.get(row as usize),
            Stream::Item(item) => self.items.get(item as usize).map(|item| &item.node),
        }
    }

    fn parent(&self, stream: Stream) -> Option<Stream> {
        match stream {
            Stream::Root => None,
            Stream::Row(_) => Some(Stream::Root),
            Stream::Item(item) => self.items.get(item as usize).map(|item| item.parent),
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn base(&mut self, stream: Stream) -> u64 {
        if let Some(seed) = self.node(stream).and_then(|node| node.seed) {
            return seed;
        }
        let seed = match stream {
            Stream::Root => entropy() & DRAWN_BITS,
            Stream::Row(row) => row_seed(self.base(Stream::Root), row as usize),
            Stream::Item(item) => match self.items.get(item as usize) {
                Some(&Item { parent, index, .. }) => row_seed(self.base(parent), index),
                None => entropy() & DRAWN_BITS,
            },
        };
        if let Some(node) = self.node(stream) {
            node.seed = Some(seed);
        }
        seed
    }

    fn touch(&mut self, stream: Stream) {
        let mut up = self.parent(stream);
        while let Some(parent) = up {
            match self.node(parent) {
                Some(node) if !node.touched => node.touched = true,
                _ => break,
            }
            up = self.parent(parent);
        }
    }

    fn draw(&mut self, stream: Stream, key: u64) -> Draw {
        let base = self.base(stream);
        let n = self.node(stream).map_or(0, |node| node.count(key));
        self.touch(stream);
        Draw::new(base, key, n)
    }

    fn child(&mut self, parent: Stream, index: usize) -> Stream {
        if let Some(&item) = self.children.get(&(parent, index)) {
            return Stream::Item(item);
        }
        let item = self.items.len() as u32;
        self.items.push(Item {
            parent,
            index,
            node: Node::default(),
        });
        self.children.insert((parent, index), item);
        Stream::Item(item)
    }

    fn drew(&self) -> bool {
        self.root.drew()
            || self.rows.iter().any(Node::drew)
            || self.items.iter().any(|item| item.node.drew())
    }

    fn rewound(&self) -> Self {
        Self {
            root: self.root.rewound(),
            rows: self.rows.iter().map(Node::rewound).collect(),
            items: self
                .items
                .iter()
                .map(|item| Item {
                    parent: item.parent,
                    index: item.index,
                    node: item.node.rewound(),
                })
                .collect(),
            children: self.children.clone(),
        }
    }

    fn reset(&mut self) {
        self.rows.clear();
        self.items.clear();
        self.children.clear();
    }

    fn restart(&mut self, row: u32) {
        if let Some(node) = self.rows.get_mut(row as usize) {
            *node = Node::default();
        }
        let parent = Stream::Row(row);
        let stale: Vec<(Stream, usize)> = self
            .children
            .range((parent, 0)..=(parent, usize::MAX))
            .map(|(key, _)| *key)
            .collect();
        for key in stale {
            self.children.remove(&key);
        }
    }
}

#[derive(Debug)]
struct Shared {
    now: OnceCell<Instant>,
    stamp: OnceCell<Arc<str>>,
    timezone: Tz,
    timezone_pinned: bool,
    batch: bool,
    streams: RefCell<Streams>,
}

impl Shared {
    fn new(pinned: Pinned, batch: bool) -> Self {
        let streams = Streams {
            root: Node {
                seed: pinned.seed,
                ..Node::default()
            },
            ..Streams::default()
        };
        Self {
            now: pinned.now.map_or_else(OnceCell::new, OnceCell::from),
            stamp: OnceCell::new(),
            timezone: pinned.timezone.unwrap_or_else(system_timezone),
            timezone_pinned: pinned.timezone.is_some(),
            batch,
            streams: RefCell::new(streams),
        }
    }

    fn now(&self) -> Instant {
        *self.now.get_or_init(|| {
            CLOCK_READS.set(CLOCK_READS.get() + 1);
            system_now()
        })
    }

    fn evaluated_at(&self) -> Arc<str> {
        self.stamp
            .get_or_init(|| instant_text(&self.now(), |text| Arc::from(text)))
            .clone()
    }

    fn zone(&self) -> Arc<str> {
        thread_local! {
            static LAST: RefCell<(Tz, Arc<str>)> =
                RefCell::new((Tz::UTC, Arc::from(Tz::UTC.name())));
        }
        LAST.with_borrow_mut(|(zone, name)| {
            if *zone != self.timezone {
                (*zone, *name) = (self.timezone, Arc::from(self.timezone.name()));
            }
            name.clone()
        })
    }

    fn row_stream(&self, row: usize) -> Stream {
        match self.batch {
            true => Stream::Row(row as u32),
            false => Stream::Root,
        }
    }

    fn child(&self, parent: Stream, index: usize) -> Stream {
        self.streams.borrow_mut().child(parent, index)
    }

    fn existing(&self, pick: Pick) -> Option<Stream> {
        match pick {
            Pick::Stream(stream) => Some(stream),
            Pick::Child(parent, index) => self
                .streams
                .borrow()
                .children
                .get(&(parent, index))
                .map(|&item| Stream::Item(item)),
        }
    }

    fn seed(&self) -> Option<u64> {
        let streams = self.streams.borrow();
        let root = &streams.root;
        let drew = match self.batch {
            true => root.draws > 0,
            false => root.drew(),
        };
        drew.then_some(root.seed).flatten()
    }

    fn stream_seed(&self, stream: Stream) -> Option<u64> {
        if stream == Stream::Root {
            return self.seed();
        }
        let streams = self.streams.borrow();
        streams
            .peek(stream)
            .filter(|node| node.drew())
            .and_then(|node| node.seed)
    }

    fn draw(&self, stream: Stream, key: u64) -> Draw {
        if self.batch && stream == Stream::Root {
            UNROWED.fetch_add(1, Ordering::Relaxed);
        }
        self.streams.borrow_mut().draw(stream, key)
    }
}

#[derive(Debug, Clone, Copy)]
enum Pick {
    Stream(Stream),
    Child(Stream, usize),
}

impl Pick {
    fn resolve(self, shared: &Shared) -> Stream {
        match self {
            Pick::Stream(stream) => stream,
            Pick::Child(parent, index) => shared.child(parent, index),
        }
    }
}

#[derive(Debug, Clone, Default)]
enum Rows {
    #[default]
    Direct,
    One(Pick),
    Picked(Rc<Picked>),
    Items(Rc<Items>),
}

#[derive(Debug)]
struct Picked {
    rows: Rc<[usize]>,
    rest: Rows,
}

#[derive(Debug)]
struct Items {
    items: Rc<[(usize, usize)]>,
    rest: Rows,
}

impl Rows {
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn pick(&self, shared: &Shared, row: usize) -> Pick {
        match self {
            Rows::Direct => Pick::Stream(shared.row_stream(row)),
            Rows::One(pick) => *pick,
            Rows::Picked(picked) => {
                let row = picked.rows.get(row).copied().unwrap_or(row);
                picked.rest.pick(shared, row)
            }
            Rows::Items(items) => match items.items.get(row) {
                Some(&(at, index)) => {
                    Pick::Child(items.rest.pick(shared, at).resolve(shared), index)
                }
                None => items.rest.pick(shared, row),
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct EvaluationContext {
    shared: Rc<Shared>,
    rows: Rows,
    scope: u64,
    field: u64,
}

impl Default for EvaluationContext {
    fn default() -> Self {
        Self::new(Pinned::default())
    }
}

impl EvaluationContext {
    pub fn new(pinned: Pinned) -> Self {
        Self {
            shared: Rc::new(Shared::new(pinned, false)),
            rows: Rows::Direct,
            scope: 0,
            field: 0,
        }
    }

    pub fn batch(pinned: Pinned) -> Self {
        Self {
            shared: Rc::new(Shared::new(pinned, true)),
            rows: Rows::Direct,
            scope: 0,
            field: 0,
        }
    }

    pub fn is_batch(&self) -> bool {
        self.shared.batch
    }

    pub fn now(&self) -> Instant {
        self.shared.now()
    }

    pub fn evaluated_at(&self) -> Arc<str> {
        self.shared.evaluated_at()
    }

    pub fn zone(&self) -> Arc<str> {
        self.shared.zone()
    }

    pub fn timezone_pinned(&self) -> bool {
        self.shared.timezone_pinned
    }

    pub fn timezone(&self) -> Tz {
        self.shared.timezone
    }

    pub fn row(&self, row: usize) -> RowContext<'_> {
        RowContext::new(self, row)
    }

    pub fn stream(&self, row: usize) -> Stream {
        self.rows.pick(&self.shared, row).resolve(&self.shared)
    }

    /// The outer request owning this row, including nested loop items.
    pub fn request_stream(&self, row: usize) -> Stream {
        let mut stream = self.stream(row);
        while let Stream::Item(_) = stream {
            let Some(parent) = self.shared.streams.borrow().parent(stream) else {
                break;
            };
            stream = parent;
        }
        stream
    }

    pub fn is_direct(&self) -> bool {
        matches!(self.rows, Rows::Direct)
    }

    fn uniform(&self) -> bool {
        match self.rows {
            Rows::Direct => !self.shared.batch,
            Rows::One(_) => true,
            Rows::Picked(_) | Rows::Items(_) => false,
        }
    }

    fn narrowed(&self, rows: Rows) -> Self {
        Self {
            shared: self.shared.clone(),
            rows,
            scope: self.scope,
            field: self.field,
        }
    }

    pub fn nested(&self, part: u64) -> Self {
        Self {
            shared: self.shared.clone(),
            rows: self.rows.clone(),
            scope: nest(self.scope, part),
            field: 0,
        }
    }

    pub fn located(&self, field: u64) -> Self {
        Self {
            shared: self.shared.clone(),
            rows: self.rows.clone(),
            scope: self.scope,
            field,
        }
    }

    pub fn scope(&self) -> u64 {
        self.scope
    }

    pub fn field(&self) -> u64 {
        self.field
    }

    pub fn rows(&self, rows: &[usize]) -> Self {
        if self.uniform() {
            return self.clone();
        }
        self.picked(Rc::from(rows))
    }

    pub fn picked(&self, rows: Rc<[usize]>) -> Self {
        if self.uniform() {
            return self.clone();
        }
        self.narrowed(Rows::Picked(Rc::new(Picked {
            rows,
            rest: self.rows.clone(),
        })))
    }

    pub fn items(&self, items: &[(usize, usize)]) -> Self {
        self.narrowed(Rows::Items(Rc::new(Items {
            items: Rc::from(items),
            rest: self.rows.clone(),
        })))
    }

    pub fn item(&self, index: usize) -> Self {
        let parent = self.rows.pick(&self.shared, 0).resolve(&self.shared);
        self.narrowed(Rows::One(Pick::Child(parent, index)))
    }

    pub fn at(&self, row: usize) -> Self {
        if self.uniform() {
            return self.clone();
        }
        self.narrowed(Rows::One(self.rows.pick(&self.shared, row)))
    }

    pub fn replay(&self) -> Self {
        let streams = self.shared.streams.borrow();
        if !streams.drew() {
            return self.clone();
        }
        let shared = Shared {
            now: self.shared.now.clone(),
            stamp: self.shared.stamp.clone(),
            timezone: self.shared.timezone,
            timezone_pinned: self.shared.timezone_pinned,
            batch: self.shared.batch,
            streams: RefCell::new(streams.rewound()),
        };
        Self {
            shared: Rc::new(shared),
            rows: self.rows.clone(),
            scope: self.scope,
            field: self.field,
        }
    }

    pub fn reset(&self) {
        self.shared.streams.borrow_mut().reset();
    }

    pub fn restart(&self, rows: &[usize]) {
        if !self.is_direct() || !self.shared.batch {
            return;
        }
        let mut streams = self.shared.streams.borrow_mut();
        for &row in rows {
            streams.restart(row as u32);
        }
    }

    pub fn seed(&self) -> Option<u64> {
        match self.rows {
            Rows::One(pick) => self
                .shared
                .existing(pick)
                .and_then(|stream| self.shared.stream_seed(stream)),
            _ => self.shared.seed(),
        }
    }

    pub fn row_seed(&self, row: usize) -> Option<u64> {
        match (&self.rows, self.shared.batch) {
            (Rows::Direct, true) => self.shared.stream_seed(Stream::Row(row as u32)),
            _ => self.seed(),
        }
    }

    pub fn draw(&self, row: usize, site: Site) -> Draw {
        let key = site.key(self.scope, self.field);
        self.shared.draw(self.stream(row), key)
    }

    pub fn next_u64(&self, row: usize, site: Site) -> u64 {
        self.draw(row, site).word(0)
    }

    pub fn random_f64(&self, row: usize, site: Site) -> f64 {
        self.draw(row, site).unit()
    }

    pub fn random_int(&self, row: usize, site: Site, upper: i64) -> Option<i64> {
        self.draw(row, site).int(upper)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RowContext<'a> {
    context: &'a EvaluationContext,
    row: usize,
    site: Site,
}

impl<'a> RowContext<'a> {
    pub fn new(context: &'a EvaluationContext, row: usize) -> Self {
        Self {
            context,
            row,
            site: Site::default(),
        }
    }

    pub fn with_site(self, site: Site) -> Self {
        Self { site, ..self }
    }

    pub fn site(&self) -> Site {
        self.site
    }

    pub fn context(&self) -> &'a EvaluationContext {
        self.context
    }

    pub fn index(&self) -> usize {
        self.row
    }

    pub fn now(&self) -> Instant {
        self.context.now()
    }

    pub fn timezone(&self) -> Tz {
        self.context.timezone()
    }

    pub fn next_u64(&self) -> u64 {
        self.context.next_u64(self.row, self.site)
    }

    pub fn random_f64(&self) -> f64 {
        self.context.random_f64(self.row, self.site)
    }

    pub fn random_int(&self, upper: i64) -> Option<i64> {
        self.context.random_int(self.row, self.site, upper)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SITE: Site = Site::new(0, 0);

    fn seeded(seed: u64) -> Pinned {
        Pinned {
            seed: Some(seed),
            ..Pinned::default()
        }
    }

    #[test]
    fn a_seeded_context_repeats_its_stream() {
        let pinned = Pinned {
            timezone: Some(Tz::UTC),
            ..seeded(42)
        };
        let a = EvaluationContext::new(pinned);
        let b = EvaluationContext::new(pinned);
        let xs: Vec<Option<i64>> = (0..8).map(|_| a.random_int(0, SITE, 1000)).collect();
        let ys: Vec<Option<i64>> = (0..8).map(|_| b.random_int(0, SITE, 1000)).collect();
        assert_eq!(xs, ys);
        assert_eq!(a.seed(), Some(42));
    }

    #[test]
    fn a_context_reads_now_once() {
        let before = clock_reads();
        let context = EvaluationContext::default();
        assert_eq!(clock_reads(), before);
        let first = context.now();
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert_eq!(context.now(), first);
        assert_eq!(context.at(3).item(2).now(), first);
        assert_eq!(clock_reads(), before + 1);
        assert_eq!(context.seed(), None);
    }

    #[test]
    fn a_batch_reads_now_once_for_all_rows() {
        let before = clock_reads();
        let batch = EvaluationContext::batch(Pinned::default());
        let rows: Vec<Instant> = (0..16).map(|row| batch.at(row).now()).collect();
        assert!(rows.iter().all(|at| *at == rows[0]));
        assert_eq!(clock_reads(), before + 1);
        let pinned = EvaluationContext::batch(Pinned {
            now: parse_instant("2026-11-04T09:30:00Z"),
            ..Pinned::default()
        });
        for row in 0..16 {
            assert_eq!(pinned.at(row).now(), pinned.now());
        }
        assert_eq!(clock_reads(), before + 1);
    }

    #[test]
    fn narrowing_creates_no_streams() {
        let batch = EvaluationContext::batch(seeded(3));
        for row in 0..64 {
            let context = batch.at(row);
            let _ = context.item(row).at(0).now();
        }
        let streams = batch.shared.streams.borrow();
        assert!(streams.rows.is_empty());
        assert!(streams.items.is_empty());
        assert!(streams.children.is_empty());
    }

    #[test]
    fn rows_replay_alone() {
        let batch = EvaluationContext::batch(seeded(7));
        let drawn: Vec<u64> = (0..4).map(|_| batch.next_u64(3, SITE)).collect();
        let alone = EvaluationContext::new(Pinned {
            now: Some(batch.now()),
            seed: batch.row_seed(3),
            ..Pinned::default()
        });
        let again: Vec<u64> = (0..4).map(|_| alone.next_u64(0, SITE)).collect();
        assert_eq!(drawn, again);
        assert_eq!(batch.row_seed(3), Some(row_seed(7, 3)));
        assert_eq!(batch.seed(), None);
    }

    #[test]
    fn items_derive_from_their_row() {
        let batch = EvaluationContext::batch(seeded(5));
        let items = batch.rows(&[2, 4]).items(&[(1, 0), (1, 1), (0, 3)]);
        let drawn: Vec<u64> = (0..3).map(|i| items.next_u64(i, SITE)).collect();
        let alone = EvaluationContext::new(seeded(row_seed(5, 4)));
        let looped = alone.items(&[(0, 0), (0, 1)]);
        assert_eq!(
            drawn[..2],
            [looped.next_u64(0, SITE), looped.next_u64(1, SITE)]
        );
        assert_eq!(batch.row_seed(4), Some(row_seed(5, 4)));
        assert_eq!(alone.seed(), Some(row_seed(5, 4)));
        assert_eq!(batch.row_seed(1), None);
    }

    #[test]
    fn an_item_matches_its_loop_position() {
        let alone = EvaluationContext::new(seeded(11));
        let looped = alone.items(&[(0, 0), (0, 1), (0, 2)]);
        let expected: Vec<u64> = (0..3).map(|i| looped.next_u64(i, SITE)).collect();
        let again = EvaluationContext::new(seeded(11));
        let single: Vec<u64> = (0..3).map(|i| again.item(i).next_u64(0, SITE)).collect();
        assert_eq!(expected, single);
    }

    #[test]
    fn two_contexts_do_not_share_streams() {
        let a = EvaluationContext::new(seeded(1));
        let b = EvaluationContext::new(seeded(1));
        let first = a.next_u64(0, SITE);
        assert_eq!(b.next_u64(0, SITE), first);
        assert_ne!(a.next_u64(0, SITE), first);
    }

    #[test]
    fn row_contexts_read_their_row() {
        let batch = EvaluationContext::batch(seeded(9));
        let row = batch.row(2);
        assert_eq!(row.index(), 2);
        let drawn = row.next_u64();
        let alone = EvaluationContext::new(seeded(row_seed(9, 2)));
        assert_eq!(alone.row(0).next_u64(), drawn);
    }

    #[test]
    fn sites_draw_independently() {
        let label = location(&["expression", "node", "key"]);
        let (first, second) = (Site::new(label, 0), Site::new(label, 1));
        let busy = EvaluationContext::new(seeded(4));
        for _ in 0..3 {
            busy.next_u64(0, first);
        }
        let quiet = EvaluationContext::new(seeded(4));
        assert_eq!(busy.next_u64(0, second), quiet.next_u64(0, second));
        assert_eq!(busy.next_u64(0, second), quiet.next_u64(0, second));
        let fresh = EvaluationContext::new(seeded(4));
        assert_ne!(fresh.next_u64(0, first), fresh.next_u64(0, first));
        assert_ne!(
            EvaluationContext::new(seeded(4)).next_u64(0, first),
            EvaluationContext::new(seeded(4)).next_u64(0, second)
        );
    }

    #[test]
    fn a_site_label_wins_over_the_located_field() {
        let label = location(&["a"]);
        let other = location(&["b"]);
        let compiled = EvaluationContext::new(seeded(6))
            .located(other)
            .next_u64(0, Site::new(label, 2));
        let runtime = EvaluationContext::new(seeded(6))
            .located(label)
            .next_u64(0, Site::new(0, 2));
        assert_eq!(compiled, runtime);
        let elsewhere = EvaluationContext::new(seeded(6))
            .located(other)
            .next_u64(0, Site::new(0, 2));
        assert_ne!(compiled, elsewhere);
    }

    #[test]
    fn narrowing_keeps_the_scope_and_field() {
        let batch = EvaluationContext::batch(seeded(12))
            .nested(location(&["decision", "call", "child"]))
            .located(location(&["field"]));
        let narrowed = batch.at(3).item(2);
        assert_eq!(narrowed.scope(), batch.scope());
        assert_eq!(narrowed.field(), batch.field());
        let nested = batch.nested(location(&["decision", "inner", "child"]));
        assert_ne!(nested.scope(), batch.scope());
        assert_eq!(nested.field(), 0);
        let alone = EvaluationContext::new(seeded(row_seed(12, 3)))
            .nested(location(&["decision", "call", "child"]))
            .located(location(&["field"]));
        assert_eq!(batch.next_u64(3, SITE), alone.next_u64(0, SITE),);
    }

    #[test]
    fn locations_are_stable() {
        assert_eq!(
            location(&["expression", "calc", "a"]),
            0x5D68_576D_4925_C850
        );
        assert_ne!(location(&["ab", "c"]), location(&["a", "bc"]));
        assert_ne!(location(&[]), 0);
    }

    #[test]
    fn draws_are_pinned() {
        let field = location(&["expression", "calc", "a"]);
        let single = EvaluationContext::new(seeded(42)).located(field);
        let batch = EvaluationContext::batch(seeded(42)).located(field);
        let drawn = [
            single.next_u64(0, Site::new(0, 0)),
            single.next_u64(0, Site::new(0, 0)),
            single.next_u64(0, Site::new(0, 1)),
            batch.next_u64(3, Site::new(0, 0)),
            batch.at(3).item(1).next_u64(0, Site::new(0, 0)),
            single
                .nested(location(&["decision", "call", "child"]))
                .next_u64(0, Site::SCRIPT),
        ];
        assert_eq!(
            drawn,
            [
                0xE0A0_738B_CB7C_FBB1,
                0x0018_4DB7_C3F4_C198,
                0xDED2_0A83_4EEC_EF04,
                0x718F_0B89_2624_9E10,
                0xCAFA_D1EF_8A7D_F658,
                0x94BB_666A_DEFA_3647,
            ]
        );
    }

    #[test]
    fn integers_are_pinned() {
        let field = location(&["expression", "calc", "a"]);
        let context = EvaluationContext::new(seeded(42)).located(field);
        let site = Site::new(0, 0);
        let drawn: Vec<Option<i64>> = [0, 1, 6, 100, 1_000_000, i64::MAX, -1]
            .into_iter()
            .map(|upper| context.random_int(0, site, upper))
            .collect();
        assert_eq!(
            drawn,
            [
                Some(0),
                Some(0),
                Some(6),
                Some(41),
                Some(621_488),
                Some(3_167_289_125_447_670_780),
                None
            ]
        );
    }

    #[test]
    fn integers_are_uniform() {
        let context = EvaluationContext::new(seeded(9));
        let mut counts = [0usize; 7];
        let draws = 70_000;
        for index in 0..draws {
            let value = context.random_int(0, Site::new(0, index), 6).unwrap();
            counts[value as usize] += 1;
        }
        let expected = draws as usize / 7;
        for count in counts {
            assert!(count.abs_diff(expected) < expected / 20, "{counts:?}");
        }
        let unit = Draw::new(1, 2, 3);
        assert_eq!(unit.int(0), Some(0));
        assert_eq!(unit.int(-5), None);
        assert!(unit.int(i64::MAX).is_some_and(|v| v >= 0));
        let wide = (0..2_000)
            .filter_map(|i| Draw::new(7, i, 0).int((1 << 62) + (1 << 61)))
            .filter(|v| *v >= 1 << 62)
            .count();
        assert!((500..833).contains(&wide), "{wide}");
    }

    #[test]
    fn instants_keep_their_precision() {
        let at = parse_instant("2026-11-04T09:30:00.125Z").unwrap();
        assert_eq!(format_instant(&at), "2026-11-04T09:30:00.125Z");
        let at = parse_instant("2026-11-04T09:30:00.12525Z").unwrap();
        assert_eq!(format_instant(&at), "2026-11-04T09:30:00.125250Z");
        let at = parse_instant("2026-11-04T09:30:00.000000001Z").unwrap();
        assert_eq!(format_instant(&at), "2026-11-04T09:30:00.000000001Z");
        let at = parse_instant("2026-11-04T10:30:00+01:00").unwrap();
        assert_eq!(format_instant(&at), "2026-11-04T09:30:00.000Z");
        for text in ["0001-01-01T00:00:00.000Z", "1999-12-31T23:59:59.999999999Z"] {
            let at = parse_instant(text).unwrap();
            assert_eq!(format_instant(&at), text);
            assert_eq!(
                at.format("%Y-%m-%dT%H:%M:%S%.9fZ").to_string()[..19],
                text[..19]
            );
        }
    }
}
