pub struct DotPath;

impl DotPath {
    #[inline]
    pub fn tail<'a>(long: &'a str, short: &str) -> Option<&'a str> {
        let (at, bytes) = (short.len(), long.as_bytes());
        match bytes.get(at) {
            Some(b'.')
                if at == 0
                    || bytes[at - 1] == short.as_bytes()[at - 1]
                        && bytes[..at] == *short.as_bytes() =>
            {
                Some(&long[at + 1..])
            }
            _ => None,
        }
    }

    #[inline]
    pub fn under(long: &str, short: &str) -> bool {
        Self::tail(long, short).is_some()
    }

    #[inline]
    pub fn within(long: &str, short: &str) -> bool {
        long == short || Self::under(long, short)
    }

    #[inline]
    pub fn nested(a: &str, b: &str) -> bool {
        Self::under(a, b) || Self::under(b, a)
    }

    #[inline]
    pub fn overlaps(a: &str, b: &str) -> bool {
        a == b || Self::nested(a, b)
    }

    #[inline]
    pub fn indexed(long: &str, short: &str) -> bool {
        long.strip_prefix(short)
            .is_some_and(|rest| rest.starts_with('.') || rest.starts_with('['))
    }

    #[inline]
    pub fn plain(key: &str) -> bool {
        !key.is_empty() && !key.bytes().any(|b| b == b'.' || b == b'\\')
    }

    pub fn escape(key: &str) -> std::borrow::Cow<'_, str> {
        if Self::plain(key) {
            return std::borrow::Cow::Borrowed(key);
        }
        let mut escaped = String::with_capacity(key.len() + 2);
        escaped.push('\\');
        for c in key.chars() {
            match c {
                '\\' => escaped.push_str("\\\\"),
                '.' => escaped.push_str("\\:"),
                c => escaped.push(c),
            }
        }
        std::borrow::Cow::Owned(escaped)
    }

    #[inline]
    pub fn unescape(segment: &str) -> std::borrow::Cow<'_, str> {
        match segment.strip_prefix('\\') {
            Some(rest) => std::borrow::Cow::Owned(Self::unescaped(rest)),
            None => std::borrow::Cow::Borrowed(segment),
        }
    }

    #[cold]
    fn unescaped(rest: &str) -> String {
        let mut key = String::with_capacity(rest.len());
        let mut chars = rest.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => match chars.next() {
                    Some(':') => key.push('.'),
                    Some(next) => key.push(next),
                    None => {}
                },
                c => key.push(c),
            }
        }
        key
    }
}

#[cfg(test)]
mod tests {
    use super::DotPath;

    #[test]
    fn dotted_relations() {
        assert_eq!(DotPath::tail("a.b.c", "a"), Some("b.c"));
        assert_eq!(DotPath::tail("ab", "a"), None);
        assert!(DotPath::under("a.b", "a"));
        assert!(!DotPath::under("ab", "a"));
        assert!(!DotPath::under("a", "a"));
        assert!(DotPath::within("a", "a"));
        assert!(DotPath::within("a.b.c", "a.b"));
        assert!(!DotPath::within("a.bc", "a.b"));
        assert!(DotPath::nested("a", "a.b") && DotPath::nested("a.b", "a"));
        assert!(!DotPath::nested("a", "a"));
        assert!(
            DotPath::overlaps("a", "a")
                && DotPath::overlaps("a.b", "a")
                && !DotPath::overlaps("a", "b")
        );
        assert!(DotPath::indexed("a[0]", "a") && DotPath::indexed("a.b", "a"));
        assert!(!DotPath::indexed("ab", "a"));
    }

    #[test]
    fn escaped_segments_round_trip_and_never_split() {
        for key in [
            "a", "a.b", "", ".", "\\", "a\\:b", "\\:", "x.y.z", "\\\\.", "é.ü",
        ] {
            let escaped = DotPath::escape(key);
            assert!(!escaped.contains('.'), "{key:?} -> {escaped:?}");
            assert_eq!(DotPath::unescape(&escaped), key, "{key:?} -> {escaped:?}");
            assert_eq!(DotPath::plain(&escaped), DotPath::plain(key), "{key:?}");
        }
        assert_ne!(DotPath::escape("a.b"), DotPath::escape("a\\:b"));
        assert_ne!(DotPath::escape(""), DotPath::escape("\\"));
    }
}
