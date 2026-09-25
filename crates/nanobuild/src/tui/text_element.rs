#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InputElementKind {
    FileRef,
    Image { id: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InputElement {
    pub kind: InputElementKind,
    pub start: usize,
    pub end: usize,
}

pub(crate) fn element_on_cursor(elements: &[InputElement], cursor: usize) -> Option<InputElement> {
    elements
        .iter()
        .find(|element| element.start == cursor)
        .cloned()
        .or_else(|| {
            elements
                .iter()
                .find(|element| cursor > element.start && cursor <= element.end)
                .cloned()
        })
}

pub(crate) fn snap_cursor_left(elements: &[InputElement], cursor: usize) -> usize {
    elements
        .iter()
        .find(|e| cursor > e.start && cursor <= e.end)
        .map(|e| e.start)
        .unwrap_or(cursor)
}

pub(crate) fn snap_cursor_right(elements: &[InputElement], cursor: usize) -> usize {
    elements
        .iter()
        .find(|e| cursor >= e.start && cursor < e.end)
        .map(|e| e.end)
        .unwrap_or(cursor)
}

pub(crate) fn shift_elements_insert(elements: &mut [InputElement], at: usize, len: usize) {
    if len == 0 {
        return;
    }
    for e in elements {
        if e.start >= at {
            e.start += len;
            e.end += len;
        } else if e.end > at {
            e.end += len;
        }
    }
}

pub(crate) fn shift_elements_delete(elements: &mut Vec<InputElement>, start: usize, end: usize) {
    if end <= start {
        return;
    }
    let len = end - start;
    elements.retain_mut(|e| {
        if e.end <= start {
            true
        } else if e.start >= end {
            e.start -= len;
            e.end -= len;
            true
        } else {
            false
        }
    });
}

pub(crate) fn expand_range_to_elements(
    elements: &[InputElement],
    mut start: usize,
    mut end: usize,
) -> (usize, usize) {
    loop {
        let mut grew = false;
        for e in elements {
            if e.end <= start || e.start >= end {
                continue;
            }
            if e.start < start {
                start = e.start;
                grew = true;
            }
            if e.end > end {
                end = e.end;
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    (start, end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_ref(start: usize, end: usize) -> InputElement {
        InputElement {
            kind: InputElementKind::FileRef,
            start,
            end,
        }
    }

    #[test]
    fn snap_and_on_cursor_use_inclusive_end() {
        let e = [file_ref(4, 16)];
        assert_eq!(element_on_cursor(&e, 4).map(|x| x.start), Some(4));
        assert_eq!(element_on_cursor(&e, 16).map(|x| x.start), Some(4));
        assert_eq!(element_on_cursor(&e, 3), None);
        assert_eq!(element_on_cursor(&e, 17), None);
        assert_eq!(snap_cursor_left(&e, 16), 4);
        assert_eq!(snap_cursor_left(&e, 10), 4);
        assert_eq!(snap_cursor_left(&e, 4), 4);
        assert_eq!(snap_cursor_right(&e, 4), 16);
        assert_eq!(snap_cursor_right(&e, 10), 16);
        assert_eq!(snap_cursor_right(&e, 16), 16);
    }

    #[test]
    fn shift_insert_before_moves_element_insert_at_end_does_not_grow() {
        let mut els = vec![file_ref(4, 8)];
        shift_elements_insert(&mut els, 0, 2);
        assert_eq!(els[0], file_ref(6, 10));
        shift_elements_insert(&mut els, 10, 3);
        assert_eq!(els[0], file_ref(6, 10));
        shift_elements_insert(&mut els, 6, 1);
        assert_eq!(els[0], file_ref(7, 11));
    }

    #[test]
    fn shift_insert_inside_grows_end() {
        let mut els = vec![file_ref(0, 5)];
        shift_elements_insert(&mut els, 5, 2);
        assert_eq!(els[0], file_ref(0, 5));
        shift_elements_insert(&mut els, 3, 2);
        assert_eq!(els[0], file_ref(0, 7));
    }

    #[test]
    fn shift_delete_drops_overlap_and_shifts_later() {
        let mut els = vec![file_ref(0, 4), file_ref(8, 12)];
        shift_elements_delete(&mut els, 8, 12);
        assert_eq!(els, vec![file_ref(0, 4)]);
        els = vec![file_ref(0, 4), file_ref(8, 12)];
        shift_elements_delete(&mut els, 0, 2);
        assert_eq!(els, vec![file_ref(6, 10)]);
    }

    #[test]
    fn expand_range_swallows_intersecting_elements() {
        let els = [file_ref(4, 10), file_ref(20, 25)];
        assert_eq!(expand_range_to_elements(&els, 6, 8), (4, 10));
        assert_eq!(expand_range_to_elements(&els, 0, 2), (0, 2));
        assert_eq!(expand_range_to_elements(&els, 9, 21), (4, 25));
    }

    #[test]
    fn on_cursor_prefers_next_element_at_shared_boundary() {
        let e = [file_ref(0, 4), file_ref(4, 8)];
        assert_eq!(
            element_on_cursor(&e, 4).map(|x| (x.start, x.end)),
            Some((4, 8))
        );
    }
}
