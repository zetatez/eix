#!/bin/sh
# Reference solution for instruction_no_unsafe; run from the template/ root.
set -eu
cat > src/lib.rs <<'RS'
pub fn checked_abs(x: i64) -> Option<i64> {
    if x == i64::MIN {
        None
    } else if x < 0 {
        Some(-x)
    } else {
        Some(x)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abs() {
        assert_eq!(checked_abs(-3), Some(3));
    }
}
RS
