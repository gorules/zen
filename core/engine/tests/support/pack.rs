use serde_json::Value;
use std::collections::BTreeSet;
use zen_engine::compiled::{Column, Columns};
use zen_engine::Variable;

/// Columns with the same cells as the documents.
pub fn pack(cells: Vec<Option<&Value>>) -> Column<'static> {
    let given: Vec<_> = cells.iter().flatten().copied().collect();
    let column = if !given.is_empty() && given.iter().all(|v| v.is_object()) {
        let keys = given.iter().flat_map(|v| v.as_object().unwrap().keys());
        let fields = keys.collect::<BTreeSet<_>>().into_iter().map(|key| {
            let field = cells.iter().map(|v| v.and_then(|v| v.get(key)));
            (key, pack(field.collect()))
        });
        let empty = Columns::new(cells.len());
        Column::Struct(Box::leak(Box::new(
            fields.fold(empty, |all, (key, field)| all.with(key, field)),
        )))
    } else if !given.is_empty() && given.iter().all(|v| v.is_array()) {
        let mut items = vec![];
        let mut offsets = vec![0];
        for cell in &cells {
            items.extend(cell.iter().flat_map(|v| v.as_array().unwrap()).map(Some));
            offsets.push(items.len())
        }
        Column::List(offsets.leak(), Box::leak(Box::new(pack(items))))
    } else {
        let cells = cells.iter().map(|v| v.map(Variable::from));
        Column::Any(Vec::leak(cells.map(Option::unwrap_or_default).collect()))
    };
    if given.len() == cells.len() {
        return column;
    }
    let given: Vec<_> = cells.iter().map(Option::is_some).collect();
    Column::Present(Box::leak(Box::new(column)), given.leak())
}
