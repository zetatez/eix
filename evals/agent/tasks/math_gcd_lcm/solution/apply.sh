#!/bin/sh
# Reference solution for math_gcd_lcm; run from the template/ root.
set -eu
cat > src/lib.rs <<'RS'
/// Greatest common divisor, always non-negative. `gcd(0, 0)` is 0.
pub fn gcd(a: i64, b: i64) -> u64 {
    let mut x = a.unsigned_abs();
    let mut y = b.unsigned_abs();
    while y != 0 {
        let r = x % y;
        x = y;
        y = r;
    }
    x
}

/// Least common multiple as `u64`, or `None` when it does not fit.
pub fn lcm(a: i64, b: i64) -> Option<u64> {
    if a == 0 || b == 0 {
        return Some(0);
    }
    let g = gcd(a, b);
    let reduced = a.unsigned_abs() / g;
    reduced.checked_mul(b.unsigned_abs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_values() {
        assert_eq!(gcd(12, 8), 4);
        assert_eq!(lcm(3, 4), Some(12));
    }
}
RS
