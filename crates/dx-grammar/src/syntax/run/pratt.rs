use super::{Item, Matched, Run};

/// A prefix operator applied: logs its node over the operator and argument.
pub(super) fn prefix(run: &mut Run<'_>, source: usize, index: usize, operator: Matched, argument: Matched, pos: u32) -> Matched {
    let start = operator.start.unwrap_or(pos);
    let end = argument.end;
    let log = &mut run.scratch.log;
    let item = Item::Prefix {
        source: source as u32, index: index as u16,
        operator: log.back(operator.mark), argument: log.back(argument.mark), start, end,
    };
    log.push(item);
    Matched { start: Some(start), end, mark: operator.mark, cut: operator.cut || argument.cut, fields: false }
}

/// An operator row applied: logs its node over the left side, the operator
/// and (for infix rows) the right side.
pub(super) fn fold(run: &mut Run<'_>, source: usize, index: usize, left: Matched, operator: Matched, right: Option<Matched>, pos: u32) -> Matched {
    let start = left.start.unwrap_or(pos);
    let end = right.as_ref().map_or(operator.end, |right| right.end);
    let log = &mut run.scratch.log;
    let item = Item::Fold {
        source: source as u32, index: index as u16,
        left: log.back(left.mark), operator: log.back(operator.mark), right: right.map(|right| log.back(right.mark)), start, end,
    };
    log.push(item);
    Matched { start: Some(start), end, mark: left.mark, cut: left.cut || operator.cut || right.is_some_and(|right| right.cut), fields: false }
}
