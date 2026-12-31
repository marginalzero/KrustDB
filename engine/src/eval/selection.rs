//! Row positions after a filter. The absence of a filter retains the input
//! attributes. A full match still gathers the column like any other selection.
use super::{Column, ErrorKind, QError, Value, ops, type_error};

pub(super) enum Selection {
    Full(usize),
    Indices(Vec<usize>),
}

impl Selection {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Full(n) => *n,
            Self::Indices(rows) => rows.len(),
        }
    }

    /// Only for translating filtered offsets back to input positions.
    /// A full match still needs a gather when binding a column.
    pub(super) fn remapping(&self) -> Option<&[usize]> {
        match self {
            Self::Full(_) => None,
            Self::Indices(rows) => Some(rows),
        }
    }

    pub(super) fn materialize(&mut self) -> &[usize] {
        if let Self::Full(n) = self {
            *self = Self::Indices((0..*n).collect());
        }
        self.remapping().expect("materialized positions")
    }
}

pub(super) fn filter_rows(
    rows: Option<Selection>,
    total_rows: usize,
    keep: Value,
) -> Result<Selection, QError> {
    let len = rows.as_ref().map_or(total_rows, Selection::len);
    match keep {
        Value::Vector(Column::Bools(mask)) if mask.len() == len => {
            if let Some(Selection::Indices(rows)) = rows {
                let kept = rows
                    .into_iter()
                    .zip(mask.iter())
                    .filter_map(|(r, &k)| k.then_some(r))
                    .collect();
                return Ok(Selection::Indices(kept));
            }
            Ok(ops::mask::selection(&mask)?.map_or(Selection::Full(len), Selection::Indices))
        }
        Value::Bool(true) => Ok(rows.unwrap_or(Selection::Full(len))),
        Value::Bool(false) => Ok(Selection::Indices(Vec::new())),
        Value::Vector(Column::Bools(_)) => Err(QError::new(ErrorKind::Length)),
        _ => Err(type_error()),
    }
}

#[test]
fn filtering_keeps_original_ordinals_across_random_masks() {
    let mut random = fastrand::Rng::with_seed(572);
    for len in [0, 1, 7, 8, 63, 64, 65, 1024, 16387] {
        for density in [0, 1, 10, 50, 90, 99, 100] {
            let mut rows = None;
            let mut expected = (0..len).collect::<Vec<_>>();
            for _ in 0..4 {
                let mask: Vec<bool> = expected
                    .iter()
                    .map(|_| random.u8(0..100) < density)
                    .collect();
                expected = expected
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| mask[*index])
                    .map(|(_, &ordinal)| ordinal)
                    .collect();
                let selected =
                    filter_rows(rows, len, Value::Vector(Column::Bools(mask.into()))).unwrap();
                match &selected {
                    Selection::Full(count) => assert!((0..*count).eq(expected.iter().copied())),
                    Selection::Indices(indices) => assert_eq!(indices, &expected),
                }
                rows = Some(selected);
            }
        }
    }
}
