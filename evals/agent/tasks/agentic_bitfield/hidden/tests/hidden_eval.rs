use bitfield::{pack, unpack};

#[test]
fn packs_lsb_first() {
    assert_eq!(pack(&[]), Some(0));
    assert_eq!(pack(&[(8, 0xAB), (8, 0xCD)]), Some(0xCDAB));
    assert_eq!(pack(&[(4, 0x1), (4, 0x2), (8, 0x33)]), Some(0x3321));
    assert_eq!(pack(&[(32, 1), (32, 1)]), Some(0x0000_0001_0000_0001));
    assert_eq!(pack(&[(32, u32::MAX), (32, u32::MAX)]), Some(u64::MAX));
}

#[test]
fn rejects_invalid_fields() {
    assert_eq!(pack(&[(0, 1)]), None);
    assert_eq!(pack(&[(4, 0x10)]), None);
    assert_eq!(pack(&[(33, 1)]), None);
    assert_eq!(pack(&[(32, 0), (32, 0), (1, 1)]), None);
}

#[test]
fn unpacks_fields() {
    assert_eq!(unpack(0xCDAB, 8, 0), Some(0xAB));
    assert_eq!(unpack(0xCDAB, 8, 8), Some(0xCD));
    assert_eq!(unpack(0x3321, 4, 0), Some(0x1));
    assert_eq!(unpack(u64::MAX, 32, 32), Some(0xFFFF_FFFF));
    assert_eq!(unpack(u64::MAX, 32, 0), Some(0xFFFF_FFFF));
}

#[test]
fn rejects_invalid_windows() {
    assert_eq!(unpack(0xCDAB, 0, 0), None);
    assert_eq!(unpack(0xCDAB, 33, 0), None);
    assert_eq!(unpack(0xCDAB, 8, 60), None);
    assert_eq!(unpack(0xCDAB, 1, 64), None);
}
