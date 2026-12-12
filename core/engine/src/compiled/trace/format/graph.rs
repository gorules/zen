pub(crate) fn cell_field(k: &str) -> Option<&str> {
    if !k.ends_with(']') {
        return None;
    }
    let i = k.rfind('[')?;
    let inner = &k[i + 1..k.len() - 1];
    if inner.contains(']') {
        return None;
    }
    Some(&k[..i])
}

pub(crate) fn cell_parts(k: &str) -> Option<(&str, &str)> {
    let field = cell_field(k)?;
    Some((field, &k[field.len() + 1..k.len() - 1]))
}

pub fn plain_path(f: &str) -> bool {
    f.split('.').all(|s| {
        let b = s.as_bytes();
        !b.is_empty()
            && (b[0].is_ascii_alphabetic() || b[0] == b'_')
            && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
    })
}
