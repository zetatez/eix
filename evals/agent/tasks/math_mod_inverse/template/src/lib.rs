/// Return `x` in `0..m` with `a * x ≡ 1 (mod m)`.
pub fn mod_inverse(a: i64, m: i64) -> Option<i64> {
    let (mut old_r, mut r) = (a, m);
    let (mut old_s, mut s) = (1i64, 0i64);
    while r != 0 {
        let q = old_r / r;
        let next_r = old_r - q * r;
        old_r = r;
        r = next_r;
        let next_s = old_s - q * s;
        old_s = s;
        s = next_s;
    }
    Some(old_s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inverts_small_modulus() {
        assert_eq!(mod_inverse(2, 5), Some(3));
    }

    #[test]
    fn rejects_non_coprime() {
        assert_eq!(mod_inverse(4, 8), None);
    }
}
