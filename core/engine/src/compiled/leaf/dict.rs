use zen_expression::lane::Dictionary;

#[derive(Debug)]
pub(crate) enum Dict {
    Text { offsets: Vec<i32>, data: String },
    Scaled { mant: Vec<i64>, scale: Vec<u8> },
    Bool(Vec<u64>),
}

impl Dict {
    pub(super) fn dictionary(&self) -> Dictionary<'_> {
        match self {
            Dict::Text { offsets, data } => Dictionary::Text {
                offsets,
                data,
                valid: None,
            },
            Dict::Scaled { mant, scale } => Dictionary::Scaled {
                mant,
                scale,
                valid: None,
            },
            Dict::Bool(bits) => Dictionary::Bool { bits, valid: None },
        }
    }
}
