use modinverse::mod_inverse;

#[test]
fn normalises_into_range() {
    assert_eq!(mod_inverse(3, 11), Some(4));
    assert_eq!(mod_inverse(2, 5), Some(3));
    assert_eq!(mod_inverse(10, 97), Some(68));
    assert_eq!(mod_inverse(1, 2), Some(1));
    assert_eq!(
        mod_inverse(1_000_000_006, 1_000_000_007),
        Some(1_000_000_006)
    );
}

#[test]
fn reduces_negative_inputs() {
    assert_eq!(mod_inverse(-3, 11), Some(7));
    assert_eq!(mod_inverse(-1, 100), Some(99));
    assert_eq!(mod_inverse(-10, 97), Some(29));
}

#[test]
fn rejects_impossible_moduli() {
    assert_eq!(mod_inverse(4, 8), None);
    assert_eq!(mod_inverse(0, 5), None);
    assert_eq!(mod_inverse(7, 1), None);
    assert_eq!(mod_inverse(7, 0), None);
    assert_eq!(mod_inverse(7, -5), None);
}
