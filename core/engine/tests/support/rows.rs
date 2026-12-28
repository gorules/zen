use zen_engine::compiled::{Kinds, Series, Session};
use zen_engine::Variable;
use zen_expression::variable::VariableMap;

pub struct Tree<'s> {
    series: Series<'s>,
    fields: Vec<(String, Tree<'s>)>,
    items: Option<(Vec<usize>, Box<Tree<'s>>)>,
}
impl<'s> From<Series<'s>> for Tree<'s> {
    fn from(series: Series<'s>) -> Self {
        let kinds = series.kinds();
        let fields = match kinds.has(Kinds::RECORD) {
            true => series.fields(),
            false => vec![],
        };
        let items = kinds.has(Kinds::LIST).then(|| {
            let (offsets, items) = series.items();
            (offsets.into_owned(), Box::new(items.into()))
        });
        Self {
            series,
            fields: (fields.into_iter())
                .map(|(key, field)| (key.to_string(), field.into()))
                .collect(),
            items,
        }
    }
}
impl Tree<'_> {
    pub fn row(&self, row: usize) -> Option<Variable> {
        let cell = self.series.at(row);
        match cell.kind() {
            Kinds::MISSING => None,
            Kinds::RECORD => {
                let mut record = VariableMap::with_capacity(self.fields.len());
                for (key, field) in &self.fields {
                    if let Some(value) = field.row(row) {
                        record.insert(key.as_str().into(), value);
                    }
                }
                Some(Variable::from_object(record))
            }
            Kinds::LIST => {
                let (offsets, items) = self.items.as_ref().unwrap();
                let range = offsets[row]..offsets[row + 1];
                let items = range.map(|i| items.row(i).unwrap_or(Variable::Null));
                Some(Variable::from_array(items.collect()))
            }
            _ => Some(self.series.value(row)),
        }
    }
    pub fn check(session: &Session) -> Result<(), String> {
        let tree = Tree::from(session.columns());
        for (key, field) in &tree.fields {
            let alone = Tree::from(session.columns().field(key).ok_or(key.as_str())?);
            for row in (0..session.len()).filter(|&row| session.error(row).is_none()) {
                let (alone, field) = (alone.row(row), field.row(row));
                if alone.as_ref().map(|v| v.to_value()) != field.as_ref().map(|v| v.to_value()) {
                    return Err(format!("row {row} of {key}: {alone:?}, not {field:?}"));
                }
            }
        }
        for row in 0..session.len() {
            let Ok(result) = session.result(row) else {
                continue;
            };
            let found = tree.row(row).unwrap_or(Variable::Null);
            let value = tree.series.value(row);
            if found.to_value() != result.to_value() || value.to_value() != result.to_value() {
                return Err(format!("row {row}: {found} or {value}, not {result}"));
            }
        }
        Ok(())
    }
}
