use super::log::Stretch;
use super::{Answer, Context, Matched, MemoEntry, Run};

pub(super) type Key = (usize, u32, Context, u16);

pub(super) enum Enter {
    Return(Answer),
    Body(Option<Key>),
}

pub(super) fn enter(run: &mut Run<'_>, expression: usize, pos: u32, context: Context, power: u16) -> Enter {
    run.scratch.counts.enters += 1;
    if !run.possible_start(expression, pos, context) {
        run.scratch.counts.impossible_starts += 1;
        // Only the labels a body would record depend on running it.
        if !run.diagnose { return Enter::Return(Err(run.fail(pos, "alternative"))); }
        return Enter::Body(None);
    }
    if !run.program.lowered[expression].memo { return Enter::Body(None); }
    let key = (expression, pos, context, power);
    match run.scratch.memo.get(&key) {
        Some(Some(Ok(entry))) => {
            run.scratch.counts.memo_hits += 1;
            let entry = *entry;
            // The same stretch again, at the log's end.
            let mark = run.mark();
            run.scratch.log.paste(entry.stretch);
            return Enter::Return(Ok(Matched { start: entry.start, end: entry.end, mark, cut: false, fields: false }));
        }
        Some(Some(Err(failure))) => {
            run.scratch.counts.memo_hits += 1;
            return Enter::Return(Err(failure.clone()));
        }
        Some(None) => return Enter::Return(Err(run.fail(pos, "non-recursive production"))),
        None => {}
    }
    run.scratch.memo.insert(key, None);
    Enter::Body(Some(key))
}

/// A production's answer as its callers see it: fields bound inside stay
/// inside, a cut inside binds nothing outside. Kept for the next asker.
pub(super) fn finish(run: &mut Run<'_>, key: Option<Key>, answer: Answer) -> Answer {
    let answer = answer.map(|mut matched| {
        if std::mem::take(&mut matched.fields) {
            let back = run.scratch.log.back(matched.mark);
            run.scratch.log.push(super::Item::Clear { back });
        }
        matched.cut = false;
        matched
    });
    if let Some(key) = key {
        run.scratch.counts.memo_stores += 1;
        let stored = match &answer {
            Ok(matched) => {
                // Kept in start order (inner productions finish first) for
                // the cut that moves stretches aside.
                let recent = &mut run.scratch.log.recent;
                let at = recent.partition_point(|&(_, start)| start <= matched.mark);
                recent.insert(at, (key, matched.mark));
                Ok(MemoEntry { start: matched.start, end: matched.end, stretch: Stretch::Log { start: matched.mark, end: run.mark() } })
            }
            Err(failure) => Err(failure.clone()),
        };
        run.scratch.memo.insert(key, Some(stored));
    }
    answer
}
