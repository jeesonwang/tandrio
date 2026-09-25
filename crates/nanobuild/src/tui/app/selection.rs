use super::*;

pub(super) fn group_id_of(units: &[ActivityUnit], member: EntryId) -> Option<EntryId> {
    units.iter().find_map(|unit| match unit {
        ActivityUnit::Group(run) if run.members.contains(&member) => Some(run.group_id),
        _ => None,
    })
}

pub(super) fn first_member_of(units: &[ActivityUnit], group_id: EntryId) -> Option<EntryId> {
    units.iter().find_map(|unit| match unit {
        ActivityUnit::Group(run) if run.group_id == group_id => run.members.first().copied(),
        _ => None,
    })
}

pub(super) fn resolved_selection(
    selected: Option<InteractionTarget>,
    units: &[ActivityUnit],
    old_targets: &[InteractionTarget],
    new_targets: &[InteractionTarget],
) -> Option<InteractionTarget> {
    let target = selected?;
    if new_targets.contains(&target) {
        return Some(target);
    }
    if let InteractionTarget::Member(id) = target {
        if let Some(group_id) = group_id_of(units, id) {
            let header = InteractionTarget::GroupHeader(group_id);
            if new_targets.contains(&header) {
                return Some(header);
            }
        }
    }
    nearest_surviving_target(target, old_targets, new_targets)
}

pub(super) fn nearest_surviving_target(
    lost: InteractionTarget,
    old_targets: &[InteractionTarget],
    new_targets: &[InteractionTarget],
) -> Option<InteractionTarget> {
    let old_idx = old_targets.iter().position(|target| *target == lost)?;
    let mut best: Option<(usize, bool, InteractionTarget)> = None;
    for (index, target) in old_targets.iter().enumerate() {
        if *target == lost || !new_targets.contains(target) {
            continue;
        }
        let dist = index.abs_diff(old_idx);
        let later = index > old_idx;
        let better = match best {
            None => true,
            Some((best_dist, best_later, _)) => {
                dist < best_dist || (dist == best_dist && later && !best_later)
            }
        };
        if better {
            best = Some((dist, later, *target));
        }
    }
    best.map(|(_, _, target)| target)
}
