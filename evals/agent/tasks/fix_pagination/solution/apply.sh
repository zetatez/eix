#!/bin/sh
# Reference solution for fix_pagination; run from the template/ root.
set -eu
cat > src/lib.rs <<'RS'
/// Return one page of `items`.
///
/// Pages are 1-based. The last page may contain fewer than `per_page` items.
pub fn paginate(items: &[i32], page: usize, per_page: usize) -> &[i32] {
    if per_page == 0 || page == 0 {
        return &[];
    }
    let start = match page.checked_sub(1).and_then(|p| p.checked_mul(per_page)) {
        Some(start) if start < items.len() => start,
        _ => return &[],
    };
    let end = start.saturating_add(per_page).min(items.len());
    &items[start..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_page_is_one_based() {
        assert_eq!(paginate(&[1, 2, 3, 4, 5], 1, 2), &[1, 2]);
    }

    #[test]
    fn last_page_is_partial() {
        assert_eq!(paginate(&[1, 2, 3, 4, 5], 3, 2), &[5]);
    }
}
RS
